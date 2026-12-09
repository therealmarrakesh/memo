use std::ops::Range;

use crate::geom::PointPx;
use crate::input::CaptionBtn;
use crate::platform::clipboard::{with_clipboard_utf16, write_clipboard_str_chunks};
use crate::platform::core::WindowHandle;
use crate::platform::os::{format_time_date, query_os_theme_rgba};
use crate::platform::window::CaptionAction;
use crate::text::edit::{ClipboardPaste, EditOutcome, TextEdit};
use crate::text::rope::Rope;
use crate::text::search::{
    ReplaceAllOutcome, SearchMatch, find_in_rope, replace_all_in_rope, rope_range_matches_query,
};
use crate::ui::dialog::{DialogKind, DialogResult};
use crate::ui::editor::Editor;
use crate::ui::theme::Palette;
use crate::ui::window_ui::{
    ClipboardTargetSnapshot, FindIntent, ResetScope, TabDragIntent, UiIntent, UiTurn,
};
use crate::ui::Command;

use super::file_open::{open_modal_dialog_in, spawn_default_window};
use super::file_workflow::{
    handle_dialog_result, on_dialog_closed, request_close_active_tab, request_close_tab,
    request_close_window, request_exit_app, request_open_dialog, request_save, request_save_all,
};
use super::model::{ActiveReplace, ActiveSearch, SearchKey, Tab, TabGrab, TabId};
use super::presenter::{drain_pending_ime, flush_turn};
use super::runtime::{begin_turn, refresh_now, shell_mut, shell_read};
use super::state::{
    App, AppCtx, Window, cancel_find_jobs, overlay_owner, reconcile_active_tab_change,
};
use super::tear_off::{
    DirectDockParams, TearOffStart, abort_unentered_tear_off_in, cancel_in_strip_drag_to_origin,
    capture_tab_origin, find_dock_target_at_screen, run_direct_dock_tab, run_lone_tab_tear_off,
    run_multi_tab_tear_off,
};
use super::workers::{CancelScope, FindJob, FindOp, FindOutcome};

const ASYNC_SEARCH_THRESHOLD: usize = 2 * 1024 * 1024;

pub(super) enum ExternalIntent {
    Command(Command),
    Caption(CaptionAction),
    CloseTab(usize),
    LoneTearOff(TabGrab),
    LeaveStrip(TabGrab),
    CancelInStripDrag,
    CancelOsMove(WindowHandle),
    DialogResult {
        result: DialogResult,
        owner_tab: Option<TabId>,
    },
    DialogClosed,
    ClipboardCopy {
        rope: Rope,
        range: Range<usize>,
    },
    ClipboardCut(ClipboardPrep),
    ClipboardPaste(ClipboardPrep),
}

pub(super) struct ClipboardSnap {
    tab_id: TabId,
    target: ClipboardTargetSnapshot,
    copy: Option<(Rope, Range<usize>)>,
}

pub(super) enum ClipboardPrep {
    Ready(ClipboardSnap),
    DrainIme,
}

pub(super) fn broadcast_theme_refresh(app: &mut App) {
    app.ctx.prefs.palette_rev = app.ctx.prefs.palette_rev.wrapping_add(1).max(1);
    let is_dark = app.ctx.prefs.palette.is_dark;
    for win in &mut app.windows {
        win.os.hwnd.set_dwm_dark_mode(is_dark);
        win.os.dirty.mark_paint();
    }
}

pub(super) fn tick_window_in(app: &mut App, hwnd: WindowHandle) -> Vec<ExternalIntent> {
    let now = app.ctx.now;
    if app.ctx.workflow.active_tear_off.is_some_and(|s| {
        s.hwnd == hwnd && s.awaiting_deadline().is_some_and(|dl| now >= dl)
    }) {
        abort_unentered_tear_off_in(app, hwnd);
    }
    let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
        return Vec::new();
    };
    let rm = ctx.prefs.os_metrics.reduce_motion;
    let view = win.view_ctx(ctx);
    let turn = win.ui.tick(&view, &mut win.tabs);
    let owner = overlay_owner(hwnd);
    if ctx.overlays.tooltip.is_delay_due_for(owner, now) {
        let blocked = win.tooltip_blocked(ctx);
        ctx.overlays.tooltip.on_timer_for(owner, blocked, rm, now);
    }
    ctx.overlays.tooltip.tick_for(owner, now, rm);
    apply_turn_in_app(app, hwnd, turn)
}

