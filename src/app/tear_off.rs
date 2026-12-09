use std::time::{Duration, Instant};

use crate::geom::{ClientRect, PointPx, RectPx, clamp_dpi, clamp_f32, dpi_scale};
use crate::platform::core::{AppInstance, WindowHandle};
use crate::platform::os::{is_primary_mouse_button_down, monitor_info_at_point};
use crate::platform::window::{
    SysCommandKind, WindowPosFlags, WindowShow, client_to_outer_rect, cursor_pos,
    find_topmost_dock_target, frame_border_px,
};
use crate::ui::chrome::MIN_HEIGHT_DIP;
use crate::ui::tabs::{DetachedSlot, compute_dock_insert_index, compute_single_tab_width};
use crate::ui::window_ui::ResetScope;
use crate::ui::{ChromeMetrics, PaintDirty};

use super::model::{
    DEFAULT_MIN_H_DIP, DEFAULT_MIN_W_DIP, PendingDestroy, TEAR_OFF_ENTER_MOVE_MS, Tab, TabGrab,
    TabId, TabOrigin, TearOffPhase, TearOffSession, WindowCreateSpec,
};
use super::paint::paint_and_commit_blocking;
use super::presenter::{
    flush_dock_handoff_barrier, flush_visible_barrier, sync_capture, sync_window_timer_and_caret,
};
use super::runtime::{
    FlushGuard, refresh_now, shell_mut, shell_read, trigger_process_quit, with_exact_rect_guard,
    with_sync_resize_suppressed,
};
use super::state::{
    App, AppCtx, Window, detach_closed_window, reconcile_active_tab_change,
};
use super::windows::{
    bring_window_to_front, defer_destroy_window, finalize_destroy_window,
    reconcile_foreground_state, set_exact_client_rect, spawn_window, sync_window_rect_after_move,
    uncloak_window, vanish_pending_destroy,
};

#[derive(Clone, Copy)]
pub(super) struct TearOffStart {
    pub hwnd: WindowHandle,
    pub grab: TabGrab,
    pub cursor_screen: PointPx,
}

#[derive(Clone, Copy)]
pub(super) struct DirectDockParams {
    pub src_hwnd: WindowHandle,
    pub dst_hwnd: WindowHandle,
    pub grab: TabGrab,
    pub cursor_screen: PointPx,
    pub continue_in_strip: bool,
    pub defer_src_destroy: bool,
}

fn clamp_restored_dip(rect: ClientRect, was_maximized: bool) -> (f32, f32) {
    if was_maximized {
        (
            rect.w_dip.max(DEFAULT_MIN_W_DIP),
            rect.h_dip.max(DEFAULT_MIN_H_DIP),
        )
    } else {
        (rect.w_dip, rect.h_dip)
    }
}

fn make_awaiting_session(hwnd: WindowHandle, grab: TabGrab, now: Instant) -> TearOffSession {
    TearOffSession {
        hwnd,
        grab,
        phase: TearOffPhase::AwaitingMoveLoop {
            enter_move_deadline: now + Duration::from_millis(u64::from(TEAR_OFF_ENTER_MOVE_MS)),
        },
    }
}

fn finish_detached_window(win: &mut Window, ctx: &AppCtx) {
    let w_dip = win.width_dip();
    win.tabs
        .clear_detached_slot(w_dip, ctx.now, ctx.prefs.os_metrics.reduce_motion);
    win.set_dwm_transitions_disabled(false);
    win.os.dirty.mark_paint();
}

fn window_restored_client_rect(win: &Window) -> (ClientRect, bool) {
    let was_maximized = win.os.hwnd.is_maximized_or_restores_maximized();
    let client_rect = if was_maximized {
        win.os.hwnd.restored_client_rect()
            .unwrap_or_else(|| win.current_client_rect_screen())
    } else {
        win.current_client_rect_screen()
    };
    (client_rect, was_maximized)
}

pub(super) fn capture_tab_origin(win: &Window, origin_idx: usize) -> TabOrigin {
    let (client_rect, was_maximized) = window_restored_client_rect(win);
    TabOrigin {
        hwnd: win.os.hwnd,
        idx: origin_idx,
        client_rect,
        was_maximized,
        was_lone_window: win.tabs.len() <= 1,
    }
}

pub(super) fn find_dock_target_at_screen(
    exclude: WindowHandle,
    cursor_screen: PointPx,
) -> Option<WindowHandle> {
    let candidates: Vec<(WindowHandle, RectPx)> = shell_read(|app| {
        app.windows
            .iter()
            .filter(|w| w.os.hwnd != exclude && w.is_dock_eligible())
            .map(|w| (w.os.hwnd, w.dock_zone_screen_rect()))
            .collect()
    })
    .unwrap_or_default();
    if !candidates.iter().any(|&(_, r)| r.contains(cursor_screen)) {
        return None;
    }
    find_topmost_dock_target(exclude, cursor_screen, &candidates)
}

