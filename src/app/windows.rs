use crate::geom::{PointPx, RectPx, clamp_dpi, clamp_f32, dpi_scale};
use crate::platform::core::{AppInstance, WindowHandle};
use crate::platform::instance;
use crate::platform::os::monitor_info_at_point;
use crate::platform::window::{
    WindowPosFlags, WindowShow, WindowSizeEvent, active_and_focused_windows, client_to_outer_rect,
    create_main_window, cursor_pos, frame_border_px,
};
use crate::ui::chrome::{MIN_HEIGHT_DIP, StatusLayoutCache};
use crate::ui::editor::Editor;
use crate::ui::tabs::TabDeck;
use crate::ui::window_ui::ResetScope;
use crate::ui::{ChromeMetrics, PaintDirty};

use super::model::{
    DEFAULT_MAX_H_DIP, DEFAULT_MAX_W_DIP, DEFAULT_MIN_H_DIP, DEFAULT_MIN_W_DIP, PendingDestroy,
    Tab, WindowCreateSpec, editor_status_snapshot,
};
use super::paint::{paint_and_commit_blocking, recover_gpu_all};
use super::presenter::{
    destroy_caret_if_owner, flush_turn, flush_visible_barrier, sync_global_shutdown_block,
};
use super::runtime::{
    FlushGuard, TIMER_WAKEUP, begin_turn, close_shell_dialogs_now, is_applying_exact_rect,
    is_flushing, refresh_now, shell_mut, shell_read, trigger_process_quit, try_enter_teardown,
    with_exact_rect_guard, with_flush_suppressed,
};
use super::state::{App, Window, WindowInit, should_quit_when_empty};
use super::workers::AppWake;

pub(crate) fn shutdown_app() {
    let Some(_teardown) = try_enter_teardown() else {
        return;
    };
    // Close any open modal STA Shell dialogs outside APP borrow while owner HWNDs are still alive.
    close_shell_dialogs_now();
    let (leftover, global_overlays): (Vec<(WindowHandle, bool)>, [Option<WindowHandle>; 2]) =
        shell_mut(|app| {
            app.ctx.workers.find.stop();
            app.ctx.res.vsync.stop();
            app.ctx.workers.file.drain_and_stop(5000);
            let mut all_pending: Vec<PendingDestroy> = std::mem::take(&mut app.windows)
                .into_iter()
                .map(|mut win| PendingDestroy {
                    hwnd: win.os.hwnd,
                    surface: win.os.surface.take(),
                    disable_transitions: false,
                    had_shutdown_block: true,
                })
                .collect();
            all_pending.extend(std::mem::take(&mut app.ctx.deferred_destroys));
            let leftover = all_pending
                .into_iter()
                .map(|mut pd| {
                    pd.drop_surfaces();
                    (pd.hwnd, pd.had_shutdown_block)
                })
                .collect();
            let global_overlays = [
                &mut app.ctx.overlays.keytips.overlay,
                &mut app.ctx.overlays.tooltip_overlay,
            ]
            .map(|ov| {
                let (ov_hwnd, ov_surf) = ov.take_hwnd_and_surface();
                drop(ov_surf);
                ov_hwnd
            });
            let _ = app.ctx.res.gpu.commit();
            (leftover, global_overlays)
        })
        .unwrap_or_default();
    for ov in global_overlays.into_iter().flatten() {
        ov.destroy();
    }
    for (hwnd, had_shutdown_block) in leftover {
        if had_shutdown_block {
            hwnd.set_shutdown_block_reason(None);
        }
        hwnd.kill_timer(TIMER_WAKEUP);
        destroy_caret_if_owner(hwnd);
        hwnd.destroy();
    }
}

