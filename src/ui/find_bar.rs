use std::cell::RefCell;
use std::time::{Duration, Instant};

use crate::geom::{Rect, clamp_f32, decelerate};
use crate::gfx::{PaintCtx, ShadowElevation, TextLayout};
use crate::input::{Key, Modifiers};
use crate::ui::field::{FieldPaint, SingleLineField};
use crate::ui::fonts::{UiFonts, UiGlyph};
use crate::ui::theme::Theme;
use crate::ui::{
    AnimProgress, ButtonState, Command, ControlId, FieldId, FindBtn, HitList, PushButtonStyle,
    UiCtx, WakeDemand, control_btn_state, draw_flyout_card, draw_push_button,
    draw_subtle_icon_button,
};

const FIND_EXPAND_MS: f32 = 300.0;
const FIND_CONTRACT_MS: f32 = 200.0;
const FIND_NOTICE_TTL_MS: u32 = 3000;

struct NoticeBoxCache {
    max_tw_bits: u32,
    scale_bits: u32,
    w: f32,
    h: f32,
    layout: Option<TextLayout>,
}

#[derive(Clone, Copy, Debug)]
enum FindPhase {
    Closed,
    Opening { start: Instant, from_p: f32 },
    Open,
    Closing { start: Instant, from_p: f32 },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FindBarLayout {
    pub card: Rect,
    pub clip_lane: Rect,
    pub chevron: Rect,
    pub query: Rect,
    pub query_search: Rect,
    pub next: Rect,
    pub prev: Rect,
    pub options: Rect,
    pub close: Rect,
    pub replace: Option<Rect>,
    pub replace_btn: Option<Rect>,
    pub replace_all_btn: Option<Rect>,
    pub notice: Option<Rect>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FindKeyAction {
    CancelImeOrClose,
    ToggleFieldFocus,
    Command(Command),
    ReplaceOne,
    Swallowed,
    PassToField,
}

pub(crate) struct FindBar {
    pub query: SingleLineField,
    pub replace: SingleLineField,
    match_case: bool,
    wrap_around: bool,
    expanded: bool,
    phase: FindPhase,
    notice: Option<(String, Instant)>,
    notice_cache: RefCell<Option<NoticeBoxCache>>,
}

pub(crate) struct FindBarPaint<'a> {
    pub editor_area: Rect,
    pub theme: Theme<'a>,
    pub window_active: bool,
    pub query_focused: bool,
    pub replace_focused: bool,
    pub options_open: bool,
    pub caret_visible: bool,
    pub caret_w_dip: f32,
    pub now: Instant,
    pub hovered: Option<ControlId>,
    pub pressed: Option<ControlId>,
}

impl Default for FindBar {
    fn default() -> Self {
        Self::new()
    }
}

impl FindBar {
    pub(crate) fn new() -> Self {
        Self {
            query: SingleLineField::with_options(String::new(), false, false, "Find", 64.0, 33.0),
            replace: SingleLineField::with_options(
                String::new(),
                false,
                false,
                "Replace",
                33.0,
                2.0,
            ),
            match_case: false,
            wrap_around: true,
            expanded: false,
            phase: FindPhase::Closed,
            notice: None,
            notice_cache: RefCell::new(None),
        }
    }

    pub(crate) fn match_case(&self) -> bool {
        self.match_case
    }

    pub(crate) fn wrap_around(&self) -> bool {
        self.wrap_around
    }

    pub(crate) fn toggle_match_case(&mut self) {
        self.match_case = !self.match_case;
    }

    pub(crate) fn toggle_wrap_around(&mut self) {
        self.wrap_around = !self.wrap_around;
    }

    pub(crate) fn query_text(&self) -> String {
        self.query.edit().text_string()
    }

    pub(crate) fn replace_text(&self) -> String {
        self.replace.edit().text_string()
    }