#[derive(Clone, Copy)]
enum AttachInsert {
    Index(usize),
    AtCursorX(f32),
}

#[derive(Clone, Copy)]
struct AttachOptions {
    insert: AttachInsert,
    animate: bool,
    set_active: bool,
    ensure_visible_and_mark_all: bool,
}

#[derive(Clone, Copy)]
struct DockDragInit {
    origin: TabOrigin,
    grab: (f32, f32),
    client_dip: (f32, f32),
}

#[derive(Clone, Copy)]
struct TransferOptions {
    clear_capture_and_hover: bool,
    insert: AttachInsert,
    animate: bool,
    ensure_visible_and_mark_all: bool,
    defer_src_destroy: bool,
    dock_drag: Option<DockDragInit>,
}

fn detach_tab_from_window(
    app: &mut App,
    hwnd: WindowHandle,
    tab_id: TabId,
    clear_capture_and_hover: bool,
) -> Option<(Tab, usize, bool)> {
    let (src, ctx) = app.window_ctx_mut(hwnd)?;
    let rm = ctx.prefs.os_metrics.reduce_motion;
    let now = ctx.now;
    let orig_idx = src.tabs.index_of(tab_id)?;
    if src.tabs.active_index() == orig_idx {
        src.finalize_active_ime(ctx);
    }
    if clear_capture_and_hover {
        src.ui.clear_capture();
        let d = src.ui.clear_hover_dirty(rm, now);
        src.os.dirty.merge(d);
    }
    src.os.active = false;
    src.workflow.forget_tab(tab_id);
    let (tab, was_active) = src.remove_tab(orig_idx, false, false, ctx);
    let remaining_empty = src.tabs.is_empty();
    if !remaining_empty {
        let next_active = src.tabs.active_index();
        let w_dip = src.width_dip();
        src.tabs.ensure_tab_visible(next_active, w_dip, now, rm);
        src.set_dwm_transitions_disabled(false);
        src.os.dirty.mark_paint();
        if was_active {
            reconcile_active_tab_change(src, ctx);
        }
    }
    Some((tab, orig_idx, remaining_empty))
}

fn attach_tab(win: &mut Window, ctx: &mut AppCtx, tab: Tab, opts: AttachOptions) {
    let rm = ctx.prefs.os_metrics.reduce_motion;
    let now = ctx.now;
    let w_dip = win.width_dip();
    let idx = match opts.insert {
        AttachInsert::Index(i) => i.min(win.tabs.len()),
        AttachInsert::AtCursorX(cx_dip) => {
            let scroll = win.tabs.scroll_x_current(now);
            compute_dock_insert_index(w_dip, win.tabs.len(), scroll, cx_dip)
        }
    };
    let idx = win.insert_tab(idx, tab, true, opts.animate, ctx);
    if opts.set_active {
        win.os.active = true;
        win.os.focused = true;
        win.ui.reset_caret_blink(now);
    }
    if opts.ensure_visible_and_mark_all {
        win.tabs.ensure_tab_visible(idx, w_dip, now, rm);
        win.os.dirty.mark_paint();
    }
    reconcile_active_tab_change(win, ctx);
}

fn run_dock_handoff(
    dst_hwnd: WindowHandle,
    src_close: Option<PendingDestroy>,
    defer_destroy: bool,
) {
    let _guard = FlushGuard::enter();
    let mut gpu_recovered = false;

    // 1. Paint dst + overlays and block until DWM ingests dst's docked frame before exposing dst / hiding src.
    flush_dock_handoff_barrier(&mut gpu_recovered);

    // 2. Bring dst forward and verify real OS focus/activation (never wedge fake caret if denied).
    dst_hwnd.bring_to_front();
    reconcile_foreground_state();

    // 3. Settle in-strip drag if dst failed to activate or LMB was released during blocking commit.
    let lmb_down = is_primary_mouse_button_down();
    shell_mut(|app| {
        if let Some((dst, ctx)) = app.window_ctx_mut(dst_hwnd)
            && dst.ui.is_capturing_tab_drag()
            && (!dst.os.active || !lmb_down)
        {
            let w_dip = dst.width_dip();
            dst.settle_tab_drag_in_place(w_dip, ctx.prefs.os_metrics.reduce_motion, ctx.now);
            dst.os.dirty.mark_paint();
        }
    });
    sync_capture();

    // 4. Immediately vanish src_hwnd and either defer DestroyWindow out of WM_EXITSIZEMOVE or destroy now.
    if let Some(pending) = src_close {
        vanish_pending_destroy(&pending);
        if defer_destroy {
            defer_destroy_window(pending);
        } else {
            finalize_destroy_window(pending, true);
        }
    }
}

