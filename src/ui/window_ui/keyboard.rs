use crate::input::{ImeAction, ImeComposition, Key, Modifiers};
use crate::text::edit::{EditOutcome, TextEdit};
use crate::text::rope::utf16_units_to_utf8_offset;
use crate::ui::dialog::DialogKeyAction;
use crate::ui::editor::Editor;
use crate::ui::find_bar::FindKeyAction;
use crate::ui::menu::is_bar_trigger_letter;
use crate::ui::tabs::TabDeck;
use crate::ui::{Command, CtrlTapOp, FieldId};

use super::{
    FindIntent, FocusLayer, NormalFocus, TabDragIntent, UiIntent, UiTurn, WindowUi, WindowViewCtx,
};

impl WindowUi {
    pub(super) fn on_key_down<T, O>(
        &mut self,
        view: &WindowViewCtx<'_>,
        tabs: &mut TabDeck<T, O>,
        key: Key,
        is_repeat: bool,
        m: Modifiers,
    ) -> UiTurn {
        let mut resp = UiTurn::default();
        // Priority 1: Bare Escape cancels in-strip tab drag back to origin.
        if key == Key::Escape && m.plain() && tabs.is_dragging_in_strip() {
            resp.intents
                .push(UiIntent::TabDrag(TabDragIntent::CancelToOrigin));
            return resp;
        }
        if key == Key::Ctrl && !m.alt && !m.shift && !m.win && !m.alt_gr {
            if !is_repeat {
                resp.tooltip.ctrl_tap = CtrlTapOp::Arm;
            }
        } else {
            resp.tooltip.ctrl_tap = CtrlTapOp::Cancel;
        }
        let editor = tabs.active_editor_mut();

        if key != Key::Alt {
            self.menus.cancel_alt_tap();
        }

        // Priority 2: Native or interactive modal dialog consumes all keys; no global shortcuts.
        match self.focus_layer(view.has_native_dialog) {
            FocusLayer::NativeModal => return resp,
            FocusLayer::Dialog => {
                self.handle_dialog_keydown(view, editor, key, m, &mut resp);
                return resp;
            }
            FocusLayer::Menu | FocusLayer::Normal(_) => {}
        }

        // Priority 3: Alt / F10 / Active menu handling.
        if self.handle_menu_keydown(view, editor, key, is_repeat, m, &mut resp) {
            return resp;
        }

        if m.win || m.alt_gr {
            return resp;
        }

        // Priority 4: Focused Find field.
        let find_fid = match self.focus_layer(view.has_native_dialog) {
            FocusLayer::Normal(NormalFocus::FindQuery) if self.find_bar.is_open() => {
                Some(FieldId::FindQuery)
            }
            FocusLayer::Normal(NormalFocus::FindReplace)
                if self.find_bar.is_open() && self.find_bar.is_expanded() =>
            {
                Some(FieldId::FindReplace)
            }
            _ => None,
        };
        if let Some(fid) = find_fid
            && self.handle_find_field_keydown(view, editor, fid, key, m, &mut resp)
        {
            return resp;
        }

        // Priority 5: Global shortcuts.
        if self.handle_global_keydown(view, editor, key, m, &mut resp) {
            return resp;
        }

        if find_fid.is_some() {
            return resp;
        }

        // Priority 6: Raw editor keys.
        self.handle_editor_keydown(view, editor, key, m, &mut resp);
        resp
    }

    pub(super) fn on_key_up(
        &mut self,
        view: &WindowViewCtx<'_>,
        editor: &mut Editor,
        key: Key,
    ) -> UiTurn {
        let mut resp = UiTurn::default();
        if key == Key::Ctrl {
            resp.tooltip.ctrl_tap = CtrlTapOp::Release;
            return resp;
        }
        if key == Key::Alt && !view.has_native_dialog && !self.dialogs.is_interactive() {
            let was_active = self.menus.is_active();
            let out = self.menus.on_alt_up();
            if !was_active && self.menus.is_active() {
                self.finalize_active_ime_into(editor, &mut resp);
            }
            self.apply_menu_outcome(out, &mut resp);
        }
        resp
    }

    pub(super) fn on_char(
        &mut self,
        view: &WindowViewCtx<'_>,
        editor: &mut Editor,
        ch: char,
    ) -> UiTurn {
        if matches!(
            self.focus_layer(view.has_native_dialog),
            FocusLayer::NativeModal | FocusLayer::Menu
        ) {
            return UiTurn::default();
        }
        let mut utf8 = [0u8; 4];
        let s = ch.encode_utf8(&mut utf8);
        let (_, resp) =
            self.edit_focused(editor, view.has_native_dialog, view.now, |e| e.insert_text(s, true));
        resp
    }