    pub(crate) fn handle_key(&self, fid: FieldId, key: Key, m: Modifiers) -> FindKeyAction {
        if key == Key::Escape && m.plain() {
            return FindKeyAction::CancelImeOrClose;
        }
        if key == Key::Tab && !m.ctrl && !m.alt {
            return if self.expanded {
                FindKeyAction::ToggleFieldFocus
            } else {
                FindKeyAction::Swallowed
            };
        }
        if key == Key::Enter && !m.ctrl && !m.alt {
            return match fid {
                FieldId::FindQuery => FindKeyAction::Command(if m.shift {
                    Command::FindPrev
                } else {
                    Command::FindNext
                }),
                FieldId::FindReplace if !m.shift => FindKeyAction::ReplaceOne,
                _ => FindKeyAction::Swallowed,
            };
        }
        // Swallowed shortcuts while Find field is focused.
        if (m.ctrl && !m.alt && !m.shift && matches!(key, Key::BracketRight | Key::BracketLeft))
            || (key == Key::F10 && m.shift_only())
            || key == Key::Apps
            || (key == Key::F5 && m.plain())
        {
            return FindKeyAction::Swallowed;
        }
        FindKeyAction::PassToField
    }

    pub(crate) fn is_expanded(&self) -> bool {
        self.expanded
    }

    pub(crate) fn set_expanded(&mut self, expanded: bool) -> bool {
        if self.expanded == expanded {
            return false;
        }
        self.expanded = expanded;
        true
    }

