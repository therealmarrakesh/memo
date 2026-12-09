use std::collections::VecDeque;
use std::time::Instant;

use crate::geom::{ClientRect, PointPx, Rect, RectPx, dpi_scale};
use crate::gfx::{Gpu, ResizePolicy, WindowSurface};
use crate::input::{CursorKind, ImeAction, OsMetrics};
use crate::platform::clipboard::is_clipboard_text_available;
use crate::platform::core::{AppInstance, UiWaker, WindowHandle};
use crate::platform::instance;
use crate::platform::mem::without_drop_offload;
use crate::platform::os::{query_os_metrics, query_os_theme_rgba};
use crate::platform::shell_dialog::ShellDialogHost;
use crate::platform::vsync::VsyncPacer;
use crate::ui::chrome::StatusLayoutCache;
use crate::ui::editor::Editor;
use crate::ui::fonts::UiFonts;
use crate::ui::overlay::{OverlayOwner, TooltipController};
use crate::ui::tabs::{
    DOCK_BOTTOM_MARGIN, DOCK_TOP_MARGIN, DockDragOpts, TabDeck, TabInsertOpts, TabRemoveOpts,
};
use crate::ui::theme::{Palette, ThemeMode};
use crate::ui::window_ui::{ResetScope, UiTurn, WindowUi, WindowViewCtx};
use crate::ui::{ChromeMetrics, CtrlTapOp, PaintDirty, TooltipEffect, TooltipOp};

use super::model::{
    FindJobs, KeyTipsOverlay, OverlayPopup, PendingDestroy, PendingOpen, SaveState, ShellPending,
    Tab, TabDoc, TabId, TabOrigin, TearOffSession, WindowWorkflow, editor_status_snapshot,
};
use super::workers::{AppWake, CancelScope, FileWorker, FindWorker, JobId, ShellJobId};

// --- App & Grouped AppCtx ---

pub(super) struct AppResources {
    pub app_instance: AppInstance,
    pub gpu: Gpu,
    pub fonts: UiFonts,
    pub waker: UiWaker,
    pub vsync: VsyncPacer,
}

pub(super) struct AppPrefs {
    pub theme_mode: ThemeMode,
    pub palette: Palette,
    pub palette_rev: u64,
    pub os_metrics: OsMetrics,
    pub show_status_bar: bool,
    pub word_wrap: bool,
}

pub(super) struct AppWorkflow {
    pub last_active_hwnd: Option<WindowHandle>,
    pub cascade_step: u32,
    pub next_tab_id: u64,
    pub next_shell_job_id: u64,
    pub pending_opens: Vec<PendingOpen>,
    pub exiting: bool,
    pub active_tear_off: Option<TearOffSession>,
}

pub(super) struct AppWorkers {
    pub file: FileWorker,
    pub find: FindWorker,
    pub shell_dialogs: Option<ShellDialogHost>,
}

pub(super) fn overlay_owner(hwnd: WindowHandle) -> OverlayOwner {
    OverlayOwner(hwnd.raw())
}

pub(super) struct AppOverlays {
    pub keytips: KeyTipsOverlay,
    pub tooltip_overlay: OverlayPopup,
    pub tooltip: TooltipController,
}

pub(super) struct AppCtx {
    pub prefs: AppPrefs,
    pub workflow: AppWorkflow,
    pub captured_hwnd: Option<WindowHandle>,
    pub pending_ime: VecDeque<(WindowHandle, ImeAction)>,
    pub deferred_destroys: Vec<PendingDestroy>,
    pub workers: AppWorkers,
    pub overlays: AppOverlays,
    pub now: Instant,
    // Must drop last so all WindowSurfaces in `deferred_destroys` and `overlays` release before `Gpu`.
    pub res: AppResources,
}

impl AppCtx {
    pub(super) fn alloc_tab_id(&mut self) -> TabId {
        TabId::next(&mut self.workflow.next_tab_id)
    }

    pub(super) fn alloc_shell_job_id(&mut self) -> ShellJobId {
        ShellJobId::next(&mut self.workflow.next_shell_job_id)
    }

