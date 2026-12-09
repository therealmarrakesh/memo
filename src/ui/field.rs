use std::cell::{Ref, RefCell};

use crate::geom::{Rect, clamp_f32, snap_stroke};
use crate::gfx::{Color, PaintCtx, TextHitRect, TextLayout};
use crate::text::edit::{DragMode, EditOutcome, ImeComposition, TextEdit};
use crate::ui::fonts::{UiFonts, UiGlyph};
use crate::ui::theme::{SurfaceColors, Theme};
use crate::ui::{ButtonState, draw_subtle_icon_button};

pub(crate) fn draw_ime_clause_underlines(
    ctx: &PaintCtx<'_>,
    ime: &ImeComposition,
    ul_y: f32,
    color: Color,
    mut span_x: impl FnMut(usize, usize) -> Option<(f32, f32)>,
) {
    let thin_h = snap_stroke(1.0, ctx.scale);
    let thick_h = snap_stroke(2.0, ctx.scale);
    let mut draw = |b0: usize, b1: usize, thick: bool| {
        if let Some((x0, x1)) = span_x(b0, b1)
            && x1 > x0
        {
            let h = if thick { thick_h } else { thin_h };
            ctx.fill_rect_unsnapped(Rect::new(x0, ul_y, x1 - x0, h), color);
        }
    };
    if !ime.clauses.is_empty() {
        for clause in &ime.clauses {
            if clause.end <= clause.start {
                continue;
            }
            draw(clause.start, clause.end, clause.target);
        }
    } else {
        draw(ime.start, ime.start + ime.len, false);
    }
}

const FIELD_TEXT_LEFT_PAD: f32 = 9.0;
const FIELD_TEXT_RIGHT_PAD: f32 = 33.0;
const FIELD_CARET_H: f32 = 19.0;

struct CachedFieldLayout {
    text_rev: u64,
    h_bits: u32,
    layout: TextLayout,
}

pub(crate) struct FieldPaint<'a> {
    pub rect: Rect,
    pub theme: Theme<'a>,
    pub surface: &'a SurfaceColors,
    pub focused: bool,
    pub window_active: bool,
    pub caret_visible: bool,
    pub caret_w_dip: f32,
    pub hovered: bool,
    pub clear_hovered: bool,
    pub clear_pressed: bool,
}

pub(crate) struct SingleLineField {
    edit: TextEdit,
    cached_layout: RefCell<Option<CachedFieldLayout>>,
    hit_boxes: RefCell<Vec<TextHitRect>>,
    scroll_x: f32,
    right_pad: f32,
    clear_right_offset: f32,
    placeholder: &'static str,
}

impl SingleLineField {
    pub(crate) fn new(initial: String, digits_only: bool, select_all: bool) -> Self {
        Self::with_options(initial, digits_only, select_all, "", FIELD_TEXT_RIGHT_PAD, 2.0)
    }

    pub(crate) fn with_options(
        initial: String,
        digits_only: bool,
        select_all: bool,
        placeholder: &'static str,
        right_pad: f32,
        clear_right_offset: f32,
    ) -> Self {
        Self {
            edit: TextEdit::from_single_line(&initial, digits_only, select_all),
            cached_layout: RefCell::new(None),
            hit_boxes: RefCell::new(Vec::new()),
            scroll_x: 0.0,
            right_pad,
            clear_right_offset,
            placeholder,
        }
    }

    pub(crate) fn edit(&self) -> &TextEdit {
        &self.edit
    }

    pub(crate) fn edit_mut(&mut self) -> &mut TextEdit {
        &mut self.edit
    }

    pub(crate) fn clear_programmatic(&mut self) {
        self.edit.clear_programmatic();
        self.scroll_x = 0.0;
    }

    pub(crate) fn set_text_programmatic(&mut self, raw: &str, select_all: bool) {
        self.edit.set_text_programmatic(raw, select_all);
        self.scroll_x = 0.0;
    }

    pub(crate) fn ime_cancel(&mut self) -> bool {
        !matches!(self.edit.ime_cancel(), EditOutcome::None)
    }

    pub(crate) fn clear_rect(&self, field_rect: Rect) -> Rect {
        let avail = (field_rect.w - self.clear_right_offset).max(0.0);
        let w = 31.0f32.min(avail);
        Rect::new(
            (field_rect.right() - self.clear_right_offset - w).max(field_rect.x),
            field_rect.y + ((field_rect.h - 28.0) * 0.5).floor(),
            w,
            28.0,
        )
    }

    fn text_clip_rect(&self, field_rect: Rect) -> Rect {
        Rect::new(
            field_rect.x + FIELD_TEXT_LEFT_PAD,
            field_rect.y,
            (field_rect.w - FIELD_TEXT_LEFT_PAD - self.right_pad).max(1.0),
            field_rect.h,
        )
    }

