use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::io::{LoadError, LoadErrorKind, LoadedFile, lexical_key};
use crate::platform::core::WindowHandle;
use crate::platform::fs::format_os_error;
use crate::platform::instance;
use crate::ui::dialog::DialogKind;
use crate::ui::editor::Editor;
use crate::ui::window_ui::ResetScope;

use super::model::{PendingOpen, SaveState, Tab, TabId, WindowCreateSpec};
use super::presenter::flush_turn;
use super::runtime::{
    FlushGuard, begin_turn, shell_mut, shell_read, stamp_turn_now, trigger_process_quit,
};
use super::state::{
    App, AppCtx, Window, cancel_find_jobs, reconcile_active_tab_change, should_quit_when_empty,
};
use super::tear_off::cancel_tear_off_in;
use super::windows::{bring_window_to_front, spawn_window};
use super::workers::{FileJob, JobId};

pub(super) fn file_error_title(prefix: &str, path: &Path) -> String {
    match path.file_name().map(|n| n.to_string_lossy()) {
        Some(name) if !name.is_empty() => format!("{prefix} {name}"),
        _ => format!("{prefix} file"),
    }
}

fn format_load_error(err: &LoadError) -> (String, String) {
    let title = file_error_title("Cannot open", &err.path);
    let body = match &err.kind {
        LoadErrorKind::NotDiskFile => "Cannot open special devices or pipes.".to_owned(),
        LoadErrorKind::TooLarge { bytes } => format!(
            "This file is too large to open ({} MB).",
            bytes.div_ceil(1024 * 1024)
        ),
        LoadErrorKind::Undecodable => "Memo can't decode the text in this file.".to_owned(),
        LoadErrorKind::Cancelled => "Cancelled.".to_owned(),
        LoadErrorKind::Io(e) => format_os_error(e),
    };
    (title, body)
}

// --- Unified Path Claim & Busy-Target Scan ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClaimKind {
    PendingOpen,
    OpenTab,
    InFlightSave,
    AwaitingLossy,
}

struct PathClaim<'a> {
    hwnd: WindowHandle,
    tab_id: Option<TabId>,
    kind: ClaimKind,
    canonical_key: Option<&'a [u16]>,
    lexical_key: Option<Cow<'a, [u16]>>,
    exclude_path: Option<&'a Path>,
}

impl PathClaim<'_> {
    fn matches_key(&self, key: &[u16]) -> bool {
        self.canonical_key == Some(key) || self.lexical_key.as_deref() == Some(key)
    }
}

fn non_empty_slice(k: &[u16]) -> Option<&[u16]> {
    (!k.is_empty()).then_some(k)
}

fn non_empty_owned(k: Vec<u16>) -> Option<Cow<'static, [u16]>> {
    (!k.is_empty()).then_some(Cow::Owned(k))
}

fn path_claims(app: &App) -> Vec<PathClaim<'_>> {
    let mut claims = Vec::new();
    for p in &app.ctx.workflow.pending_opens {
        claims.push(PathClaim {
            hwnd: p.target_hwnd,
            tab_id: None,
            kind: ClaimKind::PendingOpen,
            canonical_key: None,
            lexical_key: non_empty_slice(&p.lexical_key).map(Cow::Borrowed),
            exclude_path: Some(p.path.as_path()),
        });
    }
    for win in &app.windows {
        for tab in win.tabs.tabs() {
            if tab.doc.canonical_key().is_some() || tab.doc.file_path().is_some() {
                let canonical_key = tab.doc.canonical_key().and_then(non_empty_slice);
                claims.push(PathClaim {
                    hwnd: win.os.hwnd,
                    tab_id: Some(tab.id),
                    kind: ClaimKind::OpenTab,
                    canonical_key,
                    lexical_key: if canonical_key.is_some() {
                        None
                    } else {
                        tab.doc
                            .file_path()
                            .and_then(|p| non_empty_owned(lexical_key(p)))
                    },
                    exclude_path: None,
                });
            }
            match &tab.doc.save_state {
                SaveState::Idle | SaveState::ReadyToClose => {}
                SaveState::InFlight { target, .. } => {
                    claims.push(PathClaim {
                        hwnd: win.os.hwnd,
                        tab_id: Some(tab.id),
                        kind: ClaimKind::InFlightSave,
                        canonical_key: None,
                        lexical_key: non_empty_owned(lexical_key(&target.path)),
                        exclude_path: Some(target.path.as_path()),
                    });
                }
                SaveState::AwaitingLossy {
                    target,
                    canonical_key,
                    ..
                } => {
                    claims.push(PathClaim {
                        hwnd: win.os.hwnd,
                        tab_id: Some(tab.id),
                        kind: ClaimKind::AwaitingLossy,
                        canonical_key: non_empty_slice(canonical_key),
                        lexical_key: non_empty_owned(lexical_key(&target.path)),
                        exclude_path: None,
                    });
                }
            }
        }
    }
    claims
}

