use crate::geom::{PointPx, dpi_scale};
use crate::input::{Key, PointerZone};
use crate::platform::core::{WakeToken, WindowHandle};
use crate::platform::os::{query_os_metrics, query_os_theme_rgba, read_modifiers};
use crate::platform::window::{
    CursorReply, EventOutcome, FocusEvent, InputEvent, LifecycleEvent, NcHitResult, SizeMoveEvent,
    SysCommandKind, WindowCallbacks, WindowEvent,
};
use crate::ui::chrome::MIN_HEIGHT_DIP;
use crate::ui::theme::Palette;
use crate::ui::window_ui::{ActiveCaretTarget, ResetScope, UiEvent};
use crate::ui::ChromeMetrics;

use super::commands::{
    apply_turn_in_app, broadcast_theme_refresh, handle_find_ready, run_external_intents,
    tick_window_in,
};
use super::file_open::{handle_drop_files, handle_external_handoff};
use super::file_workflow::{
    handle_file_ready, handle_shell_dialog_ready, request_close_window, run_end_session,
};
use super::presenter::{flush_turn, paint_window_sync_resize, probe_screen_hit};
use super::runtime::{
    TIMER_WAKEUP, ack_vsync_delivery, begin_turn, is_app_borrowed, is_flushing,
    is_shutdown_blocked, re_request_vsync, shell_mut, shell_read, stamp_turn_now,
    with_flush_suppressed,
};
use super::state::{detach_closed_window, is_pending_tear_off, should_quit_when_empty};
use super::tear_off::{on_enter_size_move, on_exit_size_move, on_move_check, on_sys_command};
use super::windows::{
    destroy_window_os_cleanup, handle_deferred_destroys_msg, on_dpi_changed, on_size,
};
use super::workers::AppWake;

pub(crate) fn window_callbacks() -> WindowCallbacks {
    WindowCallbacks {
        min_track_size_dip,
        nc_hit_test,
        ime_char_position,
        set_cursor,
        can_end_session,
        on_event: handle_window_event,
        around_defproc,
        is_panicked: crate::is_panicked,
    }
}

pub(crate) fn should_translate_keydown(hwnd: Option<WindowHandle>) -> bool {
    let should = hwnd
        .and_then(|h| {
            shell_read(|app| {
                app.window(h)
                    .is_none_or(|w| w.ui.should_translate_keydown())
            })
        })
        .unwrap_or(true);
    if !should {
        return false;
    }
    let m = read_modifiers();
    !(m.ctrl && m.alt && !m.win && !m.alt_gr)
}

pub(crate) fn handle_app_wake(token: WakeToken) {
    let Some(event) = AppWake::from_token(token) else {
        return;
    };
    match event {
        AppWake::DeferredDestroy => handle_deferred_destroys_msg(),
        AppWake::Handoff => handle_external_handoff(),
        AppWake::FileReady => handle_file_ready(),
        AppWake::ShellDialogReady => handle_shell_dialog_ready(),
        AppWake::FindReady => handle_find_ready(),
    }
}

fn around_defproc(probe_pointer: bool, call_default: &mut dyn FnMut()) {
    with_flush_suppressed(call_default);
    flush_turn(false, probe_pointer);
}

fn min_track_size_dip(hwnd: WindowHandle) -> (f32, f32) {
    shell_read(|app| {
        app.window(hwnd)
            .map(|w| w.ui.min_size_dip())
            .unwrap_or((ChromeMetrics::MIN_TITLE_BAR_W, MIN_HEIGHT_DIP))
    })
    .unwrap_or((ChromeMetrics::MIN_TITLE_BAR_W, MIN_HEIGHT_DIP))
}

fn nc_hit_test(hwnd: WindowHandle, screen_px: PointPx) -> NcHitResult {
    probe_screen_hit(hwnd, screen_px).0
}