pub(super) fn apply_turn_in_app(
    app: &mut App,
    hwnd: WindowHandle,
    turn: UiTurn,
) -> Vec<ExternalIntent> {
    let mut externals = Vec::new();
    if let Some((win, ctx)) = app.window_ctx_mut(hwnd) {
        win.apply_ui_turn_effects(ctx, &turn);
    }
    for intent in turn.intents {
        apply_intent_in_app(app, hwnd, intent, &mut externals);
    }
    externals
}

fn apply_intent_in_app(
    app: &mut App,
    hwnd: WindowHandle,
    intent: UiIntent,
    externals: &mut Vec<ExternalIntent>,
) {
    match intent {
        UiIntent::Command(cmd) => apply_command_in_app(app, hwnd, cmd, externals),
        UiIntent::DialogClosed => externals.push(ExternalIntent::DialogClosed),
        UiIntent::TabDrag(TabDragIntent::CancelToOrigin) => {
            externals.push(ExternalIntent::CancelInStripDrag);
        }
        UiIntent::DialogResolved { owner_tab, result }
            if !matches!(result, DialogResult::GoToLine(_)) =>
        {
            externals.push(ExternalIntent::DialogResult { result, owner_tab });
        }
        other => {
            let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
                return;
            };
            match other {
                UiIntent::Caption(btn) => {
                    let action = match btn {
                        CaptionBtn::Minimize => CaptionAction::Minimize,
                        CaptionBtn::Maximize if win.os.maximized => CaptionAction::Restore,
                        CaptionBtn::Maximize => CaptionAction::Maximize,
                        CaptionBtn::Close => CaptionAction::Close,
                    };
                    externals.push(ExternalIntent::Caption(action));
                }
                UiIntent::ActivateTab(idx) => win.activate_tab(ctx, idx),
                UiIntent::StepTab(delta) => step_tab(win, ctx, delta),
                UiIntent::ActivateTabNumber(n) => activate_tab_number(win, ctx, n),
                UiIntent::CloseTab(id) => {
                    if let Some(idx) = win.tabs.index_of(id) {
                        externals.push(ExternalIntent::CloseTab(idx));
                    }
                }
                UiIntent::TabDrag(TabDragIntent::StartLoneTearOff {
                    tab_id,
                    origin_idx,
                    grab_ratio,
                    grab_y,
                }) => {
                    let origin = capture_tab_origin(win, origin_idx);
                    externals.push(ExternalIntent::LoneTearOff(TabGrab {
                        tab_id,
                        origin,
                        grab_ratio,
                        grab_y,
                    }));
                }
                UiIntent::TabDrag(TabDragIntent::EnterInStripDrag { origin_idx }) => {
                    let origin = capture_tab_origin(win, origin_idx);
                    win.tabs.set_drag_origin(origin);
                }
                UiIntent::TabDrag(TabDragIntent::LeaveStrip {
                    tab_id,
                    grab_ratio,
                    grab_y,
                }) => {
                    if let Some((_, origin, _, _)) = win.tabs.in_strip_drag() {
                        externals.push(ExternalIntent::LeaveStrip(TabGrab {
                            tab_id,
                            origin,
                            grab_ratio,
                            grab_y,
                        }));
                    }
                }
                UiIntent::Find(FindIntent::ReplaceOne) => run_replace_one(win, ctx, externals),
                UiIntent::Find(FindIntent::ReplaceAll) => run_replace_all(win, ctx),
                UiIntent::DialogResolved {
                    owner_tab,
                    result: DialogResult::GoToLine(line),
                } => {
                    goto_line_in(win, ctx, owner_tab, line);
                }
                edit @ (UiIntent::DocumentEdited { .. }
                | UiIntent::Find(FindIntent::QueryChanged | FindIntent::ReplaceChanged)) => {
                    apply_edit_intent(win, ctx, edit, externals);
                }
                _ => {}
            }
        }
    }
}

