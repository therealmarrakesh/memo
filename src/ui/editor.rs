use std::cell::RefCell;
use std::ops::Range;

use crate::geom::{PointPx, Rect, RectPx, clamp_f32, round_htz};
use crate::gfx::{PaintCtx, Result, TextEngine, TextHitRect, TextLayout};
use crate::text::SelRange;
use crate::text::edit::{DragMode, EditOutcome, EditPolicy, EditSpan, ImeComposition, TextEdit};
use crate::text::rope::Rope;
use crate::text::search::ReplaceAllOutput;
use crate::ui::fonts::{EditorFont, UiFonts};
use crate::ui::theme::Palette;
use crate::ui::wrap::{
    VisualRow, WrapCtx, WrapIndex, WrapResetParams, ascii_byte_cols, ascii_tab_cols_in_range,
};
use crate::ui::ScrollbarAxis;
use crate::ui::field::draw_ime_clause_underlines;
use crate::ui::scrollbar::{
    AxisLayoutInput, SB_TRACK, ScrollbarGeom, ScrollbarState, compute_axis_geom,
};

pub(crate) const AUTOSCROLL_EDGE_DIP: f32 = 16.0;
pub(crate) const AUTOSCROLL_INTERVAL_MS: u64 = 16;

const EDITOR_PAD_LEFT: f32 = 18.0;
const EDITOR_PAD_RIGHT: f32 = 12.0;
const EDITOR_PAD_TOP: f32 = 11.0;
const EDITOR_PAD_BOTTOM: f32 = 11.0;
const HORIZ_TRAIL_CUSHION: f32 = 10.0;

const HUGE_LINE_BYTES: usize = 4096;
const UNWRAPPED_ASCII_EXACT_LIMIT: usize = 64 * 1024;
const UNWRAPPED_NON_ASCII_EXACT_LIMIT: usize = 16 * 1024;
const HUGE_WINDOW_MARGIN: f32 = 256.0;
const GIANT_WINDOW_MAX_BYTES: usize = 4096;

const ROW_CACHE_LIMIT: usize = 256;
const ROW_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;

const UNWRAPPED_INITIAL_SCAN: usize = 512;
const UNWRAPPED_EDIT_SCAN_RADIUS: usize = 32;

pub(crate) fn text_viewport(editor_area: Rect) -> Rect {
    Rect::new(
        editor_area.x + EDITOR_PAD_LEFT,
        editor_area.y + EDITOR_PAD_TOP,
        (editor_area.w - EDITOR_PAD_LEFT - EDITOR_PAD_RIGHT).max(1.0),
        (editor_area.h - EDITOR_PAD_TOP - EDITOR_PAD_BOTTOM).max(1.0),
    )
}

fn wrap_width_for_area(editor_area: Rect) -> f32 {
    (text_viewport(editor_area).w - HORIZ_TRAIL_CUSHION).max(1.0)
}

fn create_nowrap_layout<'a>(
    text: &TextEngine,
    font: &EditorFont,
    chunks: impl IntoIterator<Item = &'a str>,
) -> Option<TextLayout> {
    text.create_sanitized_layout(chunks, &font.nowrap_fmt, 100_000_000.0, 10_000.0)
}

fn measure_span_px(
    rope: &Rope,
    range: Range<usize>,
    text: &TextEngine,
    font: &EditorFont,
    fallback: f64,
) -> f64 {
    if font.is_mono_ascii
        && let Some(cols) = ascii_tab_cols_in_range(rope, range.clone(), 0)
    {
        return cols as f64 * f64::from(font.space_width_dip);
    }
    create_nowrap_layout(text, font, rope.chunks_in_range(range))
        .map(|l| l.width())
        .unwrap_or(fallback)
}

fn hit_test_u16_to_byte(rope: &Rope, start: usize, end: usize, hit: Option<usize>) -> usize {
    let raw = match hit {
        Some(u16_pos) => rope.utf16_offset_to_byte(start, end, u16_pos),
        None => end,
    };
    rope.snap_grapheme_floor(raw).max(start).min(end)
}

fn giant_px_per_byte(
    rope: &Rope,
    row_start: usize,
    row_end: usize,
    text: &TextEngine,
    font: &EditorFont,
) -> f64 {
    let sw = f64::from(font.space_width_dip);
    if row_end <= row_start {
        return sw.max(1.0);
    }
    let sample_end = rope
        .snap_char_ceil((row_start + 2048).min(row_end))
        .min(row_end);
    let n = sample_end.saturating_sub(row_start).max(1) as f64;
    (measure_span_px(rope, row_start..sample_end, text, font, n * sw) / n)
        .max(sw * 0.25)
        .max(0.5)
}

fn giant_end_probe_px(
    rope: &Rope,
    row_start: usize,
    row_end: usize,
    text: &TextEngine,
    font: &EditorFont,
) -> f64 {
    let ppb = giant_px_per_byte(rope, row_start, row_end, text, font);
    let ws = rope
        .snap_grapheme_floor(row_end.saturating_sub(GIANT_WINDOW_MAX_BYTES).max(row_start))
        .max(row_start);
    (ws - row_start) as f64 * ppb
        + measure_span_px(rope, ws..row_end, text, font, (row_end - ws) as f64 * ppb)
}

#[derive(Default)]
struct UnwrappedMetrics {
    longest_line_px: f64,
    longest_line_idx: usize,
    zoom_pct: u32,
    scanned_initial: bool,
}

impl UnwrappedMetrics {
    fn reset(&mut self, zoom_pct: u32) {
        self.longest_line_px = 0.0;
        self.longest_line_idx = 0;
        self.zoom_pct = zoom_pct;
        self.scanned_initial = false;
    }

    fn record_width(&mut self, line: usize, width: f64) {
        if width > self.longest_line_px {
            self.longest_line_px = width;
            self.longest_line_idx = line;
        }
    }

    fn measure_line_px(
        &mut self,
        rope: &Rope,
        line: usize,
        text: &TextEngine,
        font: &EditorFont,
    ) -> f64 {
        let (s, e) = rope.line_range(line);
        let len = e.saturating_sub(s);
        if len == 0 {
            return 0.0;
        }
        let sw = f64::from(font.space_width_dip);
        // O(1) upper-bound prune: 8 * space_w per byte upper-bounds ASCII/tabs/CJK/BMP.
        if (len as f64) * sw * 8.0 <= self.longest_line_px {
            return 0.0;
        }
        if font.is_mono_ascii {
            if rope.is_plain_ascii_range(s..e) {
                return len as f64 * sw;
            }
            if len <= UNWRAPPED_ASCII_EXACT_LIMIT
                && let Some(cols) = ascii_tab_cols_in_range(rope, s..e, 0)
            {
                return cols as f64 * sw;
            }
        }
        if len <= UNWRAPPED_NON_ASCII_EXACT_LIMIT {
            if let Some(layout) = create_nowrap_layout(text, font, rope.chunks_in_range(s..e)) {
                return layout.width();
            }
            return len as f64 * sw;
        }
        giant_end_probe_px(rope, s, e, text, font)
    }

    fn observe_line(&mut self, rope: &Rope, line: usize, text: &TextEngine, font: &EditorFont) {
        if self.zoom_pct != font.zoom_pct {
            self.reset(font.zoom_pct);
        }
        let w = self.measure_line_px(rope, line, text, font);
        self.record_width(line, w);
    }

    fn ensure_initial(&mut self, rope: &Rope, text: &TextEngine, font: &EditorFont) {
        if self.zoom_pct != font.zoom_pct {
            self.reset(font.zoom_pct);
        }
        if self.scanned_initial {
            return;
        }
        self.scanned_initial = true;
        let limit = rope.len_lines().min(UNWRAPPED_INITIAL_SCAN);
        for line in 0..limit {
            let w = self.measure_line_px(rope, line, text, font);
            self.record_width(line, w);
        }
    }

    fn observe_range(
        &mut self,
        rope: &Rope,
        start_line: usize,
        end_line_incl: usize,
        text: &TextEngine,
        font: &EditorFont,
    ) {
        self.ensure_initial(rope, text, font);
        let max_l = rope.len_lines().saturating_sub(1);
        let lo = start_line.min(max_l);
        let hi = end_line_incl.min(max_l);
        for line in lo..=hi {
            let w = self.measure_line_px(rope, line, text, font);
            self.record_width(line, w);
        }
    }

    fn on_edit(&mut self, rope: &Rope, edit: EditLineRange, wctx: WrapCtx<'_>) {
        if (edit.start_line..=edit.old_end_line).contains(&self.longest_line_idx) {
            self.reset(wctx.font.zoom_pct);
            self.ensure_initial(rope, wctx.text, wctx.font);
        } else if self.longest_line_idx > edit.old_end_line {
            self.longest_line_idx = (self.longest_line_idx as isize + edit.line_delta).max(0) as usize;
        }
        let max_l = rope.len_lines().saturating_sub(1);
        for center in [edit.start_line, edit.new_end_line] {
            let lo = center.saturating_sub(UNWRAPPED_EDIT_SCAN_RADIUS).min(max_l);
            let hi = center.saturating_add(UNWRAPPED_EDIT_SCAN_RADIUS).min(max_l);
            self.observe_range(rope, lo, hi, wctx.text, wctx.font);
        }
    }
}

struct CachedRowLayout {
    logical_line: usize,
    rel_start: usize,
    rel_end: usize,
    epoch: u64,
    byte_len: usize,
    last_used: u64,
    layout: TextLayout,
}

