use std::ops::{Deref, DerefMut, Range};

use crate::gfx::{LineMetrics, TextEngine, TextFormat, encode_sanitized_utf16};
use crate::platform::mem::{PageBox, offload_drop, should_offload_drop};
use crate::text::rope::{Rope, utf16_units_to_utf8_offset};
use crate::text::uax29;
use crate::ui::fonts::EditorFont;

const SYNC_WRAP_MAX_BYTES: usize = 2 * 1024 * 1024;
const SYNC_NON_ASCII_BUDGET: usize = 64 * 1024;
const SYNC_LOOKAHEAD_ROWS: usize = 64;
const SYNC_BYTE_BUDGET: usize = 256 * 1024;
const EDIT_SYNC_MAX_LINES: usize = 1024;
const EDIT_SYNC_BYTE_BUDGET: usize = 512 * 1024;
const CHUNK_LINES: usize = 512;
const MAX_CHUNK_BREAKS: usize = 16 * 1024;
const HUGE_LINE_BREAKS: usize = 4096;
const BLOCK_RUNS: usize = 64;
const DWRITE_CHUNK_BYTES: usize = 8192;
const DWRITE_MAX_WINDOW_BYTES: usize = 64 * 1024;
const TAB_STOP_COLS: usize = 8;

#[derive(Clone, Copy)]
pub(super) struct WrapCtx<'a> {
    pub text: &'a TextEngine,
    pub font: &'a EditorFont,
}

#[derive(Clone, Copy)]
pub(super) struct WrapResetParams {
    pub wrap_width: f32,
    pub focus_line: usize,
    pub viewport_h: f32,
    pub caret_line: usize,
}

#[derive(Clone, Copy)]
struct WrapWindow {
    start_line: usize,
    max_lines: usize,
    byte_budget: usize,
}

#[inline]
pub(super) fn ascii_byte_cols(b: u8, col: usize) -> Option<usize> {
    if b == b'\t' {
        Some(TAB_STOP_COLS - (col % TAB_STOP_COLS))
    } else if (0x20..=0x7E).contains(&b) {
        Some(1)
    } else {
        None
    }
}

pub(super) fn ascii_tab_cols_in_range(
    rope: &Rope,
    range: Range<usize>,
    start_col: usize,
) -> Option<usize> {
    let mut col = start_col;
    for chunk in rope.chunks_in_range(range) {
        for &b in chunk.as_bytes() {
            col += ascii_byte_cols(b, col)?;
        }
    }
    Some(col)
}

#[derive(Clone, Copy, Debug)]
struct WrappedEntry {
    line: u16,
    indent_cols: u16,
    breaks_end: u32,
}

#[derive(Clone, Debug)]
struct WrappedChunk {
    line_count: u16,
    entries: Vec<WrappedEntry>,
    breaks: Vec<u32>,
}

enum WrapRun {
    Estimated(u32),
    Plain(u32),
    Wrapped(Box<WrappedChunk>),
    HugeLine { indent_cols: u16, breaks: PageBox<u32> },
}

#[derive(Clone, Copy, Default)]
struct BlockSum {
    lines: u32,
    estimated: u32,
    rows: u64,
}

const _: () = assert!(std::mem::size_of::<WrappedEntry>() == 8);
const _: () = assert!(std::mem::size_of::<BlockSum>() == 16);

#[inline]
fn prior_extra(entries: &[WrappedEntry], k: usize) -> usize {
    if k == 0 {
        0
    } else {
        entries[k - 1].breaks_end as usize
    }
}

impl WrappedChunk {
    fn line_info(&self, local: usize, space_w: f32) -> (f32, &[u32]) {
        match self.entries.binary_search_by_key(&(local as u16), |e| e.line) {
            Ok(k) => {
                let start = prior_extra(&self.entries, k);
                let end = self.entries[k].breaks_end as usize;
                ((self.entries[k].indent_cols as f32) * space_w, &self.breaks[start..end])
            }
            Err(_) => (0.0, &[]),
        }
    }

    fn local_line_to_vrow(&self, local: usize) -> usize {
        let k = self.entries.partition_point(|e| (e.line as usize) < local);
        local + prior_extra(&self.entries, k)
    }

    fn vrow_to_local_line(&self, vrow_in_run: usize) -> (usize, usize, Option<usize>) {
        let k = self
            .entries
            .partition_point(|e| e.line as usize + 1 + e.breaks_end as usize <= vrow_in_run);
        let prior = prior_extra(&self.entries, k);
        if k < self.entries.len() && vrow_in_run >= self.entries[k].line as usize + prior {
            let line = self.entries[k].line as usize;
            (line, vrow_in_run - (line + prior), Some(k))
        } else {
            (
                vrow_in_run
                    .saturating_sub(prior)
                    .min((self.line_count as usize).saturating_sub(1)),
                0,
                None,
            )
        }
    }

    fn slice_lines(&self, start_local: usize, end_local: usize) -> Option<WrapRun> {
        let count = end_local.saturating_sub(start_local);
        if count == 0 {
            return None;
        }
        let first_e = self
            .entries
            .partition_point(|e| (e.line as usize) < start_local);
        let end_e = self
            .entries
            .partition_point(|e| (e.line as usize) < end_local);
        if first_e == end_e {
            return Some(WrapRun::Plain(count as u32));
        }
        let b_base = prior_extra(&self.entries, first_e);
        let b_end = self.entries[end_e - 1].breaks_end as usize;
        let mut entries = Vec::with_capacity(end_e - first_e);
        for e in &self.entries[first_e..end_e] {
            entries.push(WrappedEntry {
                line: e.line - start_local as u16,
                indent_cols: e.indent_cols,
                breaks_end: e.breaks_end - b_base as u32,
            });
        }
        let breaks = self.breaks[b_base..b_end].to_vec();
        Some(WrapRun::Wrapped(Box::new(WrappedChunk {
            line_count: count as u16,
            entries,
            breaks,
        })))
    }

    fn try_append(&mut self, other: &WrappedChunk) -> bool {
        let total_lines = self.line_count as usize + other.line_count as usize;
        let total_breaks = self.breaks.len() + other.breaks.len();
        if total_lines > CHUNK_LINES || total_breaks > MAX_CHUNK_BREAKS / 2 {
            return false;
        }
        let line_off = self.line_count;
        let break_off = self.breaks.len() as u32;
        self.entries.reserve(other.entries.len());
        for e in &other.entries {
            self.entries.push(WrappedEntry {
                line: e.line + line_off,
                indent_cols: e.indent_cols,
                breaks_end: e.breaks_end + break_off,
            });
        }
        self.breaks.extend_from_slice(&other.breaks);
        self.line_count = total_lines as u16;
        true
    }
}

impl WrapRun {
    fn is_estimated(&self) -> bool {
        matches!(self, Self::Estimated(_))
    }

    fn line_count(&self) -> usize {
        match self {
            Self::Estimated(n) | Self::Plain(n) => *n as usize,
            Self::Wrapped(c) => c.line_count as usize,
            Self::HugeLine { .. } => 1,
        }
    }

    fn total_rows(&self) -> usize {
        match self {
            Self::Estimated(n) | Self::Plain(n) => *n as usize,
            Self::Wrapped(c) => c.line_count as usize + c.breaks.len(),
            Self::HugeLine { breaks, .. } => 1 + breaks.as_slice().len(),
        }
    }

    fn line_info(&self, local: usize, space_w: f32) -> (f32, &[u32]) {
        match self {
            Self::Estimated(_) | Self::Plain(_) => (0.0, &[]),
            Self::Wrapped(c) => c.line_info(local, space_w),
            Self::HugeLine {
                indent_cols,
                breaks,
            } => ((*indent_cols as f32) * space_w, breaks.as_slice()),
        }
    }

    fn local_line_to_vrow(&self, local: usize) -> usize {
        match self {
            Self::Estimated(_) | Self::Plain(_) => local,
            Self::Wrapped(c) => c.local_line_to_vrow(local),
            Self::HugeLine { .. } => 0,
        }
    }