pub(super) fn run_external_intents(
    hwnd: WindowHandle,
    externals: Vec<ExternalIntent>,
    screen_pt: Option<PointPx>,
) {
    for ext in externals {
        match ext {
            ExternalIntent::Command(cmd) => match cmd {
                Command::NewWindow => {
                    let _ = spawn_default_window(Some(hwnd));
                }
                Command::Open => request_open_dialog(hwnd),
                Command::Save => request_save(hwnd, false),
                Command::SaveAs => request_save(hwnd, true),
                Command::SaveAll => request_save_all(hwnd),
                Command::CloseTab => request_close_active_tab(hwnd),
                Command::CloseWindow => request_close_window(hwnd),
                Command::Exit => request_exit_app(),
                _ => {}
            },
            ExternalIntent::Caption(action) => hwnd.post_caption_action(action),
            ExternalIntent::CloseTab(idx) => request_close_tab(hwnd, idx, true),
            ExternalIntent::LoneTearOff(grab) => run_lone_tab_tear_off(TearOffStart {
                hwnd,
                grab,
                cursor_screen: screen_pt.unwrap_or_default(),
            }),
            ExternalIntent::LeaveStrip(grab) => {
                let cursor_screen = screen_pt.unwrap_or_default();
                if let Some(dst_hwnd) = find_dock_target_at_screen(hwnd, cursor_screen) {
                    run_direct_dock_tab(DirectDockParams {
                        src_hwnd: hwnd,
                        dst_hwnd,
                        grab,
                        cursor_screen,
                        continue_in_strip: true,
                        defer_src_destroy: false,
                    });
                } else {
                    run_multi_tab_tear_off(TearOffStart {
                        hwnd,
                        grab,
                        cursor_screen,
                    });
                }
            }
            ExternalIntent::CancelInStripDrag => cancel_in_strip_drag_to_origin(hwnd),
            ExternalIntent::CancelOsMove(h) => {
                h.cancel_os_move_if_active();
            }
            ExternalIntent::DialogResult { result, owner_tab } => {
                handle_dialog_result(hwnd, result, owner_tab);
            }
            ExternalIntent::DialogClosed => on_dialog_closed(hwnd),
            ExternalIntent::ClipboardCopy { rope, range } => {
                write_clipboard_str_chunks(hwnd, || rope.chunks_in_range(range.clone()));
            }
            ExternalIntent::ClipboardCut(prep) => run_clipboard_cut(hwnd, prep),
            ExternalIntent::ClipboardPaste(prep) => run_clipboard_paste(hwnd, prep),
        }
    }
}

fn show_file_size_limit_dialog(
    win: &mut Window,
    ctx: &mut AppCtx,
    externals: &mut Vec<ExternalIntent>,
) {
    let tab_id = Some(win.active_tab().id);
    if let Some(h) = open_modal_dialog_in(
        win,
        ctx,
        DialogKind::Error {
            title: "File size limit".to_owned(),
            body: "This edit exceeds the 512 MB file size limit.".to_owned(),
        },
        tab_id,
        false,
    ) {
        externals.push(ExternalIntent::CancelOsMove(h));
    }
}

fn apply_edit_intent(
    win: &mut Window,
    ctx: &mut AppCtx,
    intent: UiIntent,
    externals: &mut Vec<ExternalIntent>,
) {
    match intent {
        UiIntent::DocumentEdited {
            limit_exceeded,
            now_empty,
        } => {
            if limit_exceeded {
                show_file_size_limit_dialog(win, ctx, externals);
                return;
            }
            if win.find_jobs.has_any() {
                cancel_find_jobs(&ctx.workers.find, win);
            }
            if now_empty {
                auto_close_find_if_empty(win, ctx);
            }
        }
        UiIntent::Find(FindIntent::QueryChanged) => cancel_find_jobs(&ctx.workers.find, win),
        UiIntent::Find(FindIntent::ReplaceChanged) => {
            ctx.workers
                .find
                .cancel(win.os.hwnd, CancelScope::ReplaceOnly);
            win.find_jobs.replace = None;
        }
        _ => {}
    }
}

fn apply_edit_turn(
    win: &mut Window,
    ctx: &mut AppCtx,
    turn: UiTurn,
    externals: &mut Vec<ExternalIntent>,
) {
    win.apply_ui_turn_effects(ctx, &turn);
    for intent in turn.intents {
        apply_edit_intent(win, ctx, intent, externals);
    }
}

