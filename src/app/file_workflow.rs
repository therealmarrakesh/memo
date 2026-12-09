use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use crate::input::ImeAction;
use crate::io::{
    Encoding, LineEnding, SaveError, SaveErrorKind, SaveOutcome, clean_display_path, lexical_key,
};
use crate::platform::core::WindowHandle;
use crate::platform::fs::format_os_error;
use crate::platform::instance::{self, is_shutting_down, mark_shutting_down};
use crate::platform::shell_dialog::{
    DialogCombo, FileFilter, ShellDialogError, ShellDialogHost, ShellDialogKind,
    ShellDialogOutcome, ShellDialogRequest,
};
use crate::platform::window::reseed_pointer;
use crate::ui::ControlId;
use crate::ui::dialog::{DialogKind, DialogResult};
use crate::ui::window_ui::ResetScope;

use super::file_open::{
    file_error_title, flush_cancel_move, handle_open_result, open_modal_dialog,
    open_modal_dialog_in, open_paths, prepare_for_modal_or_save_in, scan_busy_targets_for_tab,
};
use super::model::{
    PendingDestroy, SaveState, SaveTarget, ShellPending, TabId, WindowWorkflow, encoding_label,
};
use super::presenter::{flush_turn, flush_visible_barrier};
use super::runtime::{
    FlushGuard, begin_turn, close_shell_dialogs_now, refresh_now, shell_mut, shell_read,
    trigger_process_quit, try_enter_teardown,
};
use super::state::{
    App, Window, detach_closed_window, reconcile_active_tab_change,
};
use super::tear_off::cancel_tear_off_in;
use super::windows::{bring_window_to_front, cleanup_destroyed_hwnd_os, finalize_destroy_window};
use super::workers::{FileJob, FileResult};

fn format_shell_dialog_error(err: &ShellDialogError) -> String {
    match err {
        ShellDialogError::OleInitFailed => "Failed to initialize Windows file dialog.".to_owned(),
        ShellDialogError::MissingPath => "Could not read the selected file path.".to_owned(),
        ShellDialogError::Com(msg) => msg.clone(),
    }
}