fn default_window_outer_rect(
    anchor_hwnd: Option<WindowHandle>,
    cascade_step: u32,
) -> (i32, i32, i32, i32) {
    let pt = anchor_hwnd
        .filter(|&h| !h.is_iconic())
        .and_then(|h| h.client_to_screen(PointPx::new(1, 1)))
        .or_else(cursor_pos)
        .unwrap_or_default();
    let mon = monitor_info_at_point(pt);
    let (work, dpi) = (mon.work, mon.dpi);
    let scale = dpi_scale(dpi);
    let work_w_dip = (work.width().max(1) as f32) / scale;
    let work_h_dip = (work.height().max(1) as f32) / scale;
    let client_w_dip = clamp_f32(work_w_dip * 0.9, DEFAULT_MIN_W_DIP, DEFAULT_MAX_W_DIP);
    let client_h_dip = clamp_f32(work_h_dip * 0.9, DEFAULT_MIN_H_DIP, DEFAULT_MAX_H_DIP);

    let client_w_px = (client_w_dip * scale).round();
    let client_h_px = (client_h_dip * scale).round();
    let step = (cascade_step % 8) as f32;
    let cascade_px = (28.0 * scale).round() * step;

    let base_x = work.left as f32 + (work.width() as f32 - client_w_px) * 0.5;
    let base_y = work.top as f32 + (work.height() as f32 - client_h_px) * 0.5;
    let min_x = work.left as f32;
    let min_y = work.top as f32;
    let max_x = (work.right as f32 - client_w_px).max(min_x);
    let max_y = (work.bottom as f32 - client_h_px).max(min_y);
    let client_x = clamp_f32(base_x + cascade_px, min_x, max_x);
    let client_y = clamp_f32(base_y + cascade_px, min_y, max_y);

    client_to_outer_rect(
        client_x,
        client_y,
        client_w_dip,
        client_h_dip,
        dpi,
        frame_border_px(dpi),
    )
}

pub(crate) fn create_startup_window(inst: AppInstance) -> Result<WindowHandle, String> {
    let hwnd = {
        let _guard = FlushGuard::enter();
        let mut gpu_recovered = false;
        spawn_window(inst, WindowCreateSpec::Default, None, false, &mut gpu_recovered)
            .map_err(|(err, _)| err)?
    };
    flush_turn(false, true);
    Ok(hwnd)
}

