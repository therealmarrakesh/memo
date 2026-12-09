use std::fmt::Write as _;

use crate::geom::{Rect, ceil_dip, dpi_scale};
use crate::gfx::{PaintCtx, TextLayout};
use crate::input::{CaptionBtn, NcHit};
use crate::ui::fonts::{UiFonts, UiGlyph};
use crate::ui::menu::{
    BAR_MENU_COUNT, MENU_TRIGGER_GAP, MENU_TRIGGER_PAD, menu_labels, menu_trigger_rects,
};
use crate::ui::tabs::{TabDeck, TabEntry, TabStripLayout, TabStripPaint};
use crate::ui::theme::{Palette, Theme};
use crate::ui::{
    ButtonState, ChromeMetrics, ControlId, HitList, UiCtx, control_btn_state,
    draw_subtle_icon_button,
};

const MENU_SEP_Y: f32 = ChromeMetrics::MENU_BAR_Y + ChromeMetrics::MENU_BAR_H;
const MENU_RIGHT_PAD: f32 = 8.0;
const THEME_BTN_W: f32 = 30.0;
const THEME_BTN_H: f32 = ChromeMetrics::MENU_BAR_H;

const STATUS_BAR_H: f32 = ChromeMetrics::STATUS_TOTAL_H - ChromeMetrics::SEP_H;
const STATUS_SIDE_PAD: f32 = 22.0;
const STATUS_GAP: f32 = 24.0;
const STATUS_DIV_H: f32 = 16.0;
const EDITOR_MIN_PAD_V: f32 = 22.0;
const DEFAULT_EDITOR_LINE_H: f32 = 20.0;
pub(crate) const MIN_HEIGHT_DIP: f32 =
    ChromeMetrics::EDITOR_TOP + EDITOR_MIN_PAD_V + DEFAULT_EDITOR_LINE_H + ChromeMetrics::STATUS_TOTAL_H;

#[derive(Clone, Copy)]
pub(crate) struct StatusSnapshot {
    pub line_col: (usize, usize),
    pub char_counts: (Option<usize>, usize),
    pub zoom_pct: u32,
    pub eol: &'static str,
    pub enc: &'static str,
    pub line_height_dip: f32,
}

#[derive(Clone, Copy)]
pub(crate) struct TitleBarView {
    pub hovered: Option<ControlId>,
    pub pressed: Option<ControlId>,
    pub active: bool,
    pub maximized: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct MenuBarView {
    pub hovered: Option<ControlId>,
    pub pressed: Option<ControlId>,
    pub open_trigger: Option<usize>,
    pub focused_trigger: Option<(usize, bool)>,
}

struct StatusSlot<K> {
    key: K,
    layout: TextLayout,
    raw_w: f32,
}

fn update_status_slot<K: Eq>(
    slot: &mut Option<StatusSlot<K>>,
    key: K,
    build: impl FnOnce() -> Option<(TextLayout, f32)>,
) -> bool {
    if slot.as_ref().is_some_and(|s| s.key == key) {
        return false;
    }
    if let Some((layout, raw_w)) = build() {
        *slot = Some(StatusSlot { key, layout, raw_w });
        true
    } else {
        false
    }
}

#[derive(Default)]
pub(crate) struct StatusLayoutCache {
    ln_col: Option<StatusSlot<(usize, usize)>>,
    chars: Option<StatusSlot<(Option<usize>, usize)>>,
    zoom: Option<StatusSlot<u32>>,
    eol: Option<StatusSlot<&'static str>>,
    enc: Option<StatusSlot<&'static str>>,
    scratch: String,
    pub min_w_dip: f32,
    pub min_h_dip: f32,
    min_size_dpi: u32,
    min_size_status_bar: bool,
    min_size_line_h_bits: u32,
}

impl StatusLayoutCache {
    pub(crate) fn new(
        text: &UiFonts,
        dpi: u32,
        snap: StatusSnapshot,
        show_status_bar: bool,
    ) -> Self {
        let mut cache = Self::default();
        cache.update(text, dpi, snap, show_status_bar);
        cache
    }