fn format_save_error(err: &SaveError) -> (String, String) {
    let title = file_error_title("Cannot save", &err.path);
    let body = match &err.kind {
        SaveErrorKind::TargetBusy => {
            "This file is already open in another tab. Close that tab before saving over it."
                .to_owned()
        }
        SaveErrorKind::IsDirectory => "Cannot overwrite a directory.".to_owned(),
        SaveErrorKind::ReadOnly => "This file is read-only.".to_owned(),
        SaveErrorKind::ReplacePartial {
            err,
            temp_path,
            backup_path,
        } => {
            let err_msg = format_os_error(err);
            let temp_disp = clean_display_path(temp_path);
            if let Some(bak) = backup_path {
                let bak_disp = clean_display_path(bak);
                format!(
                    "{err_msg}\nThe original file was kept as {bak_disp}\nThe new text was saved as {temp_disp}"
                )
            } else {
                format!("{err_msg}\nThe new text was saved as {temp_disp}")
            }
        }
        SaveErrorKind::Io(e) => format_os_error(e),
    };
    (title, body)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AbortReason {
    SaveFailed,
    SaveDialogFailed,
    SavePromptCancelled,
    SaveAsCancelled,
    ShellDialogLaunchFailed,
}

fn abort_pending(app: &mut App, hwnd: WindowHandle, tab_id: Option<TabId>, why: AbortReason) {
    app.ctx.workflow.exiting = false;
    let Some(win) = app.window_mut(hwnd) else {
        return;
    };
    let was_closing = win.is_closing();
    match why {
        AbortReason::SaveFailed
        | AbortReason::SaveDialogFailed
        | AbortReason::SavePromptCancelled => match &mut win.workflow {
            WindowWorkflow::CloseWindow { .. } => win.workflow = WindowWorkflow::Idle,
            WindowWorkflow::SaveAll { then_close, .. } => *then_close = false,
            WindowWorkflow::Idle => {}
        },
        AbortReason::SaveAsCancelled | AbortReason::ShellDialogLaunchFailed => {
            win.workflow = WindowWorkflow::Idle;
        }
    }
    if was_closing {
        for tab in win.tabs.tabs_mut() {
            tab.doc.clear_close_after();
        }
        if let Some(shell) = win.shell_dialog.as_mut() {
            shell.close_after = false;
        }
    } else if let Some(tid) = tab_id {
        if let Some(tab) = win.tabs.tab_by_id_mut(tid) {
            tab.doc.clear_close_after();
        }
        if let Some(shell) = win.shell_dialog.as_mut()
            && shell.tab == Some(tid)
        {
            shell.close_after = false;
        }
    }
}

fn should_bring_to_front_for_exit(app: &App, hwnd: WindowHandle) -> bool {
    !app.window(hwnd).is_some_and(Window::has_native_dialog)
}

fn has_blocker_or_pending_save(win: &Window) -> bool {
    win.has_any_modal()
        || win.ui.has_queued_dialog()
        || win.tabs.tabs().iter().any(|t| t.doc.has_pending_save())
}

fn window_has_pending_step(win: &Window) -> bool {
    if win.has_any_modal() {
        return false;
    }
    if win.ui.has_queued_dialog() {
        return true;
    }
    let any_save = win.tabs.tabs().iter().any(|t| t.doc.has_pending_save());
    win.tabs.tabs().iter().any(|t| {
        matches!(
            t.doc.save_state,
            SaveState::AwaitingLossy { .. } | SaveState::ReadyToClose
        )
    }) || (!matches!(win.workflow, WindowWorkflow::Idle) && !any_save)
}

// --- Workflow Yield Boundary (OS calls run strictly outside APP borrow) ---

enum WorkflowYield {
    Done,
    LaunchShellDialog {
        hwnd: WindowHandle,
        owner_tab: Option<TabId>,
        req: ShellDialogRequest,
    },
    CloseWindow(PendingDestroy),
}

struct WorkflowOutcome {
    cancel_move: Option<WindowHandle>,
    bring_to_front: Option<WindowHandle>,
    yield_op: WorkflowYield,
}

impl WorkflowOutcome {
    fn done(cancel_move: Option<WindowHandle>) -> Self {
        Self {
            cancel_move,
            bring_to_front: None,
            yield_op: WorkflowYield::Done,
        }
    }
}

fn merge_cancel(slot: &mut Option<WindowHandle>, next: Option<WindowHandle>) {
    if next.is_some() {
        *slot = next;
    }
}

fn finish_close_window(pd: PendingDestroy) {
    let _guard = FlushGuard::enter();
    let mut gpu_recovered = false;
    flush_visible_barrier(&mut gpu_recovered);
    finalize_destroy_window(pd, false);
}

fn run_workflow_outcome(outcome: WorkflowOutcome) -> bool {
    // Flush deferred OS move cancellation strictly BEFORE any Shell dialog, foreground switch, or DestroyWindow.
    flush_cancel_move(outcome.cancel_move);
    match outcome.yield_op {
        WorkflowYield::Done => {
            if let Some(h) = outcome.bring_to_front {
                bring_window_to_front(h);
            }
            false
        }
        WorkflowYield::LaunchShellDialog {
            hwnd,
            owner_tab,
            req,
        } => {
            let ok = finish_launch_shell_dialog(hwnd, owner_tab, req);
            if ok {
                if let Some(h) = outcome.bring_to_front {
                    bring_window_to_front(h);
                }
                false
            } else {
                true
            }
        }
        WorkflowYield::CloseWindow(pd) => {
            finish_close_window(pd);
            false
        }
    }
}

fn drive_window_workflow(hwnd: WindowHandle) {
    while !is_shutting_down() {
        let Some(outcome) = shell_mut(|app| step_window_in(app, hwnd)) else {
            break;
        };
        if !run_workflow_outcome(outcome) {
            break;
        }
    }
}

pub(super) fn on_dialog_closed(hwnd: WindowHandle) {
    step_workflow(hwnd);
}

pub(super) fn step_workflow(hwnd: WindowHandle) {
    if is_shutting_down() {
        return;
    }
    drive_window_workflow(hwnd);
    step_exit();
}

pub(super) fn step_exit() {
    if is_shutting_down() {
        return;
    }
    loop {
        let next = shell_mut(|app| {
            if !app.ctx.workflow.exiting || app.windows.iter().any(has_blocker_or_pending_save) {
                return None;
            }
            let h = app
                .windows
                .iter()
                .find(|w| w.tabs.tabs().iter().any(|t| t.is_dirty()))
                .or_else(|| app.windows.first())
                .map(|w| w.os.hwnd)?;
            if let Some(win) = app.window_mut(h) {
                win.workflow.start_close_window();
            }
            Some((h, step_window_in(app, h)))
        })
        .flatten();
        let Some((h, outcome)) = next else {
            break;
        };
        let brought = outcome.bring_to_front == Some(h);
        if run_workflow_outcome(outcome) {
            drive_window_workflow(h);
        }
        let still_alive = shell_read(|app| {
            app.window(h)
                .map(|_| !brought && should_bring_to_front_for_exit(app, h))
        })
        .flatten();
        match still_alive {
            None => continue,
            Some(need_front) => {
                if need_front {
                    bring_window_to_front(h);
                }
                break;
            }
        }
    }
}

fn check_exit_front(app: &App, hwnd: WindowHandle) -> Option<WindowHandle> {
    (app.ctx.workflow.exiting
        && app.window(hwnd).is_some_and(Window::has_any_modal)
        && should_bring_to_front_for_exit(app, hwnd))
    .then_some(hwnd)
}

fn step_window_in(app: &mut App, hwnd: WindowHandle) -> WorkflowOutcome {
    let mut cancel_move = None;
    let mut bring_to_front = None;
    loop {
        if !app.window(hwnd).is_some_and(window_has_pending_step) {
            break;
        }
        enum Action {
            None,
            Continue,
            CloseTab(TabId),
            SaveTab(TabId),
            CloseWindow,
        }
        let action = {
            let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
                break;
            };
            if win.ui.has_queued_dialog() {
                let now = ctx.now;
                let rm = ctx.prefs.os_metrics.reduce_motion;
                merge_cancel(&mut cancel_move, cancel_tear_off_in(win, ctx));
                prepare_for_modal_or_save_in(win, ctx);
                win.ui.promote_queued_dialog(now, rm);
                win.ui.reset_caret_blink(now);
                win.os.dirty.mark_paint();
                Action::Continue
            } else if let Some((tab_id, display_path)) = win.tabs.tabs().iter().find_map(|tab| {
                if let SaveState::AwaitingLossy { display_path, .. } = &tab.doc.save_state {
                    Some((tab.id, display_path.clone()))
                } else {
                    None
                }
            }) {
                merge_cancel(
                    &mut cancel_move,
                    open_modal_dialog_in(
                        win,
                        ctx,
                        DialogKind::LossyAnsi { display_path },
                        Some(tab_id),
                        false,
                    ),
                );
                Action::Continue
            } else if let Some((idx, tab_id, dirty_name)) =
                win.tabs
                    .tabs_mut()
                    .iter_mut()
                    .enumerate()
                    .find_map(|(idx, tab)| {
                        if matches!(tab.doc.save_state, SaveState::ReadyToClose) {
                            tab.doc.save_state = SaveState::Idle;
                            let dirty_name = tab
                                .is_dirty()
                                .then(|| tab.doc.display_name().to_owned());
                            Some((idx, tab.id, dirty_name))
                        } else {
                            None
                        }
                    })
            {
                if let Some(file_name) = dirty_name {
                    win.activate_tab(ctx, idx);
                    merge_cancel(
                        &mut cancel_move,
                        open_modal_dialog_in(
                            win,
                            ctx,
                            DialogKind::SavePrompt { file_name },
                            Some(tab_id),
                            false,
                        ),
                    );
                    Action::Continue
                } else {
                    Action::CloseTab(tab_id)
                }
            } else {
                let mut activate_idx = None;
                let next = match &mut win.workflow {
                    WindowWorkflow::Idle => Action::None,
                    WindowWorkflow::SaveAll {
                        remaining,
                        then_close,
                    } => {
                        let mut found = None;
                        while let Some(tab_id) = remaining.pop_front() {
                            if let Some(idx) = win.tabs.index_of(tab_id) {
                                let tab = &win.tabs.tabs()[idx];
                                if tab.is_dirty() || tab.doc.lossy_decoded {
                                    activate_idx = Some(idx);
                                    found = Some(tab_id);
                                    break;
                                }
                            }
                        }
                        if let Some(tid) = found {
                            Action::SaveTab(tid)
                        } else if *then_close {
                            win.workflow = WindowWorkflow::CloseWindow {
                                declined: Vec::new(),
                            };
                            Action::Continue
                        } else {
                            win.workflow = WindowWorkflow::Idle;
                            Action::None
                        }
                    }
                    WindowWorkflow::CloseWindow { declined } => {
                        if let Some((idx, tab_id, file_name)) =
                            win.tabs.tabs().iter().enumerate().find_map(|(idx, tab)| {
                                let rev = tab.editor.edit().rev();
                                (tab.is_dirty()
                                    && !declined.iter().any(|&(id, r)| id == tab.id && r == rev))
                                .then(|| (idx, tab.id, tab.doc.display_name().to_owned()))
                            })
                        {
                            win.activate_tab(ctx, idx);
                            merge_cancel(
                                &mut cancel_move,
                                open_modal_dialog_in(
                                    win,
                                    ctx,
                                    DialogKind::SavePrompt { file_name },
                                    Some(tab_id),
                                    false,
                                ),
                            );
                            Action::Continue
                        } else {
                            Action::CloseWindow
                        }
                    }
                };
                if let Some(idx) = activate_idx {
                    win.activate_tab(ctx, idx);
                }
                next
            }
        };

        match action {
            Action::None => break,
            Action::Continue => {
                if let Some(h) = check_exit_front(app, hwnd) {
                    bring_to_front = Some(h);
                }
            }
            Action::CloseTab(tab_id) => {
                if let Some(pd) = close_tab_clean_in(app, hwnd, tab_id, false) {
                    return WorkflowOutcome {
                        cancel_move,
                        bring_to_front,
                        yield_op: WorkflowYield::CloseWindow(pd),
                    };
                }
            }
            Action::SaveTab(tab_id) => {
                let save_out = request_save_tab_in(app, hwnd, tab_id, false, false);
                merge_cancel(&mut cancel_move, save_out.cancel_move);
                if let Some(h) = check_exit_front(app, hwnd) {
                    bring_to_front = Some(h);
                }
                if !matches!(save_out.yield_op, WorkflowYield::Done) {
                    return WorkflowOutcome {
                        cancel_move,
                        bring_to_front,
                        yield_op: save_out.yield_op,
                    };
                }
            }
            Action::CloseWindow => {
                if let Some(pd) = detach_closed_window(app, hwnd, false, false) {
                    return WorkflowOutcome {
                        cancel_move,
                        bring_to_front,
                        yield_op: WorkflowYield::CloseWindow(pd),
                    };
                }
                break;
            }
        }
    }
    WorkflowOutcome {
        cancel_move,
        bring_to_front,
        yield_op: WorkflowYield::Done,
    }
}