fn run_focused_edit(
    win: &mut Window,
    ctx: &mut AppCtx,
    externals: &mut Vec<ExternalIntent>,
    f: impl FnOnce(&mut TextEdit) -> EditOutcome,
) {
    let has_native = win.has_native_dialog();
    let (_, turn) = win
        .ui
        .edit_focused(win.tabs.active_editor_mut(), has_native, ctx.now, f);
    apply_edit_turn(win, ctx, turn, externals);
}

fn edit_document(
    win: &mut Window,
    ctx: &mut AppCtx,
    externals: &mut Vec<ExternalIntent>,
    f: impl FnOnce(&mut TextEdit) -> EditOutcome,
) {
    let (_, turn) = win
        .ui
        .edit_document(win.tabs.active_editor_mut(), ctx.now, f);
    apply_edit_turn(win, ctx, turn, externals);
}

fn snapshot_clipboard_target_in(win: &Window, capture_copy: bool) -> Option<ClipboardSnap> {
    let has_native = win.has_native_dialog();
    let target = win.ui.clipboard_snapshot(win.active_editor(), has_native)?;
    let copy = if capture_copy {
        if target.sel().is_empty() {
            return None;
        }
        let edit = win.ui.focused_edit(win.active_editor(), has_native)?;
        let (s, e) = target.sel().ordered();
        Some((edit.rope().clone(), s..e))
    } else {
        None
    };
    Some(ClipboardSnap {
        tab_id: win.active_tab().id,
        target,
        copy,
    })
}

fn prepare_clipboard_in(
    win: &mut Window,
    ctx: &mut AppCtx,
    capture_copy: bool,
) -> Option<ClipboardPrep> {
    win.ui
        .focused_edit(win.active_editor(), win.has_native_dialog())?;
    win.finalize_active_ime(ctx);
    if !ctx.pending_ime.is_empty() {
        return Some(ClipboardPrep::DrainIme);
    }
    snapshot_clipboard_target_in(win, capture_copy).map(ClipboardPrep::Ready)
}

fn resolve_clipboard_prep(
    hwnd: WindowHandle,
    prep: ClipboardPrep,
    capture_copy: bool,
) -> Option<ClipboardSnap> {
    match prep {
        ClipboardPrep::Ready(snap) => Some(snap),
        ClipboardPrep::DrainIme => {
            drain_pending_ime();
            refresh_now();
            shell_read(|app| {
                let win = app.window(hwnd)?;
                snapshot_clipboard_target_in(win, capture_copy)
            })
            .flatten()
        }
    }
}

fn commit_clipboard_edit(
    hwnd: WindowHandle,
    snap: &ClipboardSnap,
    f: impl FnOnce(&mut TextEdit) -> EditOutcome,
) {
    refresh_now();
    let nested = shell_mut(|app| {
        let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
            return Vec::new();
        };
        if win.active_tab().id != snap.tab_id {
            return Vec::new();
        }
        let has_native = win.has_native_dialog();
        let Some((_, turn)) = win.ui.apply_clipboard_edit(
            win.tabs.active_editor_mut(),
            has_native,
            snap.target,
            ctx.now,
            f,
        ) else {
            return Vec::new();
        };
        let mut externals = Vec::new();
        apply_edit_turn(win, ctx, turn, &mut externals);
        externals
    })
    .unwrap_or_default();
    if !nested.is_empty() {
        run_external_intents(hwnd, nested, None);
    }
}

fn run_clipboard_cut(hwnd: WindowHandle, prep: ClipboardPrep) {
    let Some(snap) = resolve_clipboard_prep(hwnd, prep, true) else {
        return;
    };
    let Some((ref rope, ref range)) = snap.copy else {
        return;
    };
    if !write_clipboard_str_chunks(hwnd, || rope.chunks_in_range(range.clone())) {
        return;
    }
    commit_clipboard_edit(hwnd, &snap, |e| e.delete_dir(true, false));
}

fn run_clipboard_paste(hwnd: WindowHandle, prep: ClipboardPrep) {
    let Some(snap) = resolve_clipboard_prep(hwnd, prep, false) else {
        return;
    };
    let Some(paste) = with_clipboard_utf16(hwnd, |wide| {
        TextEdit::decode_paste_for(
            snap.target.policy(),
            snap.target.cur_len(),
            snap.target.sel(),
            wide,
        )
    }) else {
        return;
    };
    if matches!(paste, ClipboardPaste::Empty) {
        return;
    }
    commit_clipboard_edit(hwnd, &snap, |e| e.apply_paste(paste));
}