pub(super) fn spawn_window(
    inst: AppInstance,
    spec: WindowCreateSpec,
    mut initial_tab: Option<Box<Tab>>,
    cloak_for_tear_off: bool,
    gpu_recovered: &mut bool,
) -> Result<WindowHandle, (String, Option<Box<Tab>>)> {
    if !cloak_for_tear_off {
        flush_visible_barrier(gpu_recovered);
    }

    let (x, y, w, h, instant_rect, maximize_after, detached_slot) = match spec {
        WindowCreateSpec::Default => {
            let (anchor, step) = shell_mut(|app| {
                let usable = |w: &Window| !w.os.minimized && !w.os.hwnd.is_iconic();
                let anchor = app
                    .ctx
                    .workflow
                    .last_active_hwnd
                    .filter(|&h| app.window(h).is_some_and(usable))
                    .or_else(|| app.windows.iter().find(|w| usable(w)).map(|w| w.os.hwnd));
                let s = app.ctx.workflow.cascade_step;
                app.ctx.workflow.cascade_step = app.ctx.workflow.cascade_step.wrapping_add(1);
                (anchor, s)
            })
            .unwrap_or((None, 0));
            let (ox, oy, ow, oh) = default_window_outer_rect(anchor, step);
            (ox, oy, ow, oh, None, false, None)
        }
        WindowCreateSpec::Instant {
            client_x,
            client_y,
            client_w_dip,
            client_h_dip,
            dpi,
            maximize_after,
            detached_slot,
        } => {
            let (ox, oy, ow, oh) = client_to_outer_rect(
                client_x,
                client_y,
                client_w_dip.max(ChromeMetrics::MIN_TITLE_BAR_W),
                client_h_dip.max(MIN_HEIGHT_DIP),
                dpi,
                frame_border_px(dpi),
            );
            (
                ox,
                oy,
                ow,
                oh,
                Some((client_x, client_y, client_w_dip, client_h_dip, dpi)),
                maximize_after,
                detached_slot,
            )
        }
    };
    let instant = instant_rect.is_some();

    let init_title = initial_tab
        .as_ref()
        .map_or("Untitled - Memo", |t| t.doc.window_title());

    // CreateWindowExW synchronously sends WM_NCCREATE/WM_NCCALCSIZE/WM_GETMINMAXINFO; must run outside APP borrow.
    let hwnd = match create_main_window(inst, init_title, x, y, w, h) {
        Ok(h) => h,
        Err(e) => return Err((e.to_string(), initial_tab)),
    };

    let is_dark = shell_read(|app| app.ctx.prefs.palette.is_dark).unwrap_or(false);
    hwnd.apply_dwm_chrome(is_dark);

    let (dpi, width_px, height_px, maximized) = {
        let dpi = hwnd.dpi();
        if let Some((client_x, client_y, client_w_dip, client_h_dip, spec_dpi)) = instant_rect
            && dpi != clamp_dpi(spec_dpi)
        {
            with_exact_rect_guard(hwnd, || {
                hwnd.place_client_rect_dip(
                    client_w_dip.max(ChromeMetrics::MIN_TITLE_BAR_W),
                    client_h_dip.max(MIN_HEIGHT_DIP),
                    dpi,
                    WindowPosFlags {
                        no_activate: true,
                        frame_changed: true,
                        no_size: false,
                    },
                    |_| (client_x, client_y),
                );
            });
        }
        if instant {
            // Instant spawns (tear-off / cancel-respawn) cloak before ShowWindow so rect resolves invisibly with zero fade.
            hwnd.set_dwm_transitions_disabled(true);
            hwnd.set_dwm_cloaked(true);
            let show_cmd = if cloak_for_tear_off {
                WindowShow::NoActivate
            } else if maximize_after {
                WindowShow::Maximized
            } else {
                WindowShow::Normal
            };
            with_flush_suppressed(|| hwnd.show(show_cmd));
        }
        let m = hwnd.client_metrics();
        (m.dpi, m.width_px.max(1), m.height_px.max(1), m.maximized)
    };

    let init_res = shell_mut(|app| -> Result<(), String> {
        let show_sb = app.ctx.prefs.show_status_bar;
        let word_wrap = app.ctx.prefs.word_wrap;
        let scale = dpi_scale(dpi);
        let w_dip = width_px as f32 / scale;
        let editor_area = ChromeMetrics::editor_area(w_dip, height_px as f32 / scale, show_sb);
        let tab = match initial_tab.take() {
            Some(mut t) => {
                t.editor.sync_for_activation(word_wrap, editor_area);
                *t
            }
            None => {
                let id = app.ctx.alloc_tab_id();
                let ed = Editor::new(&app.ctx.res.fonts, word_wrap, editor_area)
                    .map_err(|e| e.to_string())?;
                Tab::untitled(id, ed)
            }
        };
        let status_cache = StatusLayoutCache::new(
            &app.ctx.res.fonts,
            dpi,
            editor_status_snapshot(&tab),
            show_sb,
        );
        let surface = match app.ctx.res.gpu.create_surface(hwnd, width_px, height_px, dpi) {
            Ok(s) => s,
            Err(e) if app.ctx.res.gpu.is_device_lost(&e) => {
                recover_gpu_all(app, gpu_recovered);
                match app.ctx.res.gpu.create_surface(hwnd, width_px, height_px, dpi) {
                    Ok(s) => s,
                    Err(e2) => {
                        initial_tab = Some(Box::new(tab));
                        return Err(e2.to_string());
                    }
                }
            }
            Err(e) => {
                initial_tab = Some(Box::new(tab));
                return Err(e.to_string());
            }
        };
        let now = app.ctx.now;
        let tabs = TabDeck::with_single_tab(tab, detached_slot, w_dip);
        app.windows.push(Window::new(WindowInit {
            hwnd,
            surface,
            dpi,
            width_px,
            height_px,
            maximized,
            instant,
            tabs,
            status_cache,
            now,
        }));
        app.ctx.workflow.last_active_hwnd = Some(hwnd);
        // Render Frame 0 and block until DWM ingests it before the window becomes visible (zero blank flash).
        paint_and_commit_blocking(app, hwnd, gpu_recovered);
        Ok(())
    })
    .unwrap_or_else(|| Err("App state unavailable while initializing window.".to_owned()));

    if let Err(err) = init_res {
        hwnd.destroy();
        return Err((err, initial_tab));
    }

    if !instant {
        // Normal spawns stay uncloaked with DWM transitions enabled so Windows plays native fade-in over latched Frame 0.
        with_flush_suppressed(|| hwnd.show(WindowShow::Normal));
        reconcile_foreground_state();
    } else if !cloak_for_tear_off {
        uncloak_window(hwnd);
        reconcile_foreground_state();
    }
    refresh_now();
    Ok(hwnd)
}