    pub(super) fn push_ime(&mut self, hwnd: WindowHandle, action: ImeAction) {
        if action != ImeAction::None {
            if action == ImeAction::Complete {
                hwnd.arm_ime_echo_guard();
            }
            self.pending_ime.push_back((hwnd, action));
        }
    }

    pub(super) fn pop_ime(&mut self) -> Option<(WindowHandle, ImeAction)> {
        self.pending_ime.pop_front()
    }

    pub(super) fn apply_tooltip_effect(&mut self, hwnd: WindowHandle, eff: TooltipEffect) {
        let owner = overlay_owner(hwnd);
        let rm = self.prefs.os_metrics.reduce_motion;
        let now = self.now;
        match eff.ctrl_tap {
            CtrlTapOp::None => {}
            CtrlTapOp::Arm => self.overlays.tooltip.arm_ctrl_tap(owner),
            CtrlTapOp::Cancel => self.overlays.tooltip.cancel_ctrl_tap(),
            CtrlTapOp::Release => self.overlays.tooltip.on_ctrl_up(owner, rm, now),
        }
        match eff.op {
            TooltipOp::None => {}
            TooltipOp::ClearHover => self.overlays.tooltip.clear_hover_for(owner, rm, now),
            TooltipOp::Suppress => self.overlays.tooltip.suppress_for(owner, rm, now),
            TooltipOp::Hide => self.overlays.tooltip.hide_for_owner(owner),
        }
    }
}

pub(crate) struct App {
    pub(super) windows: Vec<Window>,
    pub(super) ctx: AppCtx,
}

impl App {
    pub(crate) fn new(
        app_instance: AppInstance,
        gpu: Gpu,
        fonts: UiFonts,
        waker: UiWaker,
    ) -> Self {
        let theme_mode = ThemeMode::System;
        let palette = Palette::resolve(theme_mode, query_os_theme_rgba());
        let os_metrics = query_os_metrics();
        Self {
            windows: Vec::new(),
            ctx: AppCtx {
                res: AppResources {
                    app_instance,
                    gpu,
                    fonts,
                    waker: waker.clone(),
                    vsync: VsyncPacer::new(),
                },
                prefs: AppPrefs {
                    theme_mode,
                    palette,
                    palette_rev: 1,
                    os_metrics,
                    show_status_bar: true,
                    word_wrap: true,
                },
                workflow: AppWorkflow {
                    last_active_hwnd: None,
                    cascade_step: 0,
                    next_tab_id: 1,
                    next_shell_job_id: 1,
                    pending_opens: Vec::new(),
                    exiting: false,
                    active_tear_off: None,
                },
                captured_hwnd: None,
                pending_ime: VecDeque::new(),
                deferred_destroys: Vec::new(),
                workers: AppWorkers {
                    file: FileWorker::new(waker.handle(AppWake::FileReady.token())),
                    find: FindWorker::new(waker.handle(AppWake::FindReady.token())),
                    shell_dialogs: Some(ShellDialogHost::new(
                        waker.handle(AppWake::ShellDialogReady.token()),
                    )),
                },
                overlays: AppOverlays {
                    keytips: KeyTipsOverlay::new(),
                    tooltip_overlay: OverlayPopup::default(),
                    tooltip: TooltipController::new(),
                },
                now: Instant::now(),
            },
        }
    }

    pub(super) fn window(&self, hwnd: WindowHandle) -> Option<&Window> {
        self.windows.iter().find(|w| w.os.hwnd == hwnd)
    }

    pub(super) fn window_mut(&mut self, hwnd: WindowHandle) -> Option<&mut Window> {
        self.windows.iter_mut().find(|w| w.os.hwnd == hwnd)
    }

    pub(super) fn window_ctx_mut(
        &mut self,
        hwnd: WindowHandle,
    ) -> Option<(&mut Window, &mut AppCtx)> {
        let win = self.windows.iter_mut().find(|w| w.os.hwnd == hwnd)?;
        Some((win, &mut self.ctx))
    }

    pub(super) fn find_tab(&self, tab_id: TabId) -> Option<(WindowHandle, usize)> {
        for w in &self.windows {
            if let Some(idx) = w.tabs.index_of(tab_id) {
                return Some((w.os.hwnd, idx));
            }
        }
        None
    }