// --- Save Protocol & Shell Dialogs ---

#[must_use]
fn submit_or_queue_save_in(
    app: &mut App,
    hwnd: WindowHandle,
    tab_id: TabId,
    target: SaveTarget,
    close_after: bool,
) -> Option<WindowHandle> {
    let lex = lexical_key(&target.path);
    let scan = scan_busy_targets_for_tab(app, tab_id, &lex);
    let dialog_hwnd = scan.tab_loc.map_or(hwnd, |(h, _)| h);
    if scan.target_busy {
        let (title, body) = format_save_error(&SaveError::new(
            target.path,
            SaveErrorKind::TargetBusy,
        ));
        abort_pending(app, dialog_hwnd, Some(tab_id), AbortReason::SaveFailed);
        return app.window_ctx_mut(dialog_hwnd).and_then(|(win, ctx)| {
            open_modal_dialog_in(win, ctx, DialogKind::Error { title, body }, Some(tab_id), false)
        });
    }

    let (owner_hwnd, idx) = scan.tab_loc?;
    let (win, ctx) = app.window_ctx_mut(owner_hwnd)?;
    let is_active = idx == win.tabs.active_index();
    let tab = win.tabs.get_mut(idx)?;
    let mut ime_finalized = false;
    let worker_failed = match &mut tab.doc.save_state {
        SaveState::Idle | SaveState::ReadyToClose => {
            if tab.editor.edit().is_composing() {
                tab.editor.ime_finalize_sync();
                ime_finalized = true;
            }
            let (version, rope) = tab.editor.begin_save();
            if let Some(job_id) = ctx.workers.file.submit(FileJob::Save {
                path: target.path.clone(),
                rope,
                encoding: target.encoding,
                line_ending: target.line_ending,
                allow_lossy: target.allow_lossy,
                force_lossy_prompt: target.force_lossy_prompt,
                excluded_keys: scan.keys,
                excluded_paths: scan.paths,
            }) {
                tab.doc.save_state = SaveState::InFlight {
                    id: job_id,
                    version,
                    target,
                    resave: false,
                    close_after,
                };
                false
            } else {
                true
            }
        }
        SaveState::InFlight {
            resave,
            close_after: existing_close,
            ..
        } => {
            *resave = true;
            *existing_close |= close_after;
            false
        }
        SaveState::AwaitingLossy {
            close_after: existing_close,
            ..
        } => {
            *existing_close |= close_after;
            false
        }
    };
    if ime_finalized {
        win.os.dirty.mark_paint();
        if is_active {
            ctx.push_ime(owner_hwnd, ImeAction::Complete);
        }
    }
    if worker_failed {
        abort_pending(app, owner_hwnd, Some(tab_id), AbortReason::SaveFailed);
        return app.window_ctx_mut(owner_hwnd).and_then(|(win, ctx)| {
            open_modal_dialog_in(
                win,
                ctx,
                DialogKind::Error {
                    title: "Cannot save file".to_owned(),
                    body: "Background file worker stopped unexpectedly.".to_owned(),
                },
                Some(tab_id),
                false,
            )
        });
    }
    None
}