    pub(super) fn on_ime_composition(
        &mut self,
        view: &WindowViewCtx<'_>,
        editor: &mut Editor,
        comp: ImeComposition,
    ) -> UiTurn {
        let mut resp = UiTurn::default();
        if let Some(res) = comp.result {
            let (out, r) = self.edit_focused(editor, view.has_native_dialog, view.now, |e| {
                e.ime_commit_result(&res)
            });
            resp.merge(r);
            if matches!(out, EditOutcome::LimitExceeded) {
                resp.ime.merge(ImeAction::Cancel);
                return resp;
            }
        }
        if let Some(pre) = comp.preedit {
            let cur = comp
                .cursor_u16
                .map_or(pre.len(), |u16_idx| utf16_units_to_utf8_offset(&pre, u16_idx));
            let clauses: Vec<crate::text::edit::ImeClause> = comp
                .clauses_u16
                .into_iter()
                .map(|(u0, u1, target)| crate::text::edit::ImeClause {
                    start: utf16_units_to_utf8_offset(&pre, u0 as usize),
                    end: utf16_units_to_utf8_offset(&pre, u1 as usize),
                    target,
                })
                .collect();
            let (out, r) = self.edit_focused(editor, view.has_native_dialog, view.now, |e| {
                e.ime_update_preedit(&pre, cur, clauses)
            });
            resp.merge(r);
            if matches!(out, EditOutcome::LimitExceeded) {
                resp.ime.merge(ImeAction::Cancel);
            }
        }
        resp
    }

    pub(super) fn on_ime_end_composition(
        &mut self,
        view: &WindowViewCtx<'_>,
        editor: &mut Editor,
    ) -> UiTurn {
        let (_, resp) =
            self.edit_focused(editor, view.has_native_dialog, view.now, TextEdit::ime_cancel);
        resp
    }

    fn dispatch_focused_text_key(
        &mut self,
        view: &WindowViewCtx<'_>,
        editor: &mut Editor,
        key: Key,
        m: Modifiers,
        resp: &mut UiTurn,
    ) -> bool {
        if self
            .focused_edit(editor, view.has_native_dialog)
            .is_none_or(TextEdit::is_composing)
        {
            return false;
        }
        if let Some(cmd) = edit_command_for_key(key, m) {
            resp.intents.push(UiIntent::Command(cmd));
            return true;
        }
        if m.win || m.alt_gr || m.alt {
            return false;
        }
        match key {
            Key::Left | Key::Right => {
                let (_, r) = self.edit_focused(editor, view.has_native_dialog, view.now, |e| {
                    e.move_horizontal(key == Key::Right, m.ctrl, m.shift)
                });
                resp.merge(r);
            }
            Key::Home | Key::End if m.ctrl => {
                let (_, r) = self.edit_focused(editor, view.has_native_dialog, view.now, |e| {
                    e.move_doc_edge(key == Key::End, m.shift)
                });
                resp.merge(r);
            }
            Key::Home | Key::End => match self.focus_layer(view.has_native_dialog) {
                FocusLayer::Normal(NormalFocus::Editor) => {
                    editor.move_line_edge(key == Key::End, m.shift);
                    self.caret.reset(view.now);
                    resp.dirty.mark_paint();
                }
                FocusLayer::Dialog
                | FocusLayer::Normal(NormalFocus::FindQuery | NormalFocus::FindReplace) => {
                    let (_, r) =
                        self.edit_focused(editor, view.has_native_dialog, view.now, |e| {
                            e.move_doc_edge(key == Key::End, m.shift)
                        });
                    resp.merge(r);
                }
                FocusLayer::NativeModal | FocusLayer::Menu => return false,
            },
            Key::Backspace if !(m.ctrl && m.shift) => {
                let (_, r) = self.edit_focused(editor, view.has_native_dialog, view.now, |e| {
                    e.delete_dir(false, m.ctrl)
                });
                resp.merge(r);
            }
            Key::Delete if !m.shift => {
                let (_, r) = self.edit_focused(editor, view.has_native_dialog, view.now, |e| {
                    e.delete_dir(true, m.ctrl)
                });
                resp.merge(r);
            }
            _ => return false,
        }
        true
    }

    fn handle_dialog_keydown(
        &mut self,
        view: &WindowViewCtx<'_>,
        editor: &mut Editor,
        key: Key,
        m: Modifiers,
        resp: &mut UiTurn,
    ) {
        let now = view.now;
        let rm = view.metrics.reduce_motion;
        match self.dialogs.handle_key(key, m, now, rm) {
            DialogKeyAction::CancelIme => {
                self.cancel_focused_ime(view, editor, resp);
            }
            DialogKeyAction::Handled(out) => self.apply_dialog_button_outcome(out, now, resp),
            DialogKeyAction::FocusChanged { ime, reset_blink } => {
                resp.ime.merge(ime);
                if reset_blink {
                    self.caret.reset(now);
                }
                resp.dirty.mark_paint();
            }
            DialogKeyAction::PassToField => {
                self.dispatch_focused_text_key(view, editor, key, m, resp);
            }
            DialogKeyAction::Ignored => {}
        }
    }

