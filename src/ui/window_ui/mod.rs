mod keyboard;
mod pointer;

use std::time::{Duration, Instant};

use crate::geom::{PointPx, Rect, dpi_scale};
use crate::gfx::{Color, PaintCtx};
use crate::input::{
    CaptionBtn, ImeAction, ImeComposition, Key, Modifiers, MouseButton, OsMetrics, PointerButtons,
    PointerZone,
};
use crate::text::SelRange;
use crate::text::edit::{EditOutcome, EditPolicy, TextEdit};
use crate::ui::chrome::{
    MenuBarView, StatusLayoutCache, StatusSnapshot, TitleBarView, draw_menu_bar, draw_status_bar,
    draw_title_bar,
};
use crate::ui::dialog::{
    DialogButtonOutcome, DialogKind, DialogManager, DialogPaint, DialogResult,
};
use crate::ui::editor::{AUTOSCROLL_INTERVAL_MS, Editor, EditorPaint};
use crate::ui::field::SingleLineField;
use crate::ui::find_bar::{FindBar, FindBarPaint};
use crate::ui::fonts::UiFonts;
use crate::ui::menu::{KeyTipBadge, MenuCapture, MenuManager, MenuOutcome};
use crate::ui::scrollbar::ScrollbarState;
use crate::ui::tabs::{TAB_SCROLL_REPEAT_MS, TAB_SCROLL_STEP_DIP, TabDeck, TabEntry};
use crate::ui::theme::Theme;
use crate::ui::{
    Capture, CaretBlink, ChromeMetrics, ClickTracker, CmdState, Command, ControlId, FieldId,
    FindBtn, HitList, PaintDirty, ScrollbarAxis, TabId, TooltipEffect, TooltipOp, UiCtx,
    WakeDemand,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NormalFocus {
    Editor,
    FindQuery,
    FindReplace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusLayer {
    NativeModal,
    Dialog,
    Menu,
    Normal(NormalFocus),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PointerLayer {
    NativeModal,
    Dialog,
    Menu,
    Normal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextTarget {
    Editor,
    Field(FieldId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClipboardTargetSnapshot {
    target: TextTarget,
    dialog_gen: u64,
    rev: u64,
    sel: SelRange,
    policy: EditPolicy,
    cur_len: usize,
}

impl ClipboardTargetSnapshot {
    pub(crate) fn sel(self) -> SelRange {
        self.sel
    }

    pub(crate) fn policy(self) -> EditPolicy {
        self.policy
    }

    pub(crate) fn cur_len(self) -> usize {
        self.cur_len
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum PointerLocation {
    Outside,
    NonClient(Option<CaptionBtn>),
    Client { x: f32, y: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResetScope {
    PointerLeft,
    TransientPopups,
    Resize,
    Minimized,
    CaptureLost,
    TabSwitch,
    ModalLoopEntered,
    Deactivate,
    ModalDialogOpen,
}

#[derive(Clone, Copy, Debug)]
struct FocusPresentation {
    show_selection: bool,
    show_doc_caret: bool,
    allow_field_focus: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ActiveCaretTarget {
    None,
    Field(Rect, Rect),
    Document,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FindIntent {
    QueryChanged,
    ReplaceChanged,
    ReplaceOne,
    ReplaceAll,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum TabDragIntent {
    StartLoneTearOff {
        tab_id: TabId,
        origin_idx: usize,
        grab_ratio: f32,
        grab_y: f32,
    },
    EnterInStripDrag {
        origin_idx: usize,
    },
    LeaveStrip {
        tab_id: TabId,
        grab_ratio: f32,
        grab_y: f32,
    },
    CancelToOrigin,
}

#[derive(Debug)]
pub(crate) enum UiIntent {
    Command(Command),
    Caption(CaptionBtn),
    ActivateTab(usize),
    StepTab(isize),
    ActivateTabNumber(usize),
    CloseTab(TabId),
    TabDrag(TabDragIntent),
    Find(FindIntent),
    DialogResolved {
        owner_tab: Option<TabId>,
        result: DialogResult,
    },
    DialogClosed,
    DocumentEdited {
        limit_exceeded: bool,
        now_empty: bool,
    },
}

pub(crate) enum UiEvent {
    KeyDown {
        key: Key,
        is_repeat: bool,
        modifiers: Modifiers,
    },
    KeyUp {
        key: Key,
    },
    Char(char),
    ImeComposition(ImeComposition),
    ImeEndComposition,
    MouseWheel {
        horizontal: bool,
        delta: f32,
        client_px: PointPx,
        modifiers: Modifiers,
    },
    PointerMove {
        zone: PointerZone,
        client_px: Option<PointPx>,
        buttons: PointerButtons,
        moved: bool,
    },
    PointerDown {
        zone: PointerZone,
        button: MouseButton,
        client_px: Option<PointPx>,
        msg_time_ms: u32,
        shift: bool,
    },
    PointerUp {
        zone: PointerZone,
        button: MouseButton,
        client_px: Option<PointPx>,
    },
}

#[derive(Default)]
pub(crate) struct UiTurn {
    pub dirty: PaintDirty,
    pub os_default: bool,
    pub tooltip: TooltipEffect,
    pub ime: ImeAction,
    pub intents: Vec<UiIntent>,
}

impl UiTurn {
    pub(crate) fn acted(&self) -> bool {
        self.dirty != PaintDirty::None || self.ime != ImeAction::None || !self.intents.is_empty()
    }

    fn merge(&mut self, other: Self) {
        self.dirty.merge(other.dirty);
        self.os_default |= other.os_default;
        self.tooltip.merge(other.tooltip);
        self.ime.merge(other.ime);
        self.intents.extend(other.intents);
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum HoverTooltip {
    Clear,
    Client {
        target: Option<ControlId>,
        rect_dip: Rect,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct HoverUpdate {
    pub dirty: PaintDirty,
    pub tooltip: HoverTooltip,
}

#[derive(Clone, Copy)]
pub(crate) struct WindowViewCtx<'a> {
    pub fonts: &'a UiFonts,
    pub metrics: &'a OsMetrics,
    pub dpi: u32,
    pub width_px: u32,
    pub height_px: u32,
    pub now: Instant,
    pub active: bool,
    pub focused: bool,
    pub maximized: bool,
    pub minimized: bool,
    pub in_modal_loop: bool,
    pub show_status_bar: bool,
    pub word_wrap: bool,
    pub has_native_dialog: bool,
    pub can_drag_tab: bool,
    pub clipboard_has_text: fn() -> bool,
}

impl<'a> WindowViewCtx<'a> {
    pub(crate) fn scale(&self) -> f32 {
        dpi_scale(self.dpi)
    }

    pub(crate) fn width_dip(&self) -> f32 {
        self.width_px as f32 / self.scale()
    }

    pub(crate) fn height_dip(&self) -> f32 {
        self.height_px as f32 / self.scale()
    }

    pub(crate) fn editor_area(&self) -> Rect {
        ChromeMetrics::editor_area(self.width_dip(), self.height_dip(), self.show_status_bar)
    }

    pub(crate) fn ui_ctx(&self) -> UiCtx<'a> {
        UiCtx {
            fonts: self.fonts,
            scale: self.scale(),
            vp_w: self.width_dip(),
            vp_h: self.height_dip(),
            now: self.now,
            reduce_motion: self.metrics.reduce_motion,
        }
    }

    pub(crate) fn active_focused(&self) -> bool {
        self.active && self.focused
    }
}

pub(crate) struct WindowPaintState<'a> {
    pub theme: Theme<'a>,
    pub doc_caret_rect: Option<Rect>,
    pub clip: Option<Rect>,
}

pub(crate) struct WindowUi {
    menus: MenuManager,
    dialogs: DialogManager,
    find_bar: FindBar,
    scrollbars: ScrollbarState,
    scrollbar_tab_id: TabId,
    status_cache: StatusLayoutCache,
    normal_focus: NormalFocus,
    capture: Option<Capture>,
    hovered: Option<ControlId>,
    clicks: ClickTracker,
    hits: HitList,
    caret: CaretBlink,
    last_pointer_dip: (f32, f32),
}

impl WindowUi {
    pub(crate) fn new(status_cache: StatusLayoutCache, initial_tab_id: TabId, now: Instant) -> Self {
        Self {
            menus: MenuManager::new(),
            dialogs: DialogManager::new(),
            find_bar: FindBar::new(),
            scrollbars: ScrollbarState::default(),
            scrollbar_tab_id: initial_tab_id,
            status_cache,
            normal_focus: NormalFocus::Editor,
            capture: None,
            hovered: None,
            clicks: ClickTracker::default(),
            hits: HitList::default(),
            caret: CaretBlink::new(now),
            last_pointer_dip: (0.0, 0.0),
        }
    }

    // --- Modality & State Queries ---

    fn focus_layer(&self, has_native_dialog: bool) -> FocusLayer {
        if has_native_dialog {
            FocusLayer::NativeModal
        } else if self.dialogs.is_interactive() {
            FocusLayer::Dialog
        } else if self.menus.is_active() {
            FocusLayer::Menu
        } else {
            FocusLayer::Normal(self.normal_focus)
        }
    }

    fn pointer_layer(&self, has_native_dialog: bool) -> PointerLayer {
        if has_native_dialog {
            PointerLayer::NativeModal
        } else if self.dialogs.has_visible() {
            PointerLayer::Dialog
        } else if self.menus.has_open_popup() {
            PointerLayer::Menu
        } else {
            PointerLayer::Normal
        }
    }

    fn active_text_target(&self, has_native_dialog: bool) -> Option<TextTarget> {
        match self.focus_layer(has_native_dialog) {
            FocusLayer::NativeModal | FocusLayer::Menu => None,
            FocusLayer::Dialog => {
                (self.dialogs.focus() == Some(ControlId::Field(FieldId::DialogGoTo))
                    && self.dialogs.field().is_some())
                .then_some(TextTarget::Field(FieldId::DialogGoTo))
            }
            FocusLayer::Normal(NormalFocus::Editor) => Some(TextTarget::Editor),
            FocusLayer::Normal(NormalFocus::FindQuery) => self
                .find_bar
                .is_open()
                .then_some(TextTarget::Field(FieldId::FindQuery)),
            FocusLayer::Normal(NormalFocus::FindReplace) => (self.find_bar.is_open()
                && self.find_bar.is_expanded())
            .then_some(TextTarget::Field(FieldId::FindReplace)),
        }
    }

    pub(crate) fn has_capture(&self) -> bool {
        self.capture.is_some()
    }

    pub(crate) fn is_capturing_tab_drag(&self) -> bool {
        self.capture == Some(Capture::TabDrag)
    }

    pub(crate) fn hovered(&self) -> Option<ControlId> {
        self.hovered
    }

    fn pressed(&self) -> Option<ControlId> {
        self.capture.and_then(Capture::pressed_control)
    }

    pub(crate) fn caret_visible(&self) -> bool {
        self.caret.visible
    }

    pub(crate) fn reset_caret_blink(&mut self, now: Instant) {
        self.caret.reset(now);
    }

    pub(crate) fn should_translate_keydown(&self) -> bool {
        !self.menus.is_active()
            && (!self.dialogs.is_interactive()
                || matches!(self.dialogs.focus(), Some(ControlId::Field(_))))
    }

    pub(crate) fn min_size_dip(&self) -> (f32, f32) {
        (self.status_cache.min_w_dip, self.status_cache.min_h_dip)
    }

    pub(crate) fn update_status_metrics(
        &mut self,
        fonts: &UiFonts,
        dpi: u32,
        snap: StatusSnapshot,
        show_status_bar: bool,
    ) {
        self.status_cache.update(fonts, dpi, snap, show_status_bar);
    }

    pub(crate) fn is_dialog_interactive(&self) -> bool {
        self.dialogs.is_interactive()
    }

    pub(crate) fn has_visible_dialog(&self) -> bool {
        self.dialogs.has_visible()
    }

    pub(crate) fn has_visible_popup_menu(&self) -> bool {
        self.menus.has_visible_popup()
    }

    pub(crate) fn has_visible_keytips(&self) -> bool {
        !self.dialogs.has_visible() && self.menus.has_visible_keytips()
    }

    pub(crate) fn collect_keytips(&self, ui: UiCtx<'_>) -> Vec<KeyTipBadge> {
        self.menus.collect_keytips(ui)
    }

    pub(crate) fn find_bar(&self) -> &FindBar {
        &self.find_bar
    }

    pub(crate) fn find_bar_mut(&mut self) -> &mut FindBar {
        &mut self.find_bar
    }

    fn cmd_state(&self, view: &WindowViewCtx<'_>, editor: &Editor) -> CmdState {
        let ed = editor.edit();
        CmdState {
            can_undo: ed.can_undo(),
            can_redo: ed.can_redo(),
            has_sel: ed.has_selection(),
            has_clipboard: (view.clipboard_has_text)(),
            doc_empty: ed.is_empty(),
            show_status_bar: view.show_status_bar,
            word_wrap: view.word_wrap,
            match_case: self.find_bar.match_case(),
            wrap_around: self.find_bar.wrap_around(),
        }
    }

    pub(crate) fn is_caret_in_editor(&self, has_native_dialog: bool) -> bool {
        matches!(
            self.focus_layer(has_native_dialog),
            FocusLayer::Normal(NormalFocus::Editor)
        )
    }

    pub(crate) fn tooltip_blocked_by_ui(&self, has_native_dialog: bool, any_tab_lifted: bool) -> bool {
        has_native_dialog
            || self.dialogs.has_visible()
            || self.menus.is_active()
            || self.capture.is_some()
            || any_tab_lifted
    }

    fn focus_presentation(&self, view: &WindowViewCtx<'_>) -> FocusPresentation {
        let allow_field_focus =
            view.active_focused() && !self.menus.is_active() && !self.dialogs.is_interactive();
        FocusPresentation {
            // Selection stays visible while Find bar is focused or menus are open.
            show_selection: view.active && !self.dialogs.is_interactive(),
            show_doc_caret: allow_field_focus && self.normal_focus == NormalFocus::Editor,
            allow_field_focus,
        }
    }

    fn shows_caret(&self, view: &WindowViewCtx<'_>, editor: &Editor) -> bool {
        if view.minimized || !view.active_focused() {
            return false;
        }
        match self.active_text_target(view.has_native_dialog) {
            None => false,
            Some(TextTarget::Editor) => {
                self.focus_presentation(view).show_doc_caret && editor.edit().shows_caret()
            }
            Some(TextTarget::Field(_)) => true,
        }
    }

    pub(crate) fn active_caret_target(&self, view: &WindowViewCtx<'_>) -> ActiveCaretTarget {
        let ui = view.ui_ctx();
        let caret_w_dip = (view.metrics.caret_width_px as f32 / ui.scale).max(1.0 / ui.scale);
        let field_id = match self.active_text_target(view.has_native_dialog) {
            None => return ActiveCaretTarget::None,
            Some(TextTarget::Editor) => return ActiveCaretTarget::Document,
            Some(TextTarget::Field(fid)) => fid,
        };
        let Some(f) = self.field_ref(field_id) else {
            return ActiveCaretTarget::None;
        };
        let Some(r) = self.field_rect(field_id, view) else {
            return ActiveCaretTarget::None;
        };
        let (caret_r, ime_r) = f.caret_and_ime_rects(ui.fonts, r, caret_w_dip);
        ActiveCaretTarget::Field(caret_r, ime_r)
    }

    pub(crate) fn focused_edit<'a>(
        &'a self,
        editor: &'a Editor,
        has_native_dialog: bool,
    ) -> Option<&'a TextEdit> {
        match self.active_text_target(has_native_dialog)? {
            TextTarget::Editor => Some(editor.edit()),
            TextTarget::Field(fid) => self.field_ref(fid).map(SingleLineField::edit),
        }
    }

    pub(crate) fn clipboard_snapshot(
        &self,
        editor: &Editor,
        has_native_dialog: bool,
    ) -> Option<ClipboardTargetSnapshot> {
        let target = self.active_text_target(has_native_dialog)?;
        let edit = match target {
            TextTarget::Editor => editor.edit(),
            TextTarget::Field(fid) => self.field_ref(fid)?.edit(),
        };
        if edit.is_composing() {
            return None;
        }
        Some(ClipboardTargetSnapshot {
            target,
            dialog_gen: self.dialogs.generation(),
            rev: edit.rev(),
            sel: edit.sel(),
            policy: edit.policy(),
            cur_len: edit.rope().len_bytes(),
        })
    }

    pub(crate) fn apply_clipboard_edit(
        &mut self,
        editor: &mut Editor,
        has_native_dialog: bool,
        snap: ClipboardTargetSnapshot,
        now: Instant,
        f: impl FnOnce(&mut TextEdit) -> EditOutcome,
    ) -> Option<(EditOutcome, UiTurn)> {
        let cur = self.clipboard_snapshot(editor, has_native_dialog)?;
        if cur != snap {
            return None;
        }
        Some(self.edit_text_target(snap.target, editor, now, f))
    }

    fn on_field_edited(&mut self, fid: FieldId, turn: &mut UiTurn) {
        match fid {
            FieldId::FindQuery => {
                self.find_bar.clear_notice();
                turn.intents.push(UiIntent::Find(FindIntent::QueryChanged));
            }
            FieldId::FindReplace => {
                turn.intents
                    .push(UiIntent::Find(FindIntent::ReplaceChanged));
            }
            FieldId::DialogGoTo => {}
        }
    }

    fn edit_text_target(
        &mut self,
        target: TextTarget,
        editor: &mut Editor,
        now: Instant,
        f: impl FnOnce(&mut TextEdit) -> EditOutcome,
    ) -> (EditOutcome, UiTurn) {
        let mut turn = UiTurn::default();
        let out = match target {
            TextTarget::Editor => {
                let out = editor.run_edit(f);
                self.apply_editor_outcome(editor, out, now, &mut turn);
                out
            }
            TextTarget::Field(fid) => {
                let Some(field) = self.field_mut(fid) else {
                    return (EditOutcome::None, turn);
                };
                let out = f(field.edit_mut());
                if out.should_reveal() {
                    if out.is_edited() {
                        self.on_field_edited(fid, &mut turn);
                    }
                    self.caret.reset(now);
                    turn.dirty.mark_paint();
                }
                out
            }
        };
        (out, turn)
    }

    pub(crate) fn edit_document(
        &mut self,
        editor: &mut Editor,
        now: Instant,
        f: impl FnOnce(&mut TextEdit) -> EditOutcome,
    ) -> (EditOutcome, UiTurn) {
        self.edit_text_target(TextTarget::Editor, editor, now, f)
    }

    pub(crate) fn edit_focused(
        &mut self,
        editor: &mut Editor,
        has_native_dialog: bool,
        now: Instant,
        f: impl FnOnce(&mut TextEdit) -> EditOutcome,
    ) -> (EditOutcome, UiTurn) {
        let Some(target) = self.active_text_target(has_native_dialog) else {
            return (EditOutcome::None, UiTurn::default());
        };
        self.edit_text_target(target, editor, now, f)
    }

    pub(crate) fn select_all_focused(
        &mut self,
        editor: &mut Editor,
        has_native_dialog: bool,
        now: Instant,
    ) -> PaintDirty {
        let Some(target) = self.active_text_target(has_native_dialog) else {
            return PaintDirty::None;
        };
        match target {
            TextTarget::Editor => editor.select_all(),
            TextTarget::Field(fid) => {
                if let Some(f) = self.field_mut(fid) {
                    f.edit_mut().select_all();
                } else {
                    return PaintDirty::None;
                }
            }
        }
        self.caret.reset(now);
        PaintDirty::Full
    }

    pub(crate) fn finalize_active_ime(&mut self, editor: &mut Editor) -> (PaintDirty, ImeAction) {
        // Resolve dialogs else normal_focus (not active_text_target) so menu activation still commits IME.
        let finalized = if self.dialogs.is_interactive() {
            (self.dialogs.focus() == Some(ControlId::Field(FieldId::DialogGoTo)))
                && self
                    .dialogs
                    .field_mut()
                    .is_some_and(|f| f.edit_mut().ime_finalize_sync())
        } else {
            match self.normal_focus {
                NormalFocus::Editor => editor.ime_finalize_sync(),
                NormalFocus::FindQuery => self.find_bar.query.edit_mut().ime_finalize_sync(),
                NormalFocus::FindReplace => self.find_bar.replace.edit_mut().ime_finalize_sync(),
            }
        };
        editor.break_coalescing();
        self.find_bar.break_coalescing();
        if let Some(f) = self.dialogs.field_mut() {
            f.edit_mut().break_coalescing();
        }
        if finalized {
            (PaintDirty::Full, ImeAction::Complete)
        } else {
            (PaintDirty::None, ImeAction::None)
        }
    }

    fn finalize_active_ime_into(&mut self, editor: &mut Editor, turn: &mut UiTurn) {
        let (d, ime) = self.finalize_active_ime(editor);
        turn.dirty.merge(d);
        turn.ime.merge(ime);
    }

    // --- Privatized Widget Transitions ---

    pub(crate) fn open_find_bar(
        &mut self,
        editor: &mut Editor,
        expand_replace: Option<bool>,
        now: Instant,
        reduce_motion: bool,
    ) -> (bool, UiTurn) {
        let mut turn = UiTurn::default();
        self.finalize_active_ime_into(editor, &mut turn);
        let seed = (self.normal_focus == NormalFocus::Editor
            && !self.dialogs.is_interactive()
            && !self.menus.is_active())
        .then(|| editor.single_line_selection_for_find())
        .flatten();
        let seeded = seed.is_some();
        self.find_bar.open(expand_replace, seed, now, reduce_motion);
        self.set_normal_focus(NormalFocus::FindQuery);
        self.caret.reset(now);
        turn.dirty.mark_paint();
        (seeded, turn)
    }

    pub(crate) fn close_find_bar(
        &mut self,
        editor: &mut Editor,
        now: Instant,
        reduce_motion: bool,
    ) -> UiTurn {
        let mut turn = UiTurn::default();
        if !self.find_bar.is_open() {
            return turn;
        }
        self.finalize_active_ime_into(editor, &mut turn);
        self.find_bar.close(now, reduce_motion);
        self.set_normal_focus(NormalFocus::Editor);
        if self.menus.is_find_options_open() {
            self.menus.dismiss_immediate();
            if self.capture == Some(Capture::MenuDrag) {
                self.capture = None;
            }
        }
        if self.capture.is_some_and(capture_is_find) {
            self.capture = None;
        }
        self.caret.reset(now);
        turn.dirty.mark_paint();
        turn
    }

    fn set_find_expanded(&mut self, expanded: bool, editor: &mut Editor) -> UiTurn {
        let mut turn = UiTurn::default();
        self.find_bar.set_expanded(expanded);
        if !expanded {
            if self.normal_focus == NormalFocus::FindReplace {
                self.finalize_active_ime_into(editor, &mut turn);
                self.set_normal_focus(NormalFocus::FindQuery);
            }
            if self.capture.is_some_and(capture_is_find_replace) {
                self.capture = None;
            }
        }
        turn.dirty.mark_paint();
        turn
    }

    pub(crate) fn focus_find_query_if_open(&mut self, now: Instant) -> PaintDirty {
        if self.find_bar.is_open() {
            self.set_normal_focus(NormalFocus::FindQuery);
            self.caret.reset(now);
            PaintDirty::Full
        } else {
            PaintDirty::None
        }
    }

    pub(crate) fn focus_find_query_if_editor(&mut self) -> PaintDirty {
        if self.find_bar.is_open() && self.normal_focus == NormalFocus::Editor {
            self.set_normal_focus(NormalFocus::FindQuery);
            PaintDirty::Full
        } else {
            PaintDirty::None
        }
    }

    pub(crate) fn on_tab_activated(
        &mut self,
        editor: &mut Editor,
        now: Instant,
        reduce_motion: bool,
    ) -> UiTurn {
        self.find_bar.clear_notice();
        let turn = if editor.edit().is_empty() && self.find_bar.is_open() {
            self.close_find_bar(editor, now, reduce_motion)
        } else {
            UiTurn::default()
        };
        self.set_normal_focus(NormalFocus::Editor);
        self.caret.reset(now);
        turn
    }

    pub(crate) fn has_queued_dialog(&self) -> bool {
        self.dialogs.has_queued()
    }

    pub(crate) fn clear_closing_dialog(&mut self) {
        self.dialogs.clear_closing_active();
    }

    pub(crate) fn promote_queued_dialog(&mut self, now: Instant, reduce_motion: bool) -> bool {
        self.dialogs.promote_next(now, reduce_motion)
    }

    pub(crate) fn open_dialog(
        &mut self,
        kind: DialogKind,
        owner_tab: Option<TabId>,
        show_focus_ring: bool,
        defer: bool,
        now: Instant,
        reduce_motion: bool,
    ) {
        self.dialogs
            .open_for_tab(kind, owner_tab, show_focus_ring, defer, now, reduce_motion);
    }

    pub(crate) fn dismiss_dialog_for_tab(
        &mut self,
        tab_id: TabId,
        now: Instant,
        reduce_motion: bool,
    ) -> ImeAction {
        let ime = self.dialogs.dismiss_for_tab(tab_id, now, reduce_motion);
        if !self.dialogs.is_interactive() && self.capture.is_some_and(Capture::is_dialog) {
            self.capture = None;
        }
        ime
    }

    fn dismiss_menus_immediate(&mut self) -> bool {
        let changed = self.menus.dismiss_immediate();
        if self.capture == Some(Capture::MenuDrag) {
            self.capture = None;
        }
        changed
    }

    pub(crate) fn cancel_alt_tap(&mut self) {
        self.menus.cancel_alt_tap();
    }

    pub(crate) fn clear_capture(&mut self) {
        self.capture = None;
    }

    // --- Tab Strip & Scrollbar Structural Bridges ---

    pub(crate) fn set_tab_drag_capture(&mut self, client_dip: (f32, f32)) {
        self.capture = Some(Capture::TabDrag);
        self.last_pointer_dip = client_dip;
    }

    pub(crate) fn clear_tab_drag_capture(&mut self) {
        if self.capture == Some(Capture::TabDrag) {
            self.capture = None;
        }
    }

    // --- Derived Visual Sync & Wake Demand ---

    pub(crate) fn sync_derived_visuals<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
    ) -> PaintDirty {
        let rm = view.metrics.reduce_motion;
        let now = view.now;
        let active_id = tabs.active().id;
        let editor = tabs.active_editor_mut();
        let woke = editor.take_scroll_woke();
        let mut full = if active_id != self.scrollbar_tab_id {
            self.scrollbars = ScrollbarState::default();
            self.scrollbar_tab_id = active_id;
            true
        } else if woke {
            self.scrollbars.wake(now, rm);
            true
        } else {
            false
        };
        let g = editor.scrollbar_geom(self.scrollbars.widen());
        full |= self.scrollbars.reconcile_visibility(g.any_shown());
        tabs.layout(view.width_dip(), now);
        let mut dirty = if full {
            PaintDirty::Full
        } else {
            PaintDirty::None
        };
        if self.shows_caret(view, tabs.active_editor())
            && self.caret.ensure_steady_if_expired(view.metrics, now)
        {
            dirty.mark_caret_blink();
        }
        dirty
    }

    pub(crate) fn wake_demand<T, O>(
        &self,
        view: &WindowViewCtx<'_>,
        tabs: &TabDeck<T, O>,
    ) -> WakeDemand {
        let now = view.now;
        let editor = tabs.active_editor();
        let g = editor.scrollbar_geom(self.scrollbars.widen());
        let mut d = self.scrollbars.wake_demand(now, g.any_shown());
        d.merge(tabs.wake_demand(view.width_dip(), now));
        d.merge(self.dialogs.wake_demand());
        d.merge(self.find_bar.wake_demand());
        d.merge(self.menus.wake_demand());

        if self.shows_caret(view, editor)
            && let Some(t) = self.caret.deadline(view.metrics, now)
        {
            d.merge(WakeDemand::at(t));
        }

        match self.capture {
            Some(Capture::EditorSelection {
                autoscroll_next: Some(t),
                ..
            })
            | Some(Capture::TabScrollRepeat { next: t, .. }) => d.merge(WakeDemand::at(t)),
            _ => {}
        }

        d
    }

    // --- Tick ---

    pub(crate) fn tick<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
    ) -> UiTurn {
        let mut resp = UiTurn::default();
        let now = view.now;
        let rm = view.metrics.reduce_motion;
        let w_dip = view.width_dip();

        let g = tabs.active_editor().scrollbar_geom(self.scrollbars.widen());
        let sb_changed = self.scrollbars.tick(now, rm, g.any_shown());

        let dlg_tick = self.dialogs.tick(now, rm);
        if dlg_tick.closed {
            resp.intents.push(UiIntent::DialogClosed);
        }

        let find_changed = self.find_bar.tick(now, rm);
        let menu_changed = self.menus.tick(view.ui_ctx());
        let tabs_changed = tabs.tick_with_edge_scroll(self.last_pointer_dip.0, w_dip, now, rm);

        let mut other_paint = false;
        if let Some(Capture::EditorSelection {
            mode,
            autoscroll_next: Some(next),
        }) = self.capture
            && now >= next
        {
            let (lx, ly) = self.last_pointer_dip;
            let next_dl = tabs
                .active_editor_mut()
                .autoscroll_tick(mode, lx, ly)
                .then(|| (next + Duration::from_millis(AUTOSCROLL_INTERVAL_MS)).max(now));
            if next_dl.is_some() {
                other_paint = true;
            }
            self.capture = Some(Capture::EditorSelection {
                mode,
                autoscroll_next: next_dl,
            });
        }

        if let Some(Capture::TabScrollRepeat { dir, next }) = self.capture
            && now >= next
        {
            if self.hovered == Some(ControlId::TabScroll(dir))
                && tabs.scroll_by_step(dir.sign() * TAB_SCROLL_STEP_DIP, w_dip, now, rm)
            {
                other_paint = true;
            }
            self.capture = Some(Capture::TabScrollRepeat {
                dir,
                next: now + Duration::from_millis(u64::from(TAB_SCROLL_REPEAT_MS)),
            });
        }

        if self.shows_caret(view, tabs.active_editor()) && self.caret.tick(view.metrics, now) {
            resp.dirty.mark_caret_blink();
        }

        if sb_changed || dlg_tick.changed || find_changed || menu_changed || other_paint {
            resp.dirty.mark_paint();
        } else if tabs_changed {
            resp.dirty.mark_title_bar();
        }
        resp
    }

    // --- Unified Event Dispatch ---

    pub(crate) fn handle_event<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
        event: UiEvent,
    ) -> UiTurn {
        match event {
            UiEvent::KeyDown {
                key,
                is_repeat,
                modifiers,
            } => self.on_key_down(view, tabs, key, is_repeat, modifiers),
            UiEvent::KeyUp { key } => self.on_key_up(view, tabs.active_editor_mut(), key),
            UiEvent::Char(ch) => self.on_char(view, tabs.active_editor_mut(), ch),
            UiEvent::ImeComposition(comp) => {
                self.on_ime_composition(view, tabs.active_editor_mut(), comp)
            }
            UiEvent::ImeEndComposition => self.on_ime_end_composition(view, tabs.active_editor_mut()),
            UiEvent::MouseWheel {
                horizontal,
                delta,
                client_px,
                modifiers,
            } => self.on_mouse_wheel(view, tabs, horizontal, delta, client_px, modifiers),
            UiEvent::PointerMove {
                zone,
                client_px,
                buttons,
                moved,
            } => {
                // Branch on non-client zone BEFORE client lost-button recovery (WM_NCMOUSEMOVE has no buttons).
                if zone != PointerZone::Client {
                    let mut turn = UiTurn {
                        os_default: true,
                        ..UiTurn::default()
                    };
                    if moved {
                        turn.dirty = self.on_nc_mouse_move(view, tabs, client_px);
                    }
                    return turn;
                }
                let Some(pt) = client_px else {
                    return UiTurn::default();
                };
                self.on_mouse_move(view, tabs, pt, buttons, moved)
            }
            UiEvent::PointerDown {
                zone,
                button,
                client_px,
                msg_time_ms,
                shift,
            } => {
                if zone != PointerZone::Client {
                    let btn = match zone {
                        PointerZone::Button(b) => Some(b),
                        _ => None,
                    };
                    return self.on_nc_lbutton_down(btn, zone == PointerZone::Caption);
                }
                let Some(pt) = client_px else {
                    return UiTurn::default();
                };
                match button {
                    MouseButton::Left => self.on_lbutton_down(view, tabs, pt, msg_time_ms, shift),
                    MouseButton::Middle => {
                        self.on_mbutton_down(view, tabs, pt);
                        UiTurn::default()
                    }
                    MouseButton::Right => self.on_rbutton_down(view, tabs, pt),
                }
            }
            UiEvent::PointerUp {
                zone,
                button,
                client_px,
            } => {
                if zone != PointerZone::Client {
                    let btn = match zone {
                        PointerZone::Button(b) => Some(b),
                        _ => None,
                    };
                    return self.on_nc_lbutton_up(btn);
                }
                let Some(pt) = client_px else {
                    return UiTurn::default();
                };
                self.on_mouse_up(view, tabs, button, pt)
            }
        }
    }

    // --- Reset Interaction ---

    pub(crate) fn reset_interaction<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
        scope: ResetScope,
    ) -> UiTurn {
        let mut resp = UiTurn::default();
        let rm = view.metrics.reduce_motion;
        let now = view.now;
        let w_dip = view.width_dip();

        // Scopes that must never tear down active capture, scrollbar/tab drag, or IME.
        match scope {
            ResetScope::PointerLeft => {
                let mut changed = self.set_hovered(None, rm, now);
                self.menus.cancel_submenu_timer();
                resp.tooltip.merge_op(TooltipOp::ClearHover);
                changed |= tabs.thaw_and_retarget(w_dip, now, rm);
                if changed {
                    resp.dirty.mark_paint();
                }
                return resp;
            }
            ResetScope::TransientPopups => {
                if self.dismiss_menus_immediate() {
                    resp.dirty.mark_paint();
                }
                resp.tooltip.merge_op(TooltipOp::ClearHover);
                return resp;
            }
            ResetScope::Resize => {
                if self.dismiss_menus_immediate() {
                    resp.dirty.mark_paint();
                }
                resp.tooltip.merge_op(TooltipOp::Hide);
                return resp;
            }
            ResetScope::Minimized => {
                let mut changed = self.dismiss_menus_immediate();
                changed |= self.set_hovered(None, rm, now);
                if changed {
                    resp.dirty.mark_paint();
                }
                resp.tooltip.merge_op(TooltipOp::Hide);
                return resp;
            }
            _ => {}
        }

        let mut visual_changed = false;
        let preserve_armed = scope == ResetScope::TabSwitch
            && self.capture == Some(Capture::TabDrag)
            && tabs.is_drag_armed();

        if self.scrollbars.is_dragging() {
            let (lx, ly) = self.last_pointer_dip;
            self.end_scrollbar_drag(tabs.active_editor_mut(), lx, ly, now, rm);
            visual_changed = true;
        }

        if !preserve_armed {
            visual_changed |= tabs.settle_drag(w_dip, now, rm);
            tabs.clear_drag();
            visual_changed |= self.capture.take().is_some();
        }

        if scope == ResetScope::CaptureLost {
            if visual_changed {
                resp.dirty.mark_paint();
            }
            return resp;
        }

        visual_changed |= self.set_hovered(None, rm, now);

        let editor = tabs.active_editor_mut();
        match scope {
            ResetScope::PointerLeft
            | ResetScope::TransientPopups
            | ResetScope::Resize
            | ResetScope::Minimized
            | ResetScope::CaptureLost => unreachable!(),
            ResetScope::TabSwitch => {
                self.clicks.clear();
                visual_changed |= self.dismiss_menus_immediate();
                resp.tooltip.merge_op(TooltipOp::Suppress);
                self.finalize_active_ime_into(editor, &mut resp);
            }
            ResetScope::ModalLoopEntered => {
                self.menus.cancel_alt_tap();
                visual_changed |= self.dismiss_menus_immediate();
                resp.tooltip.merge_op(TooltipOp::Hide);
            }
            ResetScope::Deactivate => {
                self.menus.cancel_alt_tap();
                visual_changed |= self.dismiss_menus_immediate();
                resp.tooltip.merge_op(TooltipOp::Hide);
                self.finalize_active_ime_into(editor, &mut resp);
                visual_changed |= tabs.thaw_and_retarget(w_dip, now, rm);
            }
            ResetScope::ModalDialogOpen => {
                self.clicks.clear();
                self.menus.cancel_alt_tap();
                visual_changed |= self.dismiss_menus_immediate();
                resp.tooltip.merge_op(TooltipOp::Hide);
                self.finalize_active_ime_into(editor, &mut resp);
                self.set_normal_focus(NormalFocus::Editor);
            }
        }
        if visual_changed {
            resp.dirty.mark_paint();
        }
        resp
    }

    // --- Prepare & Paint ---

    pub(crate) fn prepare_for_paint(
        &mut self,
        view: &WindowViewCtx<'_>,
        editor: &mut Editor,
    ) -> Option<Rect> {
        let area = view.editor_area();
        let ui = view.ui_ctx();
        self.find_bar.prepare_fields(area, ui);
        self.dialogs.prepare_field(ui);

        let fp = self.focus_presentation(view);
        if fp.show_doc_caret && editor.edit().shows_caret() {
            let r = editor.caret_rect_dip(view.metrics.caret_width_px, ui.scale);
            editor.prev_caret_rect = Some(r);
            Some(r)
        } else {
            editor.prev_caret_rect = None;
            None
        }
    }

    pub(crate) fn paint<T, O>(
        &self,
        ctx: &PaintCtx<'_>,
        view: &WindowViewCtx<'_>,
        tabs: &TabDeck<T, O>,
        p: WindowPaintState<'_>,
        tab_info: impl Fn(&TabEntry<T>) -> (&str, bool),
    ) {
        let w = view.width_dip();
        let h = view.height_dip();
        let hovered = self.hovered;
        let pressed = self.pressed();
        let theme = p.theme;
        let pal = theme.pal;
        let clip = p.clip;

        // Always clear inside DComp's updateRect clip (pixels inside a partial BeginDraw rect are undefined).
        if pal.high_contrast {
            ctx.clear(pal.layer);
        } else {
            ctx.clear(Color(0x00000000));
        }

        if clip
            .is_none_or(|c| c.intersect(Rect::new(0.0, 0.0, w, ChromeMetrics::TITLE_BAR_H)).is_some())
        {
            draw_title_bar(
                ctx,
                TitleBarView {
                    hovered,
                    pressed,
                    active: view.active,
                    maximized: view.maximized,
                },
                tabs,
                theme,
                w,
                tab_info,
            );
        }
        if clip.is_none_or(|c| {
            c.intersect(Rect::new(
                0.0,
                ChromeMetrics::TITLE_BAR_H,
                w,
                ChromeMetrics::MENU_BAR_H + ChromeMetrics::SEP_H,
            ))
            .is_some()
        }) {
            draw_menu_bar(
                ctx,
                MenuBarView {
                    hovered,
                    pressed,
                    open_trigger: self.menus.open_bar_trigger(),
                    focused_trigger: self.menus.focused_bar_trigger(),
                },
                theme,
                w,
            );
        }

        let area = view.editor_area();
        let caret_vis = self.caret.visible;
        let fp = self.focus_presentation(view);
        if let Some(ed_clip) = clip.map_or(Some(area), |c| c.intersect(area)) {
            tabs.active_editor().draw(
                ctx,
                EditorPaint {
                    pal,
                    show_selection: fp.show_selection,
                    show_caret: fp.show_doc_caret,
                    caret_visible: caret_vis,
                    caret_rect: p.doc_caret_rect,
                    clip: clip.map(|_| ed_clip),
                    scrollbars: &self.scrollbars,
                },
            );
        }

        if view.show_status_bar {
            let status_sep_y = (h - ChromeMetrics::STATUS_TOTAL_H).max(ChromeMetrics::EDITOR_TOP);
            if clip.is_none_or(|c| {
                c.intersect(Rect::new(0.0, status_sep_y, w, ChromeMetrics::STATUS_TOTAL_H))
                    .is_some()
            }) {
                draw_status_bar(ctx, &self.status_cache, pal, w, status_sep_y);
            }
        }

        let caret_w_dip = (view.metrics.caret_width_px as f32 / ctx.scale).max(1.0 / ctx.scale);
        if self.find_bar.is_visible()
            && clip.is_none_or(|c| {
                self.find_bar
                    .intersects_dirty(area, theme.fonts, ctx.scale, c)
            })
        {
            let q_foc = fp.allow_field_focus && self.normal_focus == NormalFocus::FindQuery;
            let r_foc = fp.allow_field_focus && self.normal_focus == NormalFocus::FindReplace;
            let opts_open = self.menus.is_find_options_open();
            self.find_bar.paint(
                ctx,
                FindBarPaint {
                    editor_area: area,
                    theme,
                    window_active: view.active,
                    query_focused: q_foc,
                    replace_focused: r_foc,
                    options_open: opts_open,
                    caret_visible: caret_vis,
                    caret_w_dip,
                    now: view.now,
                    hovered,
                    pressed,
                },
            );
        }

        if self.menus.has_visible_popup() {
            self.menus.paint(ctx, theme, view.now);
        }

        if self.dialogs.has_visible() {
            self.dialogs.paint(
                ctx,
                DialogPaint {
                    theme,
                    vp_w: w,
                    vp_h: h,
                    window_active: view.active,
                    caret_visible: caret_vis,
                    caret_w_dip,
                    now: view.now,
                    hovered,
                    pressed,
                },
            );
        }
    }

    // --- Shared Private Helpers ---

    fn set_normal_focus(&mut self, next: NormalFocus) {
        self.normal_focus = next;
    }

    fn focus_field(&mut self, fid: FieldId) {
        match fid {
            FieldId::FindQuery => self.set_normal_focus(NormalFocus::FindQuery),
            FieldId::FindReplace => self.set_normal_focus(NormalFocus::FindReplace),
            FieldId::DialogGoTo => {
                self.dialogs.set_focus(ControlId::Field(FieldId::DialogGoTo));
            }
        }
    }

    fn active_focus_control(&self, has_native_dialog: bool) -> ControlId {
        match self.focus_layer(has_native_dialog) {
            FocusLayer::Normal(NormalFocus::FindQuery) => ControlId::Field(FieldId::FindQuery),
            FocusLayer::Normal(NormalFocus::FindReplace) => ControlId::Field(FieldId::FindReplace),
            FocusLayer::Dialog => self.dialogs.focus().unwrap_or(ControlId::Editor),
            FocusLayer::Normal(NormalFocus::Editor)
            | FocusLayer::Menu
            | FocusLayer::NativeModal => ControlId::Editor,
        }
    }

    fn field_ref(&self, id: FieldId) -> Option<&SingleLineField> {
        match id {
            FieldId::FindQuery => self.find_bar.is_open().then_some(&self.find_bar.query),
            FieldId::FindReplace => (self.find_bar.is_open() && self.find_bar.is_expanded())
                .then_some(&self.find_bar.replace),
            FieldId::DialogGoTo => self.dialogs.field(),
        }
    }

    fn field_mut(&mut self, id: FieldId) -> Option<&mut SingleLineField> {
        match id {
            FieldId::FindQuery => self.find_bar.is_open().then_some(&mut self.find_bar.query),
            FieldId::FindReplace => (self.find_bar.is_open() && self.find_bar.is_expanded())
                .then_some(&mut self.find_bar.replace),
            FieldId::DialogGoTo => self.dialogs.field_mut(),
        }
    }

    fn field_rect(&self, id: FieldId, view: &WindowViewCtx<'_>) -> Option<Rect> {
        let ui = view.ui_ctx();
        match id {
            FieldId::FindQuery | FieldId::FindReplace => {
                self.find_bar.field_rect(id, view.editor_area(), ui)
            }
            FieldId::DialogGoTo => self.dialogs.field_rect(ui),
        }
    }

    fn set_hovered(&mut self, next: Option<ControlId>, rm: bool, now: Instant) -> bool {
        let mut changed = self.hovered != next;
        self.hovered = next;
        let hv = next == Some(ControlId::Scrollbar(ScrollbarAxis::Vertical));
        let hh = next == Some(ControlId::Scrollbar(ScrollbarAxis::Horizontal));
        if self.scrollbars.set_hover(hv, hh, now, rm) {
            changed = true;
        }
        changed
    }

    fn apply_editor_outcome(
        &mut self,
        editor: &mut Editor,
        outcome: EditOutcome,
        now: Instant,
        resp: &mut UiTurn,
    ) {
        if matches!(outcome, EditOutcome::LimitExceeded) {
            if editor.edit().is_composing() {
                let c = editor.run_edit(TextEdit::ime_cancel);
                if c.should_reveal() {
                    editor.reveal_caret_after_edit();
                }
            }
            self.caret.reset(now);
            resp.intents.push(UiIntent::DocumentEdited {
                limit_exceeded: true,
                now_empty: editor.edit().is_empty(),
            });
            return;
        }
        if !outcome.should_reveal() {
            return;
        }
        editor.reveal_caret_after_edit();
        if outcome.is_edited() {
            let now_empty = editor.edit().is_empty();
            resp.intents.push(UiIntent::DocumentEdited {
                limit_exceeded: false,
                now_empty,
            });
        }
        self.caret.reset(now);
        resp.dirty.mark_paint();
    }

    fn cancel_focused_ime(
        &mut self,
        view: &WindowViewCtx<'_>,
        editor: &mut Editor,
        resp: &mut UiTurn,
    ) -> bool {
        let (out, r) =
            self.edit_focused(editor, view.has_native_dialog, view.now, TextEdit::ime_cancel);
        resp.merge(r);
        if out.should_reveal() {
            resp.ime.merge(ImeAction::Cancel);
            true
        } else {
            false
        }
    }

    fn apply_menu_outcome(&mut self, out: MenuOutcome, resp: &mut UiTurn) {
        match out.capture {
            MenuCapture::Start => self.capture = Some(Capture::MenuDrag),
            MenuCapture::Release => {
                if self.capture == Some(Capture::MenuDrag) {
                    self.capture = None;
                }
            }
            MenuCapture::None => {}
        }
        if out.changed {
            if self.menus.is_bar_active() {
                self.set_normal_focus(NormalFocus::Editor);
            } else if self.menus.is_find_options_open() && self.find_bar.is_open() {
                self.set_normal_focus(NormalFocus::FindQuery);
            }
            if self.menus.is_active() {
                resp.tooltip.merge_op(TooltipOp::Suppress);
            }
            resp.dirty.mark_paint();
        }
        if let Some(cmd) = out.command {
            resp.intents.push(UiIntent::Command(cmd));
        }
    }

    fn apply_dialog_button_outcome(
        &mut self,
        out: DialogButtonOutcome,
        now: Instant,
        resp: &mut UiTurn,
    ) {
        resp.ime.merge(out.ime);
        if out.changed || out.resolved.is_some() {
            if self.capture.is_some_and(Capture::is_dialog) {
                self.capture = None;
            }
            if out.resolved.is_none() {
                self.caret.reset(now);
            }
            resp.dirty.mark_paint();
        }
        if let Some((result, owner_tab)) = out.resolved {
            resp.intents
                .push(UiIntent::DialogResolved { owner_tab, result });
        }
        if out.closed {
            resp.intents.push(UiIntent::DialogClosed);
        }
    }
}

fn capture_is_find(cap: Capture) -> bool {
    match cap {
        Capture::FieldDrag {
            field: FieldId::FindQuery | FieldId::FindReplace,
            ..
        } => true,
        Capture::Click { target, .. } => matches!(
            target,
            ControlId::Find(_)
                | ControlId::FindCard
                | ControlId::Field(FieldId::FindQuery | FieldId::FindReplace)
                | ControlId::FieldClear(FieldId::FindQuery | FieldId::FindReplace)
        ),
        _ => false,
    }
}

fn capture_is_find_replace(cap: Capture) -> bool {
    match cap {
        Capture::FieldDrag {
            field: FieldId::FindReplace,
            ..
        } => true,
        Capture::Click { target, .. } => matches!(
            target,
            ControlId::Find(FindBtn::ReplaceOne | FindBtn::ReplaceAll)
                | ControlId::Field(FieldId::FindReplace)
                | ControlId::FieldClear(FieldId::FindReplace)
        ),
        _ => false,
    }
}