    pub(super) fn find_in_flight_save(&self, job_id: JobId) -> Option<(WindowHandle, usize, TabId)> {
        for w in &self.windows {
            if let Some((idx, t)) = w.tabs.tabs().iter().enumerate().find(|(_, t)| {
                matches!(t.doc.save_state, SaveState::InFlight { id, .. } if id == job_id)
            }) {
                return Some((w.os.hwnd, idx, t.id));
            }
        }
        None
    }

    pub(super) fn any_dirty_or_saving(&self) -> bool {
        self.windows.iter().any(|w| {
            w.tabs
                .tabs()
                .iter()
                .any(|t| t.is_dirty() || t.doc.has_pending_save())
        })
    }

    pub(super) fn any_in_flight_save(&self) -> bool {
        self.windows.iter().any(|w| {
            w.tabs
                .tabs()
                .iter()
                .any(|t| matches!(t.doc.save_state, SaveState::InFlight { .. }))
        })
    }
}

// --- Window OS State ---

pub(super) struct WindowOsState {
    pub hwnd: WindowHandle,
    pub surface: Option<WindowSurface>,
    pub dpi: u32,
    pub width_px: u32,
    pub height_px: u32,
    pub active: bool,
    pub focused: bool,
    pub maximized: bool,
    pub minimized: bool,
    pub cloaked: bool,
    pub painted_this_vsync: bool,
    pub in_modal_loop: bool,
    pub dirty: PaintDirty,
    pub armed_deadline: Option<Instant>,
    pub modal_frame_deadline: Option<Instant>,
    pub ime_pos: Option<PointPx>,
    pub last_cursor: Option<CursorKind>,
    pub shutdown_blocked: bool,
    pub dwm_transitions_disabled: bool,
    pub title: String,
}

// --- Window ---

pub(super) struct WindowInit {
    pub hwnd: WindowHandle,
    pub surface: WindowSurface,
    pub dpi: u32,
    pub width_px: u32,
    pub height_px: u32,
    pub maximized: bool,
    pub instant: bool,
    pub tabs: TabDeck<TabDoc, TabOrigin>,
    pub status_cache: StatusLayoutCache,
    pub now: Instant,
}

pub(super) struct Window {
    pub os: WindowOsState,
    pub ui: WindowUi,
    pub tabs: TabDeck<TabDoc, TabOrigin>,
    pub workflow: WindowWorkflow,
    pub shell_dialog: Option<ShellPending>,
    pub find_jobs: FindJobs,
}

pub(super) fn cancel_find_jobs(find_worker: &FindWorker, win: &mut Window) {
    find_worker.cancel(win.os.hwnd, CancelScope::All);
    win.find_jobs.search = None;
    win.find_jobs.replace = None;
}

pub(super) fn detach_closed_window(
    app: &mut App,
    hwnd: WindowHandle,
    clear_realized_capture: bool,
    disable_transitions: bool,
) -> Option<PendingDestroy> {
    app.ctx.res.vsync.clear_pending(hwnd);
    app.ctx.workers.find.cancel(hwnd, CancelScope::All);
    app.ctx.overlays.tooltip.hide_for_owner(overlay_owner(hwnd));
    if clear_realized_capture && app.ctx.captured_hwnd == Some(hwnd) {
        app.ctx.captured_hwnd = None;
    }
    if app
        .ctx
        .workflow
        .active_tear_off
        .is_some_and(|s| s.hwnd == hwnd)
    {
        app.ctx.workflow.active_tear_off = None;
    }
    let pending = app
        .windows
        .iter()
        .position(|w| w.os.hwnd == hwnd)
        .map(|pos| {
            let mut win = app.windows.remove(pos);
            let had_shutdown_block = win.os.shutdown_blocked;
            let surface = win.os.surface.take();
            let allow_offload = !app.windows.is_empty()
                && !instance::is_shutting_down()
                && !app.ctx.workflow.exiting;
            if !allow_offload {
                without_drop_offload(|| drop(win.tabs.into_entries()));
            }
            PendingDestroy {
                hwnd,
                surface,
                disable_transitions,
                had_shutdown_block,
            }
        });
    if app.ctx.workflow.last_active_hwnd == Some(hwnd) {
        app.ctx.workflow.last_active_hwnd = app.windows.last().map(|w| w.os.hwnd);
    }
    if app.windows.is_empty() {
        app.ctx.workflow.exiting = false;
    }
    pending
}