const FILE_FILTERS: [FileFilter; 2] = [
    FileFilter {
        name: "Text documents (*.txt)",
        spec: "*.txt",
    },
    FileFilter {
        name: "All files",
        spec: "*.*",
    },
];

const SAVE_ENCODINGS: [Encoding; 5] = [
    Encoding::Ansi,
    Encoding::Utf16Le,
    Encoding::Utf16Be,
    Encoding::Utf8,
    Encoding::Utf8Bom,
];

const SAVE_ENCODING_LABELS: [&str; 5] = [
    encoding_label(SAVE_ENCODINGS[0]),
    encoding_label(SAVE_ENCODINGS[1]),
    encoding_label(SAVE_ENCODINGS[2]),
    encoding_label(SAVE_ENCODINGS[3]),
    encoding_label(SAVE_ENCODINGS[4]),
];

fn prepare_shell_dialog_in(
    app: &mut App,
    hwnd: WindowHandle,
    owner_tab: Option<TabId>,
    close_after: bool,
    initial_dir: Option<PathBuf>,
    default_filter_index: u32,
    kind: ShellDialogKind,
) -> WorkflowOutcome {
    let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
        return WorkflowOutcome::done(None);
    };
    let cancel_move = cancel_tear_off_in(win, ctx);
    if win.has_native_dialog() {
        return WorkflowOutcome::done(cancel_move);
    }
    win.ui.clear_closing_dialog();
    prepare_for_modal_or_save_in(win, ctx);
    let id = ctx.alloc_shell_job_id();
    win.shell_dialog = Some(ShellPending {
        job_id: id,
        tab: owner_tab,
        close_after,
    });
    win.os.dirty.mark_paint();
    WorkflowOutcome {
        cancel_move,
        bring_to_front: None,
        yield_op: WorkflowYield::LaunchShellDialog {
            hwnd,
            owner_tab,
            req: ShellDialogRequest {
                id: id.get(),
                initial_dir: initial_dir.map(|d| clean_display_path(&d)),
                fallback_dir: std::env::current_dir().ok().map(|d| clean_display_path(&d)),
                filters: &FILE_FILTERS,
                default_filter_index,
                kind,
            },
        },
    }
}

fn prepare_save_dialog_in(
    app: &mut App,
    hwnd: WindowHandle,
    tab_id: TabId,
    close_after: bool,
) -> WorkflowOutcome {
    let Some(win) = app.window(hwnd) else {
        return WorkflowOutcome::done(None);
    };
    let Some(doc) = win.tabs.tab_by_id(tab_id).map(|t| &t.doc) else {
        return WorkflowOutcome::done(None);
    };
    let initial_dir = doc.initial_dir();
    let default_name = doc.save_default_name();
    let selected = SAVE_ENCODINGS
        .iter()
        .position(|&e| e == doc.encoding)
        .unwrap_or(3);
    let is_txt = Path::new(&default_name)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("txt"));
    prepare_shell_dialog_in(
        app,
        hwnd,
        Some(tab_id),
        close_after,
        initial_dir,
        if is_txt { 1 } else { 2 },
        ShellDialogKind::Save {
            title: "Save as",
            default_name,
            default_ext: is_txt.then_some("txt"),
            combo: DialogCombo {
                label: "Encoding:",
                items: &SAVE_ENCODING_LABELS,
                selected,
            },
        },
    )
}

fn finish_launch_shell_dialog(
    hwnd: WindowHandle,
    owner_tab: Option<TabId>,
    req: ShellDialogRequest,
) -> bool {
    // Flush visible state & disable owner WindowHandle outside APP borrow before spawning STA Shell dialog.
    let _guard = FlushGuard::enter();
    let mut gpu_recovered = false;
    flush_visible_barrier(&mut gpu_recovered);
    hwnd.restore_if_iconic_and_disable();
    let ok = shell_mut(|app| {
        let ok = app
            .ctx
            .workers
            .shell_dialogs
            .as_mut()
            .is_some_and(|sd| sd.request(hwnd, req));
        if !ok {
            if let Some(win) = app.window_mut(hwnd) {
                win.shell_dialog = None;
                win.os.dirty.mark_paint();
            }
            abort_pending(app, hwnd, owner_tab, AbortReason::ShellDialogLaunchFailed);
        }
        ok
    })
    .unwrap_or(false);
    if !ok {
        hwnd.set_enabled(true);
        hwnd.set_foreground();
    }
    refresh_now();
    ok
}

pub(super) fn request_open_dialog(hwnd: WindowHandle) {
    let Some(outcome) = shell_mut(|app| {
        let win = app.window(hwnd)?;
        if win.is_modal_interactive() {
            return None;
        }
        let dir = win.active_tab().doc.initial_dir();
        Some(prepare_shell_dialog_in(
            app,
            hwnd,
            None,
            false,
            dir,
            1,
            ShellDialogKind::Open,
        ))
    })
    .flatten() else {
        return;
    };
    if run_workflow_outcome(outcome) {
        step_workflow(hwnd);
    }
}