#[derive(Clone, Copy)]
struct EditLineRange {
    start_line: usize,
    old_end_line: usize,
    new_end_line: usize,
    line_delta: isize,
}

#[derive(Clone, Copy)]
struct RowPaintCtx<'a> {
    pal: &'a Palette,
    vp: Rect,
    row: VisualRow,
    model: RowModel,
    row_y: f32,
}

#[derive(Default)]
struct RowLayoutCache {
    entries: Vec<CachedRowLayout>,
    total_bytes: usize,
    epoch: u64,
    tick: u64,
    hit_buf: Vec<TextHitRect>,
}

impl RowLayoutCache {
    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn invalidate_lines(&mut self, start_line: usize, old_end_line: usize, line_delta: isize) {
        let mut kept_bytes = 0usize;
        self.entries.retain_mut(|e| {
            if (start_line..=old_end_line).contains(&e.logical_line) {
                return false;
            }
            if e.logical_line > old_end_line {
                e.logical_line = (e.logical_line as isize + line_delta).max(0) as usize;
            }
            kept_bytes += e.byte_len;
            true
        });
        self.total_bytes = kept_bytes;
    }

    fn with_layout<R>(
        &mut self,
        rope: &Rope,
        row: VisualRow,
        span: Range<usize>,
        wctx: WrapCtx<'_>,
        f: impl FnOnce(&TextLayout, &mut Vec<TextHitRect>) -> R,
    ) -> Option<R> {
        let Self {
            entries,
            total_bytes,
            epoch,
            tick,
            hit_buf,
        } = self;
        let logical_line = row.logical_line;
        let rel_start = span.start.saturating_sub(row.line_byte_start);
        let rel_end = span.end.saturating_sub(row.line_byte_start);
        let cur_epoch = *epoch;
        *tick = tick.wrapping_add(1);
        let cur_tick = *tick;

        if let Some(entry) = entries.iter_mut().find(|e| {
            e.logical_line == logical_line
                && e.rel_start == rel_start
                && e.rel_end == rel_end
                && e.epoch == cur_epoch
        }) {
            entry.last_used = cur_tick;
            return Some(f(&entry.layout, hit_buf));
        }

        let layout = create_nowrap_layout(wctx.text, wctx.font, rope.chunks_in_range(span.clone()))?;
        let byte_len = span.end.saturating_sub(span.start);

        while !entries.is_empty()
            && (entries.len() >= ROW_CACHE_LIMIT || *total_bytes + byte_len > ROW_CACHE_MAX_BYTES)
        {
            let oldest = entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(i, _)| i)
                .unwrap();
            let removed = entries.swap_remove(oldest);
            *total_bytes = total_bytes.saturating_sub(removed.byte_len);
        }
        if byte_len <= ROW_CACHE_MAX_BYTES {
            *total_bytes += byte_len;
            entries.push(CachedRowLayout {
                logical_line,
                rel_start,
                rel_end,
                epoch: cur_epoch,
                byte_len,
                last_used: cur_tick,
                layout,
            });
            let cached = entries.last().expect("just pushed");
            Some(f(&cached.layout, hit_buf))
        } else {
            Some(f(&layout, hit_buf))
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct GiantWindowSpec {
    win_start: usize,
    win_end: usize,
    win_origin_x: f64,
    px_per_byte: f64,
}

#[derive(Clone, Copy, Debug)]
enum RowModel {
    FullLayout,
    PlainAscii,
    TabbedAscii,
    GiantWindow(GiantWindowSpec),
}

#[derive(Clone, Copy)]
enum RevealMode {
    Both,
    TopOnly,
    BottomOnly,
}

pub(crate) struct EditorPaint<'a> {
    pub pal: &'a Palette,
    pub show_selection: bool,
    pub show_caret: bool,
    pub caret_visible: bool,
    pub caret_rect: Option<Rect>,
    pub clip: Option<Rect>,
    pub scrollbars: &'a ScrollbarState,
}

pub(crate) struct Editor {
    pub(super) font: EditorFont,
    pub prev_caret_rect: Option<Rect>,

    edit: TextEdit,
    end_affinity: bool,
    preferred_x: Option<f64>,
    scroll_woke: bool,
    word_wrap: bool,
    scroll_x: f64,
    scroll_y: f64,
    prev_prepare_scroll_y: f64,
    area: Rect,
    text: TextEngine,
    wrap: WrapIndex,
    unwrapped: UnwrappedMetrics,
    layout_cache: RefCell<RowLayoutCache>,
}

impl Editor {
    pub(crate) fn line_height_dip(&self) -> f32 {
        self.font.line_height_dip
    }

    pub(crate) fn new(fonts: &UiFonts, word_wrap: bool, area: Rect) -> Result<Self> {
        let text = fonts.text.clone();
        let font = fonts.default_editor_font()?;
        let mut ed = Self {
            font,
            prev_caret_rect: None,
            edit: TextEdit::new(EditPolicy::Document),
            end_affinity: false,
            preferred_x: None,
            scroll_woke: false,
            word_wrap,
            scroll_x: 0.0,
            scroll_y: 0.0,
            prev_prepare_scroll_y: 0.0,
            area,
            text,
            wrap: WrapIndex::new(),
            unwrapped: UnwrappedMetrics::default(),
            layout_cache: RefCell::new(RowLayoutCache::default()),
        };
        if word_wrap {
            ed.reset_layout_mode(0);
        }
        Ok(ed)
    }

    pub(crate) fn rope(&self) -> &Rope {
        self.edit.rope()
    }

    pub(crate) fn edit(&self) -> &TextEdit {
        &self.edit
    }

    pub(crate) fn run_edit(&mut self, f: impl FnOnce(&mut TextEdit) -> EditOutcome) -> EditOutcome {
        let before_rev = self.edit.rev();
        let before_sel = self.edit.sel();
        let out = f(&mut self.edit);
        if let EditOutcome::Edited(sp) = out {
            self.update_layout_for_edit(sp);
        } else if self.edit.rev() != before_rev {
            self.preferred_x = None;
            self.end_affinity = false;
            self.rebuild_layout_full();
        } else if self.edit.sel() != before_sel || matches!(out, EditOutcome::RevealOnly) {
            self.preferred_x = None;
            self.end_affinity = false;
        }
        out
    }

    pub(crate) fn take_scroll_woke(&mut self) -> bool {
        std::mem::replace(&mut self.scroll_woke, false)
    }

    fn mark_scroll_woke(&mut self) {
        self.scroll_woke = true;
    }

    pub(crate) fn break_coalescing(&mut self) {
        self.edit.break_coalescing();
    }

    pub(crate) fn single_line_selection_for_find(&self) -> Option<String> {
        self.edit.single_line_selection_for_find()
    }

    pub(crate) fn total_rows(&self) -> usize {
        if self.word_wrap {
            self.wrap.total_rows()
        } else {
            self.edit.rope().len_lines().max(1)
        }
    }

    pub(crate) fn status_line_col(&self) -> (usize, usize) {
        let rope = self.edit.rope();
        let head = self.edit.sel().head.min(rope.len_bytes());
        let line = rope.byte_to_line(head);
        let line_start = rope.line_to_byte(line);
        let col = rope.slice_char_count(line_start..head);
        (line + 1, col + 1)
    }

    pub(crate) fn status_char_counts(&self) -> (Option<usize>, usize) {
        let rope = self.edit.rope();
        let total = rope.len_chars();
        let sel = self.edit.sel();
        if sel.is_empty() {
            (None, total)
        } else {
            let (s, e) = sel.ordered();
            (Some(rope.slice_char_count(s..e)), total)
        }
    }

    pub(crate) fn begin_save(&mut self) -> (u64, Rope) {
        self.edit.begin_save()
    }

    pub(crate) fn load_rope(&mut self, rope: Rope) -> u64 {
        let ver = self.edit.load_rope(rope);
        self.end_affinity = false;
        self.preferred_x = None;
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        self.prev_caret_rect = None;
        self.rebuild_layout_full();
        ver
    }

    fn reset_layout_mode(&mut self, focus_line: usize) {
        self.layout_cache.borrow_mut().clear();
        self.unwrapped.reset(self.font.zoom_pct);
        let rope = self.edit.rope();
        if self.word_wrap {
            let vp = text_viewport(self.area);
            let caret_line = rope.byte_to_line(self.edit.sel().head);
            self.wrap.reset_for_width(
                rope,
                WrapCtx {
                    text: &self.text,
                    font: &self.font,
                },
                WrapResetParams {
                    wrap_width: wrap_width_for_area(self.area),
                    focus_line,
                    viewport_h: vp.h,
                    caret_line,
                },
            );
        } else {
            self.wrap.clear();
            self.unwrapped.ensure_initial(rope, &self.text, &self.font);
        }
    }

    fn rebuild_layout_full(&mut self) {
        let top_line = ((self.scroll_y / f64::from(self.font.line_height_dip).max(1.0))
            .floor()
            .max(0.0) as usize)
            .min(self.edit.rope().len_lines().saturating_sub(1));
        self.reset_layout_mode(top_line);
        self.clamp_scroll();
        self.prev_prepare_scroll_y = self.scroll_y;
    }

    fn max_scroll_y(&self) -> f64 {
        let vp = text_viewport(self.area);
        let content_h = self.total_rows() as f64 * f64::from(self.font.line_height_dip);
        (content_h - f64::from(vp.h)).max(0.0)
    }