pub(super) fn uncloak_window(hwnd: WindowHandle) {
    hwnd.set_dwm_cloaked(false);
    shell_mut(|app| {
        if let Some(win) = app.window_mut(hwnd) {
            win.os.cloaked = false;
        }
    });
}

pub(super) fn bring_window_to_front(hwnd: WindowHandle) {
    if shell_read(|app| app.window(hwnd).is_some_and(Window::has_native_dialog)).unwrap_or(false) {
        return;
    }
    let _guard = FlushGuard::enter();
    let mut gpu_recovered = false;
    flush_visible_barrier(&mut gpu_recovered);
    hwnd.bring_to_front();
    refresh_now();
}

pub(super) fn reconcile_foreground_state() {
    let (active_hwnd, focus_hwnd) = active_and_focused_windows();
    shell_mut(|app| {
        let now = app.ctx.now;
        for w in &mut app.windows {
            let is_active = Some(w.os.hwnd) == active_hwnd;
            let is_focused = Some(w.os.hwnd) == focus_hwnd;
            if w.os.active != is_active || w.os.focused != is_focused {
                w.os.active = is_active;
                w.os.focused = is_focused;
                if is_active && is_focused {
                    w.ui.reset_caret_blink(now);
                }
                w.os.dirty.mark_paint();
            }
        }
    });
}

pub(super) fn vanish_pending_destroy(pending: &PendingDestroy) {
    pending.hwnd.mark_dying_and_hide();
}

pub(super) fn cleanup_destroyed_hwnd_os(hwnd: WindowHandle, had_shutdown_block: bool) {
    if had_shutdown_block {
        hwnd.set_shutdown_block_reason(None);
    }
    hwnd.kill_timer(TIMER_WAKEUP);
    destroy_caret_if_owner(hwnd);
    sync_global_shutdown_block();
}