pub(super) fn should_quit_when_empty(app: &App) -> bool {
    app.windows.is_empty()
        && app.ctx.deferred_destroys.is_empty()
        && (instance::is_shutting_down() || !instance::has_pending_handoff())
}

pub(super) fn reconcile_active_tab_change(win: &mut Window, ctx: &mut AppCtx) {
    cancel_find_jobs(&ctx.workers.find, win);
    let turn = win.ui.on_tab_activated(
        win.tabs.active_editor_mut(),
        ctx.now,
        ctx.prefs.os_metrics.reduce_motion,
    );
    win.apply_ui_turn_effects(ctx, &turn);
    win.sync_window_title();
    win.os.dirty.mark_paint();
}

pub(super) fn is_pending_tear_off(app: &App, hwnd: WindowHandle) -> bool {
    app.ctx
        .workflow
        .active_tear_off
        .is_some_and(|s| s.hwnd == hwnd && s.is_awaiting_move())
}

impl Window {
    pub(super) fn new(init: WindowInit) -> Self {
        let title = init.tabs.active().doc.window_title().to_owned();
        let ui = WindowUi::new(init.status_cache, init.tabs.active().id, init.now);
        Self {
            os: WindowOsState {
                hwnd: init.hwnd,
                surface: Some(init.surface),
                dpi: init.dpi,
                width_px: init.width_px,
                height_px: init.height_px,
                active: true,
                focused: true,
                maximized: init.maximized,
                minimized: false,
                cloaked: init.instant,
                painted_this_vsync: false,
                in_modal_loop: false,
                dirty: PaintDirty::None,
                armed_deadline: None,
                modal_frame_deadline: None,
                ime_pos: None,
                last_cursor: None,
                shutdown_blocked: false,
                dwm_transitions_disabled: init.instant,
                title,
            },
            ui,
            tabs: init.tabs,
            workflow: WindowWorkflow::Idle,
            shell_dialog: None,
            find_jobs: FindJobs::default(),
        }
    }

    pub(super) fn has_native_dialog(&self) -> bool {
        self.shell_dialog.is_some()
    }

    pub(super) fn has_any_modal(&self) -> bool {
        self.ui.has_visible_dialog() || self.has_native_dialog()
    }

    pub(super) fn is_modal_interactive(&self) -> bool {
        self.ui.is_dialog_interactive() || self.has_native_dialog()
    }

    pub(super) fn is_closing(&self) -> bool {
        self.workflow.is_closing()
    }

    pub(super) fn sync_window_title(&mut self) {
        let next = self.tabs.active().doc.window_title();
        if self.os.title != next {
            self.os.title.clear();
            self.os.title.push_str(next);
            self.os.hwnd.set_title(&self.os.title);
        }
    }

    pub(super) fn set_dwm_transitions_disabled(&mut self, disabled: bool) {
        if self.os.dwm_transitions_disabled != disabled {
            self.os.dwm_transitions_disabled = disabled;
            self.os.hwnd.set_dwm_transitions_disabled(disabled);
        }
    }