pub(super) fn request_save(hwnd: WindowHandle, save_as: bool) {
    let Some(outcome) = shell_mut(|app| {
        let tab_id = app.window(hwnd)?.active_tab().id;
        Some(request_save_tab_in(app, hwnd, tab_id, save_as, false))
    })
    .flatten() else {
        return;
    };
    if run_workflow_outcome(outcome) {
        step_workflow(hwnd);
    }
}

fn request_save_tab_in(
    app: &mut App,
    hwnd: WindowHandle,
    tab_id: TabId,
    save_as: bool,
    close_after: bool,
) -> WorkflowOutcome {
    enum SaveAction {
        None,
        LaunchSaveAs,
        Submit(SaveTarget),
    }

    let action = {
        let Some(win) = app.window_mut(hwnd) else {
            return WorkflowOutcome::done(None);
        };
        let Some(idx) = win.tabs.index_of(tab_id) else {
            return WorkflowOutcome::done(None);
        };
        if win.is_modal_interactive() {
            return WorkflowOutcome::done(None);
        }
        let tab = &mut win.tabs.tabs_mut()[idx];
        match &mut tab.doc.save_state {
            SaveState::AwaitingLossy {
                close_after: existing_close,
                ..
            } => {
                *existing_close |= close_after;
                SaveAction::None
            }
            SaveState::InFlight {
                resave,
                close_after: existing_close,
                ..
            } => {
                if !save_as {
                    *resave = true;
                    *existing_close |= close_after;
                }
                SaveAction::None
            }
            SaveState::Idle | SaveState::ReadyToClose => {
                if save_as {
                    SaveAction::LaunchSaveAs
                } else if let Some(path) = tab.doc.file_path().map(Path::to_path_buf) {
                    if !tab.is_dirty() && !tab.doc.lossy_decoded {
                        if close_after {
                            tab.doc.save_state = SaveState::ReadyToClose;
                        }
                        SaveAction::None
                    } else {
                        let force_lossy =
                            tab.doc.lossy_decoded && tab.doc.encoding == Encoding::Ansi;
                        SaveAction::Submit(SaveTarget {
                            path,
                            encoding: tab.doc.encoding,
                            line_ending: tab.doc.line_ending,
                            allow_lossy: false,
                            force_lossy_prompt: force_lossy,
                        })
                    }
                } else {
                    SaveAction::LaunchSaveAs
                }
            }
        }
    };

    match action {
        SaveAction::None => WorkflowOutcome::done(None),
        SaveAction::LaunchSaveAs => prepare_save_dialog_in(app, hwnd, tab_id, close_after),
        SaveAction::Submit(target) => {
            // Explicit UI/tear-off prep belongs at user-initiated save only (never on background Resave).
            let mut cancel_move = app.window_ctx_mut(hwnd).and_then(|(win, ctx)| {
                let c = cancel_tear_off_in(win, ctx);
                prepare_for_modal_or_save_in(win, ctx);
                c
            });
            merge_cancel(
                &mut cancel_move,
                submit_or_queue_save_in(app, hwnd, tab_id, target, close_after),
            );
            WorkflowOutcome::done(cancel_move)
        }
    }
}

// --- Save All, Close Tab, Close Window, Exit, & EndSession ---

pub(super) fn request_save_all(hwnd: WindowHandle) {
    let outcome = shell_mut(|app| {
        let win = app.window_mut(hwnd)?;
        if win.is_modal_interactive() || win.is_closing() {
            return None;
        }
        let remaining: VecDeque<TabId> = win
            .tabs
            .tabs()
            .iter()
            .filter(|t| t.is_dirty() || t.doc.lossy_decoded)
            .map(|t| t.id)
            .collect();
        if remaining.is_empty() {
            return None;
        }
        win.workflow = WindowWorkflow::SaveAll {
            remaining,
            then_close: false,
        };
        Some(step_window_in(app, hwnd))
    })
    .flatten();
    if let Some(outcome) = outcome {
        if run_workflow_outcome(outcome) {
            drive_window_workflow(hwnd);
        }
        step_exit();
    }
}

pub(super) fn request_close_active_tab(hwnd: WindowHandle) {
    let outcome = shell_mut(|app| {
        let win = app.window(hwnd)?;
        let idx = win.tabs.active_index();
        let in_freeze_zone = win.ui.hovered().is_some_and(ControlId::is_in_freeze_zone);
        Some(request_close_tab_in(app, hwnd, idx, in_freeze_zone))
    })
    .flatten();
    if let Some((outcome, step_after)) = outcome {
        if run_workflow_outcome(outcome) {
            drive_window_workflow(hwnd);
        }
        if step_after {
            step_exit();
        }
    }
}

pub(super) fn request_close_tab(hwnd: WindowHandle, idx: usize, pointer_in_freeze_zone: bool) {
    if let Some((outcome, step_after)) =
        shell_mut(|app| request_close_tab_in(app, hwnd, idx, pointer_in_freeze_zone))
    {
        if run_workflow_outcome(outcome) {
            drive_window_workflow(hwnd);
        }
        if step_after {
            step_exit();
        }
    }
}

fn request_close_tab_in(
    app: &mut App,
    hwnd: WindowHandle,
    idx: usize,
    pointer_in_freeze_zone: bool,
) -> (WorkflowOutcome, bool) {
    let clean_tab = {
        let Some((win, ctx)) = app.window_ctx_mut(hwnd) else {
            return (WorkflowOutcome::done(None), false);
        };
        if win.is_modal_interactive() || win.is_closing() {
            return (WorkflowOutcome::done(None), false);
        }
        let Some(tab) = win.tabs.get_mut(idx) else {
            return (WorkflowOutcome::done(None), false);
        };
        // Defer closing if save is in-flight or awaiting Lossy ANSI.
        if tab.doc.mark_close_when_saved() {
            return (WorkflowOutcome::done(None), false);
        }
        let tab_id = tab.id;
        if tab.is_dirty() {
            let file_name = tab.doc.display_name().to_owned();
            win.activate_tab(ctx, idx);
            let cancel_move = open_modal_dialog_in(
                win,
                ctx,
                DialogKind::SavePrompt { file_name },
                Some(tab_id),
                false,
            );
            return (WorkflowOutcome::done(cancel_move), false);
        }
        tab_id
    };

    if let Some(pd) = close_tab_clean_in(app, hwnd, clean_tab, pointer_in_freeze_zone) {
        (
            WorkflowOutcome {
                cancel_move: None,
                bring_to_front: None,
                yield_op: WorkflowYield::CloseWindow(pd),
            },
            true,
        )
    } else {
        (step_window_in(app, hwnd), true)
    }
}