pub(super) fn finalize_destroy_window(mut pending: PendingDestroy, surfaces_before_destroy: bool) {
    let hwnd = pending.hwnd;
    let drop_surfaces = |pd: &mut PendingDestroy| {
        if pd.has_surfaces() {
            shell_mut(|app| {
                pd.drop_surfaces();
                let _ = app.ctx.res.gpu.commit();
            });
        }
    };
    if surfaces_before_destroy {
        drop_surfaces(&mut pending);
    }
    cleanup_destroyed_hwnd_os(hwnd, pending.had_shutdown_block);

    let had_capture = shell_mut(|app| {
        if app.ctx.captured_hwnd == Some(hwnd) {
            app.ctx.captured_hwnd = None;
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if had_capture {
        hwnd.release_capture_if_owner();
    }

    if pending.disable_transitions {
        hwnd.set_dwm_transitions_disabled(true);
    }

    let quit = shell_read(should_quit_when_empty)
        .unwrap_or_else(|| instance::is_shutting_down() || !instance::has_pending_handoff());
    if quit {
        trigger_process_quit();
    }

    hwnd.destroy();
    if !surfaces_before_destroy {
        drop_surfaces(&mut pending);
    }
}

pub(super) fn defer_destroy_window(pending: PendingDestroy) {
    let waker = shell_mut(|app| {
        app.ctx.deferred_destroys.push(pending);
        app.ctx.res.waker.clone()
    });
    if let Some(waker) = waker {
        let _ = waker.wake(AppWake::DeferredDestroy.token());
    }
}

pub(super) fn handle_deferred_destroys_msg() {
    if crate::is_panicked() {
        return;
    }
    if is_flushing() {
        if let Some(waker) = shell_read(|app| app.ctx.res.waker.clone()) {
            let _ = waker.wake(AppWake::DeferredDestroy.token());
        }
        return;
    }
    let pending_list = shell_mut(|app| {
        let mut list = std::mem::take(&mut app.ctx.deferred_destroys);
        for pd in &mut list {
            pd.drop_surfaces();
        }
        let _ = app.ctx.res.gpu.commit();
        list
    })
    .unwrap_or_default();

    for pending in pending_list {
        finalize_destroy_window(pending, false);
    }
}

pub(super) fn destroy_window_os_cleanup(
    hwnd: WindowHandle,
    had_shutdown_block: bool,
    quit: bool,
) {
    cleanup_destroyed_hwnd_os(hwnd, had_shutdown_block);
    if quit {
        trigger_process_quit();
    } else {
        flush_turn(false, true);
    }
}

pub(super) fn on_size(app: &mut App, hwnd: WindowHandle, event: WindowSizeEvent) {
    let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
        return;
    };
    match event {
        WindowSizeEvent::Minimized { restores_max } => {
            win.os.minimized = true;
            win.os.maximized = restores_max;
            win.reset_interaction(ctx, ResetScope::Minimized);
        }
        WindowSizeEvent::Active {
            width_px,
            height_px,
            dpi,
            maximized,
        } => {
            if width_px == 0 || height_px == 0 {
                return;
            }
            let unchanged = !win.os.minimized
                && win.os.maximized == maximized
                && win.os.width_px == width_px
                && win.os.height_px == height_px
                && win.os.dpi == dpi
                && win.surface_ready(&ctx.res.gpu);
            win.os.minimized = false;
            win.os.painted_this_vsync = false;
            win.os.maximized = maximized;
            win.os.width_px = width_px;
            win.os.height_px = height_px;
            win.os.dpi = dpi;
            if unchanged {
                return;
            }
            let area = win.editor_area(ctx.prefs.show_status_bar);
            win.active_editor_mut().sync_viewport_resize(area);
            win.reset_interaction(ctx, ResetScope::Resize);
            win.os.dirty.mark_paint();
        }
    }
}

pub(super) fn on_dpi_changed(hwnd: WindowHandle, new_dpi: u32, suggested: Option<RectPx>) {
    let found = begin_turn(|app| {
        let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
            return false;
        };
        win.os.dpi = new_dpi;
        win.reset_interaction(ctx, ResetScope::Resize);
        win.update_chrome_metrics(&ctx.res.fonts, ctx.prefs.show_status_bar);
        win.os.dirty.mark_paint();
        true
    })
    .unwrap_or(false);
    if !found {
        return;
    }
    if !is_applying_exact_rect(hwnd)
        && let Some(rect) = suggested
    {
        // Guard SetWindowPos with FlushGuard so synchronous WM_SIZE uses tight paint_window_sync_resize.
        let _guard = FlushGuard::enter();
        hwnd.set_pos_rect(
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            WindowPosFlags {
                no_activate: true,
                frame_changed: false,
                no_size: false,
            },
        );
        sync_window_rect_after_move(hwnd, false);
        refresh_now();
    }
    flush_turn(false, true);
}

pub(super) fn sync_window_rect_after_move(hwnd: WindowHandle, clear_dwm_transitions: bool) {
    let m = hwnd.client_metrics();
    shell_mut(|app| {
        let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
            return;
        };
        if clear_dwm_transitions {
            win.set_dwm_transitions_disabled(false);
        }
        if !win.os.minimized && m.width_px > 0 && m.height_px > 0 {
            let prev_max = win.os.maximized;
            win.os.dpi = m.dpi;
            win.os.maximized = m.maximized;
            win.os.width_px = m.width_px;
            win.os.height_px = m.height_px;
            let area = win.editor_area(ctx.prefs.show_status_bar);
            win.active_editor_mut().sync_viewport_resize(area);
            if prev_max != m.maximized
                || win.os.dirty != PaintDirty::None
                || !win.surface_ready(&ctx.res.gpu)
            {
                win.os.dirty.mark_paint();
            }
        }
    });
}

pub(super) fn set_exact_client_rect(
    hwnd: WindowHandle,
    cx: f32,
    cy: f32,
    cw: f32,
    ch: f32,
    expected_dpi: u32,
) {
    hwnd.place_client_rect_dip(
        cw.max(ChromeMetrics::MIN_TITLE_BAR_W),
        ch.max(MIN_HEIGHT_DIP),
        expected_dpi,
        WindowPosFlags {
            no_activate: false,
            frame_changed: true,
            no_size: false,
        },
        |_| (cx, cy),
    );
}