    fn handle_menu_keydown(
        &mut self,
        view: &WindowViewCtx<'_>,
        editor: &mut Editor,
        key: Key,
        is_repeat: bool,
        m: Modifiers,
        resp: &mut UiTurn,
    ) -> bool {
        let rm = view.metrics.reduce_motion;
        let now = view.now;
        if key == Key::Alt && !m.alt_gr && !m.ctrl && !m.shift && !m.win {
            let out = self.menus.on_alt_down(is_repeat, now, rm);
            self.apply_menu_outcome(out, resp);
            return true;
        }

        if key == Key::F10 && m.plain() {
            if !is_repeat && !self.menus.is_active() {
                self.finalize_active_ime_into(editor, resp);
            }
            let out = self.menus.on_f10_down(is_repeat);
            self.apply_menu_outcome(out, resp);
            return true;
        }

        let is_alt_trigger = m.alt
            && !m.ctrl
            && !m.shift
            && !m.win
            && !m.alt_gr
            && matches!(key, Key::Letter(ch) if is_bar_trigger_letter(ch));
        if self.menus.is_active() || is_alt_trigger {
            if !self.menus.is_active() {
                self.finalize_active_ime_into(editor, resp);
            }
            let state = self.cmd_state(view, editor);
            let out = self.menus.handle_keydown(key, m, state, view.ui_ctx());
            let pass = out.pass_through;
            let has_cmd = out.command.is_some();
            self.apply_menu_outcome(out, resp);
            if !pass || has_cmd {
                return true;
            }
        }
        false
    }

    fn handle_find_field_keydown(
        &mut self,
        view: &WindowViewCtx<'_>,
        editor: &mut Editor,
        fid: FieldId,
        key: Key,
        m: Modifiers,
        resp: &mut UiTurn,
    ) -> bool {
        let now = view.now;
        match self.find_bar.handle_key(fid, key, m) {
            FindKeyAction::CancelImeOrClose => {
                if !self.cancel_focused_ime(view, editor, resp) {
                    let r = self.close_find_bar(editor, now, view.metrics.reduce_motion);
                    resp.merge(r);
                }
                true
            }
            FindKeyAction::ToggleFieldFocus => {
                self.finalize_active_ime_into(editor, resp);
                let next = if fid == FieldId::FindQuery {
                    NormalFocus::FindReplace
                } else {
                    NormalFocus::FindQuery
                };
                self.set_normal_focus(next);
                self.caret.reset(now);
                resp.dirty.mark_paint();
                true
            }
            FindKeyAction::Command(cmd) => {
                resp.intents.push(UiIntent::Command(cmd));
                true
            }
            FindKeyAction::ReplaceOne => {
                resp.intents.push(UiIntent::Find(FindIntent::ReplaceOne));
                true
            }
            FindKeyAction::Swallowed => true,
            FindKeyAction::PassToField => self.dispatch_focused_text_key(view, editor, key, m, resp),
        }
    }