fn cancel_tear_off_move(hwnd: WindowHandle) {
    if !hwnd.cancel_os_move_if_active() {
        shell_mut(|app| {
            if let Some(sess) = app.ctx.workflow.active_tear_off.as_mut()
                && sess.hwnd == hwnd
            {
                sess.set_pending_dock_target(None);
            }
        });
    }
}

pub(super) fn cancel_tear_off_in(win: &mut Window, ctx: &mut AppCtx) -> Option<WindowHandle> {
    let hwnd = win.os.hwnd;
    if !ctx
        .workflow
        .active_tear_off
        .is_some_and(|s| s.hwnd == hwnd)
    {
        return None;
    }
    let sess = ctx.workflow.active_tear_off.take()?;
    finish_detached_window(win, ctx);
    sess.is_in_move_loop().then_some(hwnd)
}

pub(super) fn cancel_tear_off_if_active(hwnd: WindowHandle) {
    let cancel_move = shell_mut(|app| {
        let (win, ctx) = app.window_ctx_mut(hwnd)?;
        cancel_tear_off_in(win, ctx)
    })
    .flatten();
    if let Some(h) = cancel_move {
        h.cancel_os_move_if_active();
    }
}

struct TearOffMoveEntry {
    hwnd: WindowHandle,
    grab: TabGrab,
    uncloak_and_reconcile: bool,
}

fn enter_tear_off_move(entry: TearOffMoveEntry, gpu_recovered: &mut bool) {
    // Seed active_tear_off BEFORE SetForegroundWindow so synchronous WM_ACTIVATE sees is_pending_tear_off.
    shell_mut(|app| {
        app.ctx.workflow.active_tear_off =
            Some(make_awaiting_session(entry.hwnd, entry.grab, app.ctx.now));
    });
    flush_visible_barrier(gpu_recovered);
    if entry.uncloak_and_reconcile {
        uncloak_window(entry.hwnd);
    }
    sync_window_timer_and_caret(entry.hwnd);
    if !entry.hwnd.initiate_os_move() {
        if entry.uncloak_and_reconcile {
            entry.hwnd.set_foreground();
            reconcile_foreground_state();
        }
        abort_unentered_tear_off(entry.hwnd);
    } else if entry.uncloak_and_reconcile {
        reconcile_foreground_state();
    }
}

fn transfer_tab_to_window(
    src_hwnd: WindowHandle,
    dst_hwnd: WindowHandle,
    tab_id: TabId,
    opts: TransferOptions,
) -> bool {
    cancel_tear_off_if_active(dst_hwnd);
    let transferred = shell_mut(|app| {
        if src_hwnd == dst_hwnd || app.window(dst_hwnd).is_none() {
            return None;
        }
        let (tab, _, src_empty) =
            detach_tab_from_window(app, src_hwnd, tab_id, opts.clear_capture_and_hover)?;
        let (win, ctx) = app
            .window_ctx_mut(dst_hwnd)
            .expect("dst_hwnd verified before detach");
        win.reset_interaction(ctx, ResetScope::ModalDialogOpen);
        attach_tab(
            win,
            ctx,
            tab,
            AttachOptions {
                insert: opts.insert,
                animate: opts.animate,
                set_active: true,
                ensure_visible_and_mark_all: opts.ensure_visible_and_mark_all,
            },
        );
        if let Some(dd) = opts.dock_drag {
            let w_dip = win.width_dip();
            win.enter_in_strip_drag_for_dock(
                tab_id,
                dd.origin,
                dd.grab,
                dd.client_dip,
                w_dip,
                ctx,
            );
            win.os.dirty.mark_paint();
        }
        let src_close = if src_empty {
            detach_closed_window(app, src_hwnd, false, true)
        } else {
            None
        };
        Some(src_close)
    })
    .flatten();
    let Some(src_close) = transferred else {
        return false;
    };
    run_dock_handoff(dst_hwnd, src_close, opts.defer_src_destroy);
    true
}