    pub(crate) fn update(
        &mut self,
        text: &UiFonts,
        dpi: u32,
        snap: StatusSnapshot,
        show_status_bar: bool,
    ) {
        let mut changed = false;
        if show_status_bar {
            let fmt = &text.status_fmt;
            let s = &mut self.scratch;
            changed |= update_status_slot(&mut self.ln_col, snap.line_col, || {
                s.clear();
                let _ = write!(s, "Ln {}, Col {}", snap.line_col.0, snap.line_col.1);
                text.text.create_measured_layout(s, fmt)
            });
            changed |= update_status_slot(&mut self.chars, snap.char_counts, || {
                let (sel_opt, total) = snap.char_counts;
                s.clear();
                if let Some(sel) = sel_opt {
                    write_with_commas(s, sel);
                    s.push_str(" of ");
                }
                write_with_commas(s, total);
                s.push_str(if total == 1 {
                    " character"
                } else {
                    " characters"
                });
                text.text.create_measured_layout(s, fmt)
            });
            changed |= update_status_slot(&mut self.zoom, snap.zoom_pct, || {
                s.clear();
                let _ = write!(s, "{}%", snap.zoom_pct);
                text.text.create_measured_layout(s, fmt)
            });
            changed |= update_status_slot(&mut self.eol, snap.eol, || {
                text.text.create_measured_layout(snap.eol, fmt)
            });
            changed |= update_status_slot(&mut self.enc, snap.enc, || {
                text.text.create_measured_layout(snap.enc, fmt)
            });
        }

        let line_h_bits = snap.line_height_dip.to_bits();
        if !changed
            && self.min_size_dpi == dpi
            && self.min_size_status_bar == show_status_bar
            && self.min_size_line_h_bits == line_h_bits
        {
            return;
        }
        let scale = dpi_scale(dpi);
        let triggers = menu_trigger_rects(text, scale);
        let menu_w = triggers[BAR_MENU_COUNT - 1].right()
            + MENU_TRIGGER_GAP
            + MENU_RIGHT_PAD
            + THEME_BTN_W;
        let mut min_w = ChromeMetrics::MIN_TITLE_BAR_W.max(menu_w);
        if show_status_bar {
            let mut status_w = STATUS_SIDE_PAD * 2.0 + STATUS_GAP * 8.0 + 3.0 + 1.0;
            for raw_w in [
                self.ln_col.as_ref().map_or(0.0, |s| s.raw_w),
                self.chars.as_ref().map_or(0.0, |s| s.raw_w),
                self.zoom.as_ref().map_or(0.0, |s| s.raw_w),
                self.eol.as_ref().map_or(0.0, |s| s.raw_w),
                self.enc.as_ref().map_or(0.0, |s| s.raw_w),
            ] {
                status_w += ceil_dip(raw_w, scale);
            }
            min_w = min_w.max(status_w);
        }
        self.min_w_dip = min_w;
        let status_h = if show_status_bar {
            ChromeMetrics::STATUS_TOTAL_H
        } else {
            0.0
        };
        self.min_h_dip = ChromeMetrics::EDITOR_TOP + EDITOR_MIN_PAD_V + snap.line_height_dip + status_h;
        self.min_size_dpi = dpi;
        self.min_size_status_bar = show_status_bar;
        self.min_size_line_h_bits = line_h_bits;
    }
}

fn caption_rects(w_dip: f32) -> (Rect, Rect, Rect) {
    let btn = |x| Rect::new(x, 0.0, ChromeMetrics::CAPTION_BTN_W, ChromeMetrics::CAPTION_BTN_H);
    (
        btn(w_dip - ChromeMetrics::CAPTION_TOTAL_W),
        btn(w_dip - ChromeMetrics::CAPTION_BTN_W * 2.0),
        btn(w_dip - ChromeMetrics::CAPTION_BTN_W),
    )
}

fn theme_toggle_rect(w_dip: f32) -> Rect {
    Rect::new(
        (w_dip - MENU_RIGHT_PAD - THEME_BTN_W).max(0.0),
        ChromeMetrics::MENU_BAR_Y,
        THEME_BTN_W,
        THEME_BTN_H,
    )
}

pub(crate) fn emit_hits<T, O>(ui: UiCtx<'_>, tabs: &TabDeck<T, O>, hits: &mut HitList) {
    for (i, &tr) in menu_trigger_rects(ui.fonts, ui.scale).iter().enumerate() {
        hits.push(ControlId::MenuTrigger(i as u8), tr);
    }
    hits.push(ControlId::ThemeToggle, theme_toggle_rect(ui.vp_w));
    tabs.emit_hits(hits);
    let (min, max, close) = caption_rects(ui.vp_w);
    hits.push(ControlId::Caption(CaptionBtn::Minimize), min);
    hits.push(ControlId::Caption(CaptionBtn::Maximize), max);
    hits.push(ControlId::Caption(CaptionBtn::Close), close);
}

pub(crate) fn classify_nchittest_dip(w_dip: f32, strip: &TabStripLayout, x: f32, y: f32) -> NcHit {
    let (min, max, close) = caption_rects(w_dip);
    if close.contains(x, y) {
        return NcHit::Button(CaptionBtn::Close);
    }
    if max.contains(x, y) {
        return NcHit::Button(CaptionBtn::Maximize);
    }
    if min.contains(x, y) {
        return NcHit::Button(CaptionBtn::Minimize);
    }
    if (0.0..ChromeMetrics::TITLE_BAR_H).contains(&y) && !strip.contains_interactive(x, y) {
        return NcHit::Caption;
    }
    NcHit::Client
}

fn write_with_commas(out: &mut String, mut n: usize) {
    let mut digits = [0u8; 24];
    let mut len = 0usize;
    if n == 0 {
        out.push('0');
        return;
    }
    while n > 0 {
        digits[len] = b'0' + (n % 10) as u8;
        n /= 10;
        len += 1;
    }
    for i in 0..len {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digits[len - 1 - i] as char);
    }
}