    fn max_scroll_x(&self) -> f64 {
        if self.word_wrap {
            return 0.0;
        }
        let vp = text_viewport(self.area);
        (self.unwrapped.longest_line_px + f64::from(HORIZ_TRAIL_CUSHION) - f64::from(vp.w)).max(0.0)
    }

    fn clamp_scroll(&mut self) {
        self.scroll_y = self.scroll_y.max(0.0).min(self.max_scroll_y());
        self.scroll_x = if self.word_wrap {
            0.0
        } else {
            self.scroll_x.max(0.0).min(self.max_scroll_x())
        };
    }

    fn with_reflow_anchor(&mut self, mutate: impl FnOnce(&mut Self)) {
        let anchor = self.wrap.capture_anchor(
            self.scroll_y,
            self.font.line_height_dip,
            self.edit.rope(),
            self.word_wrap,
        );
        mutate(self);
        self.reset_layout_mode(anchor.line());
        self.scroll_y = self.wrap.restore_scroll_y(
            anchor,
            self.font.line_height_dip,
            self.edit.rope(),
            self.word_wrap,
        );
        self.clamp_scroll();
        self.prev_prepare_scroll_y = self.scroll_y;
    }

    pub(crate) fn set_word_wrap(&mut self, enabled: bool) {
        if self.word_wrap == enabled {
            return;
        }
        self.with_reflow_anchor(|ed| {
            ed.word_wrap = enabled;
            ed.end_affinity = false;
            ed.preferred_x = None;
        });
    }

    pub(crate) fn sync_viewport_resize(&mut self, editor_area: Rect) {
        self.area = editor_area;
        if self.word_wrap {
            let new_w = wrap_width_for_area(editor_area);
            if (new_w - self.wrap.wrap_width).abs() > 0.5 {
                self.with_reflow_anchor(|_| {});
                return;
            }
        }
        // Do not overwrite prev_prepare_scroll_y on no-op frame syncs.
        self.clamp_scroll();
    }

    pub(crate) fn zoom_pct(&self) -> u32 {
        self.font.zoom_pct
    }

    pub(crate) fn set_zoom(&mut self, new_zoom: u32) -> bool {
        let clamped = new_zoom.clamp(10, 500);
        if clamped == self.font.zoom_pct {
            return false;
        }
        let Ok(new_font) = EditorFont::new(&self.text, clamped) else {
            return false;
        };
        self.with_reflow_anchor(|ed| {
            ed.font = new_font;
            ed.unwrapped.reset(clamped);
            ed.preferred_x = None;
        });
        true
    }

    pub(crate) fn sync_for_activation(&mut self, word_wrap: bool, editor_area: Rect) {
        self.area = editor_area;
        if self.word_wrap != word_wrap {
            self.set_word_wrap(word_wrap);
        } else {
            self.sync_viewport_resize(editor_area);
        }
    }

    fn update_layout_for_edit(&mut self, span: EditSpan) {
        self.preferred_x = None;
        self.end_affinity = false;
        let rope = self.edit.rope();
        let new_lines = rope.len_lines().max(1);
        let line_delta = new_lines as isize - span.old_lines.max(1) as isize;
        self.layout_cache.borrow_mut().invalidate_lines(
            span.start_line,
            span.old_end_line,
            line_delta,
        );
        let wctx = WrapCtx {
            text: &self.text,
            font: &self.font,
        };
        if self.word_wrap {
            self.wrap.update_for_edit(
                rope,
                wctx,
                span.start_line,
                span.new_end_line,
                span.old_lines,
            );
        } else {
            self.unwrapped.on_edit(
                rope,
                EditLineRange {
                    start_line: span.start_line,
                    old_end_line: span.old_end_line,
                    new_end_line: span.new_end_line,
                    line_delta,
                },
                wctx,
            );
        }
        self.clamp_scroll();
    }

    fn row_info_readonly(&self, vrow: usize) -> VisualRow {
        let rope = self.edit.rope();
        if self.word_wrap {
            self.wrap.vrow_info(rope, vrow)
        } else {
            let line = vrow.min(rope.len_lines().saturating_sub(1));
            let (s, e) = rope.line_range(line);
            VisualRow {
                logical_line: line,
                subrow: 0,
                line_byte_start: s,
                byte_start: s,
                byte_end: e,
                line_content_end: e,
                hanging_indent: 0.0,
            }
        }
    }

    fn byte_to_vrow_readonly(&self, byte_idx: usize, end_affinity: bool) -> usize {
        let rope = self.edit.rope();
        if self.word_wrap {
            self.wrap.byte_to_vrow(rope, byte_idx, end_affinity)
        } else {
            rope.byte_to_line(byte_idx)
        }
    }

    fn byte_to_vrow(&mut self, byte_idx: usize, end_affinity: bool) -> usize {
        let rope = self.edit.rope();
        if !self.word_wrap {
            return rope.byte_to_line(byte_idx);
        }
        if self.wrap.has_estimated() {
            let anchor = self.wrap.capture_anchor(
                self.scroll_y,
                self.font.line_height_dip,
                rope,
                true,
            );
            let old_y = self.scroll_y;
            let vrow = self
                .wrap
                .byte_to_vrow_ensured(
                    rope,
                    byte_idx,
                    end_affinity,
                    WrapCtx {
                        text: &self.text,
                        font: &self.font,
                    },
                );
            let new_y = self
                .wrap
                .restore_scroll_y(anchor, self.font.line_height_dip, rope, true);
            let delta = new_y - old_y;
            if delta.abs() > 0.001 {
                self.scroll_y = new_y;
                self.prev_prepare_scroll_y = (self.prev_prepare_scroll_y + delta).max(0.0);
                self.clamp_scroll();
            }
            vrow
        } else {
            self.wrap.byte_to_vrow(rope, byte_idx, end_affinity)
        }
    }

    pub(crate) fn ensure_caret_wrapped(&mut self) {
        if self.word_wrap && self.wrap.has_estimated() {
            let _ = self.byte_to_vrow(self.edit.sel().head, self.end_affinity);
            if let Some(start) = self.edit.ime().map(|c| c.start) {
                let _ = self.byte_to_vrow(start, false);
            }
        }
    }

    // Unified upward lazy wrap loop shifting scroll_y across Estimated runs.
    fn wrap_upward_estimated<F: FnMut(&Self) -> usize>(&mut self, mut target_vrow: F) -> bool {
        if !self.word_wrap || !self.wrap.has_estimated() {
            return false;
        }
        let lh = f64::from(self.font.line_height_dip);
        let mut wrapped_any = false;
        for _ in 0..16 {
            let vrow = target_vrow(self);
            let Some(shift) = self.wrap.ensure_vrow_wrapped(
                self.edit.rope(),
                vrow,
                true,
                WrapCtx {
                    text: &self.text,
                    font: &self.font,
                },
            ) else {
                break;
            };
            wrapped_any = true;
            if shift != 0 {
                self.scroll_y = (self.scroll_y + shift as f64 * lh).max(0.0);
            }
        }
        if wrapped_any {
            self.clamp_scroll();
        }
        wrapped_any
    }

    fn wrap_downward_estimated(&mut self, start_vrow: usize, end_vrow: usize) {
        if !self.word_wrap || !self.wrap.has_estimated() {
            return;
        }
        let mut cur = start_vrow;
        let mut chunks = 0usize;
        while cur <= end_vrow && chunks < 16 && self.wrap.has_estimated() {
            if self
                .wrap
                .ensure_vrow_wrapped(
                    self.edit.rope(),
                    cur,
                    false,
                    WrapCtx {
                        text: &self.text,
                        font: &self.font,
                    },
                )
                .is_some()
            {
                chunks += 1;
            } else {
                cur += 1;
            }
        }
    }

    fn visible_vrow_range(&self) -> (usize, usize) {
        let vp = text_viewport(self.area);
        let lh = f64::from(self.font.line_height_dip).max(1.0);
        let max_r = self.total_rows().saturating_sub(1);
        let first = (self.scroll_y / lh).floor().max(0.0) as usize;
        let last = ((self.scroll_y + f64::from(vp.h)) / lh).ceil().max(0.0) as usize;
        (first.min(max_r), last.min(max_r))
    }

    pub(crate) fn prepare_visible(&mut self) {
        let lh = f64::from(self.font.line_height_dip).max(1.0);
        if self.word_wrap {
            if self.wrap.has_estimated() {
                if self.scroll_y < self.prev_prepare_scroll_y {
                    self.wrap_upward_estimated(|ed| (ed.scroll_y / lh).floor().max(0.0) as usize);
                }
                let (first, last) = self.visible_vrow_range();
                let look_end = last.saturating_add(64).min(self.total_rows().saturating_sub(1));
                self.wrap_downward_estimated(first, look_end);
            }
            self.clamp_scroll();
            self.prev_prepare_scroll_y = self.scroll_y;
        } else {
            let (first, last) = self.visible_vrow_range();
            self.unwrapped
                .observe_range(self.edit.rope(), first, last, &self.text, &self.font);
            self.clamp_scroll();
            self.prev_prepare_scroll_y = self.scroll_y;
        }
    }