fn salvage_detached_tab(
    tab: Tab,
    preferred_hwnd: WindowHandle,
    preferred_idx: usize,
    fallback_origin: Option<TabOrigin>,
) {
    enum SalvageResult {
        BringToFront(WindowHandle),
        Quit,
        None,
    }
    let result = shell_mut(|app| {
        let target = if app.window(preferred_hwnd).is_some() {
            Some((preferred_hwnd, preferred_idx))
        } else if let Some(orig) = fallback_origin
            && app.window(orig.hwnd).is_some()
        {
            Some((orig.hwnd, orig.idx))
        } else if !tab.is_blank_untitled()
            && let Some(first) = app.windows.first()
        {
            Some((first.os.hwnd, first.tabs.len()))
        } else {
            None
        };

        if let Some((target_hwnd, target_idx)) = target {
            let (win, ctx) = app
                .window_ctx_mut(target_hwnd)
                .expect("salvage target verified above");
            attach_tab(
                win,
                ctx,
                tab,
                AttachOptions {
                    insert: AttachInsert::Index(target_idx),
                    animate: true,
                    set_active: target_hwnd == preferred_hwnd,
                    ensure_visible_and_mark_all: true,
                },
            );
            win.set_dwm_transitions_disabled(false);
            SalvageResult::BringToFront(target_hwnd)
        } else if app.windows.is_empty() {
            SalvageResult::Quit
        } else {
            SalvageResult::None
        }
    })
    .unwrap_or(SalvageResult::None);

    match result {
        SalvageResult::BringToFront(h) => bring_window_to_front(h),
        SalvageResult::Quit => trigger_process_quit(),
        SalvageResult::None => {}
    }
}

fn tear_off_client_origin(
    cursor: PointPx,
    slot: Option<DetachedSlot>,
    w_dip: f32,
    grab_ratio: f32,
    grab_y: f32,
    dpi: u32,
) -> (f32, f32) {
    let scale = dpi_scale(dpi);
    let (dx, dw) = slot.map_or_else(|| (0.0, compute_single_tab_width(w_dip)), |s| (s.x, s.w));
    let anchor_x = ChromeMetrics::STRIP_LEFT_INSET + dx + grab_ratio * dw;
    let anchor_y = ChromeMetrics::TAB_TOP + clamp_f32(grab_y, 0.0, ChromeMetrics::TAB_H);
    (
        cursor.x as f32 - anchor_x * scale,
        cursor.y as f32 - anchor_y * scale,
    )
}

pub(super) fn run_lone_tab_tear_off(s: TearOffStart) {
    let ok = shell_mut(|app| {
        let Some((win, ctx)) = app.window_ctx_mut(s.hwnd) else {
            return false;
        };
        let rm = ctx.prefs.os_metrics.reduce_motion;
        let now = ctx.now;
        let w_dip = win.width_dip();
        if win.tabs.thaw_and_retarget(w_dip, now, rm) {
            win.os.dirty.mark_paint();
        }
        win.clear_tab_drag();
        let d = win.ui.clear_hover_dirty(rm, now);
        win.os.dirty.merge(d);
        win.set_dwm_transitions_disabled(true);
        true
    })
    .unwrap_or(false);
    if !ok {
        return;
    }

    let _guard = FlushGuard::enter();
    let mut gpu_recovered = false;

    if s.grab.origin.was_maximized {
        let mon_dpi = monitor_info_at_point(s.cursor_screen).dpi;
        let (w_dip, h_dip) = clamp_restored_dip(s.grab.origin.client_rect, true);
        let (cx, cy) = tear_off_client_origin(
            s.cursor_screen,
            None,
            w_dip,
            s.grab.grab_ratio,
            s.grab.grab_y,
            mon_dpi,
        );
        with_exact_rect_guard(s.hwnd, || {
            s.hwnd.restore_maximized_to_client_rect(cx, cy, w_dip, h_dip, s.cursor_screen);
        });
        sync_window_rect_after_move(s.hwnd, false);
        flush_visible_barrier(&mut gpu_recovered);
        refresh_now();
    }

    enter_tear_off_move(
        TearOffMoveEntry {
            hwnd: s.hwnd,
            grab: s.grab,
            uncloak_and_reconcile: false,
        },
        &mut gpu_recovered,
    );
}

pub(super) fn run_direct_dock_tab(p: DirectDockParams) {
    let (dst_client, _) = p.dst_hwnd.screen_to_client(p.cursor_screen);
    let dst_scale = shell_read(|app| app.window(p.dst_hwnd).map(|w| dpi_scale(w.os.dpi)))
        .flatten()
        .unwrap_or(1.0);
    let cx_dip = dst_client.x as f32 / dst_scale;
    let cy_dip = dst_client.y as f32 / dst_scale;

    let _ = transfer_tab_to_window(
        p.src_hwnd,
        p.dst_hwnd,
        p.grab.tab_id,
        TransferOptions {
            clear_capture_and_hover: true,
            insert: AttachInsert::AtCursorX(cx_dip),
            animate: false,
            ensure_visible_and_mark_all: !p.continue_in_strip,
            defer_src_destroy: p.defer_src_destroy,
            dock_drag: p.continue_in_strip.then_some(DockDragInit {
                origin: p.grab.origin,
                grab: (p.grab.grab_ratio, p.grab.grab_y),
                client_dip: (cx_dip, cy_dip),
            }),
        },
    );
}