    fn cached_layout(&self, text_res: &UiFonts, h: f32) -> Option<Ref<'_, TextLayout>> {
        let rope = self.edit.rope();
        if rope.is_empty() {
            return None;
        }
        let rev = self.edit.rev();
        let h_bits = h.to_bits();
        {
            let mut slot = self.cached_layout.borrow_mut();
            let hit = matches!(
                slot.as_ref(),
                Some(c) if c.text_rev == rev && c.h_bits == h_bits
            );
            if !hit {
                let layout = text_res.text.create_sanitized_layout(
                    rope.chunks_in_range(0..rope.len_bytes()),
                    text_res.field_fmt(),
                    100_000.0,
                    h,
                )?;
                *slot = Some(CachedFieldLayout {
                    text_rev: rev,
                    h_bits,
                    layout,
                });
            }
        }
        Ref::filter_map(self.cached_layout.borrow(), |slot| {
            slot.as_ref().map(|c| &c.layout)
        })
        .ok()
    }

    fn byte_to_x(&self, layout: &TextLayout, byte_pos: usize) -> f32 {
        let u16_pos = self.edit.rope().byte_to_utf16_offset(0, byte_pos);
        layout.pos_to_x(u16_pos)
    }

    fn x_to_byte(&self, layout: &TextLayout, local_x: f32) -> usize {
        let rope = self.edit.rope();
        let raw = match layout.x_to_u16(local_x.max(0.0), 10.0) {
            Some(u16_idx) => rope.utf16_offset_to_byte(0, rope.len_bytes(), u16_idx),
            None => rope.len_bytes(),
        };
        rope.snap_grapheme_floor(raw)
    }

    fn hit_test_x(&self, px: f32, field_rect: Rect, text_res: &UiFonts) -> usize {
        let clip = self.text_clip_rect(field_rect);
        let local_x = px - clip.x + self.scroll_x;
        let layout = self.cached_layout(text_res, field_rect.h);
        layout
            .as_deref()
            .map_or(self.edit.rope().len_bytes(), |l| self.x_to_byte(l, local_x))
    }

    pub(crate) fn caret_and_ime_rects(
        &self,
        text_res: &UiFonts,
        field_rect: Rect,
        caret_w_dip: f32,
    ) -> (Rect, Rect) {
        let clip = self.text_clip_rect(field_rect);
        let y = field_rect.y + ((field_rect.h - FIELD_CARET_H) * 0.5).floor();
        let layout = self.cached_layout(text_res, field_rect.h);
        if let Some(lay) = layout.as_deref() {
            let cx = self.byte_to_x(lay, self.edit.sel().head);
            let caret = Rect::new(clip.x + cx - self.scroll_x, y, caret_w_dip, FIELD_CARET_H);
            let ime = if let Some(ime) = self.edit.ime() {
                let sx = self.byte_to_x(lay, ime.start);
                Rect::new(clip.x + sx - self.scroll_x, y, caret_w_dip, FIELD_CARET_H)
            } else {
                caret
            };
            (caret, ime)
        } else {
            let r = Rect::new(clip.x, y, caret_w_dip, FIELD_CARET_H);
            (r, r)
        }
    }

    pub(crate) fn on_lbutton_down(
        &mut self,
        px: f32,
        field_rect: Rect,
        text_res: &UiFonts,
        shift: bool,
        click_count: u8,
    ) -> DragMode {
        let pos = self.hit_test_x(px, field_rect, text_res);
        let mode = self.edit.mouse_down_at(pos, click_count, shift);
        self.ensure_caret_visible(text_res, field_rect);
        mode
    }

    pub(crate) fn on_drag_move(
        &mut self,
        mode: DragMode,
        px: f32,
        field_rect: Rect,
        text_res: &UiFonts,
    ) -> bool {
        let pos = self.hit_test_x(px, field_rect, text_res);
        let changed = self.edit.mouse_drag_to(mode, pos);
        if changed {
            self.ensure_caret_visible(text_res, field_rect);
        }
        changed
    }

    pub(crate) fn ensure_caret_visible(&mut self, text_res: &UiFonts, field_rect: Rect) {
        let clip = self.text_clip_rect(field_rect);
        let Some((cx, max_scroll)) = ({
            let layout = self.cached_layout(text_res, field_rect.h);
            layout.as_deref().map(|lay| {
                let cx = self.byte_to_x(lay, self.edit.sel().head);
                let end_x = self.byte_to_x(lay, self.edit.rope().len_bytes());
                (cx, (end_x + 2.0 - clip.w).max(0.0))
            })
        }) else {
            self.scroll_x = 0.0;
            return;
        };
        if cx < self.scroll_x {
            self.scroll_x = cx;
        } else if cx > self.scroll_x + clip.w - 2.0 {
            self.scroll_x = cx - (clip.w - 2.0);
        }
        self.scroll_x = clamp_f32(self.scroll_x, 0.0, max_scroll);
    }

    pub(crate) fn paint(&self, ctx: &PaintCtx<'_>, p: FieldPaint<'_>) {
        let field_rect = p.rect;
        let theme = p.theme;
        let pal = theme.pal;
        let fonts = theme.fonts;
        let surface = p.surface;
        let focused = p.focused;
        let window_active = p.window_active;
        let caret_visible = p.caret_visible;
        let caret_w_dip = p.caret_w_dip;
        let hovered = p.hovered;
        let clear_hovered = p.clear_hovered;
        let clear_pressed = p.clear_pressed;

        let layout = self.cached_layout(fonts, field_rect.h);

        let fill = if focused {
            pal.focused_field_fill
        } else if hovered && !pal.high_contrast {
            surface.ctrl_hover
        } else {
            surface.ctrl_rest
        };
        ctx.fill_rounded_rect_inset(field_rect, 4.0, 1.0, fill);

        let (bot_color, bot_thick) = if focused {
            (pal.accent, 2.0)
        } else {
            (surface.field_bottom, 1.0)
        };
        ctx.draw_split_border_rounded_rect(
            field_rect,
            4.0,
            surface.field_stroke,
            bot_color,
            bot_thick,
        );

        let clip = self.text_clip_rect(field_rect);
        ctx.with_clip(clip, || {
            if let Some(layout) = layout.as_deref() {
                let rope = self.edit.rope();
                if focused
                    && window_active
                    && !self.edit.is_composing()
                    && self.edit.has_selection()
                {
                    let (s, e) = self.edit.sel().ordered();
                    let u0 = rope.byte_to_utf16_offset(0, s) as u32;
                    let u1 = rope.byte_to_utf16_offset(0, e) as u32;
                    if u1 > u0 {
                        let mut boxes = self.hit_boxes.borrow_mut();
                        layout.hit_test_range(u0, u1 - u0, &mut boxes);
                        let sel_y =
                            field_rect.y + ((field_rect.h - FIELD_CARET_H) * 0.5).floor();
                        for b in boxes.iter() {
                            if b.width > 0.0 {
                                ctx.fill_rect_unsnapped(
                                    Rect::new(
                                        clip.x + b.left - self.scroll_x,
                                        sel_y,
                                        b.width,
                                        FIELD_CARET_H,
                                    ),
                                    pal.selection,
                                );
                            }
                        }
                    }
                }

                ctx.draw_layout(
                    clip.x - self.scroll_x,
                    field_rect.y,
                    layout,
                    pal.text_primary,
                );

                if let Some(ime) = self.edit.ime() {
                    let ul_y = field_rect.y
                        + (field_rect.h - 20.0) * 0.5
                        + fonts.field_baseline_dip()
                        + 2.0;
                    draw_ime_clause_underlines(
                        ctx,
                        ime,
                        ul_y,
                        pal.text_primary,
                        |b0, b1| {
                            if b1 <= b0 {
                                return None;
                            }
                            let x0 = clip.x + self.byte_to_x(layout, b0) - self.scroll_x + 0.5;
                            let x1 = clip.x + self.byte_to_x(layout, b1) - self.scroll_x - 0.5;
                            Some((x0, x1.max(x0 + 1.0)))
                        },
                    );
                }
            } else if self.edit.is_empty() && !self.placeholder.is_empty() {
                fonts.draw_text(
                    ctx,
                    self.placeholder,
                    fonts.field_fmt(),
                    clip,
                    pal.text_secondary,
                );
            }

            if focused && window_active && caret_visible && self.edit.shows_caret() {
                let cx = layout
                    .as_deref()
                    .map_or(0.0, |l| self.byte_to_x(l, self.edit.sel().head));
                let cy = field_rect.y + ((field_rect.h - FIELD_CARET_H) * 0.5).floor();
                ctx.fill_rect(
                    Rect::new(clip.x + cx - self.scroll_x, cy, caret_w_dip, FIELD_CARET_H),
                    pal.caret,
                );
            }
        });

        if focused && !self.edit.is_empty() {
            draw_subtle_icon_button(
                ctx,
                self.clear_rect(field_rect),
                UiGlyph::FieldClear,
                theme,
                pal.text_secondary,
                ButtonState {
                    hovered: clear_hovered,
                    pressed: clear_pressed && clear_hovered,
                    enabled: true,
                },
            );
        }
    }
}
