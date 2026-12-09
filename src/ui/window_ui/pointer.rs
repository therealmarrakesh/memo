use std::borrow::Cow;
use std::time::{Duration, Instant};

use crate::geom::{PointPx, Rect};
use crate::input::{
    CaptionBtn, CursorKind, ImeAction, Modifiers, MouseButton, NcHit, PointerButtons,
};
use crate::ui::chrome::{classify_nchittest_dip, emit_hits as emit_chrome_hits};
use crate::ui::editor::{AUTOSCROLL_EDGE_DIP, AUTOSCROLL_INTERVAL_MS, Editor, text_viewport};
use crate::ui::menu::MenuManager;
use crate::ui::scrollbar::ScrollbarPress;
use crate::ui::tabs::{
    TAB_SCROLL_REPEAT_INITIAL_MS, TAB_SCROLL_STEP_DIP, TabDeck, TabDragOutcome, TabStripLayout,
};
use crate::ui::{
    Capture, ChromeMetrics, Command, ControlId, CtrlTapOp, FieldId, FindBtn, PaintDirty, ScrollDir,
    ScrollbarAxis, TabId, TooltipEffect, TooltipOp,
};

use super::{
    FindIntent, HoverTooltip, HoverUpdate, NormalFocus, PointerLayer, PointerLocation, ResetScope,
    TabDragIntent, UiIntent, UiTurn, WindowUi, WindowViewCtx,
};

struct ClickTarget {
    button: MouseButton,
    target: ControlId,
    anchor: Option<(f32, f32)>,
    hit_rect: Rect,
}

impl WindowUi {
    // --- Pointer & Non-Client Events ---