pub(super) fn run_multi_tab_tear_off(s: TearOffStart) {
    let prep = shell_mut(|app| {
        let now = app.ctx.now;
        let inst = app.ctx.res.app_instance;
        // Compute the new window's exact client rect and detached slot BEFORE detaching the tab from src.
        let spec = {
            let src = app.window_mut(s.hwnd)?;
            if src.tabs.len() <= 1 {
                return None;
            }
            let cur_idx = src.tabs.index_of(s.grab.tab_id)?;
            let w_dip = src.width_dip();
            let strip = src.tabs.layout(w_dip, now);
            let slot_local = strip
                .tab_by_index(cur_idx)
                .map(|slot| DetachedSlot {
                    x: (slot.rect.x - ChromeMetrics::STRIP_LEFT_INSET).max(0.0),
                    w: slot.rect.w,
                })
                .unwrap_or(DetachedSlot {
                    x: (strip.list_rect.x - ChromeMetrics::STRIP_LEFT_INSET).max(0.0),
                    w: strip.tab_w,
                });

            let (src_rect, src_was_max) = window_restored_client_rect(src);
            let mon_dpi = monitor_info_at_point(s.cursor_screen).dpi;
            let (new_w_dip, new_h_dip) = clamp_restored_dip(src_rect, src_was_max);
            let single_w = compute_single_tab_width(new_w_dip);
            let new_room = (new_w_dip - ChromeMetrics::MIN_TITLE_BAR_W).max(0.0);
            let detach_w = slot_local.w.min(single_w).max(0.0).round();
            let detach_x = clamp_f32(slot_local.x, 0.0, (new_room - detach_w).max(0.0)).round();
            let detached_slot =
                (detach_x > 0.5 || (detach_w - single_w).abs() > 0.5).then_some(DetachedSlot {
                    x: detach_x,
                    w: detach_w,
                });
            let (client_x, client_y) = tear_off_client_origin(
                s.cursor_screen,
                detached_slot,
                new_w_dip,
                s.grab.grab_ratio,
                s.grab.grab_y,
                mon_dpi,
            );
            WindowCreateSpec::Instant {
                client_x,
                client_y,
                client_w_dip: new_w_dip,
                client_h_dip: new_h_dip,
                dpi: mon_dpi,
                maximize_after: false,
                detached_slot,
            }
        };
        let (removed_tab, cur_idx, _) = detach_tab_from_window(app, s.hwnd, s.grab.tab_id, true)?;
        Some((inst, spec, removed_tab, cur_idx))
    })
    .flatten();
    let Some((inst, spec, removed_tab, cur_idx)) = prep else {
        return;
    };

    let _guard = FlushGuard::enter();
    let mut gpu_recovered = false;

    // Keep src_hwnd visually intact while new_hwnd latches Frame 0; release src capture before SC_MOVE.
    sync_capture();

    let new_hwnd =
        match spawn_window(inst, spec, Some(Box::new(removed_tab)), true, &mut gpu_recovered) {
            Ok(h) => h,
            Err((_, Some(tab))) => {
                salvage_detached_tab(*tab, s.hwnd, cur_idx, Some(s.grab.origin));
                return;
            }
            Err((_, None)) => return,
        };

    // Snap cloaked new_hwnd to live cursor after Frame 0 latch; hold ExactRectGuard so WM_DPICHANGED never double-scales.
    if let WindowCreateSpec::Instant {
        client_w_dip,
        client_h_dip,
        detached_slot,
        ..
    } = spec
        && let Some(cursor) = cursor_pos()
    {
        with_exact_rect_guard(new_hwnd, || {
            let mon_dpi = monitor_info_at_point(cursor).dpi;
            let (w_dip, h_dip) = (
                client_w_dip.max(ChromeMetrics::MIN_TITLE_BAR_W),
                client_h_dip.max(MIN_HEIGHT_DIP),
            );
            let old_dpi = new_hwnd.dpi();
            new_hwnd.place_client_rect_dip(
                w_dip,
                h_dip,
                mon_dpi,
                WindowPosFlags {
                    no_activate: true,
                    frame_changed: mon_dpi != old_dpi,
                    no_size: mon_dpi == old_dpi,
                },
                |dpi| {
                    tear_off_client_origin(
                        cursor,
                        detached_slot,
                        client_w_dip,
                        s.grab.grab_ratio,
                        s.grab.grab_y,
                        dpi,
                    )
                },
            );
        });
        let m = new_hwnd.client_metrics();
        let (new_dpi, new_w, new_h) = (m.dpi, m.width_px.max(1), m.height_px.max(1));
        shell_mut(|app| {
            let needs_paint = {
                let Some((win, ctx)) = app.window_ctx_mut(new_hwnd) else {
                    return;
                };
                win.os.dpi = new_dpi;
                win.os.width_px = new_w;
                win.os.height_px = new_h;
                if !win.surface_ready(&ctx.res.gpu) {
                    win.os.dirty = PaintDirty::None;
                    true
                } else {
                    false
                }
            };
            if needs_paint {
                paint_and_commit_blocking(app, new_hwnd, &mut gpu_recovered);
            }
        });
    }

    // Refresh wall-clock after blocking Frame 0 latch so the move-loop timeout is accurate.
    refresh_now();
    // Flush src_hwnd tab removal + overlays in one non-blocking commit, then uncloak & enter SC_MOVE.
    enter_tear_off_move(
        TearOffMoveEntry {
            hwnd: new_hwnd,
            grab: s.grab,
            uncloak_and_reconcile: true,
        },
        &mut gpu_recovered,
    );
}