    pub(super) fn view_ctx<'a>(&self, ctx: &'a AppCtx) -> WindowViewCtx<'a> {
        WindowViewCtx {
            fonts: &ctx.res.fonts,
            metrics: &ctx.prefs.os_metrics,
            dpi: self.os.dpi,
            width_px: self.os.width_px,
            height_px: self.os.height_px,
            now: ctx.now,
            active: self.os.active,
            focused: self.os.focused,
            maximized: self.os.maximized,
            minimized: self.os.minimized,
            in_modal_loop: self.os.in_modal_loop,
            show_status_bar: ctx.prefs.show_status_bar,
            word_wrap: ctx.prefs.word_wrap,
            has_native_dialog: self.has_native_dialog(),
            can_drag_tab: self.is_dock_eligible(),
            clipboard_has_text: is_clipboard_text_available,
        }
    }

    pub(super) fn apply_ui_turn_effects(&mut self, ctx: &mut AppCtx, turn: &UiTurn) {
        self.os.dirty.merge(turn.dirty);
        ctx.apply_tooltip_effect(self.os.hwnd, turn.tooltip);
        ctx.push_ime(self.os.hwnd, turn.ime);
    }

    pub(super) fn active_tab(&self) -> &Tab {
        self.tabs.active()
    }

    pub(super) fn active_editor(&self) -> &Editor {
        self.tabs.active_editor()
    }

    pub(super) fn active_editor_mut(&mut self) -> &mut Editor {
        self.tabs.active_editor_mut()
    }

    pub(super) fn clear_tab_drag(&mut self) {
        self.tabs.clear_drag();
        self.ui.clear_tab_drag_capture();
    }

    pub(super) fn settle_tab_drag_in_place(
        &mut self,
        w_dip: f32,
        reduce_motion: bool,
        now: Instant,
    ) -> bool {
        self.ui.clear_tab_drag_capture();
        self.tabs.settle_drag(w_dip, now, reduce_motion)
    }

    pub(super) fn enter_in_strip_drag_for_dock(
        &mut self,
        tab_id: TabId,
        origin: TabOrigin,
        grab: (f32, f32),
        client_dip: (f32, f32),
        w_dip: f32,
        ctx: &AppCtx,
    ) {
        self.ui.set_tab_drag_capture(client_dip);
        self.tabs.enter_in_strip_drag_for_dock(DockDragOpts {
            tab_id,
            origin,
            grab,
            client_x: client_dip.0,
            w_dip,
            now: ctx.now,
            reduce_motion: ctx.prefs.os_metrics.reduce_motion,
        });
    }

    pub(super) fn activate_tab(&mut self, ctx: &mut AppCtx, idx: usize) {
        if idx >= self.tabs.len() || idx == self.tabs.active_index() {
            return;
        }
        self.reset_interaction(ctx, ResetScope::TabSwitch);
        let area = self.editor_area(ctx.prefs.show_status_bar);
        self.tabs.set_active_index(idx, ctx.prefs.word_wrap, area);
        let w_dip = self.width_dip();
        self.tabs.ensure_tab_visible(
            idx,
            w_dip,
            ctx.now,
            ctx.prefs.os_metrics.reduce_motion,
        );
        reconcile_active_tab_change(self, ctx);
    }

    pub(super) fn insert_tab(
        &mut self,
        idx: usize,
        tab: Tab,
        activate: bool,
        animate: bool,
        ctx: &AppCtx,
    ) -> usize {
        let w_dip = self.width_dip();
        let area = self.editor_area(ctx.prefs.show_status_bar);
        self.tabs.insert(
            tab,
            TabInsertOpts {
                idx,
                activate,
                animate,
                word_wrap: ctx.prefs.word_wrap,
                w_dip,
                editor_area: area,
                now: ctx.now,
                reduce_motion: ctx.prefs.os_metrics.reduce_motion,
            },
        )
    }

    pub(super) fn remove_tab(
        &mut self,
        idx: usize,
        animate: bool,
        pointer_in_freeze_zone: bool,
        ctx: &AppCtx,
    ) -> (Tab, bool) {
        let w_dip = self.width_dip();
        let area = self.editor_area(ctx.prefs.show_status_bar);
        let (removed, was_active) = self.tabs.remove(
            TabRemoveOpts {
                idx,
                word_wrap: ctx.prefs.word_wrap,
                w_dip,
                editor_area: area,
                now: ctx.now,
                reduce_motion: ctx.prefs.os_metrics.reduce_motion,
                spawn_ghost: animate,
                pointer_in_freeze_zone,
            },
            |t| t.doc.display_name(),
        );
        if !self.tabs.has_drag() {
            self.ui.clear_tab_drag_capture();
        }
        (removed, was_active)
    }

    pub(super) fn is_dock_eligible(&self) -> bool {
        !self.is_closing() && !self.os.minimized && !self.has_any_modal()
    }

    pub(super) fn update_chrome_metrics(&mut self, fonts: &UiFonts, show_status_bar: bool) {
        let snap = editor_status_snapshot(self.active_tab());
        self.ui
            .update_status_metrics(fonts, self.os.dpi, snap, show_status_bar);
    }

    pub(super) fn width_dip(&self) -> f32 {
        self.os.width_px as f32 / dpi_scale(self.os.dpi)
    }

    pub(super) fn height_dip(&self) -> f32 {
        self.os.height_px as f32 / dpi_scale(self.os.dpi)
    }

    pub(super) fn editor_area(&self, show_status_bar: bool) -> Rect {
        ChromeMetrics::editor_area(self.width_dip(), self.height_dip(), show_status_bar)
    }

    pub(super) fn active_focused(&self) -> bool {
        self.os.active && self.os.focused
    }

    pub(super) fn client_cursor(
        &mut self,
        ctx: &AppCtx,
        client_dip: Option<(f32, f32)>,
    ) -> Option<CursorKind> {
        let view = self.view_ctx(ctx);
        self.ui.client_cursor(&view, &mut self.tabs, client_dip)
    }

    pub(super) fn surface_ready(&self, gpu: &Gpu) -> bool {
        let policy = if self.os.in_modal_loop {
            ResizePolicy::Overallocate
        } else {
            ResizePolicy::Exact
        };
        self.os.surface.as_ref().is_some_and(|s| {
            s.is_initialized()
                && gpu.surface_matches(
                    s,
                    self.os.width_px,
                    self.os.height_px,
                    self.os.dpi,
                    policy,
                )
        })
    }

    pub(super) fn reset_interaction(&mut self, ctx: &mut AppCtx, scope: ResetScope) {
        if scope == ResetScope::ModalLoopEntered {
            self.os.last_cursor = None;
        }
        let view = self.view_ctx(ctx);
        let turn = self.ui.reset_interaction(&view, &mut self.tabs, scope);
        self.apply_ui_turn_effects(ctx, &turn);
    }

    pub(super) fn sync_derived_visuals(&mut self, ctx: &AppCtx) {
        let view = self.view_ctx(ctx);
        let dirty = self.ui.sync_derived_visuals(&view, &mut self.tabs);
        self.os.dirty.merge(dirty);
    }

    pub(super) fn finalize_active_ime(&mut self, ctx: &mut AppCtx) {
        let (dirty, ime) = self.ui.finalize_active_ime(self.tabs.active_editor_mut());
        self.os.dirty.merge(dirty);
        ctx.push_ime(self.os.hwnd, ime);
    }

    pub(super) fn tooltip_blocked(&self, ctx: &AppCtx) -> bool {
        !self.os.active
            || self.os.minimized
            || self.os.in_modal_loop
            || ctx
                .workflow
                .active_tear_off
                .is_some_and(|s| s.hwnd == self.os.hwnd)
            || self
                .ui
                .tooltip_blocked_by_ui(self.has_native_dialog(), self.tabs.is_any_lifted())
    }

    pub(super) fn dock_zone_screen_rect(&self) -> RectPx {
        let scale = dpi_scale(self.os.dpi);
        let caption_min_x = (self.width_dip() - ChromeMetrics::CAPTION_TOTAL_W).max(0.0);
        let tl_in = PointPx::new(0, (-DOCK_TOP_MARGIN * scale).round() as i32);
        let br_in = PointPx::new(
            (caption_min_x * scale).round() as i32,
            ((ChromeMetrics::TITLE_BAR_H + DOCK_BOTTOM_MARGIN) * scale).round() as i32,
        );
        let tl = self.os.hwnd.client_to_screen(tl_in).unwrap_or(tl_in);
        let br = self.os.hwnd.client_to_screen(br_in).unwrap_or(br_in);
        RectPx::new(tl.x, tl.y, br.x, br.y)
    }

    pub(super) fn current_client_rect_screen(&self) -> ClientRect {
        let tl = self
            .os
            .hwnd
            .client_to_screen(PointPx::default())
            .unwrap_or_default();
        ClientRect {
            x_px: tl.x as f32,
            y_px: tl.y as f32,
            w_dip: self.width_dip().max(1.0),
            h_dip: self.height_dip().max(1.0),
            dpi: self.os.dpi,
        }
    }
}