pub(super) struct BusyScan {
    pub tab_loc: Option<(WindowHandle, usize)>,
    pub keys: Vec<Vec<u16>>,
    pub paths: Vec<PathBuf>,
    pub target_busy: bool,
}

pub(super) fn scan_busy_targets_for_tab(
    app: &App,
    saving_tab_id: TabId,
    target_lex: &[u16],
) -> BusyScan {
    let tab_loc = app.find_tab(saving_tab_id);
    let mut key_set: HashSet<Vec<u16>> = HashSet::new();
    let mut path_set: HashSet<PathBuf> = HashSet::new();

    for claim in path_claims(app) {
        if claim.tab_id == Some(saving_tab_id) {
            continue;
        }
        if let Some(k) = claim.canonical_key {
            key_set.insert(k.to_vec());
        }
        if let Some(k) = claim.lexical_key {
            key_set.insert(k.into_owned());
        }
        if let Some(p) = claim.exclude_path {
            path_set.insert(p.to_path_buf());
        }
    }

    let target_busy = !target_lex.is_empty() && key_set.contains(target_lex);
    BusyScan {
        tab_loc,
        keys: key_set.into_iter().collect(),
        paths: path_set.into_iter().collect(),
        target_busy,
    }
}

// --- Modal Dialog & Interaction Preparation ---

pub(super) fn flush_cancel_move(cancel_move: Option<WindowHandle>) {
    if let Some(h) = cancel_move {
        h.cancel_os_move_if_active();
    }
}

pub(super) fn prepare_for_modal_or_save_in(win: &mut Window, ctx: &mut AppCtx) {
    win.reset_interaction(ctx, ResetScope::ModalDialogOpen);
    cancel_find_jobs(&ctx.workers.find, win);
    win.os.dirty.mark_paint();
}

#[must_use]
pub(super) fn open_modal_dialog_in(
    win: &mut Window,
    ctx: &mut AppCtx,
    kind: DialogKind,
    owner_tab: Option<TabId>,
    show_focus_ring: bool,
) -> Option<WindowHandle> {
    let will_open_now = !win.has_any_modal() && !win.ui.has_queued_dialog();
    let cancel_move = if will_open_now {
        let cm = cancel_tear_off_in(win, ctx);
        prepare_for_modal_or_save_in(win, ctx);
        cm
    } else {
        None
    };
    win.ui.open_dialog(
        kind,
        owner_tab,
        show_focus_ring,
        win.has_native_dialog(),
        ctx.now,
        ctx.prefs.os_metrics.reduce_motion,
    );
    if will_open_now {
        win.ui.reset_caret_blink(ctx.now);
    }
    win.os.dirty.mark_paint();
    cancel_move
}

pub(super) fn open_modal_dialog(
    hwnd: WindowHandle,
    kind: DialogKind,
    owner_tab: Option<TabId>,
    show_focus_ring: bool,
) {
    let cancel_move = shell_mut(|app| {
        let (win, ctx) = app.window_ctx_mut(hwnd)?;
        open_modal_dialog_in(win, ctx, kind, owner_tab, show_focus_ring)
    })
    .flatten();
    flush_cancel_move(cancel_move);
}

// --- Open, Handoff, Drop, & Two-Stage Dedup ---