    fn giant_window_at(&self, row: VisualRow, scroll_x: f64, ppb: f64) -> GiantWindowSpec {
        let rope = self.edit.rope();
        let vp = text_viewport(self.area);
        let len = row.byte_end.saturating_sub(row.byte_start);
        let left_x = (scroll_x - f64::from(row.hanging_indent) - f64::from(HUGE_WINDOW_MARGIN)).max(0.0);
        let win_start = rope
            .snap_grapheme_floor(row.byte_start + ((left_x / ppb).floor() as usize).min(len))
            .max(row.byte_start);
        let span = (((f64::from(vp.w) + 2.0 * f64::from(HUGE_WINDOW_MARGIN)) / ppb).ceil() as usize)
            .max(256)
            .min(GIANT_WINDOW_MAX_BYTES);
        let raw_end = (win_start + span).min(row.byte_end);
        let mut win_end = if raw_end >= row.byte_end {
            row.byte_end
        } else {
            rope.snap_grapheme_floor(raw_end).max(win_start)
        };
        if win_start < row.byte_end && win_end == win_start {
            win_end = rope.next_grapheme(win_start).min(row.byte_end);
        }
        GiantWindowSpec {
            win_start,
            win_end,
            win_origin_x: (win_start - row.byte_start) as f64 * ppb,
            px_per_byte: ppb,
        }
    }

    fn giant_window_spec(&self, row: VisualRow) -> GiantWindowSpec {
        let ppb = giant_px_per_byte(
            self.edit.rope(),
            row.byte_start,
            row.byte_end,
            &self.text,
            &self.font,
        );
        self.giant_window_at(row, self.scroll_x, ppb)
    }

    fn eval_giant_cx(&self, row: VisualRow, gw: GiantWindowSpec, byte_idx: usize, exact: bool) -> f64 {
        if !exact && self.font.is_mono_ascii {
            let (b, indent) = (byte_idx.max(row.byte_start).min(row.byte_end), f64::from(row.hanging_indent));
            if b < gw.win_start { return indent + (b - row.byte_start) as f64 * gw.px_per_byte; }
            let end = b.min(gw.win_end);
            if let Some(cols) = ascii_tab_cols_in_range(self.edit.rope(), gw.win_start..end, 0) {
                return indent + gw.win_origin_x + cols as f64 * f64::from(self.font.space_width_dip) + (b - end) as f64 * gw.px_per_byte;
            }
        }
        self.pos_to_x_model(row, RowModel::GiantWindow(gw), byte_idx)
    }

    fn converge_giant_scroll(&self, row: VisualRow, ppb: f64, span: f64, cur_cx: f64, exact: bool) -> (f64, f64) {
        let head = self.edit.sel().head;
        let eval = |s: f64| self.eval_giant_cx(row, self.giant_window_at(row, s, ppb), head, exact);
        let (lo_band, guess) = ((span - 24.0).max(0.0), (cur_cx - span).max(0.0));
        let g_cx = eval(guess);
        if (lo_band..=span).contains(&(g_cx - guess)) { return (guess, g_cx); }
        let cx0 = eval(0.0);
        if cx0 <= span { return (0.0, cx0); }
        let (mut lo, mut hi) = (0.0f64, cx0.max(span).max(1.0));
        for _ in 0..32 {
            if eval(hi) - hi <= span { break; }
            lo = hi;
            hi = (hi * 2.0).min(1e12);
        }
        let mut best = (hi, eval(hi));
        let mut in_range = (0.0..=span).contains(&(best.1 - best.0)).then_some(best);
        for _ in 0..32 {
            let mid = 0.5 * (lo + hi);
            let cx = eval(mid);
            let g = cx - mid;
            best = (mid, cx);
            if (lo_band..=span).contains(&g) { return best; }
            if (0.0..=span).contains(&g) {
                in_range = Some(best);
                if hi - lo < 1.0 { return best; }
            } else if hi - lo < 0.5 { break; }
            if g > span { lo = mid; } else { hi = mid; }
        }
        in_range.unwrap_or(best)
    }

    // Never hand a > 16 KiB Estimated or DWrite-bailed row to DirectWrite.
    fn classify_row(&self, row: VisualRow) -> RowModel {
        let rope = self.edit.rope();
        let row_len = row.byte_end.saturating_sub(row.byte_start);
        if row_len <= HUGE_LINE_BYTES
            || (self.word_wrap && row_len <= UNWRAPPED_NON_ASCII_EXACT_LIMIT)
        {
            return RowModel::FullLayout;
        }
        if self.font.is_mono_ascii && rope.is_plain_ascii_range(row.byte_start..row.byte_end) {
            return RowModel::PlainAscii;
        }
        if self.font.is_mono_ascii
            && row_len <= UNWRAPPED_ASCII_EXACT_LIMIT
            && ascii_tab_cols_in_range(rope, row.byte_start..row.byte_end, 0).is_some()
        {
            return RowModel::TabbedAscii;
        }
        if row_len <= UNWRAPPED_NON_ASCII_EXACT_LIMIT {
            return RowModel::FullLayout;
        }
        RowModel::GiantWindow(self.giant_window_spec(row))
    }

    fn with_row_layout_and_hits<R>(
        &self,
        row: VisualRow,
        byte_start: usize,
        byte_end: usize,
        f: impl FnOnce(&TextLayout, &mut Vec<TextHitRect>) -> R,
    ) -> Option<R> {
        self.layout_cache.borrow_mut().with_layout(
            self.edit.rope(),
            row,
            byte_start..byte_end,
            WrapCtx {
                text: &self.text,
                font: &self.font,
            },
            f,
        )
    }

    fn with_row_layout<R>(
        &self,
        row: VisualRow,
        byte_start: usize,
        byte_end: usize,
        f: impl FnOnce(&TextLayout) -> R,
    ) -> Option<R> {
        self.with_row_layout_and_hits(row, byte_start, byte_end, |layout, _| f(layout))
    }

    fn pos_to_x_model(&self, row: VisualRow, model: RowModel, byte_idx: usize) -> f64 {
        let rope = self.edit.rope();
        let b = byte_idx.max(row.byte_start).min(row.byte_end);
        let indent = f64::from(row.hanging_indent);
        let sw = f64::from(self.font.space_width_dip);
        match model {
            RowModel::PlainAscii => indent + (b - row.byte_start) as f64 * sw,
            RowModel::TabbedAscii => {
                let cols = ascii_tab_cols_in_range(rope, row.byte_start..b, 0)
                    .unwrap_or(b - row.byte_start);
                indent + cols as f64 * sw
            }
            RowModel::FullLayout => {
                if b == row.byte_start {
                    return indent;
                }
                let u16_pos = rope.byte_to_utf16_offset(row.byte_start, b);
                let x = self
                    .with_row_layout(row, row.byte_start, row.byte_end, |layout| {
                        layout.pos_to_x(u16_pos)
                    })
                    .unwrap_or(0.0);
                indent + f64::from(x)
            }
            RowModel::GiantWindow(gw) => {
                if b < gw.win_start {
                    indent + (b - row.byte_start) as f64 * gw.px_per_byte
                } else if b <= gw.win_end {
                    let u16_pos = rope.byte_to_utf16_offset(gw.win_start, b);
                    let Some(x) = self.with_row_layout(row, gw.win_start, gw.win_end, |layout| {
                        layout.pos_to_x(u16_pos)
                    }) else {
                        return indent + (b - row.byte_start) as f64 * gw.px_per_byte;
                    };
                    indent + gw.win_origin_x + f64::from(x)
                } else {
                    let win_w = self
                        .with_row_layout(row, gw.win_start, gw.win_end, TextLayout::width)
                        .unwrap_or((gw.win_end - gw.win_start) as f64 * gw.px_per_byte);
                    indent + gw.win_origin_x + win_w + (b - gw.win_end) as f64 * gw.px_per_byte
                }
            }
        }
    }

    fn hit_test_row(&self, row: VisualRow, x_content: f64) -> (usize, bool) {
        let rope = self.edit.rope();
        let indent = f64::from(row.hanging_indent);
        if row.subrow > 0 && x_content < indent {
            return (row.byte_start, false);
        }
        let rel_x = (x_content - indent).max(0.0);
        let sw = f64::from(self.font.space_width_dip).max(1.0);
        let model = self.classify_row(row);
        let byte_pos = match model {
            RowModel::PlainAscii => {
                let len = row.byte_end.saturating_sub(row.byte_start);
                let col = (rel_x / sw).round().max(0.0) as usize;
                row.byte_start + col.min(len)
            }
            RowModel::TabbedAscii => {
                let target_col = rel_x / sw;
                let mut col = 0usize;
                let mut byte = row.byte_start;
                'outer: for chunk in rope.chunks_in_range(row.byte_start..row.byte_end) {
                    for &ch in chunk.as_bytes() {
                        let step = ascii_byte_cols(ch, col).unwrap_or(1);
                        let mid = col as f64 + step as f64 * 0.5;
                        if target_col < mid {
                            break 'outer;
                        }
                        col += step;
                        byte += 1;
                    }
                }
                byte
            }
            RowModel::FullLayout => {
                if row.byte_start == row.byte_end {
                    row.byte_start
                } else if let Some(hit) =
                    self.with_row_layout(row, row.byte_start, row.byte_end, |layout| {
                        layout.x_to_u16(rel_x as f32, 0.0)
                    })
                {
                    hit_test_u16_to_byte(rope, row.byte_start, row.byte_end, hit)
                } else {
                    row.byte_start
                }
            }
            RowModel::GiantWindow(gw) => {
                if rel_x < gw.win_origin_x {
                    let est = (rel_x / gw.px_per_byte).round().max(0.0) as usize;
                    rope.snap_grapheme_floor((row.byte_start + est).min(row.byte_end))
                        .max(row.byte_start)
                } else if let Some((win_w, hit_opt)) =
                    self.with_row_layout(row, gw.win_start, gw.win_end, |layout| {
                        let win_w = layout.width();
                        let hit_opt = if rel_x <= gw.win_origin_x + win_w {
                            Some(layout.x_to_u16((rel_x - gw.win_origin_x) as f32, 0.0))
                        } else {
                            None
                        };
                        (win_w, hit_opt)
                    })
                {
                    if let Some(hit) = hit_opt {
                        hit_test_u16_to_byte(rope, gw.win_start, gw.win_end, hit)
                    } else {
                        let extra = ((rel_x - (gw.win_origin_x + win_w)) / gw.px_per_byte)
                            .round()
                            .max(0.0) as usize;
                        rope.snap_grapheme_floor((gw.win_end + extra).min(row.byte_end))
                            .max(gw.win_end)
                    }
                } else {
                    row.byte_start
                }
            }
        };
        let end_aff = byte_pos == row.byte_end && row.byte_end < row.line_content_end;
        (byte_pos, end_aff)
    }

