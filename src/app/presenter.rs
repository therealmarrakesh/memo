use std::cell::RefCell;
use std::time::Duration;

use crate::geom::{PointPx, Rect, clamp_f32, dpi_scale};
use crate::gfx::WindowSurface;
use crate::input::{CursorKind, NcHit};
use crate::platform::core::WindowHandle;
use crate::platform::ime;
use crate::platform::overlay::create_overlay_window;
use crate::platform::window::{NcHitResult, SystemCaret, cursor_pos_and_window, set_cursor};
use crate::ui::editor::text_viewport;
use crate::ui::overlay::TooltipHoverParams;
use crate::ui::theme::Theme;
use crate::ui::window_ui::{ActiveCaretTarget, HoverTooltip, PointerLocation, ResetScope};
use crate::ui::{PaintDirty, WakeDemand};

use super::model::OverlayPresent;
use super::paint::{
    KeyTipsPresentParams, paint_window_dirty, prepare_keytips_gpu, prepare_tooltip_gpu,
    recover_gpu_all, repaint_all_visible_no_recover,
};
use super::runtime::{
    FlushGuard, SHUTDOWN_BLOCK_REASON, TIMER_WAKEUP, is_flushing, is_sync_resize_suppressed,
    refresh_now, set_shutdown_blocked, shell_mut, shell_read,
};
use super::state::{App, AppCtx, Window, overlay_owner};

thread_local! {
    static CARET: RefCell<SystemCaret> = RefCell::new(SystemCaret::default());
}

fn with_caret(f: impl FnOnce(&mut SystemCaret)) {
    if crate::is_panicked() {
        return;
    }
    CARET.with(|cell| {
        if let Ok(mut g) = cell.try_borrow_mut() {
            f(&mut g);
        }
    });
}