fn close_tab_clean_in(
    app: &mut App,
    hwnd: WindowHandle,
    tab_id: TabId,
    pointer_in_freeze_zone: bool,
) -> Option<PendingDestroy> {
    let is_last = {
        let (win, ctx) = app.window_ctx_mut(hwnd)?;
        let idx = win.tabs.index_of(tab_id)?;
        if win.tabs.len() <= 1 {
            true
        } else {
            let rm = ctx.prefs.os_metrics.reduce_motion;
            let now = ctx.now;

            win.reset_interaction(ctx, ResetScope::TabSwitch);
            let ime = win.ui.dismiss_dialog_for_tab(tab_id, now, rm);
            if !matches!(ime, ImeAction::None) {
                ctx.push_ime(hwnd, ime);
            }
            win.workflow.forget_tab(tab_id);

            let (_removed, was_active) = win.remove_tab(idx, true, pointer_in_freeze_zone, ctx);
            if was_active {
                reconcile_active_tab_change(win, ctx);
            } else {
                win.os.dirty.mark_paint();
            }
            false
        }
    };
    is_last
        .then(|| detach_closed_window(app, hwnd, false, false))
        .flatten()
}

pub(super) fn request_close_window(hwnd: WindowHandle) {
    let outcome = shell_mut(|app| {
        let win = app.window_mut(hwnd)?;
        // Ignore close while modal or native dialog is open.
        if win.has_any_modal() {
            return None;
        }
        win.workflow.start_close_window();
        Some(step_window_in(app, hwnd))
    })
    .flatten();
    if let Some(outcome) = outcome {
        if run_workflow_outcome(outcome) {
            drive_window_workflow(hwnd);
        }
        step_exit();
    }
}

pub(super) fn request_exit_app() {
    let blocker = shell_mut(|app| {
        app.ctx.workflow.exiting = true;
        app.windows
            .iter()
            .find(|w| w.has_any_modal())
            .map(|w| (w.os.hwnd, should_bring_to_front_for_exit(app, w.os.hwnd)))
    })
    .flatten();
    if let Some((h, bring)) = blocker {
        if bring {
            bring_window_to_front(h);
        }
    } else {
        step_exit();
    }
}

pub(super) fn run_end_session() {
    let Some(_teardown) = try_enter_teardown() else {
        return;
    };
    let already_done = is_shutting_down()
        && shell_read(|app| app.windows.is_empty() && app.ctx.deferred_destroys.is_empty())
            .unwrap_or(true);
    if already_done {
        return;
    }
    mark_shutting_down();
    shell_mut(|app| {
        app.ctx.workflow.exiting = false;
    });
    instance::clear_handoff_title();
    // Close STA Shell dialogs strictly outside APP borrow while owner HWNDs are still alive.
    close_shell_dialogs_now();
    refresh_now();
    let destroyed: Vec<(WindowHandle, bool)> = shell_mut(|app| {
        if app.any_in_flight_save() {
            app.ctx.workers.file.drain_and_stop(5000);
        }
        let hwnds: Vec<WindowHandle> = app.windows.iter().map(|w| w.os.hwnd).collect();
        let mut pending: Vec<PendingDestroy> = hwnds
            .into_iter()
            .filter_map(|h| detach_closed_window(app, h, true, false))
            .collect();
        app.ctx.captured_hwnd = None;
        pending.extend(std::mem::take(&mut app.ctx.deferred_destroys));
        let mut had_surfaces = false;
        for pd in &mut pending {
            if pd.has_surfaces() {
                pd.drop_surfaces();
                had_surfaces = true;
            }
        }
        if had_surfaces {
            let _ = app.ctx.res.gpu.commit();
        }
        pending
            .into_iter()
            .map(|pd| (pd.hwnd, pd.had_shutdown_block))
            .collect()
    })
    .unwrap_or_default();
    for (hwnd, had_shutdown_block) in destroyed {
        cleanup_destroyed_hwnd_os(hwnd, had_shutdown_block);
        hwnd.destroy();
    }
    trigger_process_quit();
}

// --- Dialog Results ---

pub(super) fn handle_dialog_result(
    hwnd: WindowHandle,
    result: DialogResult,
    owner_tab: Option<TabId>,
) {
    if let Some(outcome) = shell_mut(|app| handle_dialog_result_in(app, hwnd, result, owner_tab))
        && run_workflow_outcome(outcome)
    {
        drive_window_workflow(hwnd);
    }
    step_exit();
}

