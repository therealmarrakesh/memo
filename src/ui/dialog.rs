use std::cell::{Ref, RefCell};
use std::collections::VecDeque;
use std::time::Instant;

use crate::geom::{Rect, clamp_f32, decelerate, snap_stroke};
use crate::gfx::{PaintCtx, ShadowElevation, TextLayout};
use crate::input::{ImeAction, Key, Modifiers};
use crate::ui::field::{FieldPaint, SingleLineField};
use crate::ui::fonts::UiFonts;
use crate::ui::theme::Theme;
use crate::ui::{
    AnimProgress, ButtonState, ControlId, FieldId, HitList, PushButtonStyle, TabId, UiCtx,
    WakeDemand, control_btn_state, draw_push_button,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DialogFocus {
    Field,
    Button(u8),
}

impl DialogFocus {
    fn to_control_id(self) -> ControlId {
        match self {
            Self::Field => ControlId::Field(FieldId::DialogGoTo),
            Self::Button(i) => ControlId::DialogBtn(i),
        }
    }

    fn from_control_id(id: ControlId) -> Option<Self> {
        match id {
            ControlId::Field(FieldId::DialogGoTo) => Some(Self::Field),
            ControlId::DialogBtn(i) => Some(Self::Button(i)),
            _ => None,
        }
    }
}

pub(crate) enum DialogKeyAction {
    Handled(DialogButtonOutcome),
    FocusChanged {
        ime: ImeAction,
        reset_blink: bool,
    },
    CancelIme,
    PassToField,
    Ignored,
}

const DIALOG_OPEN_SCALE_MS: f32 = 250.0;
const DIALOG_FADE_MS: f32 = 83.0;
const DIALOG_CLOSE_SCALE_MS: f32 = 167.0;

#[derive(Clone, Debug)]
pub(crate) enum DialogKind {
    SavePrompt {
        file_name: String,
    },
    LossyAnsi {
        display_path: String,
    },
    Error {
        title: String,
        body: String,
    },
    GoToLine {
        initial_line: usize,
        max_line: usize,
    },
    GoToOutOfRange {
        max_line: usize,
        prior_input: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DialogResult {
    SavePromptSave,
    SavePromptDontSave,
    SavePromptCancel,
    LossyAnsiOk,
    LossyAnsiCancel,
    ErrorOk,
    GoToLine(usize),
    GoToCancel,
}

#[derive(Clone, Copy, Debug)]
enum AnimState {
    Opening {
        start: Instant,
    },
    Open,
    Closing {
        start: Instant,
        from_scale: f32,
        from_opacity: f32,
    },
}

#[derive(Clone, Copy)]
struct DialogLayout {
    card: Rect,
    content: Rect,
    divider: Rect,
    footer: Rect,
    title: Rect,
    body: Rect,
    field: Option<Rect>,
    buttons: [Rect; 3],
    button_count: u8,
}

impl DialogLayout {
    fn buttons(&self) -> &[Rect] {
        &self.buttons[..usize::from(self.button_count)]
    }
}

enum TitleLayoutCache {
    Empty,
    Single(TextLayout),
    Split {
        line1: TextLayout,
        line2: TextLayout,
        line2_y_off: f32,
    },
}

struct CachedDialogLayout {
    key: (u32, u32, u32),
    layout: DialogLayout,
    title: TitleLayoutCache,
    body: Option<TextLayout>,
}

struct ActiveDialog {
    kind: DialogKind,
    owner_tab: Option<TabId>,
    title: String,
    body: String,
    button_labels: &'static [&'static str],
    field: Option<SingleLineField>,
    focus: DialogFocus,
    anim: AnimState,
    show_focus_ring: bool,
    cached_layout: RefCell<Option<CachedDialogLayout>>,
}

impl ActiveDialog {
    fn from_kind(
        kind: DialogKind,
        owner_tab: Option<TabId>,
        show_focus_ring: bool,
        now: Instant,
        reduce_motion: bool,
    ) -> Self {
        let (title, body, button_labels, field) = build_dialog_parts(&kind, None);
        let focus = if field.is_some() {
            DialogFocus::Field
        } else {
            DialogFocus::Button(0)
        };
        let anim = if reduce_motion {
            AnimState::Open
        } else {
            AnimState::Opening { start: now }
        };
        Self {
            kind,
            owner_tab,
            title,
            body,
            button_labels,
            field,
            focus,
            anim,
            show_focus_ring,
            cached_layout: RefCell::new(None),
        }
    }

    fn replace_in_place(&mut self, kind: DialogKind, prefill: Option<String>) {
        let (title, body, button_labels, field) = build_dialog_parts(&kind, prefill);
        self.focus = if field.is_some() {
            DialogFocus::Field
        } else {
            DialogFocus::Button(0)
        };
        self.kind = kind;
        self.title = title;
        self.body = body;
        self.button_labels = button_labels;
        self.field = field;
        *self.cached_layout.get_mut() = None;
    }

    fn is_closing(&self) -> bool {
        matches!(self.anim, AnimState::Closing { .. })
    }

    fn cycle_focus(&self, include_field: bool, backward: bool) -> Option<DialogFocus> {
        let mut buf = [DialogFocus::Button(0); 4];
        let mut len = 0usize;
        if include_field && self.field.is_some() {
            buf[len] = DialogFocus::Field;
            len += 1;
        }
        for i in 0..self.button_labels.len() {
            if self.is_button_enabled(i) && len < buf.len() {
                buf[len] = DialogFocus::Button(i as u8);
                len += 1;
            }
        }
        let order = &buf[..len];
        if order.is_empty() || (!include_field && order.len() <= 1) {
            return None;
        }
        let cur = order.iter().position(|&f| f == self.focus).unwrap_or(0);
        let next = if backward {
            (cur + order.len() - 1) % order.len()
        } else {
            (cur + 1) % order.len()
        };
        Some(order[next])
    }

    fn is_button_enabled(&self, idx: usize) -> bool {
        if idx >= self.button_labels.len() {
            return false;
        }
        // Go To button is disabled when the line-number field is empty.
        if matches!(self.kind, DialogKind::GoToLine { .. }) && idx == 0 {
            return self.field.as_ref().is_some_and(|f| !f.edit().is_empty());
        }
        true
    }

    fn anim_values(&self, now: Instant) -> (f32, f32, bool) {
        match self.anim {
            AnimState::Open => (1.0, 1.0, false),
            AnimState::Opening { start } => {
                let s_t = AnimProgress::new(start, DIALOG_OPEN_SCALE_MS).linear(now);
                let f_t = AnimProgress::new(start, DIALOG_FADE_MS).linear(now);
                let scale = 1.05 + (1.0 - 1.05) * decelerate(s_t);
                let opacity = f_t;
                (scale, opacity, s_t < 1.0 || f_t < 1.0)
            }
            AnimState::Closing {
                start,
                from_scale,
                from_opacity,
            } => {
                // Close finishes at 83 ms once fully transparent while following 167 ms velocity curve.
                let s_t = AnimProgress::new(start, DIALOG_CLOSE_SCALE_MS).linear(now);
                let f_t = AnimProgress::new(start, DIALOG_FADE_MS).linear(now);
                let scale = from_scale + (1.05 - from_scale) * decelerate(s_t);
                let opacity = from_opacity * (1.0 - f_t);
                (scale, opacity, f_t < 1.0)
            }
        }
    }

    fn cached_layout_ref(
        &self,
        text_res: &UiFonts,
        vp_w: f32,
        vp_h: f32,
        scale: f32,
    ) -> Ref<'_, CachedDialogLayout> {
        let key = (vp_w.to_bits(), vp_h.to_bits(), scale.to_bits());
        let needs_build = !self
            .cached_layout
            .borrow()
            .as_ref()
            .is_some_and(|c| c.key == key);
        if needs_build {
            let layout = self.compute_layout(text_res, vp_w, vp_h, scale);
            let title = build_title_layout(text_res, &self.title, layout.title.w);
            let body = (!self.body.is_empty() && layout.body.w > 0.0 && layout.body.h > 0.0)
                .then(|| {
                    text_res.text.create_text_layout(
                        &self.body,
                        text_res.dialog_body_fmt(),
                        layout.body.w,
                        layout.body.h,
                    )
                })
                .flatten();
            *self.cached_layout.borrow_mut() = Some(CachedDialogLayout {
                key,
                layout,
                title,
                body,
            });
        }
        Ref::map(self.cached_layout.borrow(), |opt| {
            opt.as_ref().expect("cached dialog layout initialized above")
        })
    }

    fn layout(&self, text_res: &UiFonts, vp_w: f32, vp_h: f32, scale: f32) -> DialogLayout {
        self.cached_layout_ref(text_res, vp_w, vp_h, scale).layout
    }

    fn compute_layout(
        &self,
        text_res: &UiFonts,
        vp_w: f32,
        vp_h: f32,
        scale: f32,
    ) -> DialogLayout {
        let max_card_w = (vp_w - 32.0).max(200.0);
        let card_w = if matches!(self.kind, DialogKind::GoToLine { .. }) {
            362.0f32.min(max_card_w)
        } else {
            let tw = text_res.text.measure_text_width(
                &self.title,
                text_res.dialog_title_nowrap_fmt(),
                scale,
            );
            let bw = self
                .body
                .split('\n')
                .map(|line| text_res.text.measure_text_width(line, &text_res.menu_fmt, scale))
                .fold(0.0f32, f32::max);
            clamp_f32(tw.max(bw) + 48.0, 320.0, 548.0).min(max_card_w)
        };

        let inner_w = (card_w - 48.0).max(1.0);
        let title_h = clamp_f32(
            text_res.text.measure_wrapped_height(
                &self.title,
                text_res.dialog_title_fmt(),
                inner_w,
                scale,
            ),
            28.0,
            56.0,
        );
        let body_h = text_res.text.measure_wrapped_height(
            &self.body,
            text_res.dialog_body_fmt(),
            inner_w,
            scale,
        );
        let has_field = self.field.is_some();
        let body_gap = if has_field { 12.0 } else { 11.0 };
        let field_block = if has_field { 8.0 + 32.0 } else { 0.0 };

        let content_h = 24.0 + title_h + body_gap + body_h + field_block + 24.0;
        let divider_h = 1.0;
        let footer_h = 80.0;
        let total_h = content_h + divider_h + footer_h;

        let card_x = ((vp_w - card_w) * 0.5).round();
        let card_y = ((vp_h - total_h) * 0.5).round().max(8.0);
        let card = Rect::new(card_x, card_y, card_w, total_h);
        let content = Rect::new(card_x, card_y, card_w, content_h);
        let divider = Rect::new(card_x, card_y + content_h, card_w, divider_h);
        let footer = Rect::new(card_x, card_y + content_h + divider_h, card_w, footer_h);

        let title = Rect::new(card_x + 24.0, card_y + 24.0, inner_w, title_h);
        let body = Rect::new(card_x + 24.0, title.bottom() + body_gap, inner_w, body_h);
        let field = if has_field {
            Some(Rect::new(card_x + 24.0, body.bottom() + 8.0, inner_w, 32.0))
        } else {
            None
        };

        let btn_y = footer.y + 24.0;
        let btn_h = 32.0;
        let n = self.button_labels.len().min(3);
        let mut buttons = [Rect::default(); 3];
        if n == 1 {
            let slot_w = (inner_w - 8.0) * 0.5;
            buttons[0] = Rect::new(card_x + 24.0 + slot_w + 8.0, btn_y, slot_w, btn_h);
        } else if n > 1 {
            let gap = 8.0;
            let slot_w = (inner_w - gap * (n as f32 - 1.0)) / n as f32;
            for (i, slot) in buttons.iter_mut().take(n).enumerate() {
                *slot = Rect::new(
                    card_x + 24.0 + i as f32 * (slot_w + gap),
                    btn_y,
                    slot_w,
                    btn_h,
                );
            }
        }

        DialogLayout {
            card,
            content,
            divider,
            footer,
            title,
            body,
            field,
            buttons,
            button_count: n as u8,
        }
    }
}

fn build_dialog_parts(
    kind: &DialogKind,
    prefill: Option<String>,
) -> (
    String,
    String,
    &'static [&'static str],
    Option<SingleLineField>,
) {
    match kind {
        DialogKind::SavePrompt { file_name } => (
            "Memo".to_owned(),
            format!("Do you want to save changes to {file_name}?"),
            &["Save", "Don't save", "Cancel"],
            None,
        ),
        DialogKind::LossyAnsi { display_path } => (
            "Memo".to_owned(),
            format!(
                "{display_path}\nThis file contains characters in Unicode format which will be lost if you save this file as an ANSI encoded text file. To keep the Unicode information, click Cancel below and then select one of the Unicode options from the Encoding drop down list. Continue?"
            ),
            &["OK", "Cancel"],
            None,
        ),
        DialogKind::Error { title, body } => (title.clone(), body.clone(), &["OK"], None),
        DialogKind::GoToLine { initial_line, .. } => {
            let init = prefill.unwrap_or_else(|| initial_line.to_string());
            (
                "Go to line".to_owned(),
                "Line number".to_owned(),
                &["Go to", "Cancel"],
                Some(SingleLineField::new(init, true, true)),
            )
        }
        DialogKind::GoToOutOfRange { .. } => (
            "Go to line".to_owned(),
            "The line number is beyond the total number of lines".to_owned(),
            &["OK"],
            None,
        ),
    }
}