fn run_restore_origin(hwnd: WindowHandle, client_rect: ClientRect, was_maximized: bool) {
    shell_mut(|app| {
        if let Some((win, ctx)) = app.window_ctx_mut(hwnd) {
            let w_dip = win.width_dip();
            win.tabs
                .clear_detached_slot(w_dip, ctx.now, ctx.prefs.os_metrics.reduce_motion);
        }
    });

    {
        let _guard = FlushGuard::enter();
        let mut gpu_recovered = false;
        let dpi = clamp_dpi(client_rect.dpi);
        let (ox, oy, ow, oh) = client_to_outer_rect(
            client_rect.x_px,
            client_rect.y_px,
            client_rect.w_dip.max(ChromeMetrics::MIN_TITLE_BAR_W),
            client_rect.h_dip.max(MIN_HEIGHT_DIP),
            dpi,
            frame_border_px(dpi),
        );
        with_exact_rect_guard(hwnd, || {
            with_sync_resize_suppressed(|| {
                hwnd.clear_maximized_placement(ox, oy, ow, oh);
                if was_maximized {
                    set_exact_client_rect(
                        hwnd,
                        client_rect.x_px,
                        client_rect.y_px,
                        client_rect.w_dip,
                        client_rect.h_dip,
                        dpi,
                    );
                }
            });
            if was_maximized {
                hwnd.show(WindowShow::Maximized);
            } else {
                set_exact_client_rect(
                    hwnd,
                    client_rect.x_px,
                    client_rect.y_px,
                    client_rect.w_dip,
                    client_rect.h_dip,
                    dpi,
                );
            }
        });
        // Clear dwm_transitions_disabled strictly AFTER ShowWindow(Maximized) completes.
        sync_window_rect_after_move(hwnd, true);
        flush_visible_barrier(&mut gpu_recovered);
        refresh_now();
    }
    bring_window_to_front(hwnd);
}