fn ime_char_position(hwnd: WindowHandle, char_pos: usize) -> Option<(PointPx, u32)> {
    shell_mut(|app| {
        let (win, ctx) = app.window_ctx_mut(hwnd)?;
        let scale = dpi_scale(win.os.dpi);
        let view = win.view_ctx(ctx);
        match win.ui.active_caret_target(&view) {
            ActiveCaretTarget::None => None,
            ActiveCaretTarget::Field(_, ime_r) => Some((
                PointPx::new(
                    (ime_r.x * scale).round() as i32,
                    (ime_r.y * scale).round() as i32,
                ),
                (ime_r.h * scale).round().max(1.0) as u32,
            )),
            ActiveCaretTarget::Document => {
                let (x, y, lh) = win.active_editor_mut().ime_char_position_dip(char_pos);
                Some((
                    PointPx::new((x * scale).round() as i32, (y * scale).round() as i32),
                    (lh * scale).round().max(1.0) as u32,
                ))
            }
        }
    })
    .flatten()
}

fn set_cursor(hwnd: WindowHandle, in_client: bool, client_px: Option<PointPx>) -> CursorReply {
    if !in_client {
        shell_mut(|app| {
            if let Some(win) = app.window_mut(hwnd) {
                win.os.last_cursor = None;
            }
        });
        return CursorReply::PassToDefault;
    }
    if shell_read(|app| app.window(hwnd).is_some_and(|w| w.os.in_modal_loop)).unwrap_or(false) {
        return CursorReply::KeepCurrent;
    }
    let pt = client_px.unwrap_or_default();
    begin_turn(|app| {
        let (win, ctx) = app.window_ctx_mut(hwnd)?;
        let scale = dpi_scale(win.os.dpi);
        let kind = win.client_cursor(ctx, Some((pt.x as f32 / scale, pt.y as f32 / scale)))?;
        win.os.last_cursor = Some(kind);
        Some(kind)
    })
    .flatten()
    .map_or(CursorReply::KeepCurrent, CursorReply::Set)
}

fn can_end_session() -> bool {
    !is_shutdown_blocked()
}

enum Turn {
    Flush {
        pointer_paced: bool,
        probe_pointer: bool,
        outcome: EventOutcome,
    },
    DefaultThenFlush {
        probe_pointer: bool,
    },
    NoFlush(EventOutcome),
}

impl Turn {
    const fn handled(probe_pointer: bool) -> Self {
        Self::Flush {
            pointer_paced: false,
            probe_pointer,
            outcome: EventOutcome::Handled,
        }
    }

    const fn pass_after_flush(probe_pointer: bool) -> Self {
        Self::Flush {
            pointer_paced: false,
            probe_pointer,
            outcome: EventOutcome::PassToDefault,
        }
    }

    fn finish(self) -> EventOutcome {
        match self {
            Self::Flush {
                pointer_paced,
                probe_pointer,
                outcome,
            } => {
                flush_turn(pointer_paced, probe_pointer);
                outcome
            }
            Self::DefaultThenFlush { probe_pointer } => {
                EventOutcome::DefaultThenFlush { probe_pointer }
            }
            Self::NoFlush(outcome) => outcome,
        }
    }
}

fn dispatch_ui_event(
    hwnd: WindowHandle,
    screen_px: Option<PointPx>,
    gate_modal_tear_off: bool,
    event: UiEvent,
) -> Option<(bool, bool)> {
    let (result, externals) = begin_turn(|app| {
        if gate_modal_tear_off && is_pending_tear_off(app, hwnd) {
            return None;
        }
        let (win, ctx) = app.window_ctx_mut(hwnd)?;
        if gate_modal_tear_off && win.os.in_modal_loop {
            return None;
        }
        let view = win.view_ctx(ctx);
        let turn = win.ui.handle_event(&view, &mut win.tabs, event);
        let result = (turn.acted(), turn.os_default);
        let externals = apply_turn_in_app(app, hwnd, turn);
        Some((result, externals))
    })
    .flatten()?;
    run_external_intents(hwnd, externals, screen_px);
    Some(result)
}

fn handle_window_event(hwnd: WindowHandle, event: WindowEvent) -> EventOutcome {
    let turn = match event {
        WindowEvent::SizeMove(ev) => on_size_move(hwnd, ev),
        WindowEvent::Focus(ev) => on_focus(hwnd, ev),
        WindowEvent::Input(ev) => on_input(hwnd, ev),
        WindowEvent::Lifecycle(ev) => on_lifecycle(hwnd, ev),
    };
    turn.finish()
}