fn new_tab(win: &mut Window, ctx: &mut AppCtx) {
    if win.is_modal_interactive() || win.is_closing() {
        return;
    }
    win.reset_interaction(ctx, ResetScope::TabSwitch);
    let show_sb = ctx.prefs.show_status_bar;
    let word_wrap = ctx.prefs.word_wrap;
    let rm = ctx.prefs.os_metrics.reduce_motion;
    let now = ctx.now;
    let area = win.editor_area(show_sb);
    let tab_id = ctx.alloc_tab_id();
    let Ok(ed) = Editor::new(&ctx.res.fonts, word_wrap, area) else {
        return;
    };
    let idx = win.insert_tab(win.tabs.len(), Tab::untitled(tab_id, ed), true, true, ctx);
    let w_dip = win.width_dip();
    win.tabs.ensure_tab_visible(idx, w_dip, now, rm);
    reconcile_active_tab_change(win, ctx);
}

fn step_tab(win: &mut Window, ctx: &mut AppCtx, delta: isize) {
    if win.tabs.len() <= 1 || win.is_modal_interactive() {
        return;
    }
    let len = win.tabs.len() as isize;
    let idx = ((win.tabs.active_index() as isize + delta).rem_euclid(len)) as usize;
    win.activate_tab(ctx, idx);
}

fn activate_tab_number(win: &mut Window, ctx: &mut AppCtx, n: usize) {
    if win.is_modal_interactive() {
        return;
    }
    let len = win.tabs.len();
    let idx = if n >= 9 {
        len - 1
    } else {
        let i = n.saturating_sub(1);
        if i >= len {
            return;
        }
        i
    };
    win.activate_tab(ctx, idx);
}

// --- Find & Replace ---

fn can_find(win: &Window) -> bool {
    !win.active_editor().edit().is_empty() && !win.is_modal_interactive()
}

fn auto_close_find_if_empty(win: &mut Window, ctx: &mut AppCtx) {
    if win.active_editor().edit().is_empty() && win.ui.find_bar().is_open() {
        cancel_find_jobs(&ctx.workers.find, win);
        let turn = win.ui.close_find_bar(
            win.tabs.active_editor_mut(),
            ctx.now,
            ctx.prefs.os_metrics.reduce_motion,
        );
        win.apply_ui_turn_effects(ctx, &turn);
    }
}

fn open_find_bar(win: &mut Window, ctx: &mut AppCtx, expand_replace: Option<bool>) {
    if !can_find(win) {
        return;
    }
    let (seeded, turn) = win.ui.open_find_bar(
        win.tabs.active_editor_mut(),
        expand_replace,
        ctx.now,
        ctx.prefs.os_metrics.reduce_motion,
    );
    if seeded {
        cancel_find_jobs(&ctx.workers.find, win);
    }
    win.apply_ui_turn_effects(ctx, &turn);
}

fn apply_search_match(
    win: &mut Window,
    ctx: &AppCtx,
    query: &str,
    forward: bool,
    suppress_not_found: bool,
    matched: Option<SearchMatch>,
) {
    let now = ctx.now;
    let show_notices = win.ui.find_bar().is_open();
    match matched {
        Some(m) => {
            let top_obscured = win.ui.find_bar().obscured_top_dip();
            win.active_editor_mut()
                .select_range(m.start, m.end, top_obscured);
            win.ui.reset_caret_blink(now);
            if show_notices {
                if m.wrapped {
                    let msg = if forward {
                        "Found next from the top"
                    } else {
                        "Found previous from the bottom"
                    };
                    win.ui.find_bar_mut().set_notice(msg.to_owned(), now);
                } else {
                    win.ui.find_bar_mut().clear_notice();
                }
            }
        }
        None => {
            if show_notices && !suppress_not_found {
                win.ui
                    .find_bar_mut()
                    .set_notice(format!("Cannot find \"{query}\""), now);
            }
        }
    }
    win.os.dirty.mark_paint();
}