pub(super) fn spawn_default_window(anchor: Option<WindowHandle>) -> Option<WindowHandle> {
    let inst = shell_mut(|app| {
        if let Some(a) = anchor
            && app.window(a).is_some()
        {
            app.ctx.workflow.last_active_hwnd = Some(a);
        }
        app.ctx.res.app_instance
    })?;
    let _guard = FlushGuard::enter();
    let mut gpu_recovered = false;
    match spawn_window(inst, WindowCreateSpec::Default, None, false, &mut gpu_recovered) {
        Ok(hwnd) => Some(hwnd),
        Err(_) => {
            if shell_read(should_quit_when_empty) == Some(true) {
                trigger_process_quit();
            }
            None
        }
    }
}

fn pick_target_window(app: &App, preferred: Option<WindowHandle>) -> Option<WindowHandle> {
    let eligible = |h: WindowHandle| app.window(h).is_some_and(|w| !w.is_closing());
    if let Some(p) = preferred
        && eligible(p)
    {
        return Some(p);
    }
    if let Some(la) = app.ctx.workflow.last_active_hwnd
        && eligible(la)
    {
        return Some(la);
    }
    app.windows
        .iter()
        .find(|w| !w.is_closing())
        .map(|w| w.os.hwnd)
}

fn find_open_tab_by_key(claims: &[PathClaim<'_>], key: &[u16]) -> Option<(WindowHandle, TabId)> {
    claims
        .iter()
        .find(|c| c.kind == ClaimKind::OpenTab && c.matches_key(key))
        .and_then(|c| Some((c.hwnd, c.tab_id?)))
}

fn find_in_flight_window_for_key(claims: &[PathClaim<'_>], key: &[u16]) -> Option<WindowHandle> {
    claims
        .iter()
        .find(|c| {
            matches!(
                c.kind,
                ClaimKind::PendingOpen | ClaimKind::InFlightSave | ClaimKind::AwaitingLossy
            ) && c.matches_key(key)
        })
        .map(|c| c.hwnd)
}

#[must_use]
fn insert_loaded_file_in(
    win: &mut Window,
    ctx: &mut AppCtx,
    loaded: LoadedFile,
) -> Option<WindowHandle> {
    let show_sb = ctx.prefs.show_status_bar;
    let word_wrap = ctx.prefs.word_wrap;
    let rm = ctx.prefs.os_metrics.reduce_motion;
    let now = ctx.now;
    let has_modal = win.has_any_modal();
    let area = win.editor_area(show_sb);

    // Replace active blank-untitled unsaving tab in-place if no modal/native dialog.
    if !has_modal && win.active_tab().is_blank_untitled() {
        win.reset_interaction(ctx, ResetScope::TabSwitch);
        win.active_editor_mut().sync_viewport_resize(area);
        win.tabs.active_mut().load_document(loaded);
        reconcile_active_tab_change(win, ctx);
        return None;
    }

    let ed = match Editor::new(&ctx.res.fonts, word_wrap, area) {
        Ok(ed) => ed,
        Err(err) => {
            let title = file_error_title("Cannot open", &loaded.resolved_path);
            return open_modal_dialog_in(
                win,
                ctx,
                DialogKind::Error {
                    title,
                    body: err.to_string(),
                },
                None,
                false,
            );
        }
    };
    let mut tab = Tab::untitled(ctx.alloc_tab_id(), ed);
    tab.load_document(loaded);
    if !has_modal {
        win.reset_interaction(ctx, ResetScope::TabSwitch);
    }
    let idx = win.insert_tab(win.tabs.len(), tab, !has_modal, true, ctx);
    if !has_modal {
        let w_dip = win.width_dip();
        win.tabs.ensure_tab_visible(idx, w_dip, now, rm);
    }
    win.os.dirty.mark_paint();
    if !has_modal {
        reconcile_active_tab_change(win, ctx);
    }
    None
}

#[must_use]
fn attach_pending_opens_in(
    app: &mut App,
    target_hwnd: WindowHandle,
    to_load: Vec<(PathBuf, Vec<u16>)>,
    single_new_only: bool,
) -> Option<WindowHandle> {
    for (path, key) in to_load {
        if let Some(id) = app.ctx.workers.file.submit(FileJob::Open {
            path: path.clone(),
        }) {
            app.ctx.workflow.pending_opens.push(PendingOpen {
                job_id: id,
                target_hwnd,
                path,
                lexical_key: key,
                activate_if_duplicate: single_new_only,
            });
        } else {
            return app.window_ctx_mut(target_hwnd).and_then(|(win, ctx)| {
                open_modal_dialog_in(
                    win,
                    ctx,
                    DialogKind::Error {
                        title: "Cannot open file".to_owned(),
                        body: "Background file worker stopped unexpectedly.".to_owned(),
                    },
                    None,
                    false,
                )
            });
        }
    }
    None
}

pub(crate) fn open_paths(
    preferred: Option<WindowHandle>,
    paths: Vec<PathBuf>,
    foreground_target: bool,
) {
    if paths.is_empty() {
        return;
    }

    enum OpenEffect {
        None,
        BringToFront {
            hwnd: WindowHandle,
            cancel_move: Option<WindowHandle>,
        },
        CancelMove(WindowHandle),
        SpawnAndAttach {
            to_load: Vec<(PathBuf, Vec<u16>)>,
            single_new_only: bool,
        },
    }

    let effect = shell_mut(|app| {
        let mut first_existing: Option<(WindowHandle, TabId)> = None;
        let mut first_in_flight: Option<WindowHandle> = None;
        let mut seen_batch: Vec<Vec<u16>> = Vec::new();
        let mut to_load: Vec<(PathBuf, Vec<u16>)> = Vec::new();
        let claims = path_claims(app);

        for path in paths {
            let key = lexical_key(&path);
            if key.is_empty() || seen_batch.iter().any(|k| k == &key) {
                continue;
            }
            seen_batch.push(key.clone());

            if let Some(found) = find_open_tab_by_key(&claims, &key) {
                if first_existing.is_none() {
                    first_existing = Some(found);
                }
                continue;
            }
            if let Some(in_flight_hwnd) = find_in_flight_window_for_key(&claims, &key) {
                if first_in_flight.is_none() {
                    first_in_flight = Some(in_flight_hwnd);
                }
                continue;
            }
            to_load.push((path, key));
        }
        drop(claims);

        let existing_target = pick_target_window(app, preferred);
        if to_load.is_empty() {
            if let Some((owner_hwnd, tab_id)) = first_existing {
                if let Some((win, ctx)) = app.window_ctx_mut(owner_hwnd)
                    && !win.has_any_modal()
                    && let Some(idx) = win.tabs.index_of(tab_id)
                {
                    win.activate_tab(ctx, idx);
                }
                return OpenEffect::BringToFront {
                    hwnd: owner_hwnd,
                    cancel_move: None,
                };
            }
            if foreground_target
                && let Some(h) = first_in_flight
                    .filter(|&h| app.window(h).is_some())
                    .or(existing_target)
            {
                return OpenEffect::BringToFront {
                    hwnd: h,
                    cancel_move: None,
                };
            }
            return OpenEffect::None;
        }

        let single_new_only = to_load.len() == 1 && first_existing.is_none();
        match existing_target {
            Some(target) => {
                let cancel_move = attach_pending_opens_in(app, target, to_load, single_new_only);
                if foreground_target {
                    OpenEffect::BringToFront {
                        hwnd: target,
                        cancel_move,
                    }
                } else if let Some(h) = cancel_move {
                    OpenEffect::CancelMove(h)
                } else {
                    OpenEffect::None
                }
            }
            None => OpenEffect::SpawnAndAttach {
                to_load,
                single_new_only,
            },
        }
    })
    .unwrap_or(OpenEffect::None);

    match effect {
        OpenEffect::None => {}
        OpenEffect::CancelMove(h) => flush_cancel_move(Some(h)),
        OpenEffect::BringToFront { hwnd, cancel_move } => {
            flush_cancel_move(cancel_move);
            bring_window_to_front(hwnd);
        }
        OpenEffect::SpawnAndAttach {
            to_load,
            single_new_only,
        } => {
            if let Some(new_hwnd) = spawn_default_window(preferred) {
                let cancel_move = shell_mut(|app| {
                    attach_pending_opens_in(app, new_hwnd, to_load, single_new_only)
                })
                .flatten();
                flush_cancel_move(cancel_move);
                if foreground_target {
                    bring_window_to_front(new_hwnd);
                }
            }
        }
    }
    flush_turn(false, false);
}

pub(super) fn handle_open_result(id: JobId, result: Result<LoadedFile, LoadError>) {
    enum OpenReady {
        None,
        CancelMove(WindowHandle),
        BringToFront(WindowHandle),
        SpawnAndInsert(LoadedFile),
    }

    let action = shell_mut(|app| {
        let pos = app
            .ctx
            .workflow
            .pending_opens
            .iter()
            .position(|p| p.job_id == id)?;
        let pending = app.ctx.workflow.pending_opens.remove(pos);

        Some(match result {
            Ok(loaded) => {
                let claims = path_claims(app);
                let existing = find_open_tab_by_key(&claims, &loaded.canonical_key);
                let in_flight = existing.is_none()
                    && find_in_flight_window_for_key(&claims, &loaded.canonical_key).is_some();
                drop(claims);
                if let Some((owner_hwnd, existing_tab_id)) = existing {
                    if pending.activate_if_duplicate {
                        if let Some((win, ctx)) = app.window_ctx_mut(owner_hwnd)
                            && !win.has_any_modal()
                            && let Some(idx) = win.tabs.index_of(existing_tab_id)
                        {
                            win.activate_tab(ctx, idx);
                        }
                        OpenReady::BringToFront(owner_hwnd)
                    } else {
                        OpenReady::None
                    }
                } else if in_flight {
                    OpenReady::None
                } else if let Some(target_hwnd) = pick_target_window(app, Some(pending.target_hwnd)) {
                    let cancel_move = app
                        .window_ctx_mut(target_hwnd)
                        .and_then(|(win, ctx)| insert_loaded_file_in(win, ctx, loaded));
                    cancel_move.map_or(OpenReady::None, OpenReady::CancelMove)
                } else {
                    OpenReady::SpawnAndInsert(loaded)
                }
            }
            Err(err) => {
                if let Some(h) = pick_target_window(app, Some(pending.target_hwnd)) {
                    let (title, body) = format_load_error(&err);
                    let cancel_move = app.window_ctx_mut(h).and_then(|(win, ctx)| {
                        open_modal_dialog_in(win, ctx, DialogKind::Error { title, body }, None, false)
                    });
                    cancel_move.map_or(OpenReady::None, OpenReady::CancelMove)
                } else {
                    OpenReady::None
                }
            }
        })
    })
    .flatten()
    .unwrap_or(OpenReady::None);

    match action {
        OpenReady::None => {}
        OpenReady::CancelMove(h) => flush_cancel_move(Some(h)),
        OpenReady::BringToFront(h) => bring_window_to_front(h),
        // Yield immediately before the next FileResult::Open so multi-file opens reuse the spawned window.
        OpenReady::SpawnAndInsert(loaded) => {
            if let Some(new_hwnd) = spawn_default_window(None) {
                let cancel_move = shell_mut(|app| {
                    let (win, ctx) = app.window_ctx_mut(new_hwnd)?;
                    insert_loaded_file_in(win, ctx, loaded)
                })
                .flatten();
                flush_cancel_move(cancel_move);
            }
        }
    }
}

pub(super) fn handle_external_handoff() {
    stamp_turn_now();
    for paths in instance::drain_handoff_batches() {
        if paths.is_empty() {
            let anchor = shell_read(|app| app.ctx.workflow.last_active_hwnd).flatten();
            if let Some(new_hwnd) = spawn_default_window(anchor) {
                bring_window_to_front(new_hwnd);
            }
        } else {
            open_paths(None, paths, true);
        }
    }
    let should_quit = shell_read(should_quit_when_empty).unwrap_or(false);
    if should_quit && !instance::has_pending_handoff() {
        trigger_process_quit();
    } else {
        flush_turn(false, false);
    }
}

pub(super) fn handle_drop_files(hwnd: WindowHandle, paths: Vec<PathBuf>) {
    let allow_drop = begin_turn(|app| {
        if let Some((win, ctx)) = app.window_ctx_mut(hwnd) {
            win.reset_interaction(ctx, ResetScope::TransientPopups);
            !win.has_any_modal() && !win.is_closing()
        } else {
            false
        }
    })
    .unwrap_or(false);
    if allow_drop && !paths.is_empty() {
        open_paths(Some(hwnd), paths, false);
    }
    flush_turn(false, true);
}