    pub(crate) fn scrollbar_geom(&self, widen: [f32; 2]) -> ScrollbarGeom {
        let vp = text_viewport(self.area);
        let max_y = self.max_scroll_y();
        let max_x = self.max_scroll_x();
        let v_shown = max_y > 0.5;
        let h_shown = !self.word_wrap && max_x > 0.5;

        let v_track = Rect::new(
            self.area.right() - SB_TRACK,
            self.area.y,
            SB_TRACK,
            self.area.h.max(1.0),
        );
        let h_left = self.area.x + EDITOR_PAD_LEFT;
        let h_right = if v_shown {
            self.area.right() - SB_TRACK
        } else {
            self.area.right()
        };
        let h_track = Rect::new(
            h_left,
            self.area.bottom() - SB_TRACK,
            (h_right - h_left).max(1.0),
            SB_TRACK,
        );

        let content_h = self.total_rows() as f64 * f64::from(self.font.line_height_dip);
        let content_w = self.unwrapped.longest_line_px + f64::from(HORIZ_TRAIL_CUSHION);
        let v_axis = compute_axis_geom(AxisLayoutInput {
            vertical: true,
            shown: v_shown,
            track: v_track,
            content_span: content_h,
            viewport_span: f64::from(vp.h),
            max_scroll: max_y,
            scroll: self.scroll_y,
            widen: widen[0],
        });
        let h_axis = compute_axis_geom(AxisLayoutInput {
            vertical: false,
            shown: h_shown,
            track: h_track,
            content_span: content_w,
            viewport_span: f64::from(vp.w),
            max_scroll: max_x,
            scroll: self.scroll_x,
            widen: widen[1],
        });
        ScrollbarGeom {
            axes: [v_axis, h_axis],
        }
    }

    pub(crate) fn page_scroll_axis(&mut self, axis: ScrollbarAxis, dir: f64) {
        if dir == 0.0 {
            return;
        }
        let vp = text_viewport(self.area);
        let vp_span = if axis == ScrollbarAxis::Vertical { vp.h } else { vp.w };
        let jump = f64::from((vp_span - 24.0).max(24.0));
        match axis {
            ScrollbarAxis::Vertical => self.scroll_y += dir * jump,
            ScrollbarAxis::Horizontal => self.scroll_x += dir * jump,
        }
        self.clamp_scroll();
    }

    pub(crate) fn set_scroll_axis(&mut self, axis: ScrollbarAxis, next: f64) -> bool {
        if !next.is_finite() {
            return false;
        }
        let (prev, clamped) = match axis {
            ScrollbarAxis::Vertical => (self.scroll_y, next.max(0.0).min(self.max_scroll_y())),
            ScrollbarAxis::Horizontal => (
                self.scroll_x,
                if self.word_wrap {
                    0.0
                } else {
                    next.max(0.0).min(self.max_scroll_x())
                },
            ),
        };
        if (prev - clamped).abs() > 0.001 {
            match axis {
                ScrollbarAxis::Vertical => self.scroll_y = clamped,
                ScrollbarAxis::Horizontal => self.scroll_x = clamped,
            }
            self.mark_scroll_woke();
            true
        } else {
            false
        }
    }

    pub(crate) fn is_point_inside_selection(&mut self, x: f32, y: f32) -> bool {
        if !self.edit.has_selection() || self.edit.is_composing() {
            return false;
        }
        let vp = text_viewport(self.area);
        if x < vp.x || x > vp.right() {
            return false;
        }
        let lh = f64::from(self.font.line_height_dip).max(1.0);
        let (sel_s, sel_e) = self.edit.sel().ordered();
        let r_start = self.byte_to_vrow_readonly(sel_s, false);
        let r_end = self.byte_to_vrow_readonly(sel_e, true).max(r_start);
        let top_y = f64::from(vp.y) + (r_start as f64 * lh - self.scroll_y) - 1.0;
        let bot_y = f64::from(vp.y) + ((r_end + 1) as f64 * lh - self.scroll_y) + 1.0;
        let yf = f64::from(y);
        if yf < top_y || yf > bot_y {
            return false;
        }
        let exact_r = ((yf - f64::from(vp.y) + self.scroll_y) / lh).floor() as isize;
        let vrow = (exact_r.max(r_start as isize).min(r_end as isize)) as usize;
        let row = self.row_info_readonly(vrow);
        let model = self.classify_row(row);
        let x_content = f64::from(x - vp.x) + self.scroll_x;
        let indent = f64::from(row.hanging_indent);

        if self.is_newline_selected(row, sel_s, sel_e) {
            let end_x = self.pos_to_x_model(row, model, row.byte_end);
            let nl_w = f64::from(self.font.space_width_dip.max(4.0));
            if x_content >= end_x && x_content <= end_x + nl_w {
                return true;
            }
        }

        let lo_b = sel_s.max(row.byte_start).min(row.byte_end);
        let hi_b = sel_e.max(row.byte_start).min(row.byte_end);
        if lo_b >= hi_b {
            return false;
        }
        if matches!(model, RowModel::FullLayout) {
            let rope = self.edit.rope();
            let u0 = rope.byte_to_utf16_offset(row.byte_start, lo_b);
            let u1 = rope.byte_to_utf16_offset(row.byte_start, hi_b);
            if let Some(hit) = self.with_row_layout_and_hits(
                row,
                row.byte_start,
                row.byte_end,
                |layout, hit_buf| {
                    layout.hit_test_range(u0 as u32, u1.saturating_sub(u0) as u32, hit_buf);
                    hit_buf.iter().any(|m| {
                        let rx0 = indent + f64::from(m.left);
                        let rx1 = rx0 + f64::from(m.width);
                        m.width > 0.0 && x_content >= rx0 && x_content <= rx1
                    })
                },
            ) {
                return hit;
            }
        }
        let x0 = self.pos_to_x_model(row, model, lo_b);
        let x1 = self.pos_to_x_model(row, model, hi_b);
        let (lo_x, hi_x) = (x0.min(x1), x0.max(x1));
        hi_x > lo_x && x_content >= lo_x && x_content <= hi_x
    }

    fn is_newline_selected(&self, row: VisualRow, sel_s: usize, sel_e: usize) -> bool {
        row.byte_end == row.line_content_end
            && row.logical_line + 1 < self.edit.rope().len_lines()
            && sel_s <= row.line_content_end
            && sel_e > row.line_content_end
    }

    fn byte_to_viewport_xy(&self, vrow: usize, byte_pos: usize) -> (f32, f32) {
        let vp = text_viewport(self.area);
        let lh = f64::from(self.font.line_height_dip);
        let row = self.row_info_readonly(vrow);
        let model = self.classify_row(row);
        let cx = self.pos_to_x_model(row, model, byte_pos);
        let x = vp.x + (cx - self.scroll_x) as f32;
        let y = vp.y + (vrow as f64 * lh - self.scroll_y) as f32;
        (x, y)
    }

    pub(crate) fn caret_rect_dip(&mut self, caret_width_px: u32, scale: f32) -> Rect {
        self.ensure_caret_wrapped();
        let lh = self.font.line_height_dip;
        let ch = self.font.caret_height_dip;
        let head = self.edit.sel().head;
        let vrow = self.byte_to_vrow_readonly(head, self.end_affinity);
        let (x, row_y) = self.byte_to_viewport_xy(vrow, head);
        let y = row_y + ((lh - ch) * 0.5).floor();
        let w = caret_width_px.max(1) as f32 / scale.max(0.5);
        Rect::new(x, y, w, ch)
    }

    pub(crate) fn context_menu_anchor_dip(&mut self, caret_w_px: u32, scale: f32) -> (f32, f32) {
        let vp = text_viewport(self.area);
        let r = self.caret_rect_dip(caret_w_px, scale);
        (
            clamp_f32(r.x, vp.x, vp.right()),
            clamp_f32(r.bottom(), vp.y, vp.bottom()),
        )
    }

    pub(crate) fn ime_anchor_client_px(&mut self, scale: f32) -> PointPx {
        self.ensure_caret_wrapped();
        let vp = text_viewport(self.area);
        let lh = self.font.line_height_dip;
        let (byte_pos, aff, clamp_to_vp) = match self.edit.ime() {
            Some(comp) => (comp.start, false, false),
            None => (self.edit.sel().head, self.end_affinity, true),
        };
        let vrow = self.byte_to_vrow_readonly(byte_pos, aff);
        let (mut x, row_y) = self.byte_to_viewport_xy(vrow, byte_pos);
        let mut y = row_y + lh;
        if clamp_to_vp {
            x = clamp_f32(x, vp.x, vp.right());
            y = clamp_f32(y, vp.y, vp.bottom());
        }
        PointPx {
            x: round_htz(x * scale) as i32,
            y: round_htz(y * scale) as i32,
        }
    }