pub(crate) fn draw_title_bar<T, O>(
    ctx: &PaintCtx<'_>,
    view: TitleBarView,
    tabs: &TabDeck<T, O>,
    theme: Theme<'_>,
    w: f32,
    tab_info: impl Fn(&TabEntry<T>) -> (&str, bool),
) {
    tabs.paint(
        ctx,
        TabStripPaint {
            hovered: view.hovered,
            pressed: view.pressed,
            theme,
        },
        tab_info,
    );

    let (min_r, max_r, close_r) = caption_rects(w);
    let max_glyph = if view.maximized {
        UiGlyph::CaptionRestore
    } else {
        UiGlyph::CaptionMax
    };
    for (rect, btn, glyph, nudge) in [
        (min_r, CaptionBtn::Minimize, UiGlyph::CaptionMin, (1.0, 1.0)),
        (max_r, CaptionBtn::Maximize, max_glyph, (0.0, 0.0)),
        (close_r, CaptionBtn::Close, UiGlyph::CaptionClose, (0.0, 0.0)),
    ] {
        draw_caption_button(ctx, view, theme, rect, btn, glyph, nudge);
    }
}

fn draw_caption_button(
    ctx: &PaintCtx<'_>,
    view: TitleBarView,
    theme: Theme<'_>,
    rect: Rect,
    btn: CaptionBtn,
    glyph: UiGlyph,
    nudge: (f32, f32),
) {
    let pal = theme.pal;
    let is_close = btn == CaptionBtn::Close;
    let (is_hovered, is_pressed) =
        control_btn_state(view.hovered, view.pressed, ControlId::Caption(btn));

    if is_pressed {
        ctx.fill_rect(
            rect,
            if is_close {
                pal.close_press
            } else {
                pal.subtle_press
            },
        );
    } else if is_hovered {
        ctx.fill_rect(
            rect,
            if is_close {
                pal.close_hover
            } else {
                pal.layer_hover
            },
        );
    }

    let glyph_color = if is_close && is_pressed {
        pal.close_glyph_press
    } else if is_close && is_hovered {
        pal.close_glyph_hover
    } else if pal.high_contrast && (is_pressed || is_hovered) {
        pal.on_accent
    } else if is_pressed {
        pal.caption_pressed
    } else if is_hovered || view.active {
        // Hovering a caption button on an inactive window restores the active glyph color.
        pal.caption_active
    } else {
        pal.caption_inactive
    };

    let glyph_rect = Rect::new(rect.x + nudge.0, rect.y + nudge.1, rect.w, rect.h);
    theme.fonts.draw_glyph(ctx, glyph, glyph_rect, glyph_color);
}

pub(crate) fn draw_menu_bar(
    ctx: &PaintCtx<'_>,
    view: MenuBarView,
    theme: Theme<'_>,
    w: f32,
) {
    let pal = theme.pal;
    let trigger_rects = menu_trigger_rects(theme.fonts, ctx.scale);
    ctx.fill_rect(
        Rect::new(0.0, ChromeMetrics::MENU_BAR_Y, w, ChromeMetrics::MENU_BAR_H),
        pal.layer,
    );
    ctx.fill_rect(Rect::new(0.0, MENU_SEP_Y, w, ChromeMetrics::SEP_H), pal.stroke);

    let label_y = ChromeMetrics::MENU_BAR_Y + (ChromeMetrics::MENU_BAR_H - 18.0) * 0.5 + 1.0;

    for (i, ((layout, raw_w), tr)) in menu_labels(theme.fonts)
        .iter()
        .zip(trigger_rects.iter())
        .enumerate()
    {
        let pill = Rect::new(tr.x, tr.y + 2.0, tr.w, tr.h - 4.0);
        let is_open = view.open_trigger == Some(i);
        let is_hovered =
            view.hovered == Some(ControlId::MenuTrigger(i as u8)) && view.pressed.is_none();
        let is_focused = view.focused_trigger.is_some_and(|(idx, _)| idx == i);
        let show_ring = view
            .focused_trigger
            .is_some_and(|(idx, ring)| idx == i && ring);

        if is_open {
            ctx.fill_rounded_rect(pill, 4.0, pal.subtle_press);
        } else if is_hovered || is_focused {
            ctx.fill_rounded_rect(pill, 4.0, pal.subtle_hover);
        }
        let text_c = if pal.high_contrast && (is_open || is_hovered || is_focused) {
            pal.on_accent
        } else {
            pal.text_primary
        };
        let tw = ceil_dip(*raw_w, ctx.scale);
        ctx.draw_layout_clipped(
            layout,
            Rect::new(tr.x + MENU_TRIGGER_PAD, label_y, tw, 18.0),
            text_c,
        );
        if show_ring {
            let ring_r = Rect::new(pill.x - 1.0, pill.y, pill.w + 2.0, pill.h + 1.0);
            ctx.draw_focus_ring(ring_r, 5.0, pal.focus_outer, pal.focus_inner);
        }
    }

    let btn = theme_toggle_rect(w);
    let pill = Rect::new(btn.x, btn.y + 2.0, btn.w, btn.h - 4.0);
    let icon = if pal.is_dark {
        UiGlyph::ThemeSun
    } else {
        UiGlyph::ThemeMoon
    };
    let (h, p) = control_btn_state(view.hovered, view.pressed, ControlId::ThemeToggle);
    draw_subtle_icon_button(
        ctx,
        pill,
        icon,
        theme,
        pal.text_primary,
        ButtonState {
            hovered: h,
            pressed: p,
            enabled: true,
        },
    );
}