    fn handle_global_keydown(
        &mut self,
        view: &WindowViewCtx<'_>,
        editor: &mut Editor,
        key: Key,
        m: Modifiers,
        resp: &mut UiTurn,
    ) -> bool {
        if let Some(cmd) = global_command_for_key(key, m) {
            resp.intents.push(UiIntent::Command(cmd));
            return true;
        }

        if (key == Key::F10 && m.shift_only()) || (key == Key::Apps && m.plain()) {
            self.finalize_active_ime_into(editor, resp);
            let anchor =
                editor.context_menu_anchor_dip(view.metrics.caret_width_px, view.scale());
            let state = self.cmd_state(view, editor);
            let out = self
                .menus
                .open_context_menu(anchor, state, true, view.ui_ctx());
            self.apply_menu_outcome(out, resp);
            return true;
        }

        if m.ctrl && !m.alt {
            match key {
                Key::Tab => {
                    resp.intents
                        .push(UiIntent::StepTab(if m.shift { -1 } else { 1 }));
                    return true;
                }
                Key::PageDown if !m.shift => {
                    resp.intents.push(UiIntent::StepTab(1));
                    return true;
                }
                Key::PageUp if !m.shift => {
                    resp.intents.push(UiIntent::StepTab(-1));
                    return true;
                }
                Key::Digit(n @ 1..=9) if !m.shift => {
                    resp.intents.push(UiIntent::ActivateTabNumber(n as usize));
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    fn handle_editor_keydown(
        &mut self,
        view: &WindowViewCtx<'_>,
        editor: &mut Editor,
        key: Key,
        m: Modifiers,
        resp: &mut UiTurn,
    ) {
        let now = view.now;
        if key == Key::Escape && m.plain() {
            if !self.cancel_focused_ime(view, editor, resp) && self.find_bar.is_open() {
                let r = self.close_find_bar(editor, now, view.metrics.reduce_motion);
                resp.merge(r);
            }
            return;
        }

        if key == Key::F5 && m.plain() {
            resp.intents.push(UiIntent::Command(Command::TimeDate));
            return;
        }

        if editor.edit().is_composing()
            || self.dispatch_focused_text_key(view, editor, key, m, resp)
        {
            return;
        }

        if m.ctrl && !m.alt {
            match key {
                Key::BracketRight if !m.shift => {
                    let out = editor.block_indent();
                    self.apply_editor_outcome(editor, out, now, resp);
                }
                Key::BracketLeft if !m.shift => {
                    let out = editor.block_outdent();
                    self.apply_editor_outcome(editor, out, now, resp);
                }
                Key::Enter if !m.shift => {
                    let out = editor.insert_text("\n", false);
                    self.apply_editor_outcome(editor, out, now, resp);
                }
                _ => {}
            }
            return;
        }

        if !m.ctrl && m.alt && m.shift {
            if matches!(key, Key::Left | Key::Right) {
                let (_, r) = self.edit_focused(editor, view.has_native_dialog, now, |e| {
                    e.move_horizontal(key == Key::Right, false, true)
                });
                resp.merge(r);
            }
            return;
        }

        if m.alt {
            return;
        }

        match key {
            Key::Enter => {
                let out = editor.insert_text("\n", false);
                self.apply_editor_outcome(editor, out, now, resp);
                return;
            }
            Key::Tab => {
                let out = editor.tab(m.shift);
                self.apply_editor_outcome(editor, out, now, resp);
                return;
            }
            Key::Up => editor.move_vertical(-1, false, m.shift),
            Key::Down => editor.move_vertical(1, false, m.shift),
            Key::PageUp => {
                let rows = editor.page_rows();
                editor.move_vertical(-rows, true, m.shift);
            }
            Key::PageDown => {
                let rows = editor.page_rows();
                editor.move_vertical(rows, true, m.shift);
            }
            _ => return,
        }
        self.caret.reset(now);
        resp.dirty.mark_paint();
    }
}

fn edit_command_for_key(key: Key, m: Modifiers) -> Option<Command> {
    if m.win || m.alt_gr || m.alt {
        return None;
    }
    match key {
        Key::Letter('z') if m.ctrl_only() => Some(Command::Undo),
        Key::Letter('y') if m.ctrl_only() => Some(Command::Redo),
        Key::Letter('z') if m.ctrl && m.shift => Some(Command::Redo),
        Key::Letter('x') if m.ctrl_only() => Some(Command::Cut),
        Key::Delete if m.shift_only() => Some(Command::Cut),
        Key::Letter('c') | Key::Insert if m.ctrl_only() => Some(Command::Copy),
        Key::Letter('v') if m.ctrl_only() => Some(Command::Paste),
        Key::Insert if m.shift_only() => Some(Command::Paste),
        Key::Letter('a') if m.ctrl_only() => Some(Command::SelectAll),
        _ => None,
    }
}

fn global_command_for_key(key: Key, m: Modifiers) -> Option<Command> {
    if m.win || m.alt_gr {
        return None;
    }
    if key == Key::F3 && !m.ctrl && !m.alt {
        return Some(if m.shift {
            Command::FindPrev
        } else {
            Command::FindNext
        });
    }
    if m.ctrl && m.alt && !m.shift && key == Key::Letter('s') {
        return Some(Command::SaveAll);
    }
    if m.ctrl && !m.alt {
        return match key {
            Key::Letter('n') if !m.shift => Some(Command::NewTab),
            Key::Letter('n') => Some(Command::NewWindow),
            Key::Letter('f') if !m.shift => Some(Command::Find),
            Key::Letter('h') if !m.shift => Some(Command::Replace),
            Key::Letter('o') if !m.shift => Some(Command::Open),
            Key::Letter('s') if !m.shift => Some(Command::Save),
            Key::Letter('s') => Some(Command::SaveAs),
            Key::Letter('g') if !m.shift => Some(Command::GoTo),
            Key::Letter('w') if !m.shift => Some(Command::CloseTab),
            Key::Letter('w') => Some(Command::CloseWindow),
            Key::Plus => Some(Command::ZoomIn),
            Key::Minus if !m.shift => Some(Command::ZoomOut),
            Key::Digit(0) if !m.shift => Some(Command::ZoomReset),
            _ => None,
        };
    }
    None
}