    pub(crate) fn ime_char_position_dip(&mut self, u16_char_pos: usize) -> (f32, f32, f32) {
        let lh = self.font.line_height_dip;
        let byte_pos = if let Some(comp) = self.edit.ime() {
            self.edit
                .rope()
                .utf16_offset_to_byte(comp.start, comp.start + comp.len, u16_char_pos)
        } else {
            self.edit.sel().head
        };
        let vrow = self.byte_to_vrow(byte_pos, false);
        let (x, y) = self.byte_to_viewport_xy(vrow, byte_pos);
        (x, y, lh)
    }

    pub(crate) fn compute_caret_partial_dirty(
        &mut self,
        caret_w_px: u32,
        scale: f32,
        width_px: u32,
        height_px: u32,
    ) -> Option<(RectPx, Rect, Rect)> {
        let cur = self.caret_rect_dip(caret_w_px, scale);
        let combined = match self.prev_caret_rect {
            Some(prev) => prev.union(cur),
            None => cur,
        };
        self.prev_caret_rect = Some(cur);
        let dirty = combined.expand(1.0).intersect(self.area)?;
        let min_y_px = round_htz(self.area.y * scale).max(0.0) as i32;
        let max_y_px = (round_htz(self.area.bottom() * scale) as i32).min(height_px as i32);
        let left = (dirty.x * scale).floor().max(0.0) as i32;
        let right = (dirty.right() * scale).ceil().min(width_px as f32) as i32;
        let top = ((dirty.y * scale).floor() as i32).max(min_y_px).min(max_y_px);
        let bottom = ((dirty.bottom() * scale).ceil() as i32).max(top).min(max_y_px);
        if right <= left || bottom <= top {
            return None;
        }
        let inv = 1.0 / scale.max(0.5);
        let clip_dip = Rect::new(
            left as f32 * inv,
            top as f32 * inv,
            (right - left) as f32 * inv,
            (bottom - top) as f32 * inv,
        );
        Some((
            RectPx {
                left,
                top,
                right,
                bottom,
            },
            clip_dip,
            cur,
        ))
    }

    fn draw_selection_boxes(
        &self,
        ctx: &PaintCtx<'_>,
        rp: RowPaintCtx<'_>,
        sel_s: usize,
        sel_e: usize,
    ) {
        let RowPaintCtx {
            pal,
            vp,
            row,
            model,
            row_y,
        } = rp;
        let lh = self.font.line_height_dip;
        let lo = sel_s.max(row.byte_start).min(row.byte_end);
        let hi = sel_e.max(row.byte_start).min(row.byte_end);
        let indent = f64::from(row.hanging_indent);

        if lo < hi {
            match model {
                RowModel::FullLayout | RowModel::GiantWindow(_) => {
                    let (span_s, span_e, ox_extra) = match model {
                        RowModel::GiantWindow(gw) => (gw.win_start, gw.win_end, gw.win_origin_x),
                        _ => (row.byte_start, row.byte_end, 0.0),
                    };
                    let vis_lo = lo.max(span_s).min(span_e);
                    let vis_hi = hi.max(span_s).min(span_e);
                    if vis_lo < vis_hi {
                        let rope = self.edit.rope();
                        let u0 = rope.byte_to_utf16_offset(span_s, vis_lo);
                        let u1 = rope.byte_to_utf16_offset(span_s, vis_hi);
                        let ox = f64::from(vp.x) + indent + ox_extra - self.scroll_x;
                        self.with_row_layout_and_hits(row, span_s, span_e, |layout, hit_buf| {
                            layout.hit_test_range(
                                u0 as u32,
                                u1.saturating_sub(u0) as u32,
                                hit_buf,
                            );
                            for m in hit_buf.iter() {
                                let rx = (ox + f64::from(m.left)) as f32;
                                if rx + m.width >= vp.x && rx <= vp.right() {
                                    ctx.fill_rect_unsnapped(
                                        Rect::new(rx, row_y, m.width, lh),
                                        pal.selection,
                                    );
                                }
                            }
                        });
                    }
                }
                RowModel::PlainAscii | RowModel::TabbedAscii => {
                    let x0 = self.pos_to_x_model(row, model, lo);
                    let x1 = self.pos_to_x_model(row, model, hi);
                    let sx0 = (f64::from(vp.x) + x0 - self.scroll_x).max(f64::from(vp.x - 1.0));
                    let sx1 = (f64::from(vp.x) + x1 - self.scroll_x).min(f64::from(vp.right() + 1.0));
                    if sx1 > sx0 {
                        ctx.fill_rect_unsnapped(
                            Rect::new(sx0 as f32, row_y, (sx1 - sx0) as f32, lh),
                            pal.selection,
                        );
                    }
                }
            }
        }

        if self.is_newline_selected(row, sel_s, sel_e) {
            let end_x = f64::from(vp.x) + self.pos_to_x_model(row, model, row.byte_end) - self.scroll_x;
            let nl_w = f64::from(self.font.space_width_dip.max(4.0));
            if end_x <= f64::from(vp.right()) && end_x + nl_w >= f64::from(vp.x) {
                ctx.fill_rect_unsnapped(Rect::new(end_x as f32, row_y, nl_w as f32, lh), pal.selection);
            }
        }
    }