fn run_find_next(win: &mut Window, ctx: &mut AppCtx, forward: bool, suppress_not_found: bool) {
    let hwnd = win.os.hwnd;
    if !can_find(win) {
        return;
    }
    win.finalize_active_ime(ctx);
    let query = win.ui.find_bar().query_text();
    if query.is_empty() {
        if win.ui.find_bar().is_open() {
            let d = win.ui.focus_find_query_if_open(ctx.now);
            win.os.dirty.merge(d);
        } else {
            open_find_bar(win, ctx, None);
        }
        return;
    }
    let tab_id = win.active_tab().id;
    let (sel_s, sel_e) = win.active_editor().edit().sel().ordered();
    let from = if forward { sel_e } else { sel_s };
    let match_case = win.ui.find_bar().match_case();
    let wrap_around = win.ui.find_bar().wrap_around();
    let rev = win.active_editor().edit().rev();

    if win.active_editor().rope().len_bytes() >= ASYNC_SEARCH_THRESHOLD {
        let search_key = SearchKey {
            tab_id,
            rev,
            query: query.clone(),
            from,
            forward,
            match_case,
            wrap_around,
            suppress_not_found,
        };
        let same_in_flight = win
            .find_jobs
            .search
            .as_ref()
            .is_some_and(|s| s.key == search_key);
        if !same_in_flight {
            let rope = win.active_editor().rope().clone();
            win.find_jobs.search = ctx
                .workers
                .find
                .submit(
                    hwnd,
                    FindJob {
                        rope,
                        query,
                        op: FindOp::Search {
                            from,
                            forward,
                            match_case,
                            wrap_around,
                            suppress_not_found,
                        },
                    },
                )
                .map(|job| ActiveSearch {
                    job,
                    tab_id,
                    rev,
                    key: search_key,
                });
        }
    } else {
        ctx.workers.find.cancel(hwnd, CancelScope::SearchOnly);
        win.find_jobs.search = None;
        let matched = find_in_rope(
            win.active_editor().rope(),
            &query,
            from,
            forward,
            match_case,
            wrap_around,
            None,
        )
        .into_match();
        apply_search_match(win, ctx, &query, forward, suppress_not_found, matched);
    }
}

fn run_replace_one(win: &mut Window, ctx: &mut AppCtx, externals: &mut Vec<ExternalIntent>) {
    if !can_find(win) {
        return;
    }
    win.finalize_active_ime(ctx);
    let query = win.ui.find_bar().query_text();
    if query.is_empty() {
        return;
    }
    let replacement = win.ui.find_bar().replace_text();
    let match_case = win.ui.find_bar().match_case();
    let (s, e) = win.active_editor().edit().sel().ordered();
    let suppress_not_found = if s < e
        && rope_range_matches_query(win.active_editor().rope(), s..e, &query, match_case)
    {
        win.ui.find_bar_mut().clear_notice();
        edit_document(win, ctx, externals, |ed| ed.insert_text(&replacement, false));
        true
    } else {
        false
    };
    run_find_next(win, ctx, true, suppress_not_found);
}

fn apply_replace_all_outcome(
    win: &mut Window,
    ctx: &mut AppCtx,
    query: &str,
    outcome: ReplaceAllOutcome,
) {
    let now = ctx.now;
    match outcome {
        ReplaceAllOutcome::Cancelled => return,
        ReplaceAllOutcome::TooLarge => {
            win.ui.find_bar_mut().set_notice(
                "Replace all exceeds the 512 MB file size limit.".to_owned(),
                now,
            );
        }
        ReplaceAllOutcome::Done(out) => {
            if out.count == 0 {
                win.ui
                    .find_bar_mut()
                    .set_notice(format!("Cannot find \"{query}\""), now);
            } else {
                win.ui.find_bar_mut().clear_notice();
                win.active_editor_mut().apply_replace_all(out);
                if win.find_jobs.search.is_some() {
                    ctx.workers
                        .find
                        .cancel(win.os.hwnd, CancelScope::SearchOnly);
                    win.find_jobs.search = None;
                }
                win.ui.reset_caret_blink(now);
                let d = win.ui.focus_find_query_if_editor();
                win.os.dirty.merge(d);
                auto_close_find_if_empty(win, ctx);
            }
        }
    }
    win.os.dirty.mark_paint();
}