pub(super) fn destroy_caret_if_owner(hwnd: WindowHandle) {
    with_caret(|c| c.destroy_if_owner(hwnd));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PresentMode {
    Normal,
    PointerPaced,
    Blocking,
}

pub(super) fn drain_pending_ime() {
    while let Some((hwnd, action)) = shell_mut(|app| app.ctx.pop_ime()).flatten() {
        hwnd.notify_ime(action);
    }
}

pub(super) fn sync_capture() {
    let op = shell_mut(|app| {
        let desired = app
            .windows
            .iter()
            .find(|w| w.ui.has_capture())
            .map(|w| w.os.hwnd);
        let prev = app.ctx.captured_hwnd;
        if desired == prev {
            return None;
        }
        app.ctx.captured_hwnd = desired;
        Some((prev, desired))
    })
    .flatten();
    if let Some((old, new)) = op {
        match (old, new) {
            (_, Some(dst)) => dst.set_capture(),
            (Some(old_hwnd), None) => old_hwnd.release_capture_if_owner(),
            (None, None) => {}
        }
    }
}

pub(super) fn flush_turn(pointer_paced: bool, pointer_or_window_event: bool) {
    if crate::is_panicked() || is_flushing() {
        return;
    }
    let _guard = FlushGuard::enter();
    let mut gpu_recovered = false;

    // 1. Drain pending IME notifications outside APP borrow.
    drain_pending_ime();

    // 2. Sync OS capture before paint so synchronous WM_CAPTURECHANGED updates state prior to draw.
    sync_capture();

    // 3. Sync derived visuals (scrollbars, tab strip layout, caret steady timeout, focused caret wrap).
    let any_full_or_titlebar = shell_mut(|app| {
        let mut needs_probe = false;
        for win in &mut app.windows {
            if !win.os.minimized && win.active_focused() {
                let prev_total = win.active_editor().total_rows();
                win.active_editor_mut().ensure_caret_wrapped();
                if win.active_editor().total_rows() != prev_total {
                    win.os.dirty.mark_paint();
                }
            }
            win.sync_derived_visuals(&app.ctx);
            if matches!(win.os.dirty, PaintDirty::Full | PaintDirty::TitleBar) {
                needs_probe = true;
            }
        }
        needs_probe
    })
    .unwrap_or(false);

    // 4. Automatic stationary pointer/hover/cursor probe (skips None and CaretBlink).
    if pointer_or_window_event || any_full_or_titlebar {
        reconcile_pointer_and_cursor();
    }

    // 5. Prepare & paint dirty visible windows once + prepare overlays + single atomic Commit (1 bounded retry).
    let mode = if pointer_paced {
        PresentMode::PointerPaced
    } else {
        PresentMode::Normal
    };
    let ov_ops = present_windows_and_overlays(mode, &mut gpu_recovered);

    // 6. Non-reentrant OS flush strictly after gpu.commit(): overlays, caret/IME, timers/vsync, shutdown block.
    for op in ov_ops {
        op.apply();
    }
    let hwnds: Vec<WindowHandle> =
        shell_read(|app| app.windows.iter().map(|w| w.os.hwnd).collect()).unwrap_or_default();
    for hwnd in hwnds {
        sync_window_timer_and_caret(hwnd);
    }
    sync_global_shutdown_block();
}

pub(super) fn flush_visible_barrier(gpu_recovered: &mut bool) {
    drain_pending_ime();
    sync_capture();
    let ov_ops = present_windows_and_overlays(PresentMode::Normal, gpu_recovered);
    for op in ov_ops {
        op.apply();
    }
}

pub(super) fn flush_dock_handoff_barrier(gpu_recovered: &mut bool) {
    drain_pending_ime();
    let ov_ops = present_windows_and_overlays(PresentMode::Blocking, gpu_recovered);
    refresh_now();
    for op in ov_ops {
        op.apply();
    }
}

fn flush_dirty_visible_windows(pointer_paced: bool) -> bool {
    shell_mut(|app| {
        let mut any_lost = false;
        for i in 0..app.windows.len() {
            let (hwnd, p) = {
                let w = &mut app.windows[i];
                if w.os.minimized {
                    w.os.dirty = PaintDirty::None;
                    continue;
                }
                if w.os.dirty == PaintDirty::None || (pointer_paced && w.os.painted_this_vsync) {
                    continue;
                }
                (w.os.hwnd, std::mem::take(&mut w.os.dirty))
            };
            let lost = app
                .window_ctx_mut(hwnd)
                .is_some_and(|(w, ctx)| paint_window_dirty(w, ctx, p));
            if lost {
                any_lost = true;
                break;
            }
            if pointer_paced
                && let Some((w, ctx)) = app.window_ctx_mut(hwnd)
                && !w.os.in_modal_loop
            {
                w.os.painted_this_vsync = ctx.res.vsync.request(hwnd);
            }
        }
        any_lost
    })
    .unwrap_or(false)
}

fn present_windows_and_overlays(
    mode: PresentMode,
    gpu_recovered: &mut bool,
) -> [OverlayPresent; 2] {
    let commit = |app: &mut App| match mode {
        PresentMode::Blocking => app.ctx.res.gpu.commit_and_wait().is_ok(),
        PresentMode::Normal | PresentMode::PointerPaced => app.ctx.res.gpu.commit().is_ok(),
    };

    let mut lost = flush_dirty_visible_windows(mode == PresentMode::PointerPaced);
    let mut ov_ops = [OverlayPresent::None; 2];

    if !lost {
        match prepare_all_overlays() {
            Ok(ops) => ov_ops = ops,
            Err(()) => lost = true,
        }
    }
    if !lost && !shell_mut(commit).unwrap_or(true) {
        lost = true;
    }

    if !lost {
        return ov_ops;
    }

    // Discard pre-recovery overlay ops, recover GPU once, and execute 1 bounded retry.
    let can_retry = !*gpu_recovered;
    shell_mut(|app| recover_gpu_all(app, gpu_recovered));
    if !can_retry {
        return [OverlayPresent::None; 2];
    }

    shell_mut(repaint_all_visible_no_recover);
    let retry_ops = prepare_all_overlays().unwrap_or([OverlayPresent::None; 2]);
    if shell_mut(commit).unwrap_or(false) {
        retry_ops
    } else {
        [OverlayPresent::None; 2]
    }
}

fn prepare_all_overlays() -> Result<[OverlayPresent; 2], ()> {
    let wants_keytips =
        |w: &Window| w.os.active && !w.os.minimized && w.ui.has_visible_keytips();
    let Some((inst, kt_owner, tt_owner, need_kt_hwnd, need_tt_hwnd, any_visible)) =
        shell_read(|app| {
            let kt_owner = app.windows.iter().find(|w| wants_keytips(w)).map(|w| w.os.hwnd);
            let tt_owner = app.ctx.overlays.tooltip.active_owner().and_then(|owner| {
                app.windows
                    .iter()
                    .find(|w| overlay_owner(w.os.hwnd) == owner && !w.os.minimized)
                    .map(|w| w.os.hwnd)
            });
            let need_kt =
                kt_owner.is_some() && app.ctx.overlays.keytips.overlay.hwnd().is_none();
            let need_tt = tt_owner.is_some()
                && app.ctx.overlays.tooltip.has_active()
                && app.ctx.overlays.tooltip_overlay.hwnd().is_none();
            let any_vis = app.ctx.overlays.keytips.overlay.is_os_visible()
                || app.ctx.overlays.tooltip_overlay.is_os_visible();
            (
                app.ctx.res.app_instance,
                kt_owner,
                tt_owner,
                need_kt,
                need_tt,
                any_vis,
            )
        })
    else {
        return Ok([OverlayPresent::None; 2]);
    };

    if kt_owner.is_none() && tt_owner.is_none() && !any_visible {
        return Ok([OverlayPresent::None; 2]);
    }

    let kt_origin = kt_owner.and_then(WindowHandle::client_origin_if_live);
    let tt_owner_ok = tt_owner.is_some_and(WindowHandle::is_live_non_iconic);

    let created_kt = (need_kt_hwnd && kt_origin.is_some())
        .then(|| create_overlay_window(inst).ok())
        .flatten();
    let created_tt = (need_tt_hwnd && tt_owner_ok)
        .then(|| create_overlay_window(inst).ok())
        .flatten();

    shell_mut(|app| {
        if let Some(h) = created_kt {
            app.ctx.overlays.keytips.overlay.set_hwnd(h);
        }
        if let Some(h) = created_tt {
            app.ctx.overlays.tooltip_overlay.set_hwnd(h);
        }

        let pal = app.ctx.prefs.palette;
        let palette_rev = app.ctx.prefs.palette_rev;
        let now = app.ctx.now;

        let kt_input = if let (Some(h), Some(origin)) = (kt_owner, kt_origin)
            && let Some(win) = app.window(h)
            && wants_keytips(win)
        {
            Some((
                h,
                origin,
                win.ui.collect_keytips(win.view_ctx(&app.ctx).ui_ctx()),
                win.os.dpi,
            ))
        } else {
            None
        };
        let kt_res = if let Some((h, origin, badges, owner_dpi)) = kt_input {
            prepare_keytips_gpu(
                &mut app.ctx.overlays.keytips,
                KeyTipsPresentParams {
                    owner_hwnd: h,
                    badges: &badges,
                    origin,
                    owner_dpi,
                    gpu: &app.ctx.res.gpu,
                    theme: Theme {
                        pal: &pal,
                        fonts: &app.ctx.res.fonts,
                    },
                    palette_rev,
                },
            )
        } else {
            Ok(app.ctx.overlays.keytips.overlay.take_hide_op())
        };
        let kt_op = match kt_res {
            Ok(op) => op,
            Err(err) if app.ctx.res.gpu.is_device_lost(&err) => return Err(()),
            Err(_) => OverlayPresent::None,
        };

        let tt_show = tt_owner_ok
            && tt_owner.is_some_and(|h| {
                app.ctx.overlays.tooltip.active_owner() == Some(overlay_owner(h))
                    && app.window(h).is_some_and(|w| !w.os.minimized)
            });
        let tt_res = if tt_show {
            prepare_tooltip_gpu(
                &mut app.ctx.overlays.tooltip,
                &mut app.ctx.overlays.tooltip_overlay,
                &app.ctx.res.gpu,
                Theme {
                    pal: &pal,
                    fonts: &app.ctx.res.fonts,
                },
                palette_rev,
                now,
            )
        } else {
            Ok(app.ctx.overlays.tooltip_overlay.take_hide_op())
        };
        let tt_op = match tt_res {
            Ok(op) => op,
            Err(err) if app.ctx.res.gpu.is_device_lost(&err) => return Err(()),
            Err(_) => OverlayPresent::None,
        };
        Ok([kt_op, tt_op])
    })
    .unwrap_or(Ok([OverlayPresent::None; 2]))
}

pub(super) fn paint_window_sync_resize(hwnd: WindowHandle) {
    if crate::is_panicked() || is_sync_resize_suppressed() || !hwnd.is_visible() {
        return;
    }
    let recovered = shell_mut(|app| {
        let should_paint = app.window(hwnd).is_some_and(|w| {
            !w.os.cloaked
                && !w.os.minimized
                && w.os.width_px > 0
                && w.os.height_px > 0
                && !w.surface_ready(&app.ctx.res.gpu)
        });
        if !should_paint {
            return false;
        }
        let mut recovered = false;
        let lost = app
            .window_ctx_mut(hwnd)
            .is_some_and(|(w, ctx)| paint_window_dirty(w, ctx, PaintDirty::Full));
        if lost {
            recover_gpu_all(app, &mut recovered);
            repaint_all_visible_no_recover(app);
        }
        if let Some(win) = app.window_mut(hwnd)
            && win
                .os
                .surface
                .as_ref()
                .is_some_and(WindowSurface::is_initialized)
        {
            win.os.dirty = PaintDirty::None;
        }
        if app.ctx.res.gpu.commit().is_err() {
            let can_retry = !recovered;
            recover_gpu_all(app, &mut recovered);
            if can_retry {
                repaint_all_visible_no_recover(app);
                let _ = app.ctx.res.gpu.commit();
            }
        }
        recovered
    })
    .unwrap_or(false);

    if recovered
        && let Ok(ops) = prepare_all_overlays()
        && shell_mut(|app| app.ctx.res.gpu.commit().is_ok()).unwrap_or(false)
    {
        for op in ops {
            op.apply();
        }
    }
}

#[derive(Clone, Copy)]
enum TimerOp {
    None,
    Arm(u32),
    Kill,
}

pub(super) fn sync_window_timer_and_caret(hwnd: WindowHandle) {
    struct OsProjection {
        caret: Option<(i32, i32, i32, i32, Option<PointPx>)>,
        timer_op: TimerOp,
    }

    let proj = shell_mut(|app| {
        let (win, ctx) = app.window_ctx_mut(hwnd)?;
        let show_sb = ctx.prefs.show_status_bar;
        let metrics = ctx.prefs.os_metrics;
        let now = ctx.now;

        let caret = if win.os.minimized || !win.active_focused() {
            win.os.ime_pos = None;
            None
        } else {
            let scale = dpi_scale(win.os.dpi);
            let view = win.view_ctx(ctx);
            let caret_raw = match win.ui.active_caret_target(&view) {
                ActiveCaretTarget::None => None,
                ActiveCaretTarget::Field(caret_r, ime_r) => Some((
                    (caret_r.x * scale).round() as i32,
                    (caret_r.y * scale).round() as i32,
                    (metrics.caret_width_px as i32).max(1),
                    (caret_r.h * scale).round().max(1.0) as i32,
                    PointPx::new(
                        (ime_r.x * scale).round() as i32,
                        (ime_r.bottom() * scale).round() as i32,
                    ),
                )),
                ActiveCaretTarget::Document => {
                    let area = win.editor_area(show_sb);
                    let vp = text_viewport(area);
                    let caret_r = win
                        .active_editor_mut()
                        .caret_rect_dip(metrics.caret_width_px, scale);
                    let cx = (clamp_f32(caret_r.x, vp.x, vp.right()) * scale).round() as i32;
                    let cy = (clamp_f32(caret_r.y, vp.y, vp.bottom()) * scale).round() as i32;
                    let cw = (metrics.caret_width_px as i32).max(1);
                    let ch = (caret_r.h * scale).round().max(1.0) as i32;
                    let ime_pt = win.active_editor_mut().ime_anchor_client_px(scale);
                    Some((cx, cy, cw, ch, ime_pt))
                }
            };
            match caret_raw {
                Some((cx, cy, cw, ch, ime_pt)) => {
                    let ime_out = if win.os.ime_pos != Some(ime_pt) {
                        win.os.ime_pos = Some(ime_pt);
                        Some(ime_pt)
                    } else {
                        None
                    };
                    Some((cx, cy, cw, ch, ime_out))
                }
                None => {
                    win.os.ime_pos = None;
                    None
                }
            }
        };

        let view = win.view_ctx(ctx);
        let mut demand = win.ui.wake_demand(&view, &win.tabs);
        demand.merge(ctx.overlays.tooltip.wake_demand_for(overlay_owner(hwnd)));
        if let Some(sess) = ctx.workflow.active_tear_off
            && sess.hwnd == hwnd
            && let Some(dl) = sess.awaiting_deadline()
        {
            demand.merge(WakeDemand::at(dl));
        }
        let want_frame = demand.frame && !win.os.minimized;
        let need_vsync = want_frame && !win.os.in_modal_loop;
        let modal_frame_deadline = if want_frame && win.os.in_modal_loop {
            Some(
                *win.os
                    .modal_frame_deadline
                    .get_or_insert(now + Duration::from_millis(16)),
            )
        } else {
            win.os.modal_frame_deadline = None;
            None
        };
        let effective_deadline = match (demand.deadline, modal_frame_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let timer_op = if effective_deadline != win.os.armed_deadline {
            win.os.armed_deadline = effective_deadline;
            match effective_deadline {
                Some(dl) => {
                    let ms = dl
                        .saturating_duration_since(now)
                        .as_millis()
                        .min(i32::MAX as u128) as u32;
                    TimerOp::Arm(ms)
                }
                None => TimerOp::Kill,
            }
        } else {
            TimerOp::None
        };

        if need_vsync {
            ctx.res.vsync.request(hwnd);
        }
        Some(OsProjection { caret, timer_op })
    })
    .flatten();

    let Some(proj) = proj else {
        return;
    };

    match proj.caret {
        Some((cx, cy, cw, ch, ime_pt)) => {
            with_caret(|c| c.sync(hwnd, cx, cy, cw, ch));
            if let Some(pt) = ime_pt {
                ime::set_position(hwnd, pt);
            }
        }
        None => destroy_caret_if_owner(hwnd),
    }

    match proj.timer_op {
        TimerOp::None => {}
        TimerOp::Arm(ms) => hwnd.arm_timer(TIMER_WAKEUP, ms),
        TimerOp::Kill => hwnd.kill_timer(TIMER_WAKEUP),
    }
}

pub(super) fn sync_global_shutdown_block() {
    let updates = shell_mut(|app| {
        let blocked = app.any_dirty_or_saving();
        let any_windows = !app.windows.is_empty();
        let mut changed: Vec<(WindowHandle, bool)> = Vec::new();
        for w in &mut app.windows {
            if w.os.shutdown_blocked != blocked {
                w.os.shutdown_blocked = blocked;
                changed.push((w.os.hwnd, blocked));
            }
        }
        set_shutdown_blocked(blocked && any_windows);
        changed
    })
    .unwrap_or_default();

    for (hwnd, blocked) in updates {
        hwnd.set_shutdown_block_reason(blocked.then_some(SHUTDOWN_BLOCK_REASON));
    }
}

fn reconcile_pointer_and_cursor() {
    if !shell_read(|app| !app.windows.is_empty()).unwrap_or(false) {
        return;
    }

    let probe = cursor_pos_and_window();
    let hit_hwnd = probe.and_then(|(_, h)| h);

    let hit_eligible = hit_hwnd.is_some_and(|h| {
        shell_read(|app| {
            app.window(h).is_some_and(|w| {
                !w.os.minimized
                    && !w.os.cloaked
                    && !w.os.in_modal_loop
                    && app.ctx.workflow.active_tear_off.is_none_or(|s| s.hwnd != h)
            })
        })
        .unwrap_or(false)
    });

    let hit_nc = if let (true, Some((p, Some(h)))) = (hit_eligible, probe) {
        Some((h, p, probe_screen_hit(h, p)))
    } else {
        None
    };

    let (arm_track, next_cursor) = shell_mut(|app| {
        let rm = app.ctx.prefs.os_metrics.reduce_motion;
        let now = app.ctx.now;
        let active_tear_off = app.ctx.workflow.active_tear_off;
        let cap_hwnd = app
            .windows
            .iter()
            .find(|w| w.ui.has_capture())
            .map(|w| w.os.hwnd);
        let target_hwnd = hit_nc
            .map(|(h, _, _)| h)
            .filter(|&h| cap_hwnd.is_none() || cap_hwnd == Some(h));

        let mut arm_track: Option<(WindowHandle, bool)> = None;
        let mut next_cursor: Option<CursorKind> = None;

        for i in 0..app.windows.len() {
            let hwnd = app.windows[i].os.hwnd;
            let skip = {
                let w = &app.windows[i];
                w.os.minimized
                    || w.os.cloaked
                    || w.os.in_modal_loop
                    || active_tear_off.is_some_and(|s| s.hwnd == hwnd)
            };
            if skip {
                continue;
            }
            let client_dip = if target_hwnd == Some(hwnd)
                && let Some((_, screen_pt, (hit, client_pt, client_ok))) = hit_nc
            {
                let (win, ctx) = (&mut app.windows[i], &mut app.ctx);
                let loc = match hit {
                    NcHitResult::Interior(NcHit::Caption) => PointerLocation::NonClient(None),
                    NcHitResult::Interior(NcHit::Button(btn)) => {
                        PointerLocation::NonClient(Some(btn))
                    }
                    NcHitResult::Interior(NcHit::Client)
                        if client_ok
                            && client_pt.x >= 0
                            && client_pt.y >= 0
                            && (client_pt.x as u32) < win.os.width_px
                            && (client_pt.y as u32) < win.os.height_px =>
                    {
                        let scale = dpi_scale(win.os.dpi);
                        PointerLocation::Client {
                            x: client_pt.x as f32 / scale,
                            y: client_pt.y as f32 / scale,
                        }
                    }
                    _ => PointerLocation::Outside,
                };
                match loc {
                    PointerLocation::NonClient(_) => arm_track = Some((hwnd, true)),
                    PointerLocation::Client { .. } => arm_track = Some((hwnd, false)),
                    PointerLocation::Outside => {}
                }

                update_window_hover(win, ctx, loc, screen_pt);
                match loc {
                    PointerLocation::Client { x, y } => Some((x, y)),
                    _ => None,
                }
            } else {
                let (win, ctx) = (&mut app.windows[i], &mut app.ctx);
                if win.ui.has_capture() {
                    let dirty = win.ui.clear_hover_dirty(rm, now);
                    win.os.dirty.merge(dirty);
                    ctx.overlays
                        .tooltip
                        .clear_hover_for(overlay_owner(hwnd), rm, now);
                } else {
                    win.reset_interaction(ctx, ResetScope::PointerLeft);
                }
                None
            };

            let (win, ctx) = (&mut app.windows[i], &app.ctx);
            let desired_cursor = win.client_cursor(ctx, client_dip);
            if desired_cursor != win.os.last_cursor {
                win.os.last_cursor = desired_cursor;
                if let Some(c) = desired_cursor {
                    next_cursor = Some(c);
                }
            }
        }
        (arm_track, next_cursor)
    })
    .unwrap_or((None, None));

    if let Some((hwnd, non_client)) = arm_track {
        hwnd.ensure_mouse_tracked(non_client);
    }
    if let Some(kind) = next_cursor {
        set_cursor(kind);
    }
}

pub(super) fn probe_screen_hit(
    hwnd: WindowHandle,
    screen_px: PointPx,
) -> (NcHitResult, PointPx, bool) {
    let info = hwnd.classify_border_hit(screen_px);
    if let Some(b) = info.border {
        return (NcHitResult::Border(b), info.client_pt, info.client_ok);
    }

    let scale = dpi_scale(info.dpi);
    let w_dip = info.client_rect.right as f32 / scale;
    let x_dip = info.client_pt.x as f32 / scale;
    let y_dip = info.client_pt.y as f32 / scale;
    let hit = shell_read(|app| {
        app.window(hwnd)
            .map(|w| {
                w.ui.classify_interior_nchittest(
                    w.has_native_dialog(),
                    w.tabs.cached_layout(),
                    w_dip,
                    x_dip,
                    y_dip,
                )
            })
            .unwrap_or(NcHit::Client)
    })
    .unwrap_or(NcHit::Client);
    (NcHitResult::Interior(hit), info.client_pt, info.client_ok)
}

fn update_window_hover(win: &mut Window, ctx: &mut AppCtx, loc: PointerLocation, screen_pt: PointPx) {
    let view = win.view_ctx(ctx);
    let upd = win.ui.update_hover_at(&view, &mut win.tabs, loc);
    win.os.dirty.merge(upd.dirty);
    let rm = ctx.prefs.os_metrics.reduce_motion;
    let now = ctx.now;
    let hover_ms = ctx.prefs.os_metrics.hover_time_ms;
    let owner = overlay_owner(win.os.hwnd);
    match upd.tooltip {
        HoverTooltip::Clear => ctx.overlays.tooltip.clear_hover_for(owner, rm, now),
        HoverTooltip::Client { target, rect_dip } => {
            let blocked = win.tooltip_blocked(ctx);
            let tabs = win.tabs.tabs();
            let strip = win.tabs.cached_layout();
            let (tt_target, tt_rect, tt_text) = target
                .and_then(|id| {
                    win.ui
                        .tooltip_text_for(id, strip, |tid| {
                            tabs.iter()
                                .find(|t| t.id == tid)
                                .map(|t| t.doc.tab_tooltip_path())
                        })
                        .map(|t| (Some(id), rect_dip, t))
                })
                .unwrap_or((None, Rect::default(), std::borrow::Cow::Borrowed("")));
            ctx.overlays.tooltip.update_hover(TooltipHoverParams {
                owner,
                blocked,
                target: tt_target,
                owner_rect_dip: tt_rect,
                text: &tt_text,
                cursor_screen_px: screen_pt,
                hover_time_ms: hover_ms,
                reduce_motion: rm,
                now,
            });
        }
    }
}