    fn draw_row(&self, ctx: &PaintCtx<'_>, rp: RowPaintCtx<'_>) {
        let RowPaintCtx {
            pal,
            vp,
            row,
            model,
            row_y,
        } = rp;
        if row.byte_start >= row.byte_end {
            return;
        }
        let indent = f64::from(row.hanging_indent);
        let sw = f64::from(self.font.space_width_dip).max(1.0);
        match model {
            RowModel::FullLayout => {
                let ox = (f64::from(vp.x) + indent - self.scroll_x) as f32;
                self.with_row_layout(row, row.byte_start, row.byte_end, |layout| {
                    ctx.draw_layout(ox, row_y, layout, pal.text_primary);
                });
            }
            RowModel::PlainAscii => {
                let len = row.byte_end - row.byte_start;
                let first_col = ((self.scroll_x - indent) / sw).floor().max(0.0) as usize;
                let vis_cols = (f64::from(vp.w) / sw).ceil().max(1.0) as usize + 2;
                let s = row.byte_start + first_col.min(len);
                let e = row.byte_start + (first_col + vis_cols).min(len);
                if s < e {
                    let ox =
                        (f64::from(vp.x) + indent + first_col as f64 * sw - self.scroll_x) as f32;
                    self.with_row_layout(row, s, e, |layout| {
                        ctx.draw_layout(ox, row_y, layout, pal.text_primary);
                    });
                }
            }
            RowModel::TabbedAscii => {
                let min_col = ((self.scroll_x - indent) / sw).floor().max(0.0) as usize;
                let max_col = min_col + (f64::from(vp.w) / sw).ceil().max(1.0) as usize + 8;
                let mut col = 0usize;
                let mut draw_start_col = None;
                let mut expanded = String::new();
                'scan: for chunk in self.edit.rope().chunks_in_range(row.byte_start..row.byte_end) {
                    for &b in chunk.as_bytes() {
                        let step = ascii_byte_cols(b, col).unwrap_or(1);
                        let next_col = col + step;
                        if next_col > min_col && col < max_col {
                            draw_start_col.get_or_insert(col);
                            if b == b'\t' {
                                for _ in 0..step {
                                    expanded.push(' ');
                                }
                            } else {
                                expanded.push(b as char);
                            }
                        }
                        col = next_col;
                        if col >= max_col {
                            break 'scan;
                        }
                    }
                }
                if let Some(sc) = draw_start_col
                    && !expanded.is_empty()
                    && let Some(layout) =
                        create_nowrap_layout(&self.text, &self.font, [expanded.as_str()])
                {
                    let ox = (f64::from(vp.x) + indent + sc as f64 * sw - self.scroll_x) as f32;
                    ctx.draw_layout(ox, row_y, &layout, pal.text_primary);
                }
            }
            RowModel::GiantWindow(gw) => {
                if gw.win_start < gw.win_end {
                    let ox = (f64::from(vp.x) + indent + gw.win_origin_x - self.scroll_x) as f32;
                    self.with_row_layout(row, gw.win_start, gw.win_end, |layout| {
                        ctx.draw_layout(ox, row_y, layout, pal.text_primary);
                    });
                }
            }
        }
    }

    fn draw_ime_underlines(
        &self,
        ctx: &PaintCtx<'_>,
        rp: RowPaintCtx<'_>,
        comp: &ImeComposition,
    ) {
        let RowPaintCtx {
            pal,
            vp,
            row,
            model,
            row_y,
        } = rp;
        let comp_end = comp.start + comp.len;
        if comp.len == 0 || row.byte_end <= comp.start || row.byte_start >= comp_end {
            return;
        }
        let baseline_y = row_y + self.font.baseline_dip + 2.0;
        draw_ime_clause_underlines(
            ctx,
            comp,
            baseline_y,
            pal.text_primary,
            |b0, b1| {
                let lo = b0.max(row.byte_start).min(row.byte_end);
                let hi = b1.max(row.byte_start).min(row.byte_end);
                if lo >= hi {
                    return None;
                }
                let x0 = (f64::from(vp.x) + self.pos_to_x_model(row, model, lo) - self.scroll_x) as f32 + 0.5;
                let x1 = (f64::from(vp.x) + self.pos_to_x_model(row, model, hi) - self.scroll_x) as f32 - 0.5;
                Some((x0, x1))
            },
        );
    }

    pub(crate) fn draw(&self, ctx: &PaintCtx<'_>, p: EditorPaint<'_>) {
        let EditorPaint {
            pal,
            show_selection,
            show_caret,
            caret_visible,
            caret_rect,
            clip: clip_opt,
            scrollbars,
        } = p;
        ctx.fill_rect(self.area, pal.editor);

        let vp = text_viewport(self.area);
        let text_clip = Rect::new(vp.x - 1.0, vp.y, vp.w + 2.0, vp.h);
        let effective_text_clip = match clip_opt {
            Some(c) => text_clip.intersect(c),
            None => Some(text_clip),
        };

        if let Some(effective_clip) = effective_text_clip {
            ctx.with_clip(effective_clip, || {
                let lh = f64::from(self.font.line_height_dip).max(1.0);
                let total = self.total_rows();
                let first_row = (((f64::from(effective_clip.y - vp.y) + self.scroll_y) / lh)
                    .floor()
                    .max(0.0) as usize)
                    .min(total.saturating_sub(1));
                let last_row = (((f64::from(effective_clip.bottom() - vp.y) + self.scroll_y) / lh)
                    .ceil()
                    .max(0.0) as usize)
                    .min(total.saturating_sub(1));

                let draw_sel =
                    show_selection && self.edit.has_selection() && !self.edit.is_composing();
                let (sel_s, sel_e) = self.edit.sel().ordered();

                for vrow in first_row..=last_row {
                    let row = self.row_info_readonly(vrow);
                    let row_y = vp.y + (vrow as f64 * lh - self.scroll_y) as f32;
                    let model = self.classify_row(row);
                    let rp = RowPaintCtx {
                        pal,
                        vp,
                        row,
                        model,
                        row_y,
                    };
                    if draw_sel && row.byte_end >= sel_s && row.byte_start <= sel_e {
                        self.draw_selection_boxes(ctx, rp, sel_s, sel_e);
                    }
                    self.draw_row(ctx, rp);
                    if let Some(comp) = self.edit.ime() {
                        self.draw_ime_underlines(ctx, rp, comp);
                    }
                }

                if show_caret
                    && caret_visible
                    && self.edit.shows_caret()
                    && let Some(cr) = caret_rect
                {
                    ctx.fill_rect_unsnapped(cr, pal.caret);
                }
            });
        }

        if scrollbars.is_visible() {
            let g = self.scrollbar_geom(scrollbars.widen());
            scrollbars.paint(ctx, &g, pal, clip_opt);
        }
    }

    fn reveal_caret_with_top_margin(&mut self, mode: RevealMode, top_obscured_dip: f32) {
        self.ensure_caret_wrapped();
        let vp = text_viewport(self.area);
        let lh = f64::from(self.font.line_height_dip).max(1.0);
        let vp_h = f64::from(vp.h);
        let vis_rows = (vp_h / lh).floor();
        let margin_rows = if vis_rows >= 24.0 { 3.0 } else { 1.0 };
        let v_margin = (margin_rows * lh).min(((vp_h - lh) * 0.5).max(0.0));
        let top_obs = f64::from((top_obscured_dip - (vp.y - self.area.y)).max(0.0));
        let top_pad = v_margin.max(top_obs).min((vp_h - lh).max(0.0));

        let head = self.edit.sel().head;
        let vrow = self.byte_to_vrow(head, self.end_affinity);
        let caret_y = vrow as f64 * lh;
        let old_y = self.scroll_y;
        let old_x = self.scroll_x;

        match mode {
            RevealMode::Both => {
                if caret_y < self.scroll_y + top_pad {
                    self.scroll_y = (caret_y - top_pad).max(0.0);
                } else if caret_y + lh > self.scroll_y + vp_h - v_margin {
                    self.scroll_y = (caret_y + lh - vp_h + v_margin).max(0.0);
                }
            }
            RevealMode::TopOnly => {
                if caret_y < self.scroll_y + top_pad {
                    self.scroll_y = (caret_y - top_pad).max(0.0);
                } else if caret_y + lh > self.scroll_y + vp_h {
                    self.scroll_y = (caret_y + lh - vp_h + v_margin).max(0.0);
                }
            }
            RevealMode::BottomOnly => {
                if caret_y + lh > self.scroll_y + vp_h - v_margin {
                    self.scroll_y = (caret_y + lh - vp_h + v_margin).max(0.0);
                } else if caret_y < self.scroll_y {
                    self.scroll_y = (caret_y - top_pad).max(0.0);
                }
            }
        }
        self.clamp_scroll();

        if !self.word_wrap {
            let row = self.row_info_readonly(vrow);
            self.unwrapped
                .observe_line(self.edit.rope(), row.logical_line, &self.text, &self.font);
            let vp_w = f64::from(vp.w);
            let trail = f64::from(HORIZ_TRAIL_CUSHION).min(vp_w * 0.5);
            let target_span = (vp_w - trail).max(0.0);
            let model = self.classify_row(row);
            if let RowModel::GiantWindow(gw0) = model {
                let cur_cx = self.eval_giant_cx(row, gw0, head, false);
                let cand_s = if cur_cx >= self.scroll_x && cur_cx <= self.scroll_x + target_span {
                    self.scroll_x
                } else {
                    self.converge_giant_scroll(row, gw0.px_per_byte, target_span, cur_cx, false).0
                };
                let gw = self.giant_window_at(row, cand_s, gw0.px_per_byte);
                let exact_cx = self.pos_to_x_model(row, RowModel::GiantWindow(gw), head);
                let (final_s, final_cx) =
                    if exact_cx >= cand_s && exact_cx <= cand_s + target_span {
                        (cand_s, exact_cx)
                    } else {
                        self.converge_giant_scroll(row, gw0.px_per_byte, target_span, exact_cx, true)
                    };
                self.scroll_x = final_s.max(0.0);
                let min_longest =
                    (self.scroll_x + vp_w - f64::from(HORIZ_TRAIL_CUSHION) + 0.001).max(final_cx);
                self.unwrapped.record_width(row.logical_line, min_longest);
            } else {
                let cx = self.pos_to_x_model(row, model, head);
                self.unwrapped.record_width(row.logical_line, cx);
                if cx < self.scroll_x {
                    self.scroll_x = cx;
                } else if cx > self.scroll_x + target_span {
                    self.scroll_x = cx - target_span;
                }
            }
            self.clamp_scroll();
        }

        if (self.scroll_y - old_y).abs() > 0.5 || (self.scroll_x - old_x).abs() > 0.5 {
            self.mark_scroll_woke();
        }
        self.prev_prepare_scroll_y = self.scroll_y;
    }

    pub(crate) fn reveal_caret_after_edit(&mut self) {
        self.reveal_caret_with_top_margin(RevealMode::Both, 0.0);
    }

    pub(crate) fn apply_replace_all(&mut self, out: ReplaceAllOutput) -> bool {
        if !out.any_changed {
            return false;
        }
        self.edit.ime_finalize_sync();
        let new_head = out.rope.snap_char_floor(out.new_head.min(out.rope.len_bytes()));
        let span = self.edit.apply_snapshot_replace(
            out.rope,
            out.first_changed_line,
            out.before_last_line,
            out.after_last_line,
            SelRange::caret(new_head),
            out.allocated_bytes,
        );
        self.update_layout_for_edit(span);
        self.reveal_caret_after_edit();
        true
    }

    pub(crate) fn select_range(&mut self, start: usize, end: usize, top_obscured_dip: f32) {
        self.edit.ime_finalize_sync();
        self.edit.break_coalescing();
        let rope = self.edit.rope();
        let len = rope.len_bytes();
        let a = rope.snap_char_floor(start.min(len));
        let b = rope.snap_char_floor(end.min(len));
        self.edit.set_sel(SelRange { anchor: a, head: b });
        self.preferred_x = None;
        self.end_affinity = false;
        self.reveal_caret_with_top_margin(RevealMode::Both, top_obscured_dip);
    }

    pub(crate) fn goto_line(&mut self, line_1based: usize) {
        let rope = self.edit.rope();
        let line = line_1based
            .saturating_sub(1)
            .min(rope.len_lines().saturating_sub(1));
        let pos = rope.line_to_byte(line);
        self.select_range(pos, pos, 0.0);
    }

    pub(crate) fn insert_text(&mut self, text: &str, allow_coalesce: bool) -> EditOutcome {
        self.run_edit(|e| e.insert_text(text, allow_coalesce))
    }

    pub(crate) fn tab(&mut self, shift: bool) -> EditOutcome {
        if shift {
            return self.block_outdent();
        }
        let (s, e) = self.edit.sel().ordered();
        let rope = self.edit.rope();
        if s < e && rope.byte_to_line(s) != rope.byte_to_line(e) {
            self.block_indent()
        } else {
            self.insert_text("\t", true)
        }
    }

    pub(crate) fn block_indent(&mut self) -> EditOutcome {
        self.run_edit(TextEdit::block_indent)
    }

    pub(crate) fn block_outdent(&mut self) -> EditOutcome {
        self.run_edit(TextEdit::block_outdent)
    }

    pub(crate) fn select_all(&mut self) {
        self.edit.select_all();
        self.preferred_x = None;
        self.end_affinity = false;
    }

    pub(crate) fn ime_finalize_sync(&mut self) -> bool {
        self.edit.ime_finalize_sync()
    }

    pub(crate) fn move_line_edge(&mut self, to_end: bool, extend: bool) {
        self.edit.ime_finalize_sync();
        self.edit.break_coalescing();
        self.preferred_x = None;
        self.ensure_caret_wrapped();
        let vrow = self.byte_to_vrow(self.edit.sel().head, self.end_affinity);
        let row = self.row_info_readonly(vrow);
        if to_end {
            self.end_affinity = row.byte_end < row.line_content_end;
            self.edit.set_caret_or_extend(row.byte_end, extend);
        } else {
            self.end_affinity = false;
            self.edit.set_caret_or_extend(row.byte_start, extend);
        }
        self.reveal_caret_with_top_margin(RevealMode::Both, 0.0);
    }

    pub(crate) fn page_rows(&self) -> isize {
        let vp = text_viewport(self.area);
        let lh = self.font.line_height_dip.max(1.0);
        ((vp.h / lh).floor() as isize - 1).max(1)
    }

    pub(crate) fn move_vertical(&mut self, delta_rows: isize, is_page: bool, extend: bool) {
        self.edit.ime_finalize_sync();
        self.edit.break_coalescing();
        if !extend && self.edit.has_selection() && !is_page {
            let (s, e) = self.edit.sel().ordered();
            self.edit.set_sel(SelRange::caret(if delta_rows < 0 { s } else { e }));
            self.end_affinity = false;
            self.preferred_x = None;
        }
        self.ensure_caret_wrapped();
        let head = self.edit.sel().head;
        let mut cur_vrow = self.byte_to_vrow(head, self.end_affinity);
        let cur_row = self.row_info_readonly(cur_vrow);
        let cur_model = self.classify_row(cur_row);
        let target_x = match self.preferred_x {
            Some(x) => x,
            None => {
                let x = self.pos_to_x_model(cur_row, cur_model, head);
                self.preferred_x = Some(x);
                x
            }
        };

        if extend && delta_rows < 0 && cur_vrow == 0 {
            self.end_affinity = false;
            self.edit.set_caret_or_extend(0, true);
        } else if extend && delta_rows > 0 && cur_vrow + 1 >= self.total_rows() {
            self.end_affinity = false;
            let len = self.edit.rope().len_bytes();
            self.edit.set_caret_or_extend(len, true);
        } else {
            let target_vrow = if delta_rows < 0 {
                let step = (-delta_rows) as usize;
                if self.word_wrap && self.wrap.has_estimated() {
                    let anchor_line = cur_row.logical_line;
                    let anchor_sub = cur_row.subrow;
                    self.wrap_upward_estimated(|ed| {
                        (ed.wrap.line_to_vrow(anchor_line) + anchor_sub).saturating_sub(step)
                    });
                    cur_vrow = self.wrap.line_to_vrow(anchor_line) + anchor_sub;
                }
                cur_vrow.saturating_sub(step)
            } else {
                let step = delta_rows as usize;
                self.wrap_downward_estimated(cur_vrow, cur_vrow.saturating_add(step));
                cur_vrow
                    .saturating_add(step)
                    .min(self.total_rows().saturating_sub(1))
            };

            let dst_row = self.row_info_readonly(target_vrow);
            let (pos, end_aff) = self.hit_test_row(dst_row, target_x);
            self.end_affinity = end_aff;
            self.edit.set_caret_or_extend(pos, extend);
        }
        let mode = if extend {
            RevealMode::Both
        } else if delta_rows < 0 {
            RevealMode::TopOnly
        } else if delta_rows > 0 {
            RevealMode::BottomOnly
        } else {
            RevealMode::Both
        };
        self.reveal_caret_with_top_margin(mode, 0.0);
    }

    fn hit_test_point_dip(&mut self, x_dip: f32, y_dip: f32, clamp_y: bool) -> (usize, bool) {
        let vp = text_viewport(self.area);
        let lh = f64::from(self.font.line_height_dip).max(1.0);
        let use_y = if clamp_y {
            clamp_f32(y_dip, vp.y, (vp.bottom() - 1.0).max(vp.y))
        } else {
            y_dip.max(vp.y)
        };
        let top_vrow = (self.scroll_y / lh).floor().max(0.0) as usize;
        let raw_vrow = ((f64::from(use_y - vp.y) + self.scroll_y) / lh)
            .floor()
            .max(0.0) as usize;
        let vrow = raw_vrow.min(self.total_rows().saturating_sub(1));
        if self.word_wrap && self.wrap.has_estimated() && vrow >= top_vrow {
            self.wrap.ensure_vrow_wrapped(
                self.edit.rope(),
                vrow,
                false,
                WrapCtx {
                    text: &self.text,
                    font: &self.font,
                },
            );
        }
        let row = self.row_info_readonly(vrow.min(self.total_rows().saturating_sub(1)));
        let x_content = (f64::from(x_dip - vp.x) + self.scroll_x).max(0.0);
        self.hit_test_row(row, x_content)
    }

    pub(crate) fn mouse_down(&mut self, x_dip: f32, y_dip: f32, click_count: u8, shift: bool) -> DragMode {
        self.preferred_x = None;
        let (pos, end_aff) = self.hit_test_point_dip(x_dip, y_dip, false);
        self.end_affinity = end_aff;
        self.edit.mouse_down_at(pos, click_count, shift)
    }

    pub(crate) fn mouse_drag(&mut self, mode: DragMode, x_dip: f32, y_dip: f32) -> bool {
        let (pos, end_aff) = self.hit_test_point_dip(x_dip, y_dip, true);
        self.end_affinity = if matches!(mode, DragMode::Char) { end_aff } else { false };
        self.edit.mouse_drag_to(mode, pos)
    }

    pub(crate) fn autoscroll_tick(&mut self, mode: DragMode, x_dip: f32, y_dip: f32) -> bool {
        let vp = text_viewport(self.area);
        let edge = AUTOSCROLL_EDGE_DIP;
        let step_for_pen = |pen: f32| -> f64 {
            let clamped = clamp_f32(pen, 0.0, 96.0);
            f64::from(12.0 + 52.0 * (clamped / 96.0))
        };
        let dy = if y_dip < vp.y + edge {
            -step_for_pen((vp.y + edge) - y_dip)
        } else if y_dip > vp.bottom() - edge {
            step_for_pen(y_dip - (vp.bottom() - edge))
        } else {
            0.0
        };
        let dx = if !self.word_wrap && x_dip < vp.x + edge {
            -step_for_pen((vp.x + edge) - x_dip)
        } else if !self.word_wrap && x_dip > vp.right() - edge {
            step_for_pen(x_dip - (vp.right() - edge))
        } else {
            0.0
        };
        if dy == 0.0 && dx == 0.0 {
            return false;
        }
        let old_y = self.scroll_y;
        let old_x = self.scroll_x;
        self.scroll_y += dy;
        self.scroll_x += dx;
        self.clamp_scroll();
        let mut wrapped_any = false;
        if dy < 0.0 {
            // Shift scroll_y smoothly across Estimated runs before mouse_drag.
            let lh = f64::from(self.font.line_height_dip).max(1.0);
            wrapped_any = self.wrap_upward_estimated(|ed| (ed.scroll_y / lh).floor().max(0.0) as usize);
            self.prev_prepare_scroll_y = self.scroll_y;
        }
        let sel_changed = self.mouse_drag(mode, x_dip, y_dip);
        let moved = (self.scroll_y - old_y).abs() > 0.001
            || (self.scroll_x - old_x).abs() > 0.001
            || wrapped_any;
        if moved {
            self.mark_scroll_woke();
        }
        moved || sel_changed
    }

    pub(crate) fn scroll_wheel(
        &mut self,
        dx: f32,
        dy: f32,
        shift: bool,
        scroll_lines: u32,
        scroll_chars: u32,
    ) -> bool {
        let mut moved = false;
        let horiz_delta = if dx.abs() > 0.0001 {
            dx
        } else if shift {
            -dy
        } else {
            0.0
        };
        if horiz_delta.abs() > 0.0001 && !self.word_wrap {
            let old_x = self.scroll_x;
            let step = f64::from(scroll_chars.max(1) as f32 * self.font.space_width_dip);
            self.scroll_x += f64::from(horiz_delta) * step;
            self.clamp_scroll();
            moved |= (self.scroll_x - old_x).abs() > 0.001;
        }
        if !shift && dy.abs() > 0.0001 {
            let old_y = self.scroll_y;
            let vp = text_viewport(self.area);
            let lh = f64::from(self.font.line_height_dip).max(1.0);
            let step = if scroll_lines == u32::MAX {
                f64::from(self.page_rows() as f32) * lh
            } else {
                f64::from(scroll_lines.max(1) as f32) * lh
            };
            let delta = -f64::from(dy) * step.min(f64::from(vp.h).max(lh));
            self.scroll_y += delta;
            self.clamp_scroll();
            moved |= (self.scroll_y - old_y).abs() > 0.001;
            if delta < 0.0 {
                // Return true when upward wrap shifts scroll_y even if net scroll_y == old_y.
                let wrapped_any =
                    self.wrap_upward_estimated(|ed| (ed.scroll_y / lh).floor().max(0.0) as usize);
                self.prev_prepare_scroll_y = self.scroll_y;
                moved |= wrapped_any;
            } else {
                self.prev_prepare_scroll_y = self.scroll_y;
            }
        }
        if moved {
            self.mark_scroll_woke();
        }
        moved
    }
}