pub(super) fn cancel_in_strip_drag_to_origin(hwnd: WindowHandle) {
    enum CancelPlan {
        Done,
        TransferToOrigin(TabId, TabOrigin),
        RestoreLone(TabOrigin),
        Respawn {
            inst: AppInstance,
            spec: WindowCreateSpec,
            removed_tab: Box<Tab>,
            cur_idx: usize,
        },
    }

    let plan = shell_mut(|app| {
        let (tab_id, origin) = {
            let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
                return CancelPlan::Done;
            };
            let Some((tab_id, origin, _, _)) = win.tabs.in_strip_drag() else {
                return CancelPlan::Done;
            };
            if origin.hwnd == hwnd {
                let rm = ctx.prefs.os_metrics.reduce_motion;
                let now = ctx.now;
                if let Some(cur_idx) = win.tabs.index_of(tab_id) {
                    let target_idx = origin.idx.min(win.tabs.len().saturating_sub(1));
                    if cur_idx != target_idx {
                        win.tabs.move_tab(cur_idx, target_idx);
                    }
                }
                let w_dip = win.width_dip();
                win.settle_tab_drag_in_place(w_dip, rm, now);
                let act = win.tabs.active_index();
                win.tabs.ensure_tab_visible(act, w_dip, now, rm);
                win.os.dirty.mark_paint();
                return CancelPlan::Done;
            }
            (tab_id, origin)
        };

        if app
            .window(origin.hwnd)
            .is_some_and(Window::is_dock_eligible)
        {
            return CancelPlan::TransferToOrigin(tab_id, origin);
        }

        if let Some((win, ctx)) = app.window_ctx_mut(hwnd)
            && win.tabs.len() == 1
        {
            let w_dip = win.width_dip();
            win.settle_tab_drag_in_place(w_dip, ctx.prefs.os_metrics.reduce_motion, ctx.now);
            win.set_dwm_transitions_disabled(false);
            win.os.dirty.mark_paint();
            return CancelPlan::RestoreLone(origin);
        }

        let Some((removed_tab, cur_idx, _)) = detach_tab_from_window(app, hwnd, tab_id, true)
        else {
            return CancelPlan::Done;
        };
        let (w_dip, h_dip) = clamp_restored_dip(origin.client_rect, origin.was_maximized);
        let spec = WindowCreateSpec::Instant {
            client_x: origin.client_rect.x_px,
            client_y: origin.client_rect.y_px,
            client_w_dip: w_dip,
            client_h_dip: h_dip,
            dpi: origin.client_rect.dpi,
            maximize_after: origin.was_maximized,
            detached_slot: None,
        };
        CancelPlan::Respawn {
            inst: app.ctx.res.app_instance,
            spec,
            removed_tab: Box::new(removed_tab),
            cur_idx,
        }
    })
    .unwrap_or(CancelPlan::Done);

    match plan {
        CancelPlan::Done => {}
        CancelPlan::TransferToOrigin(tab_id, origin) => {
            transfer_tab_to_window(
                hwnd,
                origin.hwnd,
                tab_id,
                TransferOptions {
                    clear_capture_and_hover: true,
                    insert: AttachInsert::Index(origin.idx),
                    animate: true,
                    ensure_visible_and_mark_all: true,
                    defer_src_destroy: false,
                    dock_drag: None,
                },
            );
        }
        CancelPlan::RestoreLone(origin) => {
            run_restore_origin(hwnd, origin.client_rect, origin.was_maximized);
        }
        CancelPlan::Respawn {
            inst,
            spec,
            removed_tab,
            cur_idx,
        } => {
            let new_hwnd = {
                let _guard = FlushGuard::enter();
                let mut gpu_recovered = false;
                spawn_window(inst, spec, Some(removed_tab), false, &mut gpu_recovered)
            };
            match new_hwnd {
                Ok(h) => {
                    shell_mut(|app| {
                        if let Some(win) = app.window_mut(h) {
                            win.set_dwm_transitions_disabled(false);
                        }
                    });
                    bring_window_to_front(h);
                }
                Err((_, Some(tab))) => salvage_detached_tab(*tab, hwnd, cur_idx, None),
                Err((_, None)) => {}
            }
        }
    }
}

pub(super) fn abort_unentered_tear_off_in(app: &mut App, hwnd: WindowHandle) {
    if app
        .ctx
        .workflow
        .active_tear_off
        .is_some_and(|s| s.hwnd == hwnd && s.is_awaiting_move())
    {
        app.ctx.workflow.active_tear_off = None;
        if let Some((win, ctx)) = app.window_ctx_mut(hwnd) {
            finish_detached_window(win, ctx);
        }
    }
}

pub(super) fn abort_unentered_tear_off(hwnd: WindowHandle) {
    shell_mut(|app| abort_unentered_tear_off_in(app, hwnd));
}

fn try_trigger_dock(hwnd: WindowHandle, cursor_screen: PointPx) {
    if let Some(dst) = find_dock_target_at_screen(hwnd, cursor_screen) {
        shell_mut(|app| {
            if let Some(sess) = app.ctx.workflow.active_tear_off.as_mut() {
                sess.set_pending_dock_target(Some(dst));
            }
        });
        cancel_tear_off_move(hwnd);
    }
}

pub(super) fn on_enter_size_move(hwnd: WindowHandle, cursor_px: Option<PointPx>) {
    let check_dock = shell_mut(|app| {
        let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
            return false;
        };
        win.os.in_modal_loop = true;
        win.reset_interaction(ctx, ResetScope::ModalLoopEntered);

        if ctx.workflow.active_tear_off.is_some_and(|s| s.hwnd == hwnd) {
            if let Some(sess) = ctx.workflow.active_tear_off.as_mut() {
                sess.phase = TearOffPhase::InMoveLoop {
                    pending_dock_target: None,
                };
            }
            true
        } else {
            false
        }
    })
    .unwrap_or(false);

    // Immediately check dock target at live cursor (catches fast drags before first WM_MOVING).
    if check_dock
        && let Some(pt) = cursor_px
    {
        try_trigger_dock(hwnd, pt);
    }
}