fn on_size_move(hwnd: WindowHandle, event: SizeMoveEvent) -> Turn {
    match event {
        SizeMoveEvent::Moving { cursor_px } => {
            if let Some(pt) = cursor_px {
                stamp_turn_now();
                on_move_check(hwnd, pt);
                Turn::pass_after_flush(false)
            } else {
                Turn::NoFlush(EventOutcome::PassToDefault)
            }
        }
        SizeMoveEvent::Moved { cursor_px } => {
            begin_turn(|app| {
                if let Some((win, ctx)) = app.window_ctx_mut(hwnd) {
                    win.reset_interaction(ctx, ResetScope::TransientPopups);
                }
            });
            if let Some(pt) = cursor_px {
                on_move_check(hwnd, pt);
            }
            Turn::handled(true)
        }
        SizeMoveEvent::Size(ev) => {
            begin_turn(|app| on_size(app, hwnd, ev));
            if is_flushing() {
                paint_window_sync_resize(hwnd);
                Turn::NoFlush(EventOutcome::Handled)
            } else {
                Turn::handled(true)
            }
        }
        SizeMoveEvent::DpiChanged {
            dpi,
            suggested_rect,
        } => {
            on_dpi_changed(hwnd, dpi, suggested_rect);
            Turn::NoFlush(EventOutcome::Handled)
        }
        SizeMoveEvent::EnterSizeMove { cursor_px } => {
            stamp_turn_now();
            on_enter_size_move(hwnd, cursor_px);
            Turn::pass_after_flush(true)
        }
        SizeMoveEvent::EnterMenuLoop => {
            begin_turn(|app| {
                if let Some((win, ctx)) = app.window_ctx_mut(hwnd) {
                    win.os.in_modal_loop = true;
                    win.reset_interaction(ctx, ResetScope::ModalLoopEntered);
                }
            });
            Turn::pass_after_flush(true)
        }
        SizeMoveEvent::ExitSizeMove {
            cursor_px,
            escape_cancelled,
            primary_down,
        } => {
            stamp_turn_now();
            on_exit_size_move(hwnd, cursor_px, escape_cancelled, primary_down);
            Turn::pass_after_flush(true)
        }
        SizeMoveEvent::ExitMenuLoop => {
            begin_turn(|app| {
                if let Some((win, ctx)) = app.window_ctx_mut(hwnd) {
                    win.os.in_modal_loop = false;
                    win.os.painted_this_vsync = false;
                    if !win.os.minimized && !win.surface_ready(&ctx.res.gpu) {
                        win.os.dirty.mark_paint();
                    }
                }
            });
            Turn::pass_after_flush(true)
        }
    }
}

fn on_focus(hwnd: WindowHandle, event: FocusEvent) -> Turn {
    match event {
        FocusEvent::Activate { active } => {
            begin_turn(|app| {
                if active {
                    app.ctx.workflow.last_active_hwnd = Some(hwnd);
                }
                let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
                    return;
                };
                if !active {
                    let was_active = win.os.active;
                    win.reset_interaction(ctx, ResetScope::Deactivate);
                    win.os.active = false;
                    win.os.painted_this_vsync = false;
                    if was_active {
                        win.os.dirty.mark_paint();
                    }
                } else {
                    let wa = win.os.active;
                    let wf = win.os.focused;
                    let wc = win.ui.caret_visible();
                    win.os.active = true;
                    win.os.ime_pos = None;
                    win.ui.reset_caret_blink(ctx.now);
                    if !wa || (wf && !wc) {
                        win.os.dirty.mark_paint();
                    }
                }
            });
            Turn::DefaultThenFlush {
                probe_pointer: true,
            }
        }
        FocusEvent::SetFocus => {
            begin_turn(|app| {
                let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
                    return;
                };
                let was_focused = win.os.focused;
                let was_caret_vis = win.ui.caret_visible();
                win.os.focused = true;
                win.os.ime_pos = None;
                win.ui.reset_caret_blink(ctx.now);
                if win.os.active && (!was_focused || !was_caret_vis) {
                    win.os.dirty.mark_paint();
                }
            });
            Turn::handled(false)
        }
        FocusEvent::KillFocus => {
            begin_turn(|app| {
                let Some(win) = app.window_mut(hwnd) else {
                    return;
                };
                let had_visible_caret = win.active_focused();
                win.os.focused = false;
                if had_visible_caret {
                    win.os.dirty.mark_paint();
                }
            });
            Turn::DefaultThenFlush {
                probe_pointer: false,
            }
        }
    }
}