fn handle_dialog_result_in(
    app: &mut App,
    hwnd: WindowHandle,
    result: DialogResult,
    owner_tab: Option<TabId>,
) -> WorkflowOutcome {
    let mut cancel_move = None;
    match result {
        DialogResult::SavePromptSave => {
            if let Some((tab_id, close_after)) = app.window(hwnd).map(|win| {
                let tab_id = owner_tab.unwrap_or_else(|| win.active_tab().id);
                let close_after = !matches!(win.workflow, WindowWorkflow::CloseWindow { .. });
                (tab_id, close_after)
            }) {
                let out = request_save_tab_in(app, hwnd, tab_id, false, close_after);
                merge_cancel(&mut cancel_move, out.cancel_move);
                if !matches!(out.yield_op, WorkflowYield::Done) {
                    return WorkflowOutcome {
                        cancel_move,
                        bring_to_front: out.bring_to_front.or_else(|| check_exit_front(app, hwnd)),
                        yield_op: out.yield_op,
                    };
                }
            }
        }
        DialogResult::SavePromptDontSave => {
            let close_tab = app.window_mut(hwnd).and_then(|win| {
                let tab_id = owner_tab.unwrap_or_else(|| win.active_tab().id);
                if let WindowWorkflow::CloseWindow { declined } = &mut win.workflow {
                    if let Some(rev) = win
                        .tabs
                        .tab_by_id(tab_id)
                        .map(|t| t.editor.edit().rev())
                    {
                        if let Some((_, r)) = declined.iter_mut().find(|(id, _)| *id == tab_id) {
                            *r = rev;
                        } else {
                            declined.push((tab_id, rev));
                        }
                    }
                    None
                } else {
                    Some(tab_id)
                }
            });
            if let Some(tab_id) = close_tab
                && let Some(pd) = close_tab_clean_in(app, hwnd, tab_id, false)
            {
                return WorkflowOutcome {
                    cancel_move,
                    bring_to_front: None,
                    yield_op: WorkflowYield::CloseWindow(pd),
                };
            }
        }
        DialogResult::SavePromptCancel => {
            abort_pending(app, hwnd, owner_tab, AbortReason::SavePromptCancelled);
        }
        DialogResult::LossyAnsiOk => {
            let target = app.window_mut(hwnd).and_then(|win| {
                let tab_id = owner_tab.unwrap_or_else(|| win.active_tab().id);
                let tab = win.tabs.tab_by_id_mut(tab_id)?;
                match std::mem::replace(&mut tab.doc.save_state, SaveState::Idle) {
                    SaveState::AwaitingLossy {
                        target,
                        close_after,
                        ..
                    } => Some((tab_id, target, close_after)),
                    other => {
                        tab.doc.save_state = other;
                        None
                    }
                }
            });
            if let Some((tab_id, mut t, close_after)) = target {
                t.allow_lossy = true;
                t.force_lossy_prompt = false;
                merge_cancel(
                    &mut cancel_move,
                    submit_or_queue_save_in(app, hwnd, tab_id, t, close_after),
                );
            }
        }
        DialogResult::LossyAnsiCancel => {
            let info = app.window_mut(hwnd).and_then(|win| {
                let id = owner_tab.unwrap_or_else(|| win.active_tab().id);
                let tab = win.tabs.tab_by_id_mut(id)?;
                match std::mem::replace(&mut tab.doc.save_state, SaveState::Idle) {
                    SaveState::AwaitingLossy { close_after, .. } => Some((id, close_after)),
                    other => {
                        tab.doc.save_state = other;
                        None
                    }
                }
            });
            if let Some((id, close_after)) = info {
                let out = prepare_save_dialog_in(app, hwnd, id, close_after);
                merge_cancel(&mut cancel_move, out.cancel_move);
                return WorkflowOutcome {
                    cancel_move,
                    bring_to_front: out.bring_to_front.or_else(|| check_exit_front(app, hwnd)),
                    yield_op: out.yield_op,
                };
            }
        }
        DialogResult::ErrorOk | DialogResult::GoToCancel | DialogResult::GoToLine(_) => {}
    }
    let mut next = step_window_in(app, hwnd);
    if next.cancel_move.is_none() {
        next.cancel_move = cancel_move;
    }
    next
}

// --- Async File & Shell Dialog Results ---

pub(super) fn handle_file_ready() {
    let Some((results, disconnected)) = begin_turn(|app| app.ctx.workers.file.drain_results())
    else {
        return;
    };
    let shutting_down = is_shutting_down();
    let mut touched_hwnds: Vec<WindowHandle> = Vec::new();
    let mut push_touched = |h: WindowHandle| {
        if !touched_hwnds.contains(&h) {
            touched_hwnds.push(h);
        }
    };

    for res in results {
        match res {
            FileResult::Open { id, result } => handle_open_result(id, result),
            FileResult::Save { id, result } => {
                let (touched, cancel_move) = shell_mut(|app| {
                    let Some((owner_hwnd, idx, tab_id)) = app.find_in_flight_save(id) else {
                        return (None, None);
                    };
                    let Some(win) = app.window_mut(owner_hwnd) else {
                        return (None, None);
                    };
                    let (ver_snap, target, resave, close_after) = match std::mem::replace(
                        &mut win.tabs.tabs_mut()[idx].doc.save_state,
                        SaveState::Idle,
                    ) {
                        SaveState::InFlight {
                            id: in_id,
                            version,
                            target,
                            resave,
                            close_after,
                        } if in_id == id => (version, target, resave, close_after),
                        other => {
                            win.tabs.tabs_mut()[idx].doc.save_state = other;
                            return (None, None);
                        }
                    };

                    let cancel_move = match result {
                        Ok(SaveOutcome::Saved {
                            resolved_path,
                            canonical_key,
                            encoding,
                            line_ending,
                        }) => {
                            let resave_path = resave.then(|| resolved_path.clone());
                            let is_active = idx == win.tabs.active_index();
                            let tab = &mut win.tabs.tabs_mut()[idx];
                            tab.doc.mark_saved(
                                ver_snap,
                                resolved_path,
                                canonical_key,
                                encoding,
                                line_ending,
                            );
                            tab.editor.break_coalescing();
                            let need_resave = resave && (tab.is_dirty() || tab.doc.lossy_decoded);
                            if !need_resave && close_after {
                                tab.doc.save_state = SaveState::ReadyToClose;
                            }
                            if is_active {
                                win.sync_window_title();
                            }
                            win.os.dirty.mark_paint();

                            if need_resave {
                                resave_path.and_then(|path| {
                                    submit_or_queue_save_in(
                                        app,
                                        owner_hwnd,
                                        tab_id,
                                        SaveTarget {
                                            path,
                                            encoding,
                                            line_ending,
                                            allow_lossy: false,
                                            force_lossy_prompt: false,
                                        },
                                        close_after,
                                    )
                                })
                            } else {
                                None
                            }
                        }
                        Ok(SaveOutcome::NeedsLossyConfirm {
                            display_path,
                            canonical_key,
                        }) => {
                            win.tabs.tabs_mut()[idx].doc.save_state = SaveState::AwaitingLossy {
                                target,
                                canonical_key,
                                display_path,
                                close_after,
                            };
                            None
                        }
                        Err(err) => {
                            abort_pending(app, owner_hwnd, Some(tab_id), AbortReason::SaveFailed);
                            let (title, body) = format_save_error(&err);
                            app.window_ctx_mut(owner_hwnd).and_then(|(win, ctx)| {
                                open_modal_dialog_in(
                                    win,
                                    ctx,
                                    DialogKind::Error { title, body },
                                    Some(tab_id),
                                    false,
                                )
                            })
                        }
                    };
                    (Some(owner_hwnd), cancel_move)
                })
                .unwrap_or((None, None));
                flush_cancel_move(cancel_move);
                if let Some(h) = touched {
                    push_touched(h);
                }
            }
        }
    }

    if disconnected {
        let (affected_hwnds, cancel_move) = shell_mut(|app| {
            app.ctx.workflow.pending_opens.clear();
            let mut affected_saves = Vec::new();
            for win in &mut app.windows {
                let hwnd = win.os.hwnd;
                for tab in win.tabs.tabs_mut() {
                    if matches!(tab.doc.save_state, SaveState::InFlight { .. }) {
                        tab.doc.save_state = SaveState::Idle;
                        affected_saves.push((hwnd, tab.id));
                        win.os.dirty.mark_paint();
                    }
                }
            }
            let mut hwnds = Vec::new();
            for (hwnd, tab_id) in affected_saves {
                abort_pending(app, hwnd, Some(tab_id), AbortReason::SaveFailed);
                hwnds.push(hwnd);
            }
            let cancel_move = if !shutting_down
                && let Some(h) = app.windows.first().map(|w| w.os.hwnd)
                && let Some((win, ctx)) = app.window_ctx_mut(h)
            {
                open_modal_dialog_in(
                    win,
                    ctx,
                    DialogKind::Error {
                        title: "Memo".to_owned(),
                        body: "Background file worker stopped unexpectedly.".to_owned(),
                    },
                    None,
                    false,
                )
            } else {
                None
            };
            (hwnds, cancel_move)
        })
        .unwrap_or_default();
        flush_cancel_move(cancel_move);
        for h in affected_hwnds {
            push_touched(h);
        }
    }

    for hwnd in touched_hwnds {
        step_workflow(hwnd);
    }
    step_exit();
    flush_turn(false, false);
}