pub(super) fn on_move_check(hwnd: WindowHandle, cursor_screen: PointPx) {
    let should_check = shell_read(|app| {
        app.ctx.workflow.active_tear_off.is_some_and(|sess| {
            sess.hwnd == hwnd && sess.is_in_move_loop() && sess.pending_dock_target().is_none()
        })
    })
    .unwrap_or(false);
    if should_check {
        try_trigger_dock(hwnd, cursor_screen);
    }
}

pub(super) fn on_exit_size_move(
    hwnd: WindowHandle,
    cursor_screen: PointPx,
    escape_cancelled: bool,
    primary_down: bool,
) {
    let sess = shell_mut(|app| {
        if let Some((win, ctx)) = app.window_ctx_mut(hwnd) {
            win.os.in_modal_loop = false;
            win.os.painted_this_vsync = false;
            if !win.os.minimized && !win.surface_ready(&ctx.res.gpu) {
                win.os.dirty.mark_paint();
            }
        }
        if app
            .ctx
            .workflow
            .active_tear_off
            .is_some_and(|s| s.hwnd == hwnd)
        {
            app.ctx.workflow.active_tear_off.take()
        } else {
            None
        }
    })
    .flatten();

    if let Some(sess) = sess {
        let pending_dock = sess.pending_dock_target();
        let origin = sess.grab.origin;

        // 1. Escape or right-click cancel -> restore to origin.
        if escape_cancelled || (pending_dock.is_none() && primary_down) {
            let origin_hwnd = origin.hwnd;
            if origin.was_lone_window && origin_hwnd == hwnd {
                run_restore_origin(hwnd, origin.client_rect, origin.was_maximized);
                return;
            }
            let origin_eligible = origin_hwnd != hwnd
                && shell_read(|app| {
                    app.window(origin_hwnd)
                        .is_some_and(Window::is_dock_eligible)
                })
                .unwrap_or(false);
            if origin_eligible
                && transfer_tab_to_window(
                    hwnd,
                    origin_hwnd,
                    sess.grab.tab_id,
                    TransferOptions {
                        clear_capture_and_hover: false,
                        insert: AttachInsert::Index(origin.idx),
                        animate: true,
                        ensure_visible_and_mark_all: true,
                        defer_src_destroy: true,
                        dock_drag: None,
                    },
                )
            {
                return;
            }
            // Origin closed or ineligible: keep window at origin rect (re-maximizing if needed).
            run_restore_origin(hwnd, origin.client_rect, origin.was_maximized);
            return;
        }

        // 2. Pending dock target -> re-verify live Z-order target at live cursor.
        if pending_dock.is_some() {
            if let Some(dst_hwnd) = find_dock_target_at_screen(hwnd, cursor_screen) {
                run_direct_dock_tab(DirectDockParams {
                    src_hwnd: hwnd,
                    dst_hwnd,
                    grab: sess.grab,
                    cursor_screen,
                    continue_in_strip: primary_down,
                    defer_src_destroy: true,
                });
                return;
            }
            if primary_down {
                // Target vanished or became occluded while mouse is still held: re-enter OS move.
                let _guard = FlushGuard::enter();
                let mut gpu_recovered = false;
                enter_tear_off_move(
                    TearOffMoveEntry {
                        hwnd,
                        grab: sess.grab,
                        uncloak_and_reconcile: false,
                    },
                    &mut gpu_recovered,
                );
                return;
            }
        }

        // 3. Normal drop: re-enable DWM transitions and settle detached tab slot smoothly over 200 ms.
        shell_mut(|app| {
            if let Some((win, ctx)) = app.window_ctx_mut(hwnd) {
                finish_detached_window(win, ctx);
            }
        });
        return;
    }

    shell_mut(|app| {
        if let Some((win, ctx)) = app.window_ctx_mut(hwnd)
            && !ctx
                .workflow
                .active_tear_off
                .is_some_and(|s| s.hwnd == hwnd)
        {
            win.set_dwm_transitions_disabled(false);
        }
    });
}

pub(super) fn on_sys_command(hwnd: WindowHandle, kind: SysCommandKind) -> bool {
    match kind {
        SysCommandKind::MoveByMouse => {
            if !is_primary_mouse_button_down() {
                shell_mut(|app| {
                    if let Some(win) = app.window_mut(hwnd) {
                        win.set_dwm_transitions_disabled(false);
                    }
                });
                abort_unentered_tear_off(hwnd);
                return true;
            }
        }
        SysCommandKind::MoveOther => {}
        SysCommandKind::Other => {
            shell_mut(|app| {
                if let Some(win) = app.window_mut(hwnd) {
                    win.set_dwm_transitions_disabled(false);
                }
            });
        }
    }
    false
}