fn run_replace_all(win: &mut Window, ctx: &mut AppCtx) {
    let hwnd = win.os.hwnd;
    if !can_find(win) {
        return;
    }
    win.finalize_active_ime(ctx);
    let query = win.ui.find_bar().query_text();
    if query.is_empty() {
        return;
    }
    let replacement = win.ui.find_bar().replace_text();
    let match_case = win.ui.find_bar().match_case();
    let tab_id = win.active_tab().id;
    let orig_head = win.active_editor().edit().sel().head;
    let rev = win.active_editor().edit().rev();

    if win.active_editor().rope().len_bytes() >= ASYNC_SEARCH_THRESHOLD {
        if win.find_jobs.search.is_some() {
            ctx.workers.find.cancel(hwnd, CancelScope::SearchOnly);
            win.find_jobs.search = None;
        }
        let rope = win.active_editor().rope().clone();
        win.find_jobs.replace = ctx
            .workers
            .find
            .submit(
                hwnd,
                FindJob {
                    rope,
                    query,
                    op: FindOp::ReplaceAll {
                        replacement,
                        orig_head,
                        match_case,
                    },
                },
            )
            .map(|job| ActiveReplace { job, tab_id, rev });
        return;
    }

    cancel_find_jobs(&ctx.workers.find, win);
    let outcome = replace_all_in_rope(
        win.active_editor().rope(),
        &query,
        &replacement,
        orig_head,
        match_case,
        None,
    );
    apply_replace_all_outcome(win, ctx, &query, outcome);
}

pub(super) fn handle_find_ready() {
    begin_turn(|app| {
        for res in app.ctx.workers.find.drain_results() {
            let Some((win, ctx)) = app.window_ctx_mut(res.hwnd()) else {
                continue;
            };
            if win.is_modal_interactive() {
                win.find_jobs = Default::default();
                continue;
            }
            let active_tab_id = win.active_tab().id;
            let active_rev = win.active_editor().edit().rev();
            match res.outcome {
                FindOutcome::Search {
                    forward,
                    suppress_not_found,
                    matched,
                } => {
                    let Some(active) = win.find_jobs.search.as_ref().filter(|s| s.job == res.id)
                    else {
                        continue;
                    };
                    let valid = active.tab_id == active_tab_id && active.rev == active_rev;
                    win.find_jobs.search = None;
                    if !valid {
                        continue;
                    }
                    apply_search_match(win, ctx, &res.query, forward, suppress_not_found, matched);
                }
                FindOutcome::ReplaceAll(output) => {
                    let Some(active) = win.find_jobs.replace.filter(|r| r.job == res.id) else {
                        continue;
                    };
                    let valid = active.tab_id == active_tab_id && active.rev == active_rev;
                    win.find_jobs.replace = None;
                    if !valid {
                        continue;
                    }
                    apply_replace_all_outcome(win, ctx, &res.query, output);
                }
            }
        }
    });
    flush_turn(false, false);
}

// --- Commands ---