    fn slice_lines(&self, start_local: usize, end_local: usize) -> Option<WrapRun> {
        let count = end_local.saturating_sub(start_local);
        if count == 0 {
            return None;
        }
        match self {
            Self::Estimated(_) => Some(Self::Estimated(count as u32)),
            Self::Plain(_) => Some(Self::Plain(count as u32)),
            Self::Wrapped(c) => c.slice_lines(start_local, end_local),
            Self::HugeLine { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct VisualRow {
    pub logical_line: usize,
    pub subrow: usize,
    pub line_byte_start: usize,
    pub byte_start: usize,
    pub byte_end: usize,
    pub line_content_end: usize,
    pub hanging_indent: f32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ReflowAnchor {
    line: usize,
    byte_in_line: usize,
    row_frac: f64,
}

impl ReflowAnchor {
    pub(super) fn line(&self) -> usize {
        self.line
    }
}

struct WrapScratch {
    line_buf: String,
    tail: Vec<u8>,
    lm_buf: Vec<LineMetrics>,
    wide_buf: Vec<u16>,
    breaks_buf: Vec<u32>,
}

impl WrapScratch {
    fn new() -> Self {
        Self {
            line_buf: String::new(),
            tail: Vec::new(),
            lm_buf: Vec::new(),
            wide_buf: Vec::new(),
            breaks_buf: Vec::new(),
        }
    }

    fn shrink_if_oversized(&mut self) {
        const CAP: usize = 64 * 1024;
        if self.line_buf.capacity() > CAP {
            self.line_buf = String::new();
        }
        if self.tail.capacity() > CAP {
            self.tail = Vec::new();
        }
        if self.lm_buf.capacity() * std::mem::size_of::<LineMetrics>() > CAP {
            self.lm_buf = Vec::new();
        }
        if self.wide_buf.capacity() * std::mem::size_of::<u16>() > CAP {
            self.wide_buf = Vec::new();
        }
        if self.breaks_buf.capacity() * std::mem::size_of::<u32>() > CAP {
            self.breaks_buf = Vec::new();
        }
    }
}

fn scan_indent_bytes(bytes: &[u8], col: &mut usize, space_w: f32, limit: f32) -> Option<u16> {
    for &b in bytes {
        match b {
            b' ' | b'\t' => *col += ascii_byte_cols(b, *col).unwrap_or(1),
            _ => return Some((*col).min(u16::MAX as usize) as u16),
        }
        if (*col as f32) * space_w >= limit { return Some(0); }
    }
    None
}

fn compute_hanging_indent_cols(rope: &Rope, range: Range<usize>, space_w: f32, wrap_width: f32) -> u16 {
    let (mut col, limit) = (0usize, wrap_width * 0.5);
    for chunk in rope.chunks_in_range(range) {
        if let Some(res) = scan_indent_bytes(chunk.as_bytes(), &mut col, space_w, limit) { return res; }
    }
    col.min(u16::MAX as usize) as u16
}

struct AsciiWrapStepper {
    line_len: usize,
    space_w: f32,
    wrap_width: f32,
    hanging_indent: f32,
    row_idx: usize,
    row_start: usize,
    col: usize,
    seen_non_ws: bool,
    last_break: Option<usize>,
}

impl AsciiWrapStepper {
    fn new(line_len: usize, space_w: f32, wrap_width: f32, hanging_indent: f32) -> Self {
        Self {
            line_len,
            space_w,
            wrap_width,
            hanging_indent,
            row_idx: 0,
            row_start: 0,
            col: 0,
            seen_non_ws: false,
            last_break: None,
        }
    }

    fn advance(
        &mut self,
        buf: &[u8],
        buf_base: usize,
        rel_i: &mut usize,
        breaks_out: &mut Vec<u32>,
    ) -> bool {
        while *rel_i < buf.len() {
            let abs_i = buf_base + *rel_i;
            let b = buf[*rel_i];
            let Some(step_cols) = ascii_byte_cols(b, self.col) else {
                return false;
            };
            let row_max_px = if self.row_idx == 0 {
                self.wrap_width
            } else {
                (self.wrap_width - self.hanging_indent).max(1.0)
            };
            let next_px = (self.col + step_cols) as f32 * self.space_w;

            if next_px > row_max_px && abs_i > self.row_start {
                let brk = self.last_break.unwrap_or(abs_i);
                if brk > u32::MAX as usize {
                    return false;
                }
                breaks_out.push(brk as u32);
                self.row_idx += 1;
                self.row_start = brk;
                self.col = 0;
                self.last_break = None;
                *rel_i = brk - buf_base;
                continue;
            }

            if b != b' ' && b != b'\t' {
                self.seen_non_ws = true;
            }
            self.col += step_cols;
            if (b == b' ' || b == b'\t' || b == b'-')
                && (self.seen_non_ws || self.row_idx > 0)
                && abs_i + 1 < self.line_len
            {
                self.last_break = Some(abs_i + 1);
            }
            *rel_i += 1;
        }
        true
    }
}

fn step_ascii_wrap(
    rope: &Rope,
    line_range: Range<usize>,
    space_w: f32,
    wrap_width: f32,
    hanging_indent: f32,
    tail: &mut Vec<u8>,
    breaks_out: &mut Vec<u32>,
) -> bool {
    let base_len = breaks_out.len();
    let line_len = line_range.end.saturating_sub(line_range.start);
    let mut stepper = AsciiWrapStepper::new(line_len, space_w, wrap_width, hanging_indent);

    let mut chunks = rope.chunks_in_range(line_range);
    let Some(first) = chunks.next() else {
        return true;
    };
    if first.len() == line_len {
        let mut rel_i = 0usize;
        if stepper.advance(first.as_bytes(), 0, &mut rel_i, breaks_out) {
            return true;
        }
        breaks_out.truncate(base_len);
        return false;
    }

    tail.clear();
    let mut tail_base = 0usize;
    let mut rel_i = 0usize;
    for piece in std::iter::once(first).chain(chunks) {
        for sub in piece.as_bytes().chunks(4096) {
            tail.extend_from_slice(sub);
            if !stepper.advance(tail, tail_base, &mut rel_i, breaks_out) {
                breaks_out.truncate(base_len);
                tail.clear();
                return false;
            }
            let keep_from = stepper.last_break.unwrap_or(tail_base + rel_i);
            let drop_n = keep_from.saturating_sub(tail_base);
            if drop_n >= 4096 {
                tail.drain(..drop_n);
                tail_base += drop_n;
                rel_i -= drop_n;
            }
        }
    }
    tail.clear();
    true
}

enum DwriteStep {
    Advanced(usize),
    GrowWindow,
    Bail,
}

#[derive(Clone, Copy)]
struct DwriteSliceParams {
    pos: usize,
    line_len: usize,
    at_eol: bool,
    can_grow: bool,
    max_w: f32,
    hanging_indent: f32,
}

struct DwriteBufs<'a> {
    lm: &'a mut Vec<LineMetrics>,
    wide: &'a mut Vec<u16>,
    breaks: &'a mut Vec<u32>,
}

fn wrap_dwrite_slice_step(
    slice: &str,
    p: DwriteSliceParams,
    row_idx: &mut usize,
    wctx: WrapCtx<'_>,
    wrap_fmt: &TextFormat,
    bufs: DwriteBufs<'_>,
) -> DwriteStep {
    encode_sanitized_utf16([slice], bufs.wide);

    let Some(layout) = wctx
        .text
        .create_layout_from_u16(bufs.wide, wrap_fmt, p.max_w, 100_000.0)
    else {
        return DwriteStep::Bail;
    };
    let count = layout.line_metrics(bufs.lm);
    let fits_width = layout.width() <= f64::from(p.max_w);

    if count > 1 {
        if *row_idx == 0 && p.hanging_indent > 0.0 {
            let u16_len = bufs.lm[0].u16_len as usize;
            let delta =
                uax29::snap_grapheme_floor(slice, utf16_units_to_utf8_offset(slice, u16_len))
                    .max(uax29::next_grapheme_boundary(slice, 0));
            let next_pos = p.pos + delta;
            if next_pos < p.line_len && next_pos <= u32::MAX as usize {
                bufs.breaks.push(next_pos as u32);
            }
            *row_idx += 1;
            return DwriteStep::Advanced(next_pos);
        }

        let take = if p.at_eol { count } else { count - 1 };
        let mut u16_acc = 0usize;
        let mut last_pushed = p.pos;
        for m in bufs.lm.iter().take(take) {
            u16_acc += m.u16_len as usize;
            let byte_off =
                uax29::snap_grapheme_floor(slice, utf16_units_to_utf8_offset(slice, u16_acc));
            let abs = p.pos + byte_off;
            if abs > last_pushed && abs < p.line_len && abs <= u32::MAX as usize {
                bufs.breaks.push(abs as u32);
                last_pushed = abs;
                *row_idx += 1;
            }
        }
        let advance =
            uax29::snap_grapheme_floor(slice, utf16_units_to_utf8_offset(slice, u16_acc))
                .max(uax29::next_grapheme_boundary(slice, 0));
        let next_pos = p.pos + advance;
        if !p.at_eol
            && next_pos > last_pushed
            && next_pos < p.line_len
            && next_pos <= u32::MAX as usize
        {
            bufs.breaks.push(next_pos as u32);
            *row_idx += 1;
        }
        return DwriteStep::Advanced(next_pos);
    }

    if p.at_eol {
        return DwriteStep::Advanced(p.line_len);
    }
    if fits_width && p.can_grow {
        return DwriteStep::GrowWindow;
    }

    let Some(layout) = wctx
        .text
        .create_layout_from_u16(bufs.wide, &wctx.font.nowrap_fmt, 100_000.0, 1000.0)
    else {
        return DwriteStep::Bail;
    };
    let u16_idx = layout.hit_test_point_pos(p.max_w, 0.0);
    let forced = uax29::snap_grapheme_floor(slice, utf16_units_to_utf8_offset(slice, u16_idx))
        .max(uax29::next_grapheme_boundary(slice, 0));
    let next_pos = p.pos + forced;
    if next_pos < p.line_len && next_pos <= u32::MAX as usize {
        bufs.breaks.push(next_pos as u32);
    }
    *row_idx += 1;
    DwriteStep::Advanced(next_pos)
}

fn wrap_line_dwrite(
    rope: &Rope,
    line_range: Range<usize>,
    wctx: WrapCtx<'_>,
    wrap_width: f32,
    hanging_indent: f32,
    scratch: &mut WrapScratch,
) {
    let Some(wrap_fmt) = wctx.font.wrap_fmt(wctx.text) else {
        return;
    };
    let line_start = line_range.start;
    let line_len = line_range.end.saturating_sub(line_start);
    let mut pos = 0usize;
    let mut row_idx = 0usize;

    while pos < line_len {
        let max_w = if row_idx == 0 {
            wrap_width.max(1.0)
        } else {
            (wrap_width - hanging_indent).max(1.0)
        };
        let mut chunk_bytes = DWRITE_CHUNK_BYTES;
        loop {
            let raw_end = (line_start + pos + chunk_bytes).min(line_range.end);
            let slice_end_abs = rope.snap_char_ceil(raw_end).min(line_range.end);
            scratch.line_buf.clear();
            for piece in rope.chunks_in_range(line_start + pos..slice_end_abs) {
                scratch.line_buf.push_str(piece);
            }
            let at_eol = slice_end_abs == line_range.end;
            let can_grow = chunk_bytes < line_len - pos && chunk_bytes < DWRITE_MAX_WINDOW_BYTES;
            match wrap_dwrite_slice_step(
                &scratch.line_buf,
                DwriteSliceParams {
                    pos,
                    line_len,
                    at_eol,
                    can_grow,
                    max_w,
                    hanging_indent,
                },
                &mut row_idx,
                wctx,
                wrap_fmt,
                DwriteBufs {
                    lm: &mut scratch.lm_buf,
                    wide: &mut scratch.wide_buf,
                    breaks: &mut scratch.breaks_buf,
                },
            ) {
                DwriteStep::Advanced(next) => {
                    pos = next;
                    break;
                }
                DwriteStep::GrowWindow => {
                    chunk_bytes = chunk_bytes.saturating_mul(2).min(DWRITE_MAX_WINDOW_BYTES);
                }
                DwriteStep::Bail => {
                    scratch.line_buf.clear();
                    return;
                }
            }
        }
    }
    scratch.line_buf.clear();
}

fn wrap_single_chunk_line(
    rope: &Rope,
    line_range: Range<usize>,
    line: &[u8],
    wctx: WrapCtx<'_>,
    wrap_width: f32,
    scratch: &mut WrapScratch,
) -> u16 {
    let space_w = wctx.font.space_width_dip;
    let mono = wctx.font.is_mono_ascii;
    if line.is_empty()
        || (mono
            && (line.len() as f32) * space_w <= wrap_width
            && line.iter().all(|&b| (0x20..=0x7E).contains(&b)))
    {
        return 0;
    }
    let mut col = 0usize;
    let ic = scan_indent_bytes(line, &mut col, space_w, wrap_width * 0.5)
        .unwrap_or_else(|| col.min(u16::MAX as usize) as u16);
    let (hi, mut ri) = ((ic as f32) * space_w, 0usize);
    let base_len = scratch.breaks_buf.len();
    if !mono
        || !AsciiWrapStepper::new(line.len(), space_w, wrap_width, hi).advance(
            line,
            0,
            &mut ri,
            &mut scratch.breaks_buf,
        )
    {
        scratch.breaks_buf.truncate(base_len);
        wrap_line_dwrite(rope, line_range, wctx, wrap_width, hi, scratch);
    }
    ic
}

fn wrap_single_line(
    rope: &Rope,
    line_range: Range<usize>,
    wctx: WrapCtx<'_>,
    wrap_width: f32,
    scratch: &mut WrapScratch,
) -> u16 {
    let line_len = line_range.end.saturating_sub(line_range.start);
    if line_len == 0 {
        return 0;
    }
    if let Some(first) = rope.chunks_in_range(line_range.clone()).next()
        && first.len() == line_len
    {
        return wrap_single_chunk_line(
            rope,
            line_range,
            first.as_bytes(),
            wctx,
            wrap_width,
            scratch,
        );
    }
    let indent_cols = compute_hanging_indent_cols(
        rope,
        line_range.clone(),
        wctx.font.space_width_dip,
        wrap_width,
    );
    let hanging_indent = (indent_cols as f32) * wctx.font.space_width_dip;
    if wctx.font.is_mono_ascii
        && step_ascii_wrap(
            rope,
            line_range.clone(),
            wctx.font.space_width_dip,
            wrap_width,
            hanging_indent,
            &mut scratch.tail,
            &mut scratch.breaks_buf,
        )
    {
        return indent_cols;
    }
    wrap_line_dwrite(rope, line_range, wctx, wrap_width, hanging_indent, scratch);
    indent_cols
}

fn push_run_merged(out: &mut Vec<WrapRun>, run: WrapRun) {
    if run.line_count() == 0 {
        return;
    }
    match (out.last_mut(), run) {
        (Some(WrapRun::Plain(a)), WrapRun::Plain(b)) => *a += b,
        (Some(WrapRun::Estimated(a)), WrapRun::Estimated(b)) => *a += b,
        (Some(WrapRun::Wrapped(a)), WrapRun::Wrapped(b)) => {
            if !a.try_append(&b) {
                out.push(WrapRun::Wrapped(b));
            }
        }
        (_, r) => out.push(r),
    }
}

fn wrap_range_into_runs(
    rope: &Rope,
    win: WrapWindow,
    wctx: WrapCtx<'_>,
    wrap_width: f32,
    scratch: &mut WrapScratch,
) -> (Vec<WrapRun>, usize, usize) {
    let total_lines = rope.len_lines().max(1);
    let count = win.max_lines.min(total_lines.saturating_sub(win.start_line));
    if count == 0 {
        return (Vec::new(), 0, 0);
    }

    let mut out: Vec<WrapRun> = Vec::new();
    let (mut pending_plain, mut pending_chunk) = (0u32, None::<WrappedChunk>);
    let (mut lines_done, mut bytes_used) = (0usize, 0usize);

    let flush_pending = |out: &mut Vec<WrapRun>, plain: &mut u32, chunk: &mut Option<WrappedChunk>| {
        if let Some(c) = chunk.take() { push_run_merged(out, WrapRun::Wrapped(Box::new(c))); }
        if *plain > 0 { push_run_merged(out, WrapRun::Plain(*plain)); *plain = 0; }
    };

    let mut commit = |indent_cols: u16, line_bytes: usize, breaks: &[u32]| -> bool {
        lines_done += 1;
        bytes_used = bytes_used.saturating_add(line_bytes + 1);
        if breaks.is_empty() {
            if let Some(c) = pending_chunk.as_mut() {
                if (c.line_count as usize) < CHUNK_LINES { c.line_count += 1; }
                else { flush_pending(&mut out, &mut pending_plain, &mut pending_chunk); pending_plain = 1; }
            } else {
                pending_plain += 1;
            }
        } else if breaks.len() >= HUGE_LINE_BREAKS {
            flush_pending(&mut out, &mut pending_plain, &mut pending_chunk);
            out.push(WrapRun::HugeLine { indent_cols, breaks: PageBox::from_slice(breaks) });
        } else {
            if pending_chunk.as_ref().is_some_and(|c| {
                c.line_count as usize + 1 > CHUNK_LINES || c.breaks.len() + breaks.len() > MAX_CHUNK_BREAKS
            }) {
                flush_pending(&mut out, &mut pending_plain, &mut pending_chunk);
            }
            if pending_chunk.is_none() && pending_plain > 0 {
                push_run_merged(&mut out, WrapRun::Plain(pending_plain));
                pending_plain = 0;
            }
            let c = pending_chunk.get_or_insert_with(|| WrappedChunk {
                line_count: 0, entries: Vec::new(), breaks: Vec::new(),
            });
            c.breaks.extend_from_slice(breaks);
            c.entries.push(WrappedEntry { line: c.line_count, indent_cols, breaks_end: c.breaks.len() as u32 });
            c.line_count += 1;
        }
        lines_done >= count || bytes_used >= win.byte_budget
    };

    let (start_byte, rope_len) = (rope.line_to_byte(win.start_line), rope.len_bytes());
    let (mut line_start, mut cur_byte, mut spans_chunks, mut stopped) = (start_byte, start_byte, false, false);

    'chunks: for chunk in rope.chunks_in_range(start_byte..rope_len) {
        let (bytes, mut pos) = (chunk.as_bytes(), 0usize);
        while pos < bytes.len() {
            let Some(rel_nl) = bytes[pos..].iter().position(|&b| b == b'\n') else {
                spans_chunks = true;
                break;
            };
            let line_end = cur_byte + pos + rel_nl;
            scratch.breaks_buf.clear();
            let ic = if spans_chunks {
                wrap_single_line(rope, line_start..line_end, wctx, wrap_width, scratch)
            } else {
                wrap_single_chunk_line(
                    rope,
                    line_start..line_end,
                    &bytes[pos..pos + rel_nl],
                    wctx,
                    wrap_width,
                    scratch,
                )
            };
            if commit(ic, line_end - line_start, &scratch.breaks_buf) { stopped = true; break 'chunks; }
            pos += rel_nl + 1;
            line_start = line_end + 1;
            spans_chunks = false;
        }
        cur_byte += bytes.len();
    }
    if !stopped {
        scratch.breaks_buf.clear();
        let ic = wrap_single_line(rope, line_start..rope_len, wctx, wrap_width, scratch);
        commit(ic, rope_len - line_start, &scratch.breaks_buf);
    }
    drop(commit);
    flush_pending(&mut out, &mut pending_plain, &mut pending_chunk);
    (out, lines_done, bytes_used)
}

struct WrapRuns(Vec<WrapRun>);

impl WrapRuns {
    fn from_single(run: WrapRun) -> Self {
        Self(vec![run])
    }

    fn is_heavy(&self) -> bool {
        self.0.len() >= 256
            || self
                .0
                .iter()
                .map(|r| r.total_rows().saturating_sub(r.line_count()))
                .sum::<usize>()
                >= 65_536
    }
}

impl Deref for WrapRuns {
    type Target = Vec<WrapRun>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for WrapRuns {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for WrapRuns {
    fn drop(&mut self) {
        if !self.0.is_empty() && should_offload_drop() && self.is_heavy() {
            offload_drop(std::mem::take(&mut self.0));
        }
    }
}

pub(super) struct WrapIndex {
    runs: WrapRuns,
    blocks: Vec<BlockSum>,
    total_lines: usize,
    total_rows: usize,
    estimated_lines: usize,
    pub wrap_width: f32,
    space_width_dip: f32,
    pub zoom_pct: u32,
    scratch: WrapScratch,
}

impl Default for WrapIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl WrapIndex {
    pub(super) fn new() -> Self {
        Self {
            runs: WrapRuns::from_single(WrapRun::Estimated(1)),
            blocks: vec![BlockSum {
                lines: 1,
                estimated: 1,
                rows: 1,
            }],
            total_lines: 1,
            total_rows: 1,
            estimated_lines: 1,
            wrap_width: 800.0,
            space_width_dip: 8.0,
            zoom_pct: 100,
            scratch: WrapScratch::new(),
        }
    }

    pub(super) fn total_rows(&self) -> usize {
        self.total_rows.max(1)
    }

    pub(super) fn has_estimated(&self) -> bool {
        self.estimated_lines > 0
    }

    pub(super) fn clear(&mut self) {
        self.runs = WrapRuns::from_single(WrapRun::Estimated(1));
        self.rebuild_blocks_from(0);
    }

    fn rebuild_blocks_from(&mut self, start_block: usize) {
        let num_blocks = self.runs.len().div_ceil(BLOCK_RUNS);
        self.blocks.truncate(start_block.min(num_blocks));
        if self.blocks.len() < num_blocks {
            self.blocks.resize(num_blocks, BlockSum::default());
        }
        for b in start_block..num_blocks {
            let lo = b * BLOCK_RUNS;
            let hi = (lo + BLOCK_RUNS).min(self.runs.len());
            let mut sum = BlockSum::default();
            for r in &self.runs[lo..hi] {
                sum.lines += r.line_count() as u32;
                if let WrapRun::Estimated(n) = r {
                    sum.estimated += *n;
                }
                sum.rows += r.total_rows() as u64;
            }
            self.blocks[b] = sum;
        }
        let mut total_lines = 0usize;
        let mut total_rows = 0usize;
        let mut estimated_lines = 0usize;
        for b in &self.blocks {
            total_lines += b.lines as usize;
            total_rows += b.rows as usize;
            estimated_lines += b.estimated as usize;
        }
        self.total_lines = total_lines;
        self.total_rows = total_rows;
        self.estimated_lines = estimated_lines;
    }

    fn find_run<const BY_VROW: bool>(&self, target: usize) -> (usize, usize, usize) {
        let cap = if BY_VROW {
            self.total_rows
        } else {
            self.total_lines
        };
        let clamped = target.min(cap.saturating_sub(1));
        let mut line_acc = 0usize;
        let mut vrow_acc = 0usize;
        let mut blk_idx = self.blocks.len().saturating_sub(1);
        for (bi, b) in self.blocks.iter().enumerate() {
            let bl = b.lines as usize;
            let br = b.rows as usize;
            let hit = if BY_VROW {
                clamped < vrow_acc + br
            } else {
                clamped < line_acc + bl
            };
            if hit {
                blk_idx = bi;
                break;
            }
            line_acc += bl;
            vrow_acc += br;
        }
        let lo = blk_idx * BLOCK_RUNS;
        let hi = (lo + BLOCK_RUNS).min(self.runs.len());
        let mut run_idx = hi.saturating_sub(1);
        for (ri, r) in self.runs[lo..hi].iter().enumerate() {
            let rl = r.line_count();
            let rr = r.total_rows();
            let hit = if BY_VROW {
                clamped < vrow_acc + rr
            } else {
                clamped < line_acc + rl
            };
            if hit {
                run_idx = lo + ri;
                break;
            }
            line_acc += rl;
            vrow_acc += rr;
        }
        (run_idx, line_acc, vrow_acc)
    }

    fn splice_runs_coalesced(&mut self, first_run: usize, last_run: usize, mut mid: Vec<WrapRun>) {
        let mut lo = first_run;
        let mut hi = last_run;
        let mut merged: Vec<WrapRun> = Vec::with_capacity(mid.len() + 2);

        let merge_prev = lo > 0
            && !mid.is_empty()
            && matches!(
                (&self.runs[lo - 1], &mid[0]),
                (WrapRun::Plain(_), WrapRun::Plain(_))
                    | (WrapRun::Estimated(_), WrapRun::Estimated(_))
                    | (WrapRun::Wrapped(_), WrapRun::Wrapped(_))
            );
        if merge_prev {
            lo -= 1;
            let prev = std::mem::replace(&mut self.runs[lo], WrapRun::Plain(0));
            merged.push(prev);
        }

        for r in mid.drain(..) {
            push_run_merged(&mut merged, r);
        }

        let merge_next = hi + 1 < self.runs.len()
            && !merged.is_empty()
            && matches!(
                (merged.last().unwrap(), &self.runs[hi + 1]),
                (WrapRun::Plain(_), WrapRun::Plain(_))
                    | (WrapRun::Estimated(_), WrapRun::Estimated(_))
                    | (WrapRun::Wrapped(_), WrapRun::Wrapped(_))
            );
        if merge_next {
            hi += 1;
            let next = std::mem::replace(&mut self.runs[hi], WrapRun::Plain(0));
            push_run_merged(&mut merged, next);
        }

        let _removed = WrapRuns(self.runs.splice(lo..=hi, merged).collect());
        self.rebuild_blocks_from(lo / BLOCK_RUNS);
    }

    fn wrap_estimated_subrange(
        &mut self,
        run_idx: usize,
        run_start_line: usize,
        win: WrapWindow,
        rope: &Rope,
        wctx: WrapCtx<'_>,
    ) -> (isize, usize, usize) {
        let run_len = self.runs[run_idx].line_count();
        let run_end = run_start_line + run_len;
        let clamped_start = win.start_line.clamp(run_start_line, run_end.saturating_sub(1));
        let max_lines = win.max_lines.min(run_end - clamped_start).max(1);
        let (wrapped, lines_done, bytes_used) = wrap_range_into_runs(
            rope,
            WrapWindow {
                start_line: clamped_start,
                max_lines,
                byte_budget: win.byte_budget,
            },
            wctx,
            self.wrap_width,
            &mut self.scratch,
        );
        self.scratch.shrink_if_oversized();
        let new_rows: usize = wrapped.iter().map(WrapRun::total_rows).sum();
        let delta_rows = new_rows as isize - lines_done as isize;

        let mut replacement = Vec::with_capacity(wrapped.len() + 2);
        let prefix = clamped_start - run_start_line;
        if prefix > 0 {
            replacement.push(WrapRun::Estimated(prefix as u32));
        }
        for r in wrapped {
            push_run_merged(&mut replacement, r);
        }
        let suffix = run_end - (clamped_start + lines_done);
        if suffix > 0 {
            push_run_merged(&mut replacement, WrapRun::Estimated(suffix as u32));
        }

        self.splice_runs_coalesced(run_idx, run_idx, replacement);
        (delta_rows, lines_done, bytes_used)
    }

    pub(super) fn reset_for_width(
        &mut self,
        rope: &Rope,
        wctx: WrapCtx<'_>,
        p: WrapResetParams,
    ) {
        let total_lines = rope.len_lines().max(1);
        self.runs = WrapRuns::from_single(WrapRun::Estimated(total_lines as u32));
        self.wrap_width = p.wrap_width;
        self.space_width_dip = wctx.font.space_width_dip;
        self.zoom_pct = wctx.font.zoom_pct;
        self.rebuild_blocks_from(0);

        // <= 2 MiB plain mono-ASCII wraps synchronously in full; non-ASCII/proportional caps at 64 KiB.
        if rope.len_bytes() <= SYNC_WRAP_MAX_BYTES {
            let byte_budget =
                if wctx.font.is_mono_ascii && rope.is_plain_ascii_range(0..rope.len_bytes()) {
                    usize::MAX
                } else {
                    SYNC_NON_ASCII_BUDGET
                };
            self.wrap_estimated_subrange(
                0,
                0,
                WrapWindow {
                    start_line: 0,
                    max_lines: total_lines,
                    byte_budget,
                },
                rope,
                wctx,
            );
        }

        if !self.has_estimated() {
            return;
        }

        let focus_line = p.focus_line.min(total_lines - 1);
        let caret_line = p.caret_line.min(total_lines - 1);

        // Unconditionally wrap focus_line and caret_line before applying viewport byte budget.
        let mut budget = SYNC_BYTE_BUDGET;
        let (f_idx, f_start, _) = self.find_run::<false>(focus_line);
        if self.runs[f_idx].is_estimated() {
            let (_, _, used) = self.wrap_estimated_subrange(
                f_idx,
                f_start,
                WrapWindow {
                    start_line: focus_line,
                    max_lines: 1,
                    byte_budget: usize::MAX,
                },
                rope,
                wctx,
            );
            budget = budget.saturating_sub(used);
        }
        let (c_idx, c_start, _) = self.find_run::<false>(caret_line);
        if self.runs[c_idx].is_estimated() {
            let (_, _, used) = self.wrap_estimated_subrange(
                c_idx,
                c_start,
                WrapWindow {
                    start_line: caret_line,
                    max_lines: 1,
                    byte_budget: usize::MAX,
                },
                rope,
                wctx,
            );
            budget = budget.saturating_sub(used);
        }

        let vis_rows =
            ((p.viewport_h / wctx.font.line_height_dip.max(1.0)).ceil().max(1.0) as usize)
                + SYNC_LOOKAHEAD_ROWS;
        let mut cursor = focus_line.saturating_add(1).min(total_lines);
        let limit_line = focus_line.saturating_add(vis_rows).min(total_lines);
        while cursor < limit_line && budget > 0 && self.has_estimated() {
            let (ri, r_start, _) = self.find_run::<false>(cursor);
            let r_end = r_start + self.runs[ri].line_count();
            if self.runs[ri].is_estimated() {
                let want = (limit_line - cursor).min(CHUNK_LINES);
                let (_, done, used) = self.wrap_estimated_subrange(
                    ri,
                    r_start,
                    WrapWindow {
                        start_line: cursor,
                        max_lines: want,
                        byte_budget: budget,
                    },
                    rope,
                    wctx,
                );
                budget = budget.saturating_sub(used);
                cursor += done.max(1);
            } else {
                cursor = r_end;
            }
        }
    }

    pub(super) fn ensure_line_wrapped(
        &mut self,
        rope: &Rope,
        line: usize,
        wctx: WrapCtx<'_>,
    ) -> isize {
        self.space_width_dip = wctx.font.space_width_dip;
        if !self.has_estimated() {
            return 0;
        }
        let target = line.min(self.total_lines.saturating_sub(1));
        let (run_idx, run_start_line, _) = self.find_run::<false>(target);
        if !self.runs[run_idx].is_estimated() {
            return 0;
        }
        let (delta, _, _) = self.wrap_estimated_subrange(
            run_idx,
            run_start_line,
            WrapWindow {
                start_line: target,
                max_lines: CHUNK_LINES,
                byte_budget: SYNC_BYTE_BUDGET,
            },
            rope,
            wctx,
        );
        delta
    }

    // Dual alignment: returns None if vrow is already wrapped, or Some(scroll_shift_rows)
    // when an Estimated chunk was wrapped (Some(0) for forward-aligned/deep jumps or Plain tails).
    pub(super) fn ensure_vrow_wrapped(
        &mut self,
        rope: &Rope,
        vrow: usize,
        backward: bool,
        wctx: WrapCtx<'_>,
    ) -> Option<isize> {
        self.space_width_dip = wctx.font.space_width_dip;
        if !self.has_estimated() {
            return None;
        }
        let clamped = vrow.min(self.total_rows().saturating_sub(1));
        let (run_idx, run_start_line, run_start_vrow) = self.find_run::<true>(clamped);
        if !self.runs[run_idx].is_estimated() {
            return None;
        }
        let run_len = self.runs[run_idx].line_count();
        let run_end = run_start_line + run_len;
        let target_line = run_start_line + clamped.saturating_sub(run_start_vrow);

        if backward && run_idx + 1 < self.runs.len() && run_end - target_line <= CHUNK_LINES {
            let mut win_start = run_end - 1;
            let mut acc_bytes = rope.line_len_bytes(win_start) + 1;
            let mut count = 1usize;
            while win_start > run_start_line && count < CHUNK_LINES && acc_bytes < SYNC_BYTE_BUDGET
            {
                let prev = win_start - 1;
                let prev_bytes = rope.line_len_bytes(prev) + 1;
                if acc_bytes + prev_bytes > SYNC_BYTE_BUDGET {
                    break;
                }
                win_start = prev;
                acc_bytes += prev_bytes;
                count += 1;
            }
            let (delta, _, _) = self.wrap_estimated_subrange(
                run_idx,
                run_start_line,
                WrapWindow {
                    start_line: win_start,
                    max_lines: run_end - win_start,
                    byte_budget: usize::MAX,
                },
                rope,
                wctx,
            );
            Some(delta)
        } else {
            self.wrap_estimated_subrange(
                run_idx,
                run_start_line,
                WrapWindow {
                    start_line: target_line,
                    max_lines: CHUNK_LINES,
                    byte_budget: SYNC_BYTE_BUDGET,
                },
                rope,
                wctx,
            );
            Some(0)
        }
    }

    pub(super) fn update_for_edit(
        &mut self,
        rope: &Rope,
        wctx: WrapCtx<'_>,
        edit_start_line: usize,
        edit_end_line: usize,
        old_total_lines: usize,
    ) {
        let new_total_lines = rope.len_lines().max(1);
        let old_total_lines = old_total_lines.max(1);
        let edit_start_line = edit_start_line.min(new_total_lines - 1);
        let edit_end_line = edit_end_line.max(edit_start_line).min(new_total_lines - 1);
        let line_delta = new_total_lines as isize - old_total_lines as isize;
        self.space_width_dip = wctx.font.space_width_dip;

        let untouched_suffix = new_total_lines.saturating_sub(edit_end_line + 1);
        if self.total_lines != old_total_lines
            || self.runs.is_empty()
            || untouched_suffix >= old_total_lines.saturating_sub(edit_start_line)
        {
            self.reset_for_width(
                rope,
                wctx,
                WrapResetParams {
                    wrap_width: self.wrap_width,
                    focus_line: edit_start_line,
                    viewport_h: 0.0,
                    caret_line: edit_start_line,
                },
            );
            return;
        }
        let old_end_excl = old_total_lines - untouched_suffix;
        let old_count = old_end_excl - edit_start_line;
        let new_count = edit_end_line + 1 - edit_start_line;

        // O(1) Plain -> Plain or in-place Wrapped fast path for small local edits.
        if old_count <= 2 && new_count <= 2 {
            let (run_idx, run_start_line, _) = self.find_run::<false>(edit_start_line);
            if matches!(self.runs[run_idx], WrapRun::Plain(_))
                && old_end_excl <= run_start_line + self.runs[run_idx].line_count()
            {
                self.scratch.breaks_buf.clear();
                for line in edit_start_line..edit_start_line + new_count {
                    let (s, e) = rope.line_range(line);
                    wrap_single_line(rope, s..e, wctx, self.wrap_width, &mut self.scratch);
                    if !self.scratch.breaks_buf.is_empty() {
                        break;
                    }
                }
                if self.scratch.breaks_buf.is_empty() {
                    if let WrapRun::Plain(n) = &mut self.runs[run_idx] {
                        *n = (*n as isize + line_delta) as u32;
                    }
                    self.total_lines = new_total_lines;
                    self.total_rows = (self.total_rows as isize + line_delta) as usize;
                    let blk = &mut self.blocks[run_idx / BLOCK_RUNS];
                    blk.lines = (blk.lines as isize + line_delta) as u32;
                    blk.rows = (blk.rows as isize + line_delta) as u64;
                    self.scratch.shrink_if_oversized();
                    return;
                }
            } else if old_count == 1 && new_count == 1 && matches!(self.runs[run_idx], WrapRun::Wrapped(_)) {
                let (local, (s, e)) = ((edit_start_line - run_start_line) as u16, rope.line_range(edit_start_line));
                self.scratch.breaks_buf.clear();
                let ic = wrap_single_line(rope, s..e, wctx, self.wrap_width, &mut self.scratch);
                let new_b = self.scratch.breaks_buf.len();
                if new_b < HUGE_LINE_BREAKS && let WrapRun::Wrapped(ref mut c) = self.runs[run_idx] {
                    let slot = c.entries.binary_search_by_key(&local, |en| en.line);
                    let (k, bs, be) = match slot {
                        Ok(k) => (k, prior_extra(&c.entries, k), c.entries[k].breaks_end as usize),
                        Err(k) => { let b = prior_extra(&c.entries, k); (k, b, b) }
                    };
                    let delta_b = new_b as isize - (be - bs) as isize;
                    if (c.breaks.len() as isize + delta_b) as usize <= MAX_CHUNK_BREAKS {
                        if delta_b == 0 && new_b > 0 {
                            c.breaks[bs..be].copy_from_slice(&self.scratch.breaks_buf);
                            c.entries[k].indent_cols = ic;
                        } else if delta_b != 0 {
                            c.breaks.splice(bs..be, self.scratch.breaks_buf.iter().copied());
                            let en = WrappedEntry { line: local, indent_cols: ic, breaks_end: (bs + new_b) as u32 };
                            let from = match (slot.is_ok(), new_b == 0) {
                                (true, true) => { c.entries.remove(k); k }
                                (true, false) => { c.entries[k] = en; k + 1 }
                                (false, false) => { c.entries.insert(k, en); k + 1 }
                                (false, true) => k,
                            };
                            for e in &mut c.entries[from..] { e.breaks_end = (e.breaks_end as isize + delta_b) as u32; }
                        }
                        if c.entries.is_empty() {
                            let lc = u32::from(c.line_count);
                            self.splice_runs_coalesced(run_idx, run_idx, vec![WrapRun::Plain(lc)]);
                        } else if delta_b != 0 {
                            self.total_rows = (self.total_rows as isize + delta_b) as usize;
                            self.blocks[run_idx / BLOCK_RUNS].rows =
                                (self.blocks[run_idx / BLOCK_RUNS].rows as isize + delta_b) as u64;
                        }
                        self.scratch.shrink_if_oversized();
                        return;
                    }
                }
            }
        }

        // General splice over [first_run..=last_run], preserving untouched prefixes/suffixes & HugeLine runs.
        let (first_run, first_run_start, _) = self.find_run::<false>(edit_start_line);
        let old_last_line = old_end_excl
            .saturating_sub(1)
            .max(edit_start_line)
            .min(old_total_lines - 1);
        let (last_run, last_run_start, _) = self.find_run::<false>(old_last_line);
        let last_run_len = self.runs[last_run].line_count();
        let last_run_end = last_run_start + last_run_len;

        let prefix = self.runs[first_run].slice_lines(0, edit_start_line - first_run_start);
        let suffix = self.runs[last_run].slice_lines(
            last_run_len - (last_run_end - old_end_excl),
            last_run_len,
        );

        let sync_limit = new_count.min(EDIT_SYNC_MAX_LINES);
        let (wrapped_mid, lines_done, _) = wrap_range_into_runs(
            rope,
            WrapWindow {
                start_line: edit_start_line,
                max_lines: sync_limit,
                byte_budget: EDIT_SYNC_BYTE_BUDGET,
            },
            wctx,
            self.wrap_width,
            &mut self.scratch,
        );
        self.scratch.shrink_if_oversized();

        let mut replacement = Vec::with_capacity(wrapped_mid.len() + 3);
        if let Some(p) = prefix {
            push_run_merged(&mut replacement, p);
        }
        for r in wrapped_mid {
            push_run_merged(&mut replacement, r);
        }
        if lines_done < new_count {
            push_run_merged(
                &mut replacement,
                WrapRun::Estimated((new_count - lines_done) as u32),
            );
        }
        if let Some(s) = suffix {
            push_run_merged(&mut replacement, s);
        }

        self.splice_runs_coalesced(first_run, last_run, replacement);
    }

    pub(super) fn line_to_vrow(&self, line: usize) -> usize {
        let clamped = line.min(self.total_lines.saturating_sub(1));
        let (run_idx, run_start_line, run_start_vrow) = self.find_run::<false>(clamped);
        let run = &self.runs[run_idx];
        let local = (clamped - run_start_line).min(run.line_count().saturating_sub(1));
        run_start_vrow + run.local_line_to_vrow(local)
    }

    pub(super) fn byte_to_vrow(&self, rope: &Rope, byte_idx: usize, end_affinity: bool) -> usize {
        let line = rope.byte_to_line(byte_idx);
        let (run_idx, run_start_line, run_start_vrow) = self.find_run::<false>(line);
        let line_start = rope.line_to_byte(line);
        let rel = byte_idx.saturating_sub(line_start);
        let run = &self.runs[run_idx];
        let local = (line - run_start_line).min(run.line_count().saturating_sub(1));
        let base = run_start_vrow + run.local_line_to_vrow(local);
        let (_, breaks) = run.line_info(local, self.space_width_dip);
        base + subrow_for_rel_byte(breaks, rel, end_affinity)
    }

    pub(super) fn byte_to_vrow_ensured(
        &mut self,
        rope: &Rope,
        byte_idx: usize,
        end_affinity: bool,
        wctx: WrapCtx<'_>,
    ) -> usize {
        let line = rope.byte_to_line(byte_idx);
        self.ensure_line_wrapped(rope, line, wctx);
        self.byte_to_vrow(rope, byte_idx, end_affinity)
    }

    fn vrow_info_in_run(
        &self,
        rope: &Rope,
        run_idx: usize,
        run_start_line: usize,
        run_start_vrow: usize,
        vrow: usize,
    ) -> VisualRow {
        let run = &self.runs[run_idx];
        let vrow_in_run = vrow.saturating_sub(run_start_vrow);
        let (local_line, subrow, hanging, breaks) = match run {
            WrapRun::Estimated(n) | WrapRun::Plain(n) => (
                vrow_in_run.min((*n as usize).saturating_sub(1)),
                0,
                0.0,
                &[][..],
            ),
            WrapRun::Wrapped(c) => {
                let (local, sub, entry_idx) = c.vrow_to_local_line(vrow_in_run);
                let (h, b) = match entry_idx {
                    Some(k) => {
                        let start = prior_extra(&c.entries, k);
                        let end = c.entries[k].breaks_end as usize;
                        (
                            (c.entries[k].indent_cols as f32) * self.space_width_dip,
                            &c.breaks[start..end],
                        )
                    }
                    None => (0.0, &[][..]),
                };
                (local, sub, h, b)
            }
            WrapRun::HugeLine {
                indent_cols,
                breaks,
            } => (
                0,
                vrow_in_run.min(breaks.as_slice().len()),
                (*indent_cols as f32) * self.space_width_dip,
                breaks.as_slice(),
            ),
        };
        let logical_line = run_start_line + local_line;
        let (line_start, line_end) = rope.line_range(logical_line);
        let rel_start = if subrow == 0 {
            0
        } else {
            breaks.get(subrow - 1).copied().unwrap_or(0) as usize
        };
        let rel_end = breaks
            .get(subrow)
            .copied()
            .map(|b| b as usize)
            .unwrap_or(line_end - line_start);
        let byte_start = (line_start + rel_start).min(line_end);
        let byte_end = (line_start + rel_end).min(line_end);
        VisualRow {
            logical_line,
            subrow,
            line_byte_start: line_start,
            byte_start,
            byte_end,
            line_content_end: line_end,
            hanging_indent: if subrow == 0 { 0.0 } else { hanging },
        }
    }

    pub(super) fn vrow_info(&self, rope: &Rope, vrow: usize) -> VisualRow {
        let clamped = vrow.min(self.total_rows().saturating_sub(1));
        let (run_idx, run_start_line, run_start_vrow) = self.find_run::<true>(clamped);
        self.vrow_info_in_run(rope, run_idx, run_start_line, run_start_vrow, clamped)
    }

    pub(super) fn capture_anchor(
        &self,
        scroll_y: f64,
        line_h: f32,
        rope: &Rope,
        word_wrap: bool,
    ) -> ReflowAnchor {
        let lh = f64::from(line_h);
        let exact = (scroll_y / lh).max(0.0);
        let vrow = exact.floor() as usize;
        let row_frac = exact - exact.floor();
        if word_wrap {
            let info = self.vrow_info(rope, vrow);
            ReflowAnchor {
                line: info.logical_line,
                byte_in_line: info.byte_start.saturating_sub(info.line_byte_start),
                row_frac,
            }
        } else {
            let line = vrow.min(rope.len_lines().saturating_sub(1));
            ReflowAnchor {
                line,
                byte_in_line: 0,
                row_frac,
            }
        }
    }

    pub(super) fn restore_scroll_y(
        &self,
        anchor: ReflowAnchor,
        new_line_h: f32,
        rope: &Rope,
        word_wrap: bool,
    ) -> f64 {
        let lh = f64::from(new_line_h);
        let line = anchor.line.min(rope.len_lines().saturating_sub(1));
        if word_wrap {
            let (line_start, line_end) = rope.line_range(line);
            let abs = (line_start + anchor.byte_in_line).min(line_end);
            let vrow = self.byte_to_vrow(rope, abs, false);
            (vrow as f64 + anchor.row_frac) * lh
        } else {
            (line as f64 + anchor.row_frac) * lh
        }
    }
}

fn subrow_for_rel_byte(breaks: &[u32], rel: usize, end_affinity: bool) -> usize {
    if breaks.is_empty() {
        return 0;
    }
    let rel32 = rel.min(u32::MAX as usize) as u32;
    if end_affinity {
        breaks.partition_point(|&b| b < rel32)
    } else {
        breaks.partition_point(|&b| b <= rel32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_dwrite() -> (TextEngine, EditorFont) {
        let engine = TextEngine::new().unwrap();
        let font = EditorFont::new(&engine, 100).unwrap();
        (engine, font)
    }

    fn assert_wrap_invariants(idx: &WrapIndex, rope: &Rope) {
        assert_eq!(idx.total_lines, rope.len_lines().max(1));
        let mut sum_lines = 0usize;
        let mut sum_rows = 0usize;
        let mut sum_est = 0usize;
        for (i, r) in idx.runs.iter().enumerate() {
            assert!(r.line_count() >= 1, "zero-line run at {i}");
            if i > 0 {
                assert!(
                    !matches!(
                        (&idx.runs[i - 1], r),
                        (WrapRun::Plain(_), WrapRun::Plain(_))
                            | (WrapRun::Estimated(_), WrapRun::Estimated(_))
                    ),
                    "adjacent unmerged RLE runs at {i}"
                );
            }
            match r {
                WrapRun::Estimated(n) => sum_est += *n as usize,
                WrapRun::Wrapped(c) => {
                    assert!(!c.entries.is_empty(), "empty entries in Wrapped at {i}");
                    assert!(c.line_count as usize <= CHUNK_LINES * 2);
                    assert!(
                        c.breaks.len() <= MAX_CHUNK_BREAKS,
                        "chunk break cap exceeded: {}",
                        c.breaks.len()
                    );
                    let mut prev_line = None;
                    let mut prev_end = 0u32;
                    for e in &c.entries {
                        assert!(e.line < c.line_count);
                        if let Some(pl) = prev_line {
                            assert!(e.line > pl);
                        }
                        assert!(e.breaks_end > prev_end);
                        prev_line = Some(e.line);
                        prev_end = e.breaks_end;
                    }
                    assert_eq!(prev_end as usize, c.breaks.len());
                }
                WrapRun::HugeLine { breaks, .. } => {
                    assert!(breaks.as_slice().len() >= HUGE_LINE_BREAKS);
                }
                WrapRun::Plain(_) => {}
            }
            sum_lines += r.line_count();
            sum_rows += r.total_rows();
        }
        assert_eq!(sum_lines, idx.total_lines);
        assert_eq!(sum_rows, idx.total_rows);
        assert_eq!(sum_est, idx.estimated_lines);
    }

    fn wrap_all_v2(idx: &mut WrapIndex, rope: &Rope, wctx: WrapCtx<'_>) {
        let mut line = 0usize;
        while idx.has_estimated() && line < rope.len_lines() {
            idx.ensure_line_wrapped(rope, line, wctx);
            line += 1;
        }
        assert!(!idx.has_estimated());
    }

    #[test]
    fn hanging_indent_and_leaf_seam_ascii_wrap() {
        let sw = 10.0;
        let line = "    foo superlongword";
        let r = Rope::from_str(line);
        let hi_cols = compute_hanging_indent_cols(&r, 0..r.len_bytes(), sw, 100.0);
        assert_eq!(hi_cols as f32 * sw, 40.0);
        let mut breaks = Vec::new();
        let mut tail = Vec::new();
        assert!(step_ascii_wrap(&r, 0..r.len_bytes(), sw, 100.0, 40.0, &mut tail, &mut breaks));
        assert_eq!(breaks, vec![8, 14, 20]);

        // Space/hyphen right at an 8 KiB leaf boundary must record last_break and match contiguous slice.
        let mut s = "a".repeat(8191);
        s.push(' ');
        s.push_str(&"b".repeat(50));
        s.push('-');
        s.push_str(&"c".repeat(200));
        let mut b = crate::text::rope::RopeBuilder::new();
        b.append(&s);
        let multi = b.finish();
        let mut multi_breaks = Vec::new();
        assert!(step_ascii_wrap(
            &multi,
            0..multi.len_bytes(),
            8.0,
            240.0,
            0.0,
            &mut tail,
            &mut multi_breaks
        ));
        let mut ref_breaks = Vec::new();
        let mut ri = 0usize;
        assert!(AsciiWrapStepper::new(s.len(), 8.0, 240.0, 0.0).advance(
            s.as_bytes(),
            0,
            &mut ri,
            &mut ref_breaks
        ));
        assert_eq!(multi_breaks, ref_breaks);
        let (factory, font) = make_dwrite();
        let wctx = WrapCtx {
            text: &factory,
            font: &font,
        };
        let mut idx = WrapIndex::new();
        idx.reset_for_width(
            &multi,
            wctx,
            WrapResetParams {
                wrap_width: 240.0,
                focus_line: 0,
                viewport_h: 400.0,
                caret_line: 0,
            },
        );
        wrap_all_v2(&mut idx, &multi, wctx);
        assert_wrap_invariants(&idx, &multi);
    }

    #[test]
    fn dual_alignment_upward_and_deep_jump_across_estimated() {
        let (factory, font) = make_dwrite();
        let wctx = WrapCtx {
            text: &factory,
            font: &font,
        };
        // Build a 3,000-line doc > 2 MiB so distant lines start Estimated.
        let long_line = format!("{}\n", "word ".repeat(200)); // ~1,001 bytes/line -> ~3 MiB
        let mut text = String::with_capacity(3000 * long_line.len());
        for _ in 0..3000 {
            text.push_str(&long_line);
        }
        let rope = Rope::from_str(&text);
        assert!(rope.len_bytes() > SYNC_WRAP_MAX_BYTES);

        let mut idx = WrapIndex::new();
        // Focus near line 2000 so lines 0..2000 start Estimated and lines 2000.. are Wrapped.
        idx.reset_for_width(
            &rope,
            wctx,
            WrapResetParams {
                wrap_width: 200.0,
                focus_line: 2000,
                viewport_h: 400.0,
                caret_line: 2000,
            },
        );
        assert_wrap_invariants(&idx, &rope);
        assert!(idx.has_estimated());

        let lh = f64::from(font.line_height_dip);
        let vrow_2000_before = idx.line_to_vrow(2000);
        let mut scroll_y = (vrow_2000_before as f64) * lh;

        // Smooth upward scroll by 2 visual rows into the tail of Estimated(0..2000).
        scroll_y -= 2.0 * lh;
        let top_vrow = (scroll_y / lh).floor() as usize;
        let shift = idx
            .ensure_vrow_wrapped(&rope, top_vrow, true, wctx)
            .expect("must wrap Estimated tail");
        assert!(shift > 0, "tail wrap must report positive scroll shift");
        scroll_y += (shift as f64) * lh;
        assert_wrap_invariants(&idx, &rope);

        // Line 2000 must now sit at vrow_2000_before + shift, so scroll_y is STILL exactly 2 rows above line 2000!
        let vrow_2000_after = idx.line_to_vrow(2000);
        assert_eq!(vrow_2000_after, vrow_2000_before + shift as usize);
        let new_top_vrow = (scroll_y / lh).round() as usize;
        assert_eq!(new_top_vrow + 2, vrow_2000_after);
        let info = idx.vrow_info(&rope, new_top_vrow);
        assert_eq!(info.logical_line, 1999);
        assert!(info.subrow > 0, "must land on bottom subrows of line 1999, not teleport to subrow 0");

        // Deep upward jump to line 10 (> 512 lines above wrapped boundary) must forward-align with Some(0).
        let deep_shift = idx.ensure_vrow_wrapped(&rope, 10, true, wctx);
        assert_eq!(deep_shift, Some(0));
        assert_eq!(idx.ensure_vrow_wrapped(&rope, 10, true, wctx), None);
        assert_eq!(idx.line_to_vrow(10), 10);
        assert_wrap_invariants(&idx, &rope);
    }

    #[test]
    fn plain_tail_returns_some_zero_and_zero_old_count_near_huge_line() {
        let (factory, font) = make_dwrite();
        let wctx = WrapCtx {
            text: &factory,
            font: &font,
        };
        // > 2 MiB doc where a > 256 KiB plain tail wraps with delta_rows == 0 while target is above it.
        let mut text = String::with_capacity(2_900_000);
        let short_line = format!("{}\n", "p".repeat(10));
        let wide_wrapped = format!("{}\n", "w".repeat(3000)); // > 20_000 DIP at 8 DIP/char
        let wide_plain = format!("{}\n", "p".repeat(2000)); // 16_000 DIP <= 20_000 DIP -> Plain!
        for _ in 0..800 {
            text.push_str(&wide_wrapped); // 2.4 MiB
        }
        for _ in 0..200 {
            text.push_str(&wide_plain); // 400 KiB of Plain lines (> 256 KiB budget!)
        }
        text.push_str(&short_line); // line 1000 focus
        let rope = Rope::from_str(&text);
        assert!(rope.len_bytes() > SYNC_WRAP_MAX_BYTES);

        let mut idx = WrapIndex::new();
        idx.reset_for_width(
            &rope,
            wctx,
            WrapResetParams {
                wrap_width: 20_000.0,
                focus_line: 1000,
                viewport_h: 400.0,
                caret_line: 1000,
            },
        );
        assert_wrap_invariants(&idx, &rope);
        // Target line 799 (wrapped!) is 201 lines above line 1000 (<= CHUNK_LINES = 512),
        // separated by 400 KiB of Plain lines (lines 800..1000).
        // First backward call wraps ~128 lines of the Plain tail (256 KiB budget) -> delta == 0 -> Some(0)!
        let first = idx.ensure_vrow_wrapped(&rope, 799, true, wctx);
        assert_eq!(first, Some(0), "Plain tail wrap must return Some(0), not None");
        // Looping until None reaches and wraps line 799!
        let mut iters = 1;
        let mut saw_positive = false;
        while let Some(shift) = idx.ensure_vrow_wrapped(&rope, 799, true, wctx) {
            if shift > 0 {
                saw_positive = true;
            }
            iters += 1;
            assert!(iters < 16);
        }
        assert!(saw_positive, "must eventually reach and wrap wrapped line 799");
        assert_wrap_invariants(&idx, &rope);

        // old_count == 0 near a HugeLine falls back cleanly without dropping the HugeLine.
        let mut huge_doc = String::with_capacity(500_000);
        huge_doc.push_str("a\n");
        huge_doc.push_str(&"x".repeat(400_000));
        huge_doc.push_str("\nb\n");
        let r0 = Rope::from_str(&huge_doc);
        let mut idx2 = WrapIndex::new();
        idx2.reset_for_width(
            &r0,
            wctx,
            WrapResetParams {
                wrap_width: 40.0,
                focus_line: 1,
                viewport_h: 400.0,
                caret_line: 1,
            },
        );
        assert!(idx2.runs.iter().any(|r| matches!(r, WrapRun::HugeLine { .. })));
        let mut r1 = r0.clone();
        r1.replace_bytes(0..0, "z\n");
        // Caller passes edit_start_line=1, edit_end_line=0 (or stale range where untouched_suffix == old_total_lines - edit_start_line -> old_count == 0)
        idx2.update_for_edit(&r1, wctx, 2, 1, r0.len_lines());
        assert_wrap_invariants(&idx2, &r1);
        assert!(idx2.total_rows() > 40_000);
    }

    #[test]
    fn huge_line_isolation_focus_line_over_256kib_and_70k_rows() {
        let (factory, font) = make_dwrite();
        let wctx = WrapCtx {
            text: &factory,
            font: &font,
        };
        // Line 1 is ~400 KiB (> 256 KiB budget, > 70,000 rows at narrow width -> HugeLine + PageBox).
        let huge = "a".repeat(400 * 1024);
        let mut text = String::with_capacity(2_500_000);
        text.push_str("line0\n");
        text.push_str(&huge);
        text.push('\n');
        for _ in 0..2500 {
            text.push_str(&format!("{}\n", "z".repeat(850)));
        }
        let rope = Rope::from_str(&text);
        assert!(rope.len_bytes() > SYNC_WRAP_MAX_BYTES);

        let mut idx = WrapIndex::new();
        idx.reset_for_width(
            &rope,
            wctx,
            WrapResetParams {
                wrap_width: 40.0,
                focus_line: 1,
                viewport_h: 400.0,
                caret_line: 2000,
            },
        );
        assert_wrap_invariants(&idx, &rope);
        // focus_line (1) and caret_line (2000) must both be wrapped despite focus_line > 256 KiB.
        assert!(idx.total_rows() > 70_000, "expected > 70k rows for HugeLine, got {}", idx.total_rows());
        assert!(matches!(idx.runs[1], WrapRun::HugeLine { .. }));
        assert!(idx.runs.is_heavy());
        let v_caret = idx.byte_to_vrow(&rope, rope.line_to_byte(2000) + 100, false);
        assert!(v_caret > idx.line_to_vrow(2000), "caret_line 2000 must be wrapped");

        // Editing line 0 (neighbor of HugeLine) must keep HugeLine isolated without re-wrapping it.
        let mut edited = rope.clone();
        edited.replace_bytes(0..5, "hello\nworld");
        idx.update_for_edit(&edited, wctx, 0, 1, rope.len_lines());
        assert_wrap_invariants(&idx, &edited);
        assert!(idx.runs.iter().any(|r| matches!(r, WrapRun::HugeLine { .. })));
    }

    #[test]
    fn wrapped_in_place_four_way_transitions_and_plain_coalesce() {
        let (factory, font) = make_dwrite();
        let wctx = WrapCtx {
            text: &factory,
            font: &font,
        };
        let long = "word ".repeat(30);
        // Plain prefix + Wrapped chunk containing [wrapped, unwrapped, wrapped] + Plain suffix.
        let mut text = String::new();
        for _ in 0..600 {
            text.push_str("short\n");
        }
        text.push_str(&format!("{long}\nshort_mid\n{long}\n"));
        for _ in 0..600 {
            text.push_str("tail\n");
        }
        let mut rope = Rope::from_str(&text);
        let mut idx = WrapIndex::new();
        idx.reset_for_width(
            &rope,
            wctx,
            WrapResetParams {
                wrap_width: 160.0,
                focus_line: 0,
                viewport_h: 600.0,
                caret_line: 0,
            },
        );
        assert_wrap_invariants(&idx, &rope);

        // 1. wrapped -> wrapped (grow & shrink breaks)
        let l0 = 600usize;
        let (s, e) = rope.line_range(l0);
        let old = rope.len_lines();
        rope.replace_bytes(e..e, " extra extra extra extra extra");
        idx.update_for_edit(&rope, wctx, l0, l0, old);
        assert_wrap_invariants(&idx, &rope);

        // 2. unwrapped -> unwrapped inside Wrapped chunk
        let l1 = 601usize;
        let (s1, e1) = rope.line_range(l1);
        rope.replace_bytes(s1..e1, "still_short");
        idx.update_for_edit(&rope, wctx, l1, l1, old);
        assert_wrap_invariants(&idx, &rope);

        // 3. unwrapped -> wrapped inside Wrapped chunk
        let (s1, e1) = rope.line_range(l1);
        rope.replace_bytes(s1..e1, &long);
        idx.update_for_edit(&rope, wctx, l1, l1, old);
        assert_wrap_invariants(&idx, &rope);

        // 4. wrapped -> unwrapped for all three lines -> Wrapped collapses & coalesces into Plain!
        for l in [l0, l1, 602] {
            let (ls, le) = rope.line_range(l);
            rope.replace_bytes(ls..le, "tiny");
            idx.update_for_edit(&rope, wctx, l, l, old);
            assert_wrap_invariants(&idx, &rope);
        }
        assert_eq!(idx.runs.len(), 1);
        assert!(matches!(idx.runs[0], WrapRun::Plain(_)));
        let _ = s;
    }

    #[test]
    fn plain_two_line_edit_preserves_wrap_before_non_ascii_second_line() {
        let (text_res, font) = make_dwrite();
        let wctx = WrapCtx {
            text: &text_res,
            font: &font,
        };
        let mut rope = Rope::from_str("short\n");
        let mut idx = WrapIndex::new();
        idx.reset_for_width(
            &rope,
            wctx,
            WrapResetParams {
                wrap_width: 120.0,
                focus_line: 0,
                viewport_h: 400.0,
                caret_line: 0,
            },
        );
        assert_eq!(idx.runs.len(), 1);
        assert!(matches!(idx.runs[0], WrapRun::Plain(_)));

        let old = rope.len_lines();
        let inserted = format!("{}\né", "wrappedword ".repeat(20));
        rope.replace_bytes(0..5, &inserted);
        idx.update_for_edit(&rope, wctx, 0, 1, old);
        assert_wrap_invariants(&idx, &rope);
        assert!(
            idx.line_to_vrow(1) > 1,
            "line 0 must stay wrapped when line 1 falls back to DirectWrite"
        );
    }
}