fn on_input(hwnd: WindowHandle, event: InputEvent) -> Turn {
    match event {
        InputEvent::KeyDown {
            key,
            sys,
            is_repeat,
            modifiers,
        } => {
            if sys && matches!(key, Key::F4 | Key::Space) {
                begin_turn(|app| {
                    if let Some(win) = app.window_mut(hwnd) {
                        win.ui.cancel_alt_tap();
                    }
                });
                return Turn::NoFlush(EventOutcome::PassToDefault);
            }
            dispatch_ui_event(
                hwnd,
                None,
                false,
                UiEvent::KeyDown {
                    key,
                    is_repeat,
                    modifiers,
                },
            );
            Turn::handled(false)
        }
        InputEvent::KeyUp { key } => {
            dispatch_ui_event(hwnd, None, false, UiEvent::KeyUp { key });
            Turn::handled(false)
        }
        InputEvent::Char(ch) => {
            if dispatch_ui_event(hwnd, None, false, UiEvent::Char(ch))
                .is_some_and(|(acted, _)| acted)
            {
                Turn::handled(false)
            } else {
                Turn::NoFlush(EventOutcome::Handled)
            }
        }
        InputEvent::ImeStartComposition => {
            begin_turn(|app| {
                if let Some(win) = app.window_mut(hwnd) {
                    win.os.ime_pos = None;
                }
            });
            Turn::handled(false)
        }
        InputEvent::ImeComposition(reading) => {
            dispatch_ui_event(hwnd, None, false, UiEvent::ImeComposition(reading));
            Turn::handled(false)
        }
        InputEvent::ImeEndComposition => {
            dispatch_ui_event(hwnd, None, false, UiEvent::ImeEndComposition);
            Turn::DefaultThenFlush {
                probe_pointer: false,
            }
        }
        InputEvent::MouseWheel {
            horizontal,
            delta,
            client_px,
            modifiers,
        } => {
            dispatch_ui_event(
                hwnd,
                None,
                false,
                UiEvent::MouseWheel {
                    horizontal,
                    delta,
                    client_px,
                    modifiers,
                },
            );
            Turn::handled(true)
        }
        InputEvent::PointerMove {
            zone,
            client_px,
            screen_px,
            buttons,
            moved,
        } => {
            let os_default = if zone == PointerZone::Client || moved {
                dispatch_ui_event(
                    hwnd,
                    (zone == PointerZone::Client).then_some(screen_px),
                    true,
                    UiEvent::PointerMove {
                        zone,
                        client_px,
                        buttons: buttons.unwrap_or_default(),
                        moved,
                    },
                )
                .map_or(zone != PointerZone::Client, |(_, d)| d)
            } else {
                true
            };
            Turn::Flush {
                pointer_paced: true,
                probe_pointer: true,
                outcome: if os_default {
                    EventOutcome::PassToDefault
                } else {
                    EventOutcome::Handled
                },
            }
        }
        InputEvent::PointerDown {
            zone,
            button,
            client_px,
            msg_time_ms,
            shift,
        } => {
            let os_default = dispatch_ui_event(
                hwnd,
                None,
                false,
                UiEvent::PointerDown {
                    zone,
                    button,
                    client_px,
                    msg_time_ms,
                    shift,
                },
            )
            .map_or(zone != PointerZone::Client, |(_, d)| d);
            if os_default {
                Turn::pass_after_flush(true)
            } else {
                Turn::handled(true)
            }
        }
        InputEvent::PointerUp {
            zone,
            button,
            client_px,
        } => {
            let os_default = dispatch_ui_event(
                hwnd,
                None,
                false,
                UiEvent::PointerUp {
                    zone,
                    button,
                    client_px,
                },
            )
            .map_or(zone != PointerZone::Client, |(_, d)| d);
            if os_default {
                Turn::NoFlush(EventOutcome::PassToDefault)
            } else {
                Turn::handled(true)
            }
        }
        InputEvent::CaptureChanged => {
            let stolen = begin_turn(|app| {
                if app.ctx.captured_hwnd == Some(hwnd) {
                    app.ctx.captured_hwnd = None;
                }
                let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
                    return false;
                };
                if win.ui.has_capture() {
                    win.reset_interaction(ctx, ResetScope::CaptureLost);
                    win.os.dirty.mark_paint();
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
            if stolen {
                Turn::handled(true)
            } else {
                Turn::NoFlush(EventOutcome::Handled)
            }
        }
        InputEvent::PointerLeave => {
            let left = begin_turn(|app| {
                let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
                    return false;
                };
                if win.os.in_modal_loop || win.ui.has_capture() {
                    return false;
                }
                win.reset_interaction(ctx, ResetScope::PointerLeft);
                true
            })
            .unwrap_or(false);
            if left {
                Turn::handled(true)
            } else {
                Turn::NoFlush(EventOutcome::Handled)
            }
        }
    }
}

fn on_lifecycle(hwnd: WindowHandle, event: LifecycleEvent) -> Turn {
    match event {
        LifecycleEvent::SysCommand(kind) => {
            if matches!(kind, SysCommandKind::MoveOther) {
                return Turn::NoFlush(EventOutcome::PassToDefault);
            }
            stamp_turn_now();
            if on_sys_command(hwnd, kind) {
                Turn::handled(false)
            } else {
                Turn::pass_after_flush(false)
            }
        }
        LifecycleEvent::Timer { id } => {
            if id != TIMER_WAKEUP {
                return Turn::NoFlush(EventOutcome::Handled);
            }
            hwnd.kill_timer(TIMER_WAKEUP);
            let externals = begin_turn(|app| {
                if let Some((win, ctx)) = app.window_ctx_mut(hwnd) {
                    let fired = win.os.armed_deadline.take();
                    if win
                        .os
                        .modal_frame_deadline
                        .is_some_and(|d| Some(d) == fired || ctx.now >= d)
                    {
                        win.os.modal_frame_deadline = None;
                    }
                }
                tick_window_in(app, hwnd)
            })
            .unwrap_or_default();
            run_external_intents(hwnd, externals, None);
            Turn::handled(false)
        }
        LifecycleEvent::Vsync => {
            ack_vsync_delivery(hwnd);
            if is_app_borrowed() {
                if !crate::is_panicked() {
                    re_request_vsync(hwnd);
                }
                return Turn::NoFlush(EventOutcome::Handled);
            }
            let Some(externals) = begin_turn(|app| {
                let externals = tick_window_in(app, hwnd);
                if let Some(win) = app.window_mut(hwnd) {
                    win.os.painted_this_vsync = false;
                }
                externals
            }) else {
                return Turn::NoFlush(EventOutcome::Handled);
            };
            run_external_intents(hwnd, externals, None);
            Turn::Flush {
                pointer_paced: true,
                probe_pointer: false,
                outcome: EventOutcome::Handled,
            }
        }
        LifecycleEvent::DropFiles(paths) => {
            handle_drop_files(hwnd, paths);
            Turn::NoFlush(EventOutcome::Handled)
        }
        LifecycleEvent::EndSession { ending } => {
            if ending {
                stamp_turn_now();
                run_end_session();
            }
            Turn::NoFlush(EventOutcome::Handled)
        }
        LifecycleEvent::ThemeOrMetricsChanged => {
            begin_turn(|app| {
                app.ctx.prefs.os_metrics = query_os_metrics();
                app.ctx.prefs.palette =
                    Palette::resolve(app.ctx.prefs.theme_mode, query_os_theme_rgba());
                broadcast_theme_refresh(app);
            });
            Turn::pass_after_flush(true)
        }
        LifecycleEvent::Close => {
            stamp_turn_now();
            request_close_window(hwnd);
            Turn::handled(true)
        }
        LifecycleEvent::Destroy => {
            let cleanup = begin_turn(|app| {
                let mut pd = detach_closed_window(app, hwnd, true, false)?;
                pd.drop_surfaces();
                let _ = app.ctx.res.gpu.commit();
                Some((pd.had_shutdown_block, should_quit_when_empty(app)))
            })
            .flatten();
            if let Some((had_shutdown_block, quit)) = cleanup {
                destroy_window_os_cleanup(hwnd, had_shutdown_block, quit);
            }
            Turn::NoFlush(EventOutcome::Handled)
        }
    }
}