struct QueuedDialog {
    kind: DialogKind,
    owner_tab: Option<TabId>,
    show_focus_ring: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DialogTick {
    pub changed: bool,
    pub closed: bool,
}

pub(crate) struct DialogButtonOutcome {
    pub changed: bool,
    pub ime: ImeAction,
    pub resolved: Option<(DialogResult, Option<TabId>)>,
    pub closed: bool,
}

struct DialogClose {
    ime: ImeAction,
    closed: bool,
}

pub(crate) struct DialogPaint<'a> {
    pub theme: Theme<'a>,
    pub vp_w: f32,
    pub vp_h: f32,
    pub window_active: bool,
    pub caret_visible: bool,
    pub caret_w_dip: f32,
    pub now: Instant,
    pub hovered: Option<ControlId>,
    pub pressed: Option<ControlId>,
}

pub(crate) struct DialogManager {
    active: Option<ActiveDialog>,
    queue: VecDeque<QueuedDialog>,
    generation: u64,
}

impl Default for DialogManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DialogManager {
    pub(crate) fn new() -> Self {
        Self {
            active: None,
            queue: VecDeque::new(),
            generation: 0,
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn has_visible(&self) -> bool {
        self.active.is_some()
    }

    fn interactive(&self) -> Option<&ActiveDialog> {
        self.active.as_ref().filter(|d| !d.is_closing())
    }

    fn interactive_mut(&mut self) -> Option<&mut ActiveDialog> {
        self.active.as_mut().filter(|d| !d.is_closing())
    }

    pub(crate) fn is_interactive(&self) -> bool {
        self.interactive().is_some()
    }

    pub(crate) fn wake_demand(&self) -> WakeDemand {
        if self
            .active
            .as_ref()
            .is_some_and(|d| !matches!(d.anim, AnimState::Open))
        {
            WakeDemand::FRAME
        } else {
            WakeDemand::NONE
        }
    }

    pub(crate) fn focus(&self) -> Option<ControlId> {
        self.interactive().map(|d| d.focus.to_control_id())
    }

    pub(crate) fn set_focus(&mut self, id: ControlId) -> bool {
        let Some(dlg) = self.interactive_mut() else {
            return false;
        };
        let Some(next) = DialogFocus::from_control_id(id) else {
            return false;
        };
        let valid = match next {
            DialogFocus::Field => dlg.field.is_some(),
            DialogFocus::Button(i) => dlg.is_button_enabled(usize::from(i)),
        };
        if valid && dlg.focus != next {
            dlg.focus = next;
            true
        } else {
            false
        }
    }

    pub(crate) fn hide_focus_ring(&mut self) {
        if let Some(d) = self.interactive_mut() {
            d.show_focus_ring = false;
        }
    }

    pub(crate) fn handle_key(
        &mut self,
        key: Key,
        m: Modifiers,
        now: Instant,
        reduce_motion: bool,
    ) -> DialogKeyAction {
        let Some(dlg) = self.interactive_mut() else {
            return DialogKeyAction::Ignored;
        };
        let focus = dlg.focus;
        let is_save_prompt = matches!(dlg.kind, DialogKind::SavePrompt { .. });
        if key != Key::Escape && !key.is_modifier() {
            dlg.show_focus_ring = true;
        }
        match key {
            Key::Escape => {
                if focus == DialogFocus::Field
                    && dlg.field.as_ref().is_some_and(|f| f.edit().is_composing())
                {
                    return DialogKeyAction::CancelIme;
                }
                let cancel_idx = dlg.button_labels.len().saturating_sub(1) as u8;
                DialogKeyAction::Handled(self.activate_button(cancel_idx, now, reduce_motion))
            }
            Key::Tab if !m.ctrl && !m.alt && !m.alt_gr && !m.win => {
                let mut ime = ImeAction::None;
                if focus == DialogFocus::Field
                    && let Some(f) = dlg.field.as_mut()
                {
                    if f.edit_mut().ime_finalize_sync() {
                        ime = ImeAction::Complete;
                    }
                    f.edit_mut().break_coalescing();
                }
                if let Some(next) = dlg.cycle_focus(true, m.shift) {
                    dlg.focus = next;
                }
                DialogKeyAction::FocusChanged {
                    ime,
                    reset_blink: true,
                }
            }
            Key::Enter if m.plain() => {
                let target = match focus {
                    DialogFocus::Button(i) => i,
                    DialogFocus::Field => 0,
                };
                DialogKeyAction::Handled(self.activate_button(target, now, reduce_motion))
            }
            Key::Space if m.plain() => {
                if let DialogFocus::Button(i) = focus {
                    DialogKeyAction::Handled(self.activate_button(i, now, reduce_motion))
                } else {
                    DialogKeyAction::Ignored
                }
            }
            Key::Left | Key::Right if m.plain() => match focus {
                DialogFocus::Button(_) => {
                    if let Some(next) = dlg.cycle_focus(false, key == Key::Left) {
                        dlg.focus = next;
                        DialogKeyAction::FocusChanged {
                            ime: ImeAction::None,
                            reset_blink: false,
                        }
                    } else {
                        DialogKeyAction::Ignored
                    }
                }
                DialogFocus::Field => DialogKeyAction::PassToField,
            },
            Key::Letter('s' | 'S') if is_save_prompt && !m.ctrl && !m.alt_gr && !m.win => {
                DialogKeyAction::Handled(self.activate_button(0, now, reduce_motion))
            }
            Key::Letter('n' | 'N') if is_save_prompt && !m.ctrl && !m.alt_gr && !m.win => {
                DialogKeyAction::Handled(self.activate_button(1, now, reduce_motion))
            }
            _ => {
                if focus == DialogFocus::Field {
                    DialogKeyAction::PassToField
                } else {
                    DialogKeyAction::Ignored
                }
            }
        }
    }

    pub(crate) fn field(&self) -> Option<&SingleLineField> {
        self.interactive().and_then(|d| d.field.as_ref())
    }

    pub(crate) fn field_mut(&mut self) -> Option<&mut SingleLineField> {
        self.interactive_mut().and_then(|d| d.field.as_mut())
    }

    pub(crate) fn field_rect(&self, ui: UiCtx<'_>) -> Option<Rect> {
        let dlg = self.interactive()?;
        dlg.layout(ui.fonts, ui.vp_w, ui.vp_h, ui.scale).field
    }

    pub(crate) fn has_queued(&self) -> bool {
        !self.queue.is_empty()
    }

    pub(crate) fn clear_closing_active(&mut self) {
        if self.active.as_ref().is_some_and(ActiveDialog::is_closing) {
            self.active = None;
        }
    }

    pub(crate) fn promote_next(&mut self, now: Instant, reduce_motion: bool) -> bool {
        if self.active.is_some() {
            return false;
        }
        let Some(q) = self.queue.pop_front() else {
            return false;
        };
        self.generation = self.generation.wrapping_add(1);
        self.active = Some(ActiveDialog::from_kind(
            q.kind,
            q.owner_tab,
            q.show_focus_ring,
            now,
            reduce_motion,
        ));
        true
    }

    fn replace_in_place(&mut self, kind: DialogKind, prefill: Option<String>) {
        if let Some(dlg) = self.active.as_mut() {
            self.generation = self.generation.wrapping_add(1);
            dlg.replace_in_place(kind, prefill);
        }
    }

    pub(crate) fn open_for_tab(
        &mut self,
        kind: DialogKind,
        owner_tab: Option<TabId>,
        show_focus_ring: bool,
        defer: bool,
        now: Instant,
        reduce_motion: bool,
    ) {
        if defer || self.active.is_some() || !self.queue.is_empty() {
            self.queue.push_back(QueuedDialog {
                kind,
                owner_tab,
                show_focus_ring,
            });
        } else {
            self.generation = self.generation.wrapping_add(1);
            self.active = Some(ActiveDialog::from_kind(
                kind,
                owner_tab,
                show_focus_ring,
                now,
                reduce_motion,
            ));
        }
    }

    pub(crate) fn dismiss_for_tab(
        &mut self,
        tab_id: TabId,
        now: Instant,
        reduce_motion: bool,
    ) -> ImeAction {
        self.queue.retain(|q| q.owner_tab != Some(tab_id));
        if self
            .active
            .as_ref()
            .is_some_and(|d| !d.is_closing() && d.owner_tab == Some(tab_id))
        {
            return self.begin_close(now, reduce_motion).ime;
        }
        ImeAction::None
    }

    pub(crate) fn tick(&mut self, now: Instant, reduce_motion: bool) -> DialogTick {
        let Some(ref mut dlg) = self.active else {
            return DialogTick::default();
        };
        let still_running = !reduce_motion && dlg.anim_values(now).2;
        if !still_running {
            match dlg.anim {
                AnimState::Opening { .. } => {
                    dlg.anim = AnimState::Open;
                    return DialogTick {
                        changed: true,
                        closed: false,
                    };
                }
                AnimState::Closing { .. } => {
                    self.active = None;
                    return DialogTick {
                        changed: true,
                        closed: true,
                    };
                }
                AnimState::Open => return DialogTick::default(),
            }
        }
        DialogTick {
            changed: true,
            closed: false,
        }
    }

    fn begin_close(&mut self, now: Instant, reduce_motion: bool) -> DialogClose {
        let had_ime = self
            .field_mut()
            .is_some_and(SingleLineField::ime_cancel);
        let ime = if had_ime {
            ImeAction::Cancel
        } else {
            ImeAction::None
        };
        if reduce_motion {
            let closed = self.active.take().is_some();
            DialogClose { ime, closed }
        } else {
            if let Some(ref mut dlg) = self.active {
                let (s, o, _) = dlg.anim_values(now);
                dlg.anim = AnimState::Closing {
                    start: now,
                    from_scale: s,
                    from_opacity: o,
                };
            }
            DialogClose { ime, closed: false }
        }
    }

    pub(crate) fn activate_button(
        &mut self,
        idx: u8,
        now: Instant,
        reduce_motion: bool,
    ) -> DialogButtonOutcome {
        let noop = DialogButtonOutcome {
            changed: false,
            ime: ImeAction::None,
            resolved: None,
            closed: false,
        };
        let idx = usize::from(idx);
        let Some(dlg) = self.interactive_mut() else {
            return noop;
        };
        if !dlg.is_button_enabled(idx) {
            return noop;
        }
        let owner_tab = dlg.owner_tab;

        let resolve = |mgr: &mut Self, res: DialogResult, ime_override: Option<ImeAction>| {
            let close = mgr.begin_close(now, reduce_motion);
            let ime = ime_override.unwrap_or(close.ime);
            DialogButtonOutcome {
                changed: true,
                ime,
                resolved: Some((res, owner_tab)),
                closed: close.closed,
            }
        };

        match &mut dlg.kind {
            DialogKind::SavePrompt { .. } => {
                let res = match idx {
                    0 => DialogResult::SavePromptSave,
                    1 => DialogResult::SavePromptDontSave,
                    _ => DialogResult::SavePromptCancel,
                };
                resolve(self, res, None)
            }
            DialogKind::LossyAnsi { .. } => {
                let res = if idx == 0 {
                    DialogResult::LossyAnsiOk
                } else {
                    DialogResult::LossyAnsiCancel
                };
                resolve(self, res, None)
            }
            DialogKind::Error { .. } => resolve(self, DialogResult::ErrorOk, None),
            DialogKind::GoToLine { max_line, .. } => {
                let max_line = *max_line;
                if idx != 0 {
                    return resolve(self, DialogResult::GoToCancel, None);
                }
                let ime = if dlg
                    .field
                    .as_mut()
                    .is_some_and(|f| f.edit_mut().ime_finalize_sync())
                {
                    ImeAction::Complete
                } else {
                    ImeAction::None
                };
                if let Some(line) = dlg
                    .field
                    .as_ref()
                    .and_then(|f| f.edit().text_string().parse::<usize>().ok())
                    && line >= 1
                    && line <= max_line
                {
                    return resolve(self, DialogResult::GoToLine(line), Some(ime));
                }
                let prior_input = dlg
                    .field
                    .as_ref()
                    .map(|f| f.edit().text_string())
                    .unwrap_or_default();
                self.replace_in_place(
                    DialogKind::GoToOutOfRange {
                        max_line,
                        prior_input,
                    },
                    None,
                );
                DialogButtonOutcome {
                    changed: true,
                    ime,
                    resolved: None,
                    closed: false,
                }
            }
            DialogKind::GoToOutOfRange {
                max_line,
                prior_input,
            } => {
                let max_line = *max_line;
                let prior_input = std::mem::take(prior_input);
                self.replace_in_place(
                    DialogKind::GoToLine {
                        initial_line: 1,
                        max_line,
                    },
                    Some(prior_input),
                );
                DialogButtonOutcome {
                    changed: true,
                    ime: ImeAction::None,
                    resolved: None,
                    closed: false,
                }
            }
        }
    }

    pub(crate) fn emit_hits(&self, ui: UiCtx<'_>, hits: &mut HitList) {
        if !self.has_visible() {
            return;
        }
        hits.push(ControlId::DialogScrim, Rect::new(0.0, 0.0, ui.vp_w, ui.vp_h));
        let Some(dlg) = self.interactive() else {
            return;
        };
        let layout = dlg.layout(ui.fonts, ui.vp_w, ui.vp_h, ui.scale);
        if let (Some(fr), Some(f)) = (layout.field, dlg.field.as_ref()) {
            hits.push(ControlId::Field(FieldId::DialogGoTo), fr);
            if dlg.focus == DialogFocus::Field && !f.edit().is_empty() {
                hits.push(ControlId::FieldClear(FieldId::DialogGoTo), f.clear_rect(fr));
            }
        }
        for (i, &br) in layout.buttons().iter().enumerate() {
            if dlg.is_button_enabled(i) {
                hits.push(ControlId::DialogBtn(i as u8), br);
            }
        }
    }

    pub(crate) fn prepare_field(&mut self, ui: UiCtx<'_>) {
        let Some(dlg) = self.active.as_mut() else {
            return;
        };
        let layout = dlg.layout(ui.fonts, ui.vp_w, ui.vp_h, ui.scale);
        if let (Some(fr), Some(f)) = (layout.field, dlg.field.as_mut()) {
            f.ensure_caret_visible(ui.fonts, fr);
        }
    }

    pub(crate) fn paint(&self, ctx: &PaintCtx<'_>, p: DialogPaint<'_>) {
        let Some(dlg) = self.active.as_ref() else {
            return;
        };
        let theme = p.theme;
        let pal = theme.pal;
        let fonts = theme.fonts;
        let (anim_scale, opacity, _) = dlg.anim_values(p.now);
        if opacity <= 0.001 {
            return;
        }

        // Full-window smoke scrim.
        ctx.fill_rect(
            Rect::new(0.0, 0.0, p.vp_w, p.vp_h),
            pal.smoke_scrim.with_alpha(opacity),
        );

        let cached = dlg.cached_layout_ref(fonts, p.vp_w, p.vp_h, ctx.scale);
        let layout = cached.layout;
        let cx = layout.card.x + layout.card.w * 0.5;
        let cy = layout.card.y + layout.card.h * 0.5;

        ctx.with_scale_around(cx, cy, anim_scale, || {
            ctx.with_opacity(layout.card.expand(96.0), opacity, || {
                ctx.draw_shadow(
                    layout.card,
                    ShadowElevation::Z128R8,
                    pal.is_dark,
                    pal.high_contrast,
                );

                let sw = snap_stroke(1.0, ctx.scale);
                ctx.with_clip(layout.content.snap(ctx.scale), || {
                    ctx.fill_rounded_rect_inset(layout.card, 8.0, 1.0, pal.content.panel);
                });

                ctx.with_clip(layout.footer.snap(ctx.scale), || {
                    ctx.fill_rounded_rect_inset(layout.card, 8.0, 1.0, pal.command.panel);
                });

                ctx.fill_rect(
                    Rect::new(
                        layout.divider.x + sw,
                        layout.divider.y,
                        (layout.divider.w - 2.0 * sw).max(0.0),
                        layout.divider.h,
                    ),
                    pal.dialog_divider,
                );

                ctx.draw_rounded_stroke(layout.card, 8.0, 1.0, pal.surface_stroke);
                if layout.title.w > 0.0 && layout.title.h > 0.0 {
                    ctx.with_clip(layout.title.snap(ctx.scale), || match &cached.title {
                        TitleLayoutCache::Empty => {}
                        TitleLayoutCache::Single(l) => {
                            ctx.draw_layout(layout.title.x, layout.title.y, l, pal.text_primary);
                        }
                        TitleLayoutCache::Split {
                            line1,
                            line2,
                            line2_y_off,
                        } => {
                            ctx.draw_layout(
                                layout.title.x,
                                layout.title.y,
                                line1,
                                pal.text_primary,
                            );
                            ctx.draw_layout(
                                layout.title.x,
                                layout.title.y + *line2_y_off,
                                line2,
                                pal.text_primary,
                            );
                        }
                    });
                }
                if let Some(ref body_layout) = cached.body {
                    ctx.draw_layout_clipped(body_layout, layout.body, pal.text_primary);
                }

                let field_focused = !dlg.is_closing() && dlg.focus == DialogFocus::Field;
                if let (Some(fr), Some(f)) = (layout.field, dlg.field.as_ref()) {
                    let f_hovered = p.pressed.is_none()
                        && p.hovered == Some(ControlId::Field(FieldId::DialogGoTo));
                    let (fc_h, fc_p) = control_btn_state(
                        p.hovered,
                        p.pressed,
                        ControlId::FieldClear(FieldId::DialogGoTo),
                    );
                    f.paint(
                        ctx,
                        FieldPaint {
                            rect: fr,
                            theme,
                            surface: &pal.content,
                            focused: field_focused,
                            window_active: p.window_active,
                            caret_visible: p.caret_visible,
                            caret_w_dip: p.caret_w_dip,
                            hovered: f_hovered,
                            clear_hovered: fc_h,
                            clear_pressed: fc_p,
                        },
                    );
                }

                let other_btn_focused = matches!(dlg.focus, DialogFocus::Button(i) if i > 0);
                for (i, (&label, &br)) in dlg
                    .button_labels
                    .iter()
                    .zip(layout.buttons().iter())
                    .enumerate()
                {
                    let id = ControlId::DialogBtn(i as u8);
                    let enabled = dlg.is_button_enabled(i);
                    let (btn_h, btn_p) = control_btn_state(p.hovered, p.pressed, id);
                    let is_hovered = enabled && btn_h;
                    let btn_pressed = enabled && btn_p;
                    let focused = !dlg.is_closing() && dlg.focus == DialogFocus::Button(i as u8);
                    let accented = i == 0 && !other_btn_focused && enabled;

                    draw_push_button(
                        ctx,
                        br,
                        label,
                        PushButtonStyle {
                            theme,
                            surface: &pal.command,
                            state: ButtonState {
                                hovered: is_hovered,
                                pressed: btn_pressed,
                                enabled,
                            },
                            accented,
                            focus_ring: focused && dlg.show_focus_ring,
                        },
                    );
                }
            });
        });
    }
}

// DirectWrite only invokes ellipsis trimming on NO_WRAP layouts; split 3+ line dialog titles into 2 NO_WRAP lines.
fn build_title_layout(text_res: &UiFonts, text: &str, width: f32) -> TitleLayoutCache {
    if width <= 0.0 || text.is_empty() {
        return TitleLayoutCache::Empty;
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    let Some(layout) =
        text_res
            .text
            .create_layout_from_u16(&wide, text_res.dialog_title_fmt(), width, 10_000.0)
    else {
        return TitleLayoutCache::Empty;
    };
    let mut lm = Vec::new();
    let count = layout.line_metrics(&mut lm);
    if count <= 2 {
        return TitleLayoutCache::Single(layout);
    }
    let split = (lm[0].u16_len as usize).min(wide.len());
    let mut line1_end = split;
    while line1_end > 0
        && (wide[line1_end - 1] == b'\r' as u16 || wide[line1_end - 1] == b'\n' as u16)
    {
        line1_end -= 1;
    }
    let line2: Vec<u16> = wide[split..]
        .iter()
        .map(|&u| {
            if u == b'\r' as u16 || u == b'\n' as u16 {
                b' ' as u16
            } else {
                u
            }
        })
        .collect();
    let nowrap = text_res.dialog_title_nowrap_fmt();
    let Some(l1) = text_res.text.create_layout_from_u16(
        &wide[..line1_end],
        nowrap,
        width,
        lm[0].height.max(28.0),
    ) else {
        return TitleLayoutCache::Single(layout);
    };
    let Some(l2) = text_res.text.create_layout_from_u16(&line2, nowrap, width, 28.0) else {
        return TitleLayoutCache::Single(layout);
    };
    TitleLayoutCache::Split {
        line1: l1,
        line2: l2,
        line2_y_off: lm[0].height,
    }
}