pub(super) fn handle_shell_dialog_ready() {
    let drained = begin_turn(|app| {
        app.ctx
            .workers
            .shell_dialogs
            .as_ref()
            .map_or_else(Vec::new, ShellDialogHost::drain_results)
    })
    .unwrap_or_default();

    for res in drained {
        let matched = shell_mut(|app| {
            app.windows.iter_mut().find_map(|win| {
                let sp = win.shell_dialog.filter(|s| s.job_id.get() == res.id)?;
                win.shell_dialog = None;
                Some((win.os.hwnd, sp.tab, sp.close_after))
            })
        })
        .flatten();
        let Some((hwnd, shell_tab, close_after)) = matched else {
            continue;
        };

        // Re-enable owner WindowHandle and restore foreground outside APP borrow.
        hwnd.set_enabled(true);
        hwnd.set_foreground();
        reseed_pointer();

        match res.outcome {
            ShellDialogOutcome::Open(result) => match result {
                Ok(paths) => {
                    if !paths.is_empty() {
                        open_paths(Some(hwnd), paths, false);
                    }
                }
                Err(err) => {
                    open_modal_dialog(
                        hwnd,
                        DialogKind::Error {
                            title: "Cannot open file".to_owned(),
                            body: format_shell_dialog_error(&err),
                        },
                        None,
                        false,
                    );
                }
            },
            ShellDialogOutcome::Save(result) => {
                let cancel_move = shell_mut(|app| {
                    let tab_id = shell_tab
                        .or_else(|| app.window(hwnd).map(|w| w.active_tab().id));
                    match result {
                        Ok(Some((path, enc_idx))) => {
                            let encoding = SAVE_ENCODINGS
                                .get(enc_idx)
                                .copied()
                                .unwrap_or(Encoding::Utf8);
                            let tid = tab_id?;
                            let (line_ending, force_lossy) = app
                                .find_tab(tid)
                                .and_then(|(h, i)| app.window(h).and_then(|w| w.tabs.get(i)))
                                .map_or((LineEnding::CrLf, false), |t| {
                                    (
                                        t.doc.line_ending,
                                        t.doc.lossy_decoded && encoding == Encoding::Ansi,
                                    )
                                });
                            submit_or_queue_save_in(
                                app,
                                hwnd,
                                tid,
                                SaveTarget {
                                    path,
                                    encoding,
                                    line_ending,
                                    allow_lossy: false,
                                    force_lossy_prompt: force_lossy,
                                },
                                close_after,
                            )
                        }
                        Ok(None) => {
                            // Save As Cancel aborts Save All, Close Window, and Exit App.
                            abort_pending(app, hwnd, tab_id, AbortReason::SaveAsCancelled);
                            None
                        }
                        Err(err) => {
                            abort_pending(app, hwnd, tab_id, AbortReason::SaveDialogFailed);
                            app.window_ctx_mut(hwnd).and_then(|(win, ctx)| {
                                open_modal_dialog_in(
                                    win,
                                    ctx,
                                    DialogKind::Error {
                                        title: "Cannot save file".to_owned(),
                                        body: format_shell_dialog_error(&err),
                                    },
                                    tab_id,
                                    false,
                                )
                            })
                        }
                    }
                })
                .flatten();
                flush_cancel_move(cancel_move);
            }
        }
        step_workflow(hwnd);
    }
    flush_turn(false, true);
}