    pub(crate) fn obscured_top_dip(&self) -> f32 {
        if !self.is_open() {
            0.0
        } else if self.expanded {
            108.0
        } else {
            68.0
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        matches!(self.phase, FindPhase::Opening { .. } | FindPhase::Open)
    }

    pub(crate) fn is_visible(&self) -> bool {
        !matches!(self.phase, FindPhase::Closed)
    }

    pub(crate) fn is_animating(&self) -> bool {
        matches!(
            self.phase,
            FindPhase::Opening { .. } | FindPhase::Closing { .. }
        )
    }

    fn current_progress(&self, now: Instant) -> f32 {
        match self.phase {
            FindPhase::Closed => 0.0,
            FindPhase::Open => 1.0,
            FindPhase::Opening { start, from_p } => {
                let raw = AnimProgress::new(start, FIND_EXPAND_MS).linear(now);
                from_p + (1.0 - from_p) * decelerate(raw)
            }
            FindPhase::Closing { start, from_p } => {
                let raw = AnimProgress::new(start, FIND_CONTRACT_MS).linear(now);
                let eased = 1.0 - decelerate(1.0 - raw);
                from_p * (1.0 - eased)
            }
        }
    }

    pub(crate) fn open(
        &mut self,
        expand_replace: Option<bool>,
        seed: Option<String>,
        now: Instant,
        reduce_motion: bool,
    ) {
        let was_open = self.is_open();
        match expand_replace {
            Some(true) => self.expanded = true,
            // Ctrl+F collapses Replace row only if bar is already open; opening from closed/closing preserves expanded state.
            Some(false) if was_open => self.expanded = false,
            _ => {}
        }
        self.clear_notice();
        if let Some(s) = seed {
            self.query.set_text_programmatic(&s, true);
        } else if !was_open {
            self.query.edit_mut().select_all();
        }
        if reduce_motion {
            self.phase = FindPhase::Open;
        } else if !was_open {
            let from_p = self.current_progress(now);
            self.phase = FindPhase::Opening { start: now, from_p };
        }
    }

    pub(crate) fn close(&mut self, now: Instant, reduce_motion: bool) {
        self.clear_notice();
        if matches!(self.phase, FindPhase::Closed | FindPhase::Closing { .. }) {
            return;
        }
        if reduce_motion {
            self.phase = FindPhase::Closed;
        } else {
            let from_p = self.current_progress(now);
            self.phase = FindPhase::Closing { start: now, from_p };
        }
    }

    pub(crate) fn set_notice(&mut self, text: String, now: Instant) {
        self.notice = Some((
            text,
            now + Duration::from_millis(u64::from(FIND_NOTICE_TTL_MS)),
        ));
        *self.notice_cache.get_mut() = None;
    }

    pub(crate) fn clear_notice(&mut self) {
        if self.notice.take().is_some() {
            *self.notice_cache.get_mut() = None;
        }
    }

    pub(crate) fn wake_demand(&self) -> WakeDemand {
        WakeDemand {
            frame: self.is_animating(),
            deadline: self.notice.as_ref().map(|(_, until)| *until),
        }
    }

    pub(crate) fn tick(&mut self, now: Instant, reduce_motion: bool) -> bool {
        let mut changed = false;
        if self.notice.as_ref().is_some_and(|(_, until)| now >= *until) {
            self.clear_notice();
            changed = true;
        }
        let anim_changed = match self.phase {
            FindPhase::Closed | FindPhase::Open => false,
            FindPhase::Opening { start, .. } => {
                if reduce_motion || AnimProgress::new(start, FIND_EXPAND_MS).done(now) {
                    self.phase = FindPhase::Open;
                }
                true
            }
            FindPhase::Closing { start, .. } => {
                if reduce_motion || AnimProgress::new(start, FIND_CONTRACT_MS).done(now) {
                    self.phase = FindPhase::Closed;
                }
                true
            }
        };
        changed || anim_changed
    }

    pub(crate) fn break_coalescing(&mut self) {
        self.query.edit_mut().break_coalescing();
        self.replace.edit_mut().break_coalescing();
    }

    pub(crate) fn compute_layout(
        &self,
        editor_area: Rect,
        text_res: &UiFonts,
        scale: f32,
    ) -> FindBarLayout {
        let card_w = clamp_f32(editor_area.w - 24.0, 0.0, 860.0);
        let card_h = if self.expanded { 88.0 } else { 48.0 };
        let card_x = editor_area.x + ((editor_area.w - card_w) * 0.5).floor();
        let card_y = editor_area.y + 12.0;
        let card = Rect::new(card_x, card_y, card_w, card_h);

        let lane_top = (card.y - 6.0).max(editor_area.y);
        let lane_bot = (card.bottom() + 14.0).min(editor_area.bottom());
        let clip_lane = Rect::new(
            editor_area.x,
            lane_top,
            editor_area.w,
            (lane_bot - lane_top).max(0.0),
        );

        let inner_x = card.x + 8.0;
        let inner_w = (card.w - 16.0).max(0.0);
        let row1_y = card.y + 8.0;
        let gap1 = if inner_w < 220.0 { 4.0 } else { 10.0 };
        let min_query_w = 48.0f32.min(inner_w);
        let btn_budget = (inner_w - min_query_w - 5.0 * gap1).max(0.0);
        let btn_w = (btn_budget / 5.0).min(30.0);
        let btn_y = row1_y + 1.0;

        let chevron = Rect::new(inner_x, btn_y, btn_w, 30.0);
        let right_group_w = 4.0 * btn_w + 3.0 * gap1;
        let query_x = chevron.right() + gap1;
        let query_w = (inner_x + inner_w - right_group_w - gap1 - query_x).max(0.0);
        let query = Rect::new(query_x, row1_y, query_w, 32.0);
        let qs_w = 31.0f32.min((query.w - 2.0).max(0.0));
        let query_search = Rect::new(
            (query.right() - 2.0 - qs_w).max(query.x),
            query.y + ((query.h - 28.0) * 0.5).floor(),
            qs_w,
            28.0,
        );

        let mut bx = query.right() + gap1;
        let next = Rect::new(bx, btn_y, btn_w, 30.0);
        bx += btn_w + gap1;
        let prev = Rect::new(bx, btn_y, btn_w, 30.0);
        bx += btn_w + gap1;
        let options = Rect::new(bx, btn_y, btn_w, 30.0);
        bx += btn_w + gap1;
        let close = Rect::new(bx, btn_y, btn_w, 30.0);

        let (replace, replace_btn, replace_all_btn) = if self.expanded {
            let row2_y = card.y + 48.0;
            let spacer = clamp_f32(inner_w - 200.0, 0.0, 40.0);
            let rem = (inner_w - spacer).max(0.0);
            let gap2 = if rem < 220.0 { 4.0 } else { 10.0 };
            let min_rep_w = 48.0f32.min(rem);
            let rbtn_budget = (rem - min_rep_w - 2.0 * gap2).max(0.0);
            let rbtn_w = (rbtn_budget * 0.5).min(90.0);
            let rx = inner_x + spacer;
            let rf_w = (inner_x + inner_w - 2.0 * rbtn_w - 2.0 * gap2 - rx).max(0.0);
            let rf = Rect::new(rx, row2_y, rf_w, 32.0);
            let rb1 = Rect::new(rf.right() + gap2, row2_y, rbtn_w, 32.0);
            let rb2 = Rect::new(rb1.right() + gap2, row2_y, rbtn_w, 32.0);
            (Some(rf), Some(rb1), Some(rb2))
        } else {
            (None, None, None)
        };

        let notice = if self.is_open()
            && let Some((ref msg, _)) = self.notice
        {
            let max_tw = (card.w - 36.0).max(1.0);
            let key = (max_tw.to_bits(), scale.to_bits());
            let cached_dims = self.notice_cache.borrow().as_ref().and_then(|c| {
                ((c.max_tw_bits, c.scale_bits) == key).then_some((c.w, c.h))
            });
            let (tw, th) = if let Some(dims) = cached_dims {
                dims
            } else {
                let (layout, w, h) = match text_res.text.create_wrapped_layout_measured(
                    msg,
                    text_res.find_notice_fmt(),
                    max_tw,
                    scale,
                ) {
                    Some((layout, w, h)) => (Some(layout), w, h),
                    None => (None, 0.0, 0.0),
                };
                *self.notice_cache.borrow_mut() = Some(NoticeBoxCache {
                    max_tw_bits: key.0,
                    scale_bits: key.1,
                    w,
                    h,
                    layout,
                });
                (w, h)
            };
            let nw = (tw + 36.0).min(card.w.max(1.0));
            let nh = th + 31.0;
            let nx = clamp_f32(
                card.x + (card.w - nw) * 0.5,
                editor_area.x,
                (editor_area.right() - nw).max(editor_area.x),
            );
            let ny = clamp_f32(
                card.bottom() + 8.0,
                editor_area.y,
                (editor_area.bottom() - nh).max(editor_area.y),
            );
            Some(Rect::new(nx, ny, nw, nh))
        } else {
            None
        };

        FindBarLayout {
            card,
            clip_lane,
            chevron,
            query,
            query_search,
            next,
            prev,
            options,
            close,
            replace,
            replace_btn,
            replace_all_btn,
            notice,
        }
    }

    pub(crate) fn emit_hits(
        &self,
        editor_area: Rect,
        ui: UiCtx<'_>,
        focus: ControlId,
        hits: &mut HitList,
    ) {
        if !self.is_open() {
            return;
        }
        let layout = self.compute_layout(editor_area, ui.fonts, ui.scale);
        hits.push(ControlId::FindCard, layout.card);
        if let Some(nr) = layout.notice {
            hits.push(ControlId::FindCard, nr);
        }
        hits.push(ControlId::Find(FindBtn::Chevron), layout.chevron);
        hits.push(ControlId::Field(FieldId::FindQuery), layout.query);
        if focus == ControlId::Field(FieldId::FindQuery) && !self.query.edit().is_empty() {
            hits.push(
                ControlId::FieldClear(FieldId::FindQuery),
                self.query.clear_rect(layout.query),
            );
        }
        hits.push(ControlId::Find(FindBtn::QuerySearch), layout.query_search);
        hits.push(ControlId::Find(FindBtn::Next), layout.next);
        hits.push(ControlId::Find(FindBtn::Prev), layout.prev);
        hits.push(ControlId::Find(FindBtn::Options), layout.options);
        hits.push(ControlId::Find(FindBtn::Close), layout.close);
        if let Some(rr) = layout.replace {
            hits.push(ControlId::Field(FieldId::FindReplace), rr);
            if focus == ControlId::Field(FieldId::FindReplace) && !self.replace.edit().is_empty() {
                hits.push(
                    ControlId::FieldClear(FieldId::FindReplace),
                    self.replace.clear_rect(rr),
                );
            }
        }
        if let Some(rb) = layout.replace_btn {
            hits.push(ControlId::Find(FindBtn::ReplaceOne), rb);
        }
        if let Some(rab) = layout.replace_all_btn {
            hits.push(ControlId::Find(FindBtn::ReplaceAll), rab);
        }
    }

    pub(crate) fn field_rect(&self, id: FieldId, editor_area: Rect, ui: UiCtx<'_>) -> Option<Rect> {
        if !self.is_open() {
            return None;
        }
        let layout = self.compute_layout(editor_area, ui.fonts, ui.scale);
        match id {
            FieldId::FindQuery => Some(layout.query),
            FieldId::FindReplace => layout.replace,
            FieldId::DialogGoTo => None,
        }
    }

    pub(crate) fn intersects_dirty(
        &self,
        editor_area: Rect,
        text_res: &UiFonts,
        scale: f32,
        clip_dip: Rect,
    ) -> bool {
        if !self.is_visible() {
            return false;
        }
        let layout = self.compute_layout(editor_area, text_res, scale);
        if layout.card.expand(32.0).intersect(clip_dip).is_some() {
            return true;
        }
        if let Some(nr) = layout.notice
            && nr.expand(24.0).intersect(clip_dip).is_some()
        {
            return true;
        }
        false
    }

    pub(crate) fn prepare_fields(&mut self, editor_area: Rect, ui: UiCtx<'_>) {
        if !self.is_visible() {
            return;
        }
        let layout = self.compute_layout(editor_area, ui.fonts, ui.scale);
        self.query.ensure_caret_visible(ui.fonts, layout.query);
        if let Some(rr) = layout.replace {
            self.replace.ensure_caret_visible(ui.fonts, rr);
        }
    }

    pub(crate) fn paint(&self, ctx: &PaintCtx<'_>, p: FindBarPaint<'_>) {
        if !self.is_visible() {
            return;
        }
        let theme = p.theme;
        let pal = theme.pal;
        let fonts = theme.fonts;
        let hovered = p.hovered;
        let pressed = p.pressed;
        let layout = self.compute_layout(p.editor_area, fonts, ctx.scale);
        if layout.card.w <= 0.0 || layout.card.h <= 0.0 {
            return;
        }
        let prog = self.current_progress(p.now);

        let (sx, sy) = match self.phase {
            FindPhase::Opening { .. } => {
                let s = 0.01 + 0.99 * prog;
                (s, s)
            }
            FindPhase::Closing { .. } => {
                let min_sx = (20.0 / layout.card.w).min(1.0);
                let min_sy = (20.0 / layout.card.h).min(1.0);
                (min_sx + (1.0 - min_sx) * prog, min_sy + (1.0 - min_sy) * prog)
            }
            FindPhase::Open | FindPhase::Closed => (1.0, 1.0),
        };

        ctx.with_clip(layout.clip_lane, || {
            ctx.with_scale_xy_around(
                layout.card.x + layout.card.w * 0.5,
                layout.card.y + layout.card.h * 0.5,
                sx,
                sy,
                || {
                    draw_flyout_card(
                        ctx,
                        layout.card,
                        8.0,
                        ShadowElevation::Z32R8,
                        pal.card.panel,
                        pal.flyout_stroke,
                        pal,
                    );

                    let chev_glyph = if self.expanded {
                        UiGlyph::ChevronDown
                    } else {
                        UiGlyph::ChevronRight
                    };
                    let (ch_h, ch_p) =
                        control_btn_state(hovered, pressed, ControlId::Find(FindBtn::Chevron));
                    draw_subtle_icon_button(
                        ctx,
                        layout.chevron,
                        chev_glyph,
                        theme,
                        pal.text_primary,
                        ButtonState {
                            hovered: ch_h,
                            pressed: ch_p,
                            enabled: true,
                        },
                    );

                    let q_hovered = pressed.is_none()
                        && matches!(
                            hovered,
                            Some(
                                ControlId::Field(FieldId::FindQuery)
                                    | ControlId::FieldClear(FieldId::FindQuery)
                                    | ControlId::Find(FindBtn::QuerySearch)
                            )
                        );
                    let (qc_h, qc_p) = control_btn_state(
                        hovered,
                        pressed,
                        ControlId::FieldClear(FieldId::FindQuery),
                    );
                    self.query.paint(
                        ctx,
                        FieldPaint {
                            rect: layout.query,
                            theme,
                            surface: &pal.card,
                            focused: p.query_focused,
                            window_active: p.window_active,
                            caret_visible: p.caret_visible,
                            caret_w_dip: p.caret_w_dip,
                            hovered: q_hovered,
                            clear_hovered: qc_h,
                            clear_pressed: qc_p,
                        },
                    );

                    let (sq_h, sq_p) =
                        control_btn_state(hovered, pressed, ControlId::Find(FindBtn::QuerySearch));
                    draw_subtle_icon_button(
                        ctx,
                        layout.query_search,
                        UiGlyph::Search,
                        theme,
                        if p.query_focused {
                            pal.text_secondary
                        } else {
                            pal.text_primary
                        },
                        ButtonState {
                            hovered: sq_h,
                            pressed: sq_p,
                            enabled: true,
                        },
                    );

                    for (rect, btn, glyph, active) in [
                        (layout.next, FindBtn::Next, UiGlyph::FindNext, false),
                        (layout.prev, FindBtn::Prev, UiGlyph::FindPrev, false),
                        (
                            layout.options,
                            FindBtn::Options,
                            UiGlyph::FindOptions,
                            p.options_open,
                        ),
                        (layout.close, FindBtn::Close, UiGlyph::FindClose, false),
                    ] {
                        let (h, pr) = control_btn_state(hovered, pressed, ControlId::Find(btn));
                        draw_subtle_icon_button(
                            ctx,
                            rect,
                            glyph,
                            theme,
                            pal.text_primary,
                            ButtonState {
                                hovered: h,
                                pressed: pr || active,
                                enabled: true,
                            },
                        );
                    }

                    if let (Some(rr), Some(rb1), Some(rb2)) =
                        (layout.replace, layout.replace_btn, layout.replace_all_btn)
                    {
                        let r_hovered = pressed.is_none()
                            && matches!(
                                hovered,
                                Some(
                                    ControlId::Field(FieldId::FindReplace)
                                        | ControlId::FieldClear(FieldId::FindReplace)
                                )
                            );
                        let (rc_h, rc_p) = control_btn_state(
                            hovered,
                            pressed,
                            ControlId::FieldClear(FieldId::FindReplace),
                        );
                        self.replace.paint(
                            ctx,
                            FieldPaint {
                                rect: rr,
                                theme,
                                surface: &pal.card,
                                focused: p.replace_focused,
                                window_active: p.window_active,
                                caret_visible: p.caret_visible,
                                caret_w_dip: p.caret_w_dip,
                                hovered: r_hovered,
                                clear_hovered: rc_h,
                                clear_pressed: rc_p,
                            },
                        );
                        for (rect, btn, label) in [
                            (rb1, FindBtn::ReplaceOne, "Replace"),
                            (rb2, FindBtn::ReplaceAll, "Replace all"),
                        ] {
                            let (h, pr) = control_btn_state(hovered, pressed, ControlId::Find(btn));
                            draw_push_button(
                                ctx,
                                rect,
                                label,
                                PushButtonStyle {
                                    theme,
                                    surface: &pal.card,
                                    state: ButtonState {
                                        hovered: h,
                                        pressed: pr,
                                        enabled: true,
                                    },
                                    accented: false,
                                    focus_ring: false,
                                },
                            );
                        }
                    }
                },
            );
        });

        // Notice toast renders below Find card outside the card clip lane.
        if let (Some(nr), Some((msg, _))) = (layout.notice, &self.notice) {
            draw_flyout_card(
                ctx,
                nr,
                8.0,
                ShadowElevation::Z16R8,
                pal.find_notice,
                pal.flyout_stroke,
                pal,
            );
            let text_rect = Rect::new(
                nr.x + 18.0,
                nr.y + 16.0,
                (nr.w - 36.0).max(1.0),
                (nr.h - 31.0).max(1.0),
            );
            let cache = self.notice_cache.borrow();
            if let Some(layout) = cache.as_ref().and_then(|c| c.layout.as_ref()) {
                ctx.draw_layout_clipped(layout, text_rect, pal.text_primary);
            } else {
                fonts.draw_text(ctx, msg, fonts.find_notice_fmt(), text_rect, pal.text_primary);
            }
        }
    }
}