fn apply_command_in_app(
    app: &mut App,
    hwnd: WindowHandle,
    cmd: Command,
    externals: &mut Vec<ExternalIntent>,
) {
    match cmd {
        Command::NewWindow
        | Command::Open
        | Command::Save
        | Command::SaveAs
        | Command::SaveAll
        | Command::CloseTab
        | Command::CloseWindow
        | Command::Exit => {
            externals.push(ExternalIntent::Command(cmd));
            return;
        }
        Command::ToggleStatusBar => {
            app.ctx.prefs.show_status_bar = !app.ctx.prefs.show_status_bar;
            let show_sb = app.ctx.prefs.show_status_bar;
            for win in &mut app.windows {
                let area = win.editor_area(show_sb);
                win.active_editor_mut().sync_viewport_resize(area);
                win.os.dirty.mark_paint();
            }
            return;
        }
        Command::ToggleWordWrap => {
            // App-global across all windows; inactive tabs sync lazily on activation.
            app.ctx.prefs.word_wrap = !app.ctx.prefs.word_wrap;
            let next = app.ctx.prefs.word_wrap;
            let show_sb = app.ctx.prefs.show_status_bar;
            for win in &mut app.windows {
                let area = win.editor_area(show_sb);
                win.active_editor_mut().sync_for_activation(next, area);
                win.os.dirty.mark_paint();
            }
            return;
        }
        Command::ToggleTheme => {
            app.ctx.prefs.theme_mode = app
                .ctx
                .prefs
                .theme_mode
                .toggle(app.ctx.prefs.palette.is_dark);
            app.ctx.prefs.palette =
                Palette::resolve(app.ctx.prefs.theme_mode, query_os_theme_rgba());
            broadcast_theme_refresh(app);
            return;
        }
        _ => {}
    }

    let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
        return;
    };
    match cmd {
        Command::NewTab => new_tab(win, ctx),
        Command::Find => open_find_bar(win, ctx, Some(false)),
        Command::FindNext => run_find_next(win, ctx, true, false),
        Command::FindPrev => run_find_next(win, ctx, false, false),
        Command::Replace => open_find_bar(win, ctx, Some(true)),
        Command::GoTo => {
            let ed = win.active_editor();
            let initial_line = ed.status_line_col().0;
            let max_line = ed.rope().len_lines().max(1);
            let tab_id = Some(win.active_tab().id);
            if let Some(h) = open_modal_dialog_in(
                win,
                ctx,
                DialogKind::GoToLine {
                    initial_line,
                    max_line,
                },
                tab_id,
                true,
            ) {
                externals.push(ExternalIntent::CancelOsMove(h));
            }
        }
        Command::TimeDate => {
            let ts = format_time_date();
            if !ts.is_empty() {
                win.finalize_active_ime(ctx);
                edit_document(win, ctx, externals, |ed| ed.insert_text(&ts, false));
            }
        }
        Command::Undo => run_focused_edit(win, ctx, externals, TextEdit::undo),
        Command::Redo => run_focused_edit(win, ctx, externals, TextEdit::redo),
        Command::Cut => {
            if let Some(prep) = prepare_clipboard_in(win, ctx, true) {
                externals.push(ExternalIntent::ClipboardCut(prep));
            }
        }
        Command::Copy => {
            let has_native = win.has_native_dialog();
            if let Some(e) = win.ui.focused_edit(win.active_editor(), has_native)
                && !e.sel().is_empty()
            {
                let (s, end) = e.sel().ordered();
                externals.push(ExternalIntent::ClipboardCopy {
                    rope: e.rope().clone(),
                    range: s..end,
                });
            }
        }
        Command::Paste => {
            if let Some(prep) = prepare_clipboard_in(win, ctx, false) {
                externals.push(ExternalIntent::ClipboardPaste(prep));
            }
        }
        Command::Delete => run_focused_edit(win, ctx, externals, |e| e.delete_dir(true, false)),
        Command::SelectAll => {
            let has_native = win.has_native_dialog();
            let d = win
                .ui
                .select_all_focused(win.tabs.active_editor_mut(), has_native, ctx.now);
            win.os.dirty.merge(d);
        }
        Command::ZoomIn | Command::ZoomOut | Command::ZoomReset => {
            let target = match cmd {
                Command::ZoomIn => win.active_editor().zoom_pct().saturating_add(10),
                Command::ZoomOut => win.active_editor().zoom_pct().saturating_sub(10),
                _ => 100,
            };
            if win.active_editor_mut().set_zoom(target) {
                win.os.dirty.mark_paint();
            }
        }
        Command::ToggleMatchCase | Command::ToggleWrapAround => {
            cancel_find_jobs(&ctx.workers.find, win);
            if cmd == Command::ToggleMatchCase {
                win.ui.find_bar_mut().toggle_match_case();
            } else {
                win.ui.find_bar_mut().toggle_wrap_around();
            }
            let d = win.ui.focus_find_query_if_editor();
            win.os.dirty.merge(d);
            win.os.dirty.mark_paint();
        }
        _ => {}
    }
}

fn goto_line_in(win: &mut Window, ctx: &AppCtx, owner_tab: Option<TabId>, line: usize) {
    let now = ctx.now;
    let active_id = win.active_tab().id;
    let tid = owner_tab.unwrap_or(active_id);
    let Some(tab) = win.tabs.tab_by_id_mut(tid) else {
        return;
    };
    tab.editor.goto_line(line);
    if tid == active_id {
        win.ui.reset_caret_blink(now);
    }
    win.os.dirty.mark_paint();
}