pub(crate) fn draw_status_bar(
    ctx: &PaintCtx<'_>,
    cache: &StatusLayoutCache,
    pal: &Palette,
    w: f32,
    sep_y: f32,
) {
    ctx.fill_rect(Rect::new(0.0, sep_y, w, ChromeMetrics::SEP_H), pal.divider);
    let bar_y = sep_y + ChromeMetrics::SEP_H;
    ctx.fill_rect(Rect::new(0.0, bar_y, w, STATUS_BAR_H), pal.layer);

    let (Some(ln), Some(ch), Some(zoom), Some(eol), Some(enc)) = (
        cache.ln_col.as_ref(),
        cache.chars.as_ref(),
        cache.zoom.as_ref(),
        cache.eol.as_ref(),
        cache.enc.as_ref(),
    ) else {
        return;
    };

    let text_y = bar_y + (STATUS_BAR_H - 16.0) * 0.5;
    let div_y = bar_y + (STATUS_BAR_H - STATUS_DIV_H) * 0.5;

    let ln_w = ceil_dip(ln.raw_w, ctx.scale);
    let ch_w = ceil_dip(ch.raw_w, ctx.scale);
    let zoom_w = ceil_dip(zoom.raw_w, ctx.scale);
    let eol_w = ceil_dip(eol.raw_w, ctx.scale);
    let enc_w = ceil_dip(enc.raw_w, ctx.scale);

    let mut lx = STATUS_SIDE_PAD;
    ctx.draw_layout_clipped(
        &ln.layout,
        Rect::new(lx, text_y, ln_w, 16.0),
        pal.text_secondary,
    );
    lx += ln_w + STATUS_GAP;
    ctx.fill_hairline(Rect::new(lx, div_y, 1.0, STATUS_DIV_H), pal.divider);
    lx += 1.0 + STATUS_GAP;
    ctx.draw_layout_clipped(
        &ch.layout,
        Rect::new(lx, text_y, ch_w, 16.0),
        pal.text_secondary,
    );
    let left_end = lx + ch_w;

    let mut rx = w - STATUS_SIDE_PAD;
    rx -= enc_w;
    ctx.draw_layout_clipped(
        &enc.layout,
        Rect::new(rx, text_y, enc_w, 16.0),
        pal.text_secondary,
    );
    rx -= STATUS_GAP + 1.0;
    ctx.fill_hairline(Rect::new(rx, div_y, 1.0, STATUS_DIV_H), pal.divider);
    rx -= STATUS_GAP + eol_w;
    ctx.draw_layout_clipped(
        &eol.layout,
        Rect::new(rx, text_y, eol_w, 16.0),
        pal.text_secondary,
    );
    rx -= STATUS_GAP + 1.0;
    ctx.fill_hairline(Rect::new(rx, div_y, 1.0, STATUS_DIV_H), pal.divider);
    rx -= STATUS_GAP + zoom_w;
    ctx.draw_layout_clipped(
        &zoom.layout,
        Rect::new(rx, text_y, zoom_w, 16.0),
        pal.text_secondary,
    );
    let right_start = rx;

    let spacer_start = left_end + STATUS_GAP;
    let spacer_end = right_start - STATUS_GAP;
    let spacer_w = spacer_end - spacer_start;
    if spacer_w < 1.5 {
        let mid_x = (spacer_start + spacer_end) * 0.5 - 0.5;
        ctx.fill_hairline(Rect::new(mid_x, div_y, 1.0, STATUS_DIV_H), pal.divider);
    }
}