    pub(super) fn on_mouse_wheel<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
        is_hwheel: bool,
        raw_delta: f32,
        pt: PointPx,
        m: Modifiers,
    ) -> UiTurn {
        let mut turn = UiTurn {
            tooltip: TooltipEffect {
                op: TooltipOp::None,
                ctrl_tap: CtrlTapOp::Cancel,
            },
            ..UiTurn::default()
        };
        self.menus.cancel_alt_tap();
        if !matches!(self.pointer_layer(view.has_native_dialog), PointerLayer::Normal) {
            return turn;
        }
        let scale = view.scale();
        let x = pt.x as f32 / scale;
        let y = pt.y as f32 / scale;
        let (dx, dy) = if is_hwheel {
            (raw_delta, 0.0)
        } else {
            (0.0, raw_delta)
        };
        let w_dip = view.width_dip();
        let now = view.now;
        let rm = view.metrics.reduce_motion;

        // Tab-strip wheel scrolling: consumes only when overflowing and not dragging.
        if y < ChromeMetrics::TITLE_BAR_H
            && !m.ctrl
            && !m.alt
            && !m.win
            && !tabs.is_dragging_in_strip()
            && tabs.layout(w_dip, now).list_rect.contains(x, y)
            && tabs.scroll_by_wheel((dx, dy), view.metrics.wheel_scroll_lines, w_dip, now, rm)
        {
            turn.dirty = PaintDirty::Full;
            return turn;
        }

        let editor = tabs.active_editor_mut();
        let area = view.editor_area();
        if m.ctrl {
            if !m.alt && !m.shift && !m.win && !is_hwheel && area.contains(x, y) {
                let next_zoom = if raw_delta > 0.0 {
                    editor.zoom_pct().saturating_add(10)
                } else {
                    editor.zoom_pct().saturating_sub(10)
                };
                if editor.set_zoom(next_zoom) {
                    turn.dirty = PaintDirty::Full;
                }
            }
            return turn;
        }

        if editor.scroll_wheel(
            dx,
            dy,
            m.shift,
            view.metrics.wheel_scroll_lines,
            view.metrics.wheel_scroll_chars,
        ) {
            turn.dirty = PaintDirty::Full;
        }
        turn
    }

    pub(super) fn on_nc_mouse_move<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
        client_px: Option<PointPx>,
    ) -> PaintDirty {
        self.menus.cancel_submenu_timer();
        let scale = view.scale();
        let w_dip = view.width_dip();
        let now = view.now;
        let in_strip = client_px.is_some_and(|pt| {
            tabs.layout(w_dip, now)
                .is_in_strip_area(pt.x as f32 / scale, pt.y as f32 / scale)
        });
        if !in_strip && tabs.thaw_and_retarget(w_dip, now, view.metrics.reduce_motion) {
            PaintDirty::TitleBar
        } else {
            PaintDirty::None
        }
    }

    pub(super) fn on_nc_lbutton_down(
        &mut self,
        btn: Option<CaptionBtn>,
        is_caption: bool,
    ) -> UiTurn {
        let mut turn = UiTurn::default();
        if is_caption {
            if self.dismiss_menus_immediate() {
                turn.dirty.mark_paint();
            }
            turn.tooltip.merge_op(TooltipOp::ClearHover);
            turn.os_default = true;
            return turn;
        }
        if let Some(btn) = btn {
            if self.capture.is_some() {
                return turn;
            }
            self.dismiss_menus_immediate();
            turn.tooltip.merge_op(TooltipOp::Hide);
            self.capture = Some(Capture::Click {
                button: MouseButton::Left,
                target: ControlId::Caption(btn),
                anchor: None,
            });
            turn.dirty.mark_paint();
            return turn;
        }
        turn.os_default = true;
        turn
    }

    pub(super) fn on_nc_lbutton_up(&mut self, btn: Option<CaptionBtn>) -> UiTurn {
        let mut turn = UiTurn::default();
        let Some(btn) = btn else {
            turn.os_default = true;
            return turn;
        };
        let id = ControlId::Caption(btn);
        let fire = matches!(
            self.capture,
            Some(Capture::Click {
                button: MouseButton::Left,
                target,
                ..
            }) if target == id
        );
        if self.capture.is_some_and(|c| c.button() == MouseButton::Left) {
            self.capture = None;
        }
        turn.dirty.mark_paint();
        if fire {
            turn.intents.push(UiIntent::Caption(btn));
        }
        turn
    }

    pub(super) fn on_mouse_move<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
        client_px: PointPx,
        buttons: PointerButtons,
        pointer_moved: bool,
    ) -> UiTurn {
        let mut resp = UiTurn::default();
        let scale = view.scale();
        let x = client_px.x as f32 / scale;
        let y = client_px.y as f32 / scale;
        self.last_pointer_dip = (x, y);

        // Run lost-button recovery unconditionally before gating on physical motion.
        if let Some(cap) = self.capture {
            let down = match cap.button() {
                MouseButton::Left => buttons.left,
                MouseButton::Middle => buttons.middle,
                MouseButton::Right => buttons.right,
            };
            if !down {
                let r = self.reset_interaction(view, tabs, ResetScope::CaptureLost);
                resp.merge(r);
                resp.dirty.mark_paint();
            }
        }

        if !pointer_moved || view.has_native_dialog {
            return resp;
        }

        if self.pointer_layer(false) == PointerLayer::Menu {
            let state = self.cmd_state(view, tabs.active_editor());
            let ui = view.ui_ctx();
            let out = self
                .menus
                .handle_mouse_move((x, y), state, view.metrics.menu_show_delay_ms, ui);
            self.apply_menu_outcome(out, &mut resp);
            return resp;
        }

        let w_dip = view.width_dip();
        let now = view.now;
        let rm = view.metrics.reduce_motion;

        match self.capture {
            Some(Capture::FieldDrag { field: fid, mode }) => {
                if let Some(r) = self.field_rect(fid, view)
                    && self
                        .field_mut(fid)
                        .is_some_and(|f| f.on_drag_move(mode, x, r, view.fonts))
                {
                    resp.dirty.mark_paint();
                }
                return resp;
            }
            Some(Capture::TabDrag) => {
                let step = tabs.step_drag_move(x, y, w_dip, now, rm);
                if let Some(origin_idx) = step.entered_origin_idx {
                    resp.intents
                        .push(UiIntent::TabDrag(TabDragIntent::EnterInStripDrag {
                            origin_idx,
                        }));
                }
                match step.outcome {
                    TabDragOutcome::None => {}
                    TabDragOutcome::Moved => resp.dirty.mark_title_bar(),
                    TabDragOutcome::StartLoneTearOff {
                        tab_id,
                        origin_idx,
                        grab_ratio,
                        grab_y,
                    } => resp
                        .intents
                        .push(UiIntent::TabDrag(TabDragIntent::StartLoneTearOff {
                            tab_id,
                            origin_idx,
                            grab_ratio,
                            grab_y,
                        })),
                    TabDragOutcome::LeaveStrip {
                        tab_id,
                        grab_ratio,
                        grab_y,
                    } => resp
                        .intents
                        .push(UiIntent::TabDrag(TabDragIntent::LeaveStrip {
                            tab_id,
                            grab_ratio,
                            grab_y,
                        })),
                }
                return resp;
            }
            Some(Capture::Scrollbar) => {
                if self.drag_scrollbar(tabs.active_editor_mut(), x, y) {
                    resp.dirty.mark_paint();
                }
                return resp;
            }
            Some(Capture::EditorSelection {
                mode,
                autoscroll_next,
            }) => {
                let changed = tabs.active_editor_mut().mouse_drag(mode, x, y);
                let vp = text_viewport(view.editor_area());
                let in_edge = y < vp.y + AUTOSCROLL_EDGE_DIP
                    || y > vp.bottom() - AUTOSCROLL_EDGE_DIP
                    || (!view.word_wrap
                        && (x < vp.x + AUTOSCROLL_EDGE_DIP || x > vp.right() - AUTOSCROLL_EDGE_DIP));
                let next_dl = if in_edge {
                    Some(
                        autoscroll_next
                            .unwrap_or(now + Duration::from_millis(AUTOSCROLL_INTERVAL_MS)),
                    )
                } else {
                    None
                };
                self.capture = Some(Capture::EditorSelection {
                    mode,
                    autoscroll_next: next_dl,
                });
                if changed {
                    resp.dirty.mark_paint();
                }
                return resp;
            }
            _ => {}
        }

        // Thaw frozen tab strip if pointer moved outside strip area.
        if !self.dialogs.has_visible() && self.capture.is_none() {
            let in_strip = tabs.layout(w_dip, now).is_in_strip_area(x, y);
            if !in_strip && tabs.thaw_and_retarget(w_dip, now, rm) {
                tabs.layout(w_dip, now);
                resp.dirty.mark_title_bar();
            }
        }
        resp
    }

    pub(super) fn on_lbutton_down<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
        client_px: PointPx,
        msg_time: u32,
        shift: bool,
    ) -> UiTurn {
        let mut resp = UiTurn::default();
        if self.capture.is_some() || view.has_native_dialog {
            return resp;
        }
        self.menus.cancel_alt_tap();
        resp.tooltip.ctrl_tap = CtrlTapOp::Cancel;
        resp.tooltip.merge_op(TooltipOp::Suppress);

        let scale = view.scale();
        let x = client_px.x as f32 / scale;
        let y = client_px.y as f32 / scale;
        self.last_pointer_dip = (x, y);
        let now = view.now;
        let rm = view.metrics.reduce_motion;

        if !self.dialogs.has_visible() {
            if !self.menus.is_active() && MenuManager::hits_bar_trigger(view.ui_ctx(), x, y) {
                self.finalize_active_ime_into(tabs.active_editor_mut(), &mut resp);
            }
            let state = self.cmd_state(view, tabs.active_editor());
            let menu_out = self.menus.handle_lbutton_down((x, y), state, view.ui_ctx());
            let pass_through = menu_out.pass_through;
            let has_cmd = menu_out.command.is_some();
            self.apply_menu_outcome(menu_out, &mut resp);
            if !pass_through || has_cmd {
                return resp;
            }
        }

        let hit = self.hit_test_at(view, tabs, x, y);
        if self.dialogs.is_interactive() {
            self.dialogs.hide_focus_ring();
        }

        match hit {
            Some((ControlId::DialogScrim, _)) => {
                if self.dialogs.is_interactive() {
                    self.capture = Some(Capture::Click {
                        button: MouseButton::Left,
                        target: ControlId::DialogScrim,
                        anchor: None,
                    });
                }
            }
            Some((ControlId::FindCard, _)) => {
                self.capture = Some(Capture::Click {
                    button: MouseButton::Left,
                    target: ControlId::FindCard,
                    anchor: None,
                });
                resp.dirty.mark_paint();
            }
            Some((id @ ControlId::Field(fid), rect)) => {
                self.finalize_active_ime_into(tabs.active_editor_mut(), &mut resp);
                self.focus_field(fid);
                let click_count =
                    self.clicks
                        .record(id, client_px.x, client_px.y, msg_time, shift, view.metrics);
                if let Some(f) = self.field_mut(fid) {
                    let mode = f.on_lbutton_down(x, rect, view.fonts, shift, click_count);
                    self.capture = Some(Capture::FieldDrag { field: fid, mode });
                }
                self.caret.reset(now);
                resp.dirty.mark_paint();
            }
            Some((
                id @ (ControlId::FieldClear(_)
                | ControlId::Find(_)
                | ControlId::DialogBtn(_)
                | ControlId::ThemeToggle
                | ControlId::TabClose(_)
                | ControlId::NewTab),
                _,
            )) => {
                if let ControlId::FieldClear(fid) = id
                    && self.active_focus_control(view.has_native_dialog) != ControlId::Field(fid)
                {
                    self.finalize_active_ime_into(tabs.active_editor_mut(), &mut resp);
                    self.focus_field(fid);
                }
                self.capture = Some(Capture::Click {
                    button: MouseButton::Left,
                    target: id,
                    anchor: None,
                });
                if matches!(id, ControlId::FieldClear(_) | ControlId::Find(_)) {
                    self.caret.reset(now);
                }
                resp.dirty.mark_paint();
            }
            Some((ControlId::Tab(tid), _)) => {
                let slot_opt = tabs
                    .cached_layout()
                    .tabs
                    .iter()
                    .find(|s| s.tab_id == tid)
                    .copied();
                if let Some(slot) = slot_opt {
                    if view.can_drag_tab {
                        tabs.arm_drag(tid, slot.index, slot.rect, x, y);
                        self.capture = Some(Capture::TabDrag);
                    }
                    if tabs.ensure_tab_visible(slot.index, view.width_dip(), now, rm) {
                        resp.dirty.mark_paint();
                    }
                    if slot.index != tabs.active_index() {
                        resp.intents.push(UiIntent::ActivateTab(slot.index));
                    }
                }
            }
            Some((ControlId::TabScroll(dir), _)) => {
                let enabled = match dir {
                    ScrollDir::Back => tabs.cached_layout().back_enabled,
                    ScrollDir::Forward => tabs.cached_layout().fwd_enabled,
                };
                if enabled {
                    tabs.scroll_by_step(
                        dir.sign() * TAB_SCROLL_STEP_DIP,
                        view.width_dip(),
                        now,
                        rm,
                    );
                    self.capture = Some(Capture::TabScrollRepeat {
                        dir,
                        next: now + Duration::from_millis(u64::from(TAB_SCROLL_REPEAT_INITIAL_MS)),
                    });
                    resp.dirty.mark_paint();
                }
            }
            Some((ControlId::Scrollbar(_), _)) => {
                if self.begin_scrollbar_press(tabs.active_editor_mut(), x, y, now, rm) {
                    self.capture = self.scrollbars.is_dragging().then_some(Capture::Scrollbar);
                    resp.dirty.mark_paint();
                }
            }
            Some((ControlId::Editor, _)) => {
                let editor = tabs.active_editor_mut();
                self.finalize_active_ime_into(editor, &mut resp);
                self.set_normal_focus(NormalFocus::Editor);
                let click_count = self.clicks.record(
                    ControlId::Editor,
                    client_px.x,
                    client_px.y,
                    msg_time,
                    shift,
                    view.metrics,
                );
                let mode = editor.mouse_down(x, y, click_count, shift);
                self.caret.reset(now);
                self.capture = Some(Capture::EditorSelection {
                    mode,
                    autoscroll_next: None,
                });
                resp.dirty.mark_paint();
            }
            Some((ControlId::MenuTrigger(_) | ControlId::Caption(_), _)) | None => {}
        }
        resp
    }

    pub(super) fn on_mbutton_down<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
        client_px: PointPx,
    ) {
        if view.has_native_dialog
            || self.dialogs.has_visible()
            || self.menus.is_active()
            || self.capture.is_some()
            || tabs.is_any_lifted()
        {
            return;
        }
        let scale = view.scale();
        let x = client_px.x as f32 / scale;
        let y = client_px.y as f32 / scale;
        if let Some(tid) = self
            .hit_test_at(view, tabs, x, y)
            .and_then(|(id, _)| id.tab_id())
        {
            self.capture = Some(Capture::Click {
                button: MouseButton::Middle,
                target: ControlId::Tab(tid),
                anchor: None,
            });
        }
    }

    pub(super) fn on_rbutton_down<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
        client_px: PointPx,
    ) -> UiTurn {
        let mut resp = UiTurn::default();
        if self.capture.is_some() {
            return resp;
        }
        self.menus.cancel_alt_tap();
        resp.tooltip.ctrl_tap = CtrlTapOp::Cancel;
        resp.tooltip.merge_op(TooltipOp::Suppress);
        if view.has_native_dialog || self.dialogs.has_visible() {
            return resp;
        }
        if self.menus.is_active() {
            self.dismiss_menus_immediate();
            resp.dirty.mark_paint();
        }
        let scale = view.scale();
        let x = client_px.x as f32 / scale;
        let y = client_px.y as f32 / scale;
        if !matches!(
            self.hit_test_at(view, tabs, x, y),
            Some((ControlId::Editor | ControlId::Scrollbar(_), _))
        ) {
            return resp;
        }
        let editor = tabs.active_editor_mut();
        self.finalize_active_ime_into(editor, &mut resp);
        self.set_normal_focus(NormalFocus::Editor);
        if !editor.is_point_inside_selection(x, y) {
            editor.mouse_down(x, y, 1, false);
            self.caret.reset(view.now);
        }
        self.capture = Some(Capture::Click {
            button: MouseButton::Right,
            target: ControlId::Editor,
            anchor: Some((x, y)),
        });
        resp.dirty.mark_paint();
        resp
    }

    pub(super) fn on_mouse_up<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
        button: MouseButton,
        client_px: PointPx,
    ) -> UiTurn {
        let mut resp = UiTurn::default();
        let scale = view.scale();
        let x = client_px.x as f32 / scale;
        let y = client_px.y as f32 / scale;
        let now = view.now;
        let rm = view.metrics.reduce_motion;

        if button == MouseButton::Left && self.pointer_layer(view.has_native_dialog) == PointerLayer::Menu {
            let out = self.menus.handle_lbutton_up((x, y), view.ui_ctx());
            self.apply_menu_outcome(out, &mut resp);
            return resp;
        }

        let Some(cap) = self.capture else {
            return resp;
        };
        if cap.button() != button {
            return resp;
        }
        self.capture = None;
        resp.dirty.mark_paint();

        match cap {
            Capture::TabDrag | Capture::TabScrollRepeat { .. } => {
                tabs.settle_drag(view.width_dip(), now, rm);
            }
            Capture::Scrollbar => {
                self.end_scrollbar_drag(tabs.active_editor_mut(), x, y, now, rm);
            }
            Capture::EditorSelection { .. } | Capture::FieldDrag { .. } | Capture::MenuDrag => {}
            Capture::Click {
                button,
                target,
                anchor,
            } => {
                let hit = self.hit_test_at(view, tabs, x, y);
                let raw_id = hit.map(|(id, _)| id);
                let hit_rect = hit.map_or(Rect::default(), |(_, r)| r);
                let matched = match (button, target) {
                    (MouseButton::Middle, ControlId::Tab(tid)) => {
                        raw_id.and_then(ControlId::tab_id) == Some(tid)
                    }
                    (MouseButton::Right, ControlId::Editor) => {
                        matches!(raw_id, Some(ControlId::Editor | ControlId::Scrollbar(_)))
                    }
                    _ => raw_id == Some(target),
                };
                if matched {
                    self.dispatch_click(
                        view,
                        tabs.active_editor_mut(),
                        ClickTarget {
                            button,
                            target,
                            anchor,
                            hit_rect,
                        },
                        &mut resp,
                    );
                }
            }
        }
        resp
    }

    fn dispatch_click(
        &mut self,
        view: &WindowViewCtx<'_>,
        editor: &mut Editor,
        click: ClickTarget,
        resp: &mut UiTurn,
    ) {
        let ClickTarget {
            button,
            target,
            anchor,
            hit_rect,
        } = click;
        let now = view.now;
        let rm = view.metrics.reduce_motion;
        match (button, target) {
            (MouseButton::Middle, ControlId::Tab(id))
            | (MouseButton::Left, ControlId::TabClose(id)) => {
                resp.intents.push(UiIntent::CloseTab(id));
            }
            (MouseButton::Right, ControlId::Editor) => {
                let Some(anchor) = anchor else {
                    return;
                };
                if view.has_native_dialog || self.dialogs.has_visible() {
                    return;
                }
                let state = self.cmd_state(view, editor);
                let out = self
                    .menus
                    .open_context_menu(anchor, state, false, view.ui_ctx());
                self.apply_menu_outcome(out, resp);
            }
            (MouseButton::Left, ControlId::NewTab) => {
                resp.intents.push(UiIntent::Command(Command::NewTab));
            }
            (MouseButton::Left, ControlId::ThemeToggle) => {
                resp.intents.push(UiIntent::Command(Command::ToggleTheme));
            }
            (MouseButton::Left, ControlId::Caption(btn)) => {
                resp.intents.push(UiIntent::Caption(btn));
            }
            (MouseButton::Left, ControlId::Find(btn)) => match btn {
                FindBtn::QuerySearch | FindBtn::Next => {
                    resp.intents.push(UiIntent::Command(Command::FindNext));
                }
                FindBtn::Prev => {
                    resp.intents.push(UiIntent::Command(Command::FindPrev));
                }
                FindBtn::ReplaceOne => {
                    resp.intents.push(UiIntent::Find(FindIntent::ReplaceOne));
                }
                FindBtn::ReplaceAll => {
                    resp.intents.push(UiIntent::Find(FindIntent::ReplaceAll));
                }
                FindBtn::Close => {
                    let r = self.close_find_bar(editor, now, rm);
                    resp.merge(r);
                }
                FindBtn::Options => {
                    let out = if self.menus.is_find_options_open() {
                        self.menus.dismiss(now, rm)
                    } else {
                        self.finalize_active_ime_into(editor, resp);
                        let state = self.cmd_state(view, editor);
                        self.menus
                            .open_find_options(hit_rect, state, view.ui_ctx())
                    };
                    self.apply_menu_outcome(out, resp);
                }
                FindBtn::Chevron => {
                    let r = self.set_find_expanded(!self.find_bar.is_expanded(), editor);
                    resp.merge(r);
                }
            },
            (MouseButton::Left, ControlId::FieldClear(fid)) => {
                if let Some(f) = self.field_mut(fid) {
                    if f.ime_cancel() || fid != FieldId::DialogGoTo {
                        resp.ime.merge(ImeAction::Cancel);
                    }
                    f.clear_programmatic();
                    self.focus_field(fid);
                    self.on_field_edited(fid, resp);
                    self.caret.reset(now);
                    resp.dirty.mark_paint();
                }
            }
            (MouseButton::Left, ControlId::DialogBtn(idx)) => {
                let out = self.dialogs.activate_button(idx, now, rm);
                self.apply_dialog_button_outcome(out, now, resp);
            }
            _ => {}
        }
    }

    // --- Hit-Testing, Hover, Cursor, & Tooltip Text ---

    pub(crate) fn classify_interior_nchittest(
        &self,
        has_native_dialog: bool,
        strip: &TabStripLayout,
        w_dip: f32,
        x: f32,
        y: f32,
    ) -> NcHit {
        if y >= ChromeMetrics::TITLE_BAR_H
            || self.pointer_layer(has_native_dialog) != PointerLayer::Normal
        {
            return NcHit::Client;
        }
        classify_nchittest_dip(w_dip, strip, x, y)
    }

    fn hit_test_at<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
        x: f32,
        y: f32,
    ) -> Option<(ControlId, Rect)> {
        let ui = view.ui_ctx();
        let area = view.editor_area();
        let focus = self.active_focus_control(view.has_native_dialog);
        let g = tabs.active_editor().scrollbar_geom(self.scrollbars.widen());
        tabs.layout(view.width_dip(), ui.now);
        let sb_vis = self.scrollbars.is_visible();
        self.hits.clear();
        match self.pointer_layer(view.has_native_dialog) {
            PointerLayer::NativeModal => return None,
            PointerLayer::Dialog => {
                self.dialogs.emit_hits(ui, &mut self.hits);
                return self.hits.hit_test(x, y);
            }
            PointerLayer::Menu | PointerLayer::Normal => {}
        }
        self.hits.push(ControlId::Editor, area);
        if sb_vis {
            g.emit_hits(&mut self.hits);
        }
        emit_chrome_hits(ui, tabs, &mut self.hits);
        self.find_bar.emit_hits(area, ui, focus, &mut self.hits);
        self.hits.hit_test(x, y)
    }

    pub(crate) fn client_cursor<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
        client_dip: Option<(f32, f32)>,
    ) -> Option<CursorKind> {
        if let Some(cap) = self.capture {
            if matches!(
                self.pointer_layer(view.has_native_dialog),
                PointerLayer::NativeModal | PointerLayer::Menu
            ) {
                return Some(CursorKind::Arrow);
            }
            return Some(match cap {
                Capture::EditorSelection { .. }
                | Capture::FieldDrag { .. }
                | Capture::Click {
                    target: ControlId::Editor | ControlId::Field(_),
                    ..
                } => CursorKind::IBeam,
                _ => CursorKind::Arrow,
            });
        }
        let (x, y) = client_dip?;
        if matches!(
            self.pointer_layer(view.has_native_dialog),
            PointerLayer::NativeModal | PointerLayer::Menu
        ) {
            return Some(CursorKind::Arrow);
        }
        let hit = self.hit_test_at(view, tabs, x, y).map(|(id, _)| id);
        Some(match hit {
            Some(ControlId::Field(_) | ControlId::Editor) => CursorKind::IBeam,
            _ => CursorKind::Arrow,
        })
    }

    pub(crate) fn clear_hover_dirty(&mut self, rm: bool, now: Instant) -> PaintDirty {
        let prev = self.hovered;
        if self.set_hovered(None, rm, now) {
            hover_dirty_for(prev, None)
        } else {
            PaintDirty::None
        }
    }

    pub(crate) fn update_hover_at<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
        loc: PointerLocation,
    ) -> HoverUpdate {
        let rm = view.metrics.reduce_motion;
        let now = view.now;
        if view.minimized
            || view.in_modal_loop
            || matches!(
                self.pointer_layer(view.has_native_dialog),
                PointerLayer::NativeModal | PointerLayer::Menu
            )
        {
            return HoverUpdate {
                dirty: self.clear_hover_dirty(rm, now),
                tooltip: HoverTooltip::Clear,
            };
        }
        let needs_hit = matches!(
            self.capture,
            None | Some(Capture::Click {
                button: MouseButton::Left,
                ..
            }) | Some(Capture::TabScrollRepeat { .. })
        );
        let raw_hit = if needs_hit {
            match loc {
                PointerLocation::Outside => None,
                PointerLocation::NonClient(btn) => {
                    if self.dialogs.has_visible() {
                        None
                    } else {
                        btn.map(|b| (ControlId::Caption(b), Rect::default()))
                    }
                }
                PointerLocation::Client { x, y } => match self.hit_test_at(view, tabs, x, y) {
                    Some((ControlId::Editor, r)) if !self.scrollbars.is_visible() => {
                        let g = tabs.active_editor().scrollbar_geom(self.scrollbars.widen());
                        let (hv, hh) = g.hover_tracks(x, y);
                        if hv {
                            Some((ControlId::Scrollbar(ScrollbarAxis::Vertical), r))
                        } else if hh {
                            Some((ControlId::Scrollbar(ScrollbarAxis::Horizontal), r))
                        } else {
                            Some((ControlId::Editor, r))
                        }
                    }
                    other => other,
                },
            }
        } else {
            None
        };
        let hover_hit = hoverable_hit(raw_hit.map(|(id, _)| id), self.menus.is_active());
        let next = match self.capture {
            Some(Capture::Click {
                button: MouseButton::Left,
                target,
                ..
            }) => (hover_hit == Some(target)).then_some(target),
            Some(Capture::TabScrollRepeat { dir, .. }) => {
                let target = ControlId::TabScroll(dir);
                (hover_hit == Some(target)).then_some(target)
            }
            Some(_) => None,
            None => hover_hit,
        };
        let prev = self.hovered;
        let dirty = if self.set_hovered(next, rm, now) {
            hover_dirty_for(prev, next)
        } else {
            PaintDirty::None
        };
        let tooltip = match loc {
            PointerLocation::Client { .. } if !self.dialogs.has_visible() => HoverTooltip::Client {
                target: next,
                rect_dip: raw_hit.map_or(Rect::default(), |(_, r)| r),
            },
            _ => HoverTooltip::Clear,
        };
        HoverUpdate { dirty, tooltip }
    }

    pub(crate) fn tooltip_text_for<'a>(
        &self,
        id: ControlId,
        strip: &TabStripLayout,
        tab_path: impl FnOnce(TabId) -> Option<&'a str>,
    ) -> Option<Cow<'a, str>> {
        match id {
            ControlId::ThemeToggle => Some(command_tooltip(Command::ToggleTheme)),
            ControlId::NewTab => Some(command_tooltip(Command::NewTab)),
            ControlId::TabScroll(ScrollDir::Back) if strip.back_enabled => {
                Some(Cow::Borrowed("Scroll tab list backward"))
            }
            ControlId::TabScroll(ScrollDir::Forward) if strip.fwd_enabled => {
                Some(Cow::Borrowed("Scroll tab list forward"))
            }
            ControlId::TabClose(_) => Some(command_tooltip(Command::CloseTab)),
            ControlId::Tab(tid) => tab_path(tid).map(Cow::Borrowed),
            ControlId::Find(FindBtn::Chevron) => Some(Cow::Borrowed(if self.find_bar.is_expanded() {
                "Close replace options"
            } else {
                "Open replace options"
            })),
            ControlId::Find(FindBtn::Next) => Some(Cow::Borrowed("Search down")),
            ControlId::Find(FindBtn::Prev) => Some(Cow::Borrowed("Search up")),
            ControlId::Find(FindBtn::Options) => Some(Cow::Borrowed("More options")),
            ControlId::Find(FindBtn::Close) => Some(Cow::Borrowed("Exit Find and Replace")),
            _ => None,
        }
    }

    // --- Scrollbar Drag Helpers ---

    fn begin_scrollbar_press(
        &mut self,
        editor: &mut Editor,
        x: f32,
        y: f32,
        now: Instant,
        rm: bool,
    ) -> bool {
        let g = editor.scrollbar_geom(self.scrollbars.widen());
        match self.scrollbars.begin_press(&g, x, y, now, rm) {
            ScrollbarPress::None => false,
            ScrollbarPress::ThumbDrag => true,
            ScrollbarPress::TrackPage(axis, dir) => {
                editor.page_scroll_axis(axis, dir);
                true
            }
        }
    }

    fn drag_scrollbar(&mut self, editor: &mut Editor, x: f32, y: f32) -> bool {
        let g = editor.scrollbar_geom(self.scrollbars.widen());
        let Some((axis, next)) = self.scrollbars.drag_target(&g, x, y) else {
            return false;
        };
        editor.set_scroll_axis(axis, next)
    }

    pub(super) fn end_scrollbar_drag(
        &mut self,
        editor: &mut Editor,
        x: f32,
        y: f32,
        now: Instant,
        rm: bool,
    ) {
        let g = editor.scrollbar_geom(self.scrollbars.widen());
        if let Some((axis, next)) = self.scrollbars.end_drag(&g, x, y, now, rm) {
            editor.set_scroll_axis(axis, next);
        }
    }
}

fn hoverable_hit(hit: Option<ControlId>, menus_active: bool) -> Option<ControlId> {
    match hit {
        Some(ControlId::MenuTrigger(_)) if menus_active => None,
        Some(ControlId::FindCard | ControlId::DialogScrim | ControlId::Editor) => None,
        other => other,
    }
}

fn hover_dirty_for(prev: Option<ControlId>, next: Option<ControlId>) -> PaintDirty {
    let title_only = |c: Option<ControlId>| c.is_none_or(ControlId::is_titlebar_only);
    if title_only(prev) && title_only(next) {
        PaintDirty::TitleBar
    } else {
        PaintDirty::Full
    }
}

fn command_tooltip(cmd: Command) -> Cow<'static, str> {
    let shortcut = cmd.shortcut();
    if shortcut.is_empty() {
        Cow::Borrowed(cmd.label())
    } else {
        Cow::Owned(format!("{} ({shortcut})", cmd.label()))
    }
}
