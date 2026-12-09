use crate::text::rope::{
    Rope, RopeBuilder, SNAPSHOT_THRESHOLD_BYTES, normalize_line_endings_lf_cow, ranges_eq,
};
use crate::text::uax29;
use crate::text::undo::{CoalesceKind, UndoSnapshot, UndoStack, should_snapshot_edit};
use crate::text::{MAX_DOCUMENT_BYTES, SelRange, find_byte};

const FIELD_PASTE_CAP_BYTES: usize = 1024;
pub(crate) const FIELD_MAX_BYTES: usize = 16 * 1024;
const FIELD_UNDO_CAP: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditPolicy {
    Document,
    SingleLine { digits_only: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EditSpan {
    pub start_line: usize,
    pub old_end_line: usize,
    pub new_end_line: usize,
    pub old_lines: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditOutcome {
    None,
    RevealOnly,
    LimitExceeded,
    Edited(EditSpan),
}

impl EditOutcome {
    pub(crate) fn is_edited(self) -> bool {
        matches!(self, Self::Edited(_))
    }

    pub(crate) fn should_reveal(self) -> bool {
        matches!(self, Self::RevealOnly | Self::Edited(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DragMode {
    Char,
    Word(usize, usize),
    Line(usize, usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ImeClause {
    pub start: usize,
    pub end: usize,
    pub target: bool,
}

pub(crate) struct ImeComposition {
    pub start: usize,
    pub len: usize,
    before_rope: Rope,
    replaced_len: usize,
    prev_sel: SelRange,
    pub clauses: Vec<ImeClause>,
}

pub(crate) enum ClipboardPaste {
    Empty,
    TooLarge,
    Small(String),
    Large(Rope, usize),
}

fn flush_clipboard_stage(
    stage: &[u8],
    stage_len: &mut usize,
    total_utf8: &mut usize,
    max_insert: usize,
    small: &mut String,
    builder: &mut Option<RopeBuilder>,
) -> bool {
    let n = *stage_len;
    if n == 0 {
        return true;
    }
    if total_utf8.saturating_add(n) > max_insert {
        return false;
    }
    *total_utf8 += n;
    let s = std::str::from_utf8(&stage[..n]).expect("staging buffer holds valid UTF-8");
    if let Some(b) = builder.as_mut() {
        b.append(s);
    } else if small.len() + n >= SNAPSHOT_THRESHOLD_BYTES / 2 {
        let mut b = RopeBuilder::new();
        b.append(small);
        small.clear();
        small.shrink_to_fit();
        b.append(s);
        *builder = Some(b);
    } else {
        small.push_str(s);
    }
    *stage_len = 0;
    true
}

pub(crate) fn decode_clipboard_utf16_paste(wide: &[u16], max_insert: usize) -> ClipboardPaste {
    if wide.is_empty() {
        return ClipboardPaste::Empty;
    }
    if wide.len() / 2 > max_insert {
        return ClipboardPaste::TooLarge;
    }

    let mut stage = [0u8; 32 * 1024];
    let mut stage_len = 0usize;
    let mut total_utf8 = 0usize;
    let mut small = String::new();
    let mut builder: Option<RopeBuilder> = None;
    let mut pending_cr = false;
    let mut i = 0usize;

    while i < wide.len() {
        if stage_len + 4 > stage.len()
            && !flush_clipboard_stage(
                &stage,
                &mut stage_len,
                &mut total_utf8,
                max_insert,
                &mut small,
                &mut builder,
            )
        {
            return ClipboardPaste::TooLarge;
        }
        if pending_cr {
            stage[stage_len] = b'\n';
            stage_len += 1;
            pending_cr = false;
            if wide[i] == 0x000A {
                i += 1;
                continue;
            }
        }
        while i + 4 <= wide.len() && stage_len + 4 <= stage.len() {
            let u0 = wide[i];
            let u1 = wide[i + 1];
            let u2 = wide[i + 2];
            let u3 = wide[i + 3];
            if (u0 | u1 | u2 | u3) < 0x80
                && u0 != 0x000D
                && u1 != 0x000D
                && u2 != 0x000D
                && u3 != 0x000D
            {
                stage[stage_len] = u0 as u8;
                stage[stage_len + 1] = u1 as u8;
                stage[stage_len + 2] = u2 as u8;
                stage[stage_len + 3] = u3 as u8;
                stage_len += 4;
                i += 4;
            } else {
                break;
            }
        }
        if i >= wide.len() || stage_len + 4 > stage.len() {
            continue;
        }
        let u = wide[i];
        if u == 0x000D {
            pending_cr = true;
            i += 1;
        } else if u < 0x80 {
            stage[stage_len] = u as u8;
            stage_len += 1;
            i += 1;
        } else {
            let ch = if (0xD800..=0xDBFF).contains(&u) {
                if i + 1 < wide.len() && (0xDC00..=0xDFFF).contains(&wide[i + 1]) {
                    let hi = u32::from(u - 0xD800);
                    let lo = u32::from(wide[i + 1] - 0xDC00);
                    i += 2;
                    char::from_u32(0x10000 + (hi << 10) + lo).unwrap_or('\u{FFFD}')
                } else {
                    i += 1;
                    '\u{FFFD}'
                }
            } else if (0xDC00..=0xDFFF).contains(&u) {
                i += 1;
                '\u{FFFD}'
            } else {
                i += 1;
                char::from_u32(u32::from(u)).unwrap_or('\u{FFFD}')
            };
            let enc = ch.encode_utf8(&mut stage[stage_len..]);
            stage_len += enc.len();
        }
    }

    if pending_cr {
        if stage_len >= stage.len()
            && !flush_clipboard_stage(
                &stage,
                &mut stage_len,
                &mut total_utf8,
                max_insert,
                &mut small,
                &mut builder,
            )
        {
            return ClipboardPaste::TooLarge;
        }
        stage[stage_len] = b'\n';
        stage_len += 1;
    }

    if !flush_clipboard_stage(
        &stage,
        &mut stage_len,
        &mut total_utf8,
        max_insert,
        &mut small,
        &mut builder,
    ) {
        return ClipboardPaste::TooLarge;
    }

    if total_utf8 == 0 {
        return ClipboardPaste::Empty;
    }
    if let Some(b) = builder {
        let alloc = b.allocated_bytes();
        ClipboardPaste::Large(b.finish(), alloc)
    } else {
        ClipboardPaste::Small(small)
    }
}

fn push_block_stage(stage: &mut String, builder: &mut RopeBuilder, s: &str) {
    if stage.len() + s.len() > 16 * 1024 {
        if !stage.is_empty() {
            builder.append(stage);
            stage.clear();
        }
        if s.len() >= 16 * 1024 {
            builder.append(s);
            return;
        }
    }
    stage.push_str(s);
}

fn admit_single_line(
    chars: impl Iterator<Item = char>,
    digits_only: bool,
    max_bytes: usize,
) -> String {
    let mut out = String::new();
    for ch in chars {
        if ch == '\r' || ch == '\n' {
            break;
        }
        if ch == '\t' || (digits_only && !ch.is_ascii_digit()) {
            continue;
        }
        out.push(ch);
        if out.len() > max_bytes {
            break;
        }
    }
    if out.len() > max_bytes {
        let keep = uax29::snap_grapheme_floor(&out, max_bytes);
        out.truncate(keep);
    }
    out
}

fn admit_single_line_utf16(wide: &[u16], digits_only: bool, max_bytes: usize) -> String {
    let chars = char::decode_utf16(wide.iter().copied().take_while(|&u| u != 0))
        .take(max_bytes.saturating_add(FIELD_MAX_BYTES))
        .map(|r| r.unwrap_or('\u{FFFD}'));
    admit_single_line(chars, digits_only, max_bytes)
}

fn admit_text<'a>(
    policy: EditPolicy,
    raw: &'a str,
    base_len: usize,
    replaced_len: usize,
) -> std::borrow::Cow<'a, str> {
    match policy {
        EditPolicy::Document => normalize_line_endings_lf_cow(raw),
        EditPolicy::SingleLine { digits_only } => {
            let budget = FIELD_MAX_BYTES.saturating_sub(base_len.saturating_sub(replaced_len));
            std::borrow::Cow::Owned(admit_single_line(
                raw.chars(),
                digits_only,
                FIELD_PASTE_CAP_BYTES.min(budget),
            ))
        }
    }
}

fn make_undo(policy: EditPolicy) -> UndoStack {
    match policy {
        EditPolicy::Document => UndoStack::new(),
        EditPolicy::SingleLine { .. } => UndoStack::with_max_entries(FIELD_UNDO_CAP),
    }
}

pub(crate) struct TextEdit {
    rope: Rope,
    sel: SelRange,
    undo: UndoStack,
    ime: Option<ImeComposition>,
    rev: u64,
    policy: EditPolicy,
}

impl TextEdit {
    pub(crate) fn new(policy: EditPolicy) -> Self {
        Self {
            rope: Rope::new(),
            sel: SelRange::default(),
            undo: make_undo(policy),
            ime: None,
            rev: 1,
            policy,
        }
    }

    pub(crate) fn from_single_line(initial: &str, digits_only: bool, select_all: bool) -> Self {
        let mut te = Self::new(EditPolicy::SingleLine { digits_only });
        te.set_text_programmatic(initial, select_all);
        te
    }

    pub(crate) fn rope(&self) -> &Rope {
        &self.rope
    }

    pub(crate) fn sel(&self) -> SelRange {
        self.sel
    }

    pub(crate) fn set_sel(&mut self, sel: SelRange) {
        self.sel = sel;
    }

    pub(crate) fn rev(&self) -> u64 {
        self.rev
    }

    pub(crate) fn policy(&self) -> EditPolicy {
        self.policy
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rope.is_empty()
    }

    pub(crate) fn can_undo(&self) -> bool {
        self.undo.can_undo()
    }

    pub(crate) fn can_redo(&self) -> bool {
        self.undo.can_redo()
    }

    pub(crate) fn has_selection(&self) -> bool {
        !self.sel.is_empty()
    }

    pub(crate) fn is_composing(&self) -> bool {
        self.ime.is_some()
    }

    pub(crate) fn ime(&self) -> Option<&ImeComposition> {
        self.ime.as_ref()
    }

    pub(crate) fn shows_caret(&self) -> bool {
        self.ime.is_some() || self.sel.is_empty()
    }

    pub(crate) fn current_version(&self) -> u64 {
        self.undo.current_version()
    }

    pub(crate) fn break_coalescing(&mut self) {
        self.undo.break_coalescing();
    }

    pub(crate) fn text_string(&self) -> String {
        self.rope.slice_to_string(0..self.rope.len_bytes())
    }

    pub(crate) fn begin_save(&mut self) -> (u64, Rope) {
        self.undo.break_coalescing();
        (self.undo.current_version(), self.rope.clone())
    }

    fn bump_rev(&mut self) {
        self.rev = self.rev.wrapping_add(1).max(1);
    }

    fn finish_span(
        &mut self,
        start_line: usize,
        old_end_line: usize,
        new_end_line: usize,
        old_lines: usize,
    ) -> EditOutcome {
        self.bump_rev();
        EditOutcome::Edited(EditSpan {
            start_line,
            old_end_line,
            new_end_line,
            old_lines,
        })
    }

    fn reset_content(&mut self, new_rope: Option<Rope>, sel: SelRange) {
        self.ime = None;
        if let Some(rope) = new_rope {
            self.rope = rope;
            self.bump_rev();
        }
        self.undo = make_undo(self.policy);
        self.sel = sel;
    }

    pub(crate) fn load_rope(&mut self, rope: Rope) -> u64 {
        self.reset_content(Some(rope), SelRange::default());
        self.undo.current_version()
    }

    pub(crate) fn clear_programmatic(&mut self) {
        self.set_text_programmatic("", false);
    }

    pub(crate) fn set_text_programmatic(&mut self, raw: &str, select_all: bool) {
        debug_assert!(matches!(self.policy, EditPolicy::SingleLine { .. }));
        let digits_only = matches!(self.policy, EditPolicy::SingleLine { digits_only: true });
        let clean = admit_single_line(raw.chars(), digits_only, FIELD_MAX_BYTES);
        let cur_len = self.rope.len_bytes();
        let changed = cur_len != clean.len() || !self.rope.range_eq_str(0..cur_len, &clean);
        let new_rope = changed.then(|| {
            if clean.is_empty() {
                Rope::new()
            } else {
                Rope::from(clean.as_str())
            }
        });
        let len = clean.len();
        self.reset_content(
            new_rope,
            SelRange {
                anchor: if select_all { 0 } else { len },
                head: len,
            },
        );
    }

    fn record_snapshot_span(
        &mut self,
        before_rope: Rope,
        before_sel: SelRange,
        start_line: usize,
        old_end_line: usize,
        new_end_line: usize,
        alloc_bytes: usize,
    ) -> EditSpan {
        let old_lines = before_rope.len_lines();
        self.undo.record_snapshot(UndoSnapshot {
            before: before_rope,
            after: self.rope.clone(),
            start_line,
            before_end_line: old_end_line,
            after_end_line: new_end_line,
            before_sel,
            after_sel: self.sel,
            mem_bytes: alloc_bytes,
        });
        self.bump_rev();
        EditSpan {
            start_line,
            old_end_line,
            new_end_line,
            old_lines,
        }
    }

    pub(crate) fn apply_snapshot_replace(
        &mut self,
        new_rope: Rope,
        first_line: usize,
        before_end_line: usize,
        after_end_line: usize,
        after_sel: SelRange,
        alloc_bytes: usize,
    ) -> EditSpan {
        let before_sel = self.sel;
        let before_rope = std::mem::replace(&mut self.rope, new_rope);
        self.sel = after_sel;
        self.record_snapshot_span(
            before_rope,
            before_sel,
            first_line,
            before_end_line,
            after_end_line,
            alloc_bytes,
        )
    }

    fn apply_range_edit(
        &mut self,
        start: usize,
        end: usize,
        insert: &str,
        coalesce: Option<CoalesceKind>,
    ) -> EditOutcome {
        let orig_len = self.rope.len_bytes();
        let s = self.rope.snap_char_floor(start.min(orig_len));
        let e = self.rope.snap_char_ceil(end.min(orig_len)).max(s);
        let del_len = e - s;
        if orig_len - del_len + insert.len() > MAX_DOCUMENT_BYTES.max(orig_len) {
            return EditOutcome::LimitExceeded;
        }
        if del_len == insert.len() && self.rope.range_eq_str(s..e, insert) {
            self.sel = SelRange::caret(s + insert.len());
            self.undo.break_coalescing();
            return EditOutcome::RevealOnly;
        }

        let before_sel = self.sel;
        let old_lines = self.rope.len_lines();
        let start_line = self.rope.byte_to_line(s);
        let old_end_line = self.rope.byte_to_line(e);
        let after_sel = SelRange::caret(s + insert.len());

        if should_snapshot_edit(del_len.saturating_add(insert.len())) {
            let before_rope = self.rope.clone();
            self.rope.replace_bytes(s..e, insert);
            let new_end_line = self.rope.byte_to_line(s + insert.len());
            self.sel = after_sel;
            let span = self.record_snapshot_span(
                before_rope,
                before_sel,
                start_line,
                old_end_line,
                new_end_line,
                del_len.saturating_add(insert.len()),
            );
            return EditOutcome::Edited(span);
        }

        let deleted = self.rope.slice_to_string(s..e);
        self.rope.replace_bytes(s..e, insert);
        let new_end_line = self.rope.byte_to_line(s + insert.len());
        self.sel = after_sel;
        self.undo
            .record_single(s, deleted, insert.to_owned(), before_sel, after_sel, coalesce);
        self.finish_span(start_line, old_end_line, new_end_line, old_lines)
    }

    fn insert_rope(&mut self, insert: Rope, alloc_bytes: usize) -> EditOutcome {
        let orig_len = self.rope.len_bytes();
        let (s, e) = self.sel.ordered();
        let del_len = e - s;
        let ins_len = insert.len_bytes();
        if orig_len - del_len + ins_len > MAX_DOCUMENT_BYTES.max(orig_len) {
            return EditOutcome::LimitExceeded;
        }
        if del_len == ins_len && ranges_eq(&self.rope, s..e, &insert, 0..ins_len) {
            self.sel = SelRange::caret(s + ins_len);
            self.undo.break_coalescing();
            return EditOutcome::RevealOnly;
        }
        let before_sel = self.sel;
        let before_rope = self.rope.clone();
        let start_line = self.rope.byte_to_line(s);
        let old_end_line = self.rope.byte_to_line(e);
        self.rope.replace_with_rope(s..e, insert);
        let new_end_line = self.rope.byte_to_line(s + ins_len);
        self.sel = SelRange::caret(s + ins_len);
        let span = self.record_snapshot_span(
            before_rope,
            before_sel,
            start_line,
            old_end_line,
            new_end_line,
            alloc_bytes.max(del_len),
        );
        EditOutcome::Edited(span)
    }

    pub(crate) fn insert_text(&mut self, raw: &str, allow_coalesce: bool) -> EditOutcome {
        self.ime_finalize_sync();
        let (s, e) = self.sel.ordered();
        let text = admit_text(self.policy, raw, self.rope.len_bytes(), e - s);
        if text.is_empty() && (matches!(self.policy, EditPolicy::SingleLine { .. }) || s == e) {
            return EditOutcome::None;
        }
        let coalesce =
            (allow_coalesce && s == e && !text.contains('\n')).then_some(CoalesceKind::Insert);
        self.apply_range_edit(s, e, &text, coalesce)
    }

    pub(crate) fn delete_dir(&mut self, forward: bool, word: bool) -> EditOutcome {
        self.ime_finalize_sync();
        let (s, e) = self.sel.ordered();
        if s < e {
            return self.apply_range_edit(s, e, "", None);
        }
        let len = self.rope.len_bytes();
        let (ds, de, kind) = if forward {
            if s >= len {
                return EditOutcome::None;
            }
            let next = if word {
                self.rope.next_word(s)
            } else {
                self.rope.next_grapheme(s)
            };
            (s, next, CoalesceKind::Delete)
        } else {
            if s == 0 {
                return EditOutcome::None;
            }
            let prev = if word {
                self.rope.prev_word(s)
            } else {
                self.rope.prev_grapheme(s)
            };
            (prev, s, CoalesceKind::Backspace)
        };
        let has_nl = self.rope.byte_to_line(ds) != self.rope.byte_to_line(de);
        let coalesce = (!word && !has_nl).then_some(kind);
        self.apply_range_edit(ds, de, "", coalesce)
    }

    fn step_history(&mut self, is_redo: bool) -> EditOutcome {
        self.ime_finalize_sync();
        let old_lines = self.rope.len_lines();
        let stepped = if is_redo {
            self.undo.redo(&mut self.rope)
        } else {
            self.undo.undo(&mut self.rope)
        };
        let Some(step) = stepped else {
            return EditOutcome::None;
        };
        self.sel = step.sel;
        self.finish_span(step.start_line, step.old_end_line, step.new_end_line, old_lines)
    }

    pub(crate) fn undo(&mut self) -> EditOutcome {
        self.step_history(false)
    }

    pub(crate) fn redo(&mut self) -> EditOutcome {
        self.step_history(true)
    }

    fn block_line_range(&self) -> (usize, usize) {
        let (s, e) = self.sel.ordered();
        let first = self.rope.byte_to_line(s);
        let mut last = self.rope.byte_to_line(e);
        if e > s && last > first && self.rope.line_to_byte(last) == e {
            last -= 1;
        }
        (first, last)
    }

    fn finish_block_edit(
        &mut self,
        new_rope: Rope,
        alloc: usize,
        first: usize,
        last: usize,
        new_s: usize,
        new_e: usize,
    ) -> EditOutcome {
        let after_sel = if self.sel.anchor <= self.sel.head {
            SelRange {
                anchor: new_s,
                head: new_e,
            }
        } else {
            SelRange {
                anchor: new_e,
                head: new_s,
            }
        };
        let span = self.apply_snapshot_replace(new_rope, first, last, last, after_sel, alloc);
        EditOutcome::Edited(span)
    }

    pub(crate) fn block_indent(&mut self) -> EditOutcome {
        if !matches!(self.policy, EditPolicy::Document) {
            return EditOutcome::None;
        }
        self.ime_finalize_sync();
        let orig_len = self.rope.len_bytes();
        let (first, last) = self.block_line_range();
        let num_lines = last - first + 1;
        if orig_len + num_lines > MAX_DOCUMENT_BYTES.max(orig_len) {
            return EditOutcome::LimitExceeded;
        }
        let total_lines = self.rope.len_lines();
        let block_start = self.rope.line_to_byte(first);
        let block_end = if last + 1 < total_lines {
            self.rope.line_to_byte(last + 1)
        } else {
            orig_len
        };

        let mut builder = RopeBuilder::new();
        builder.append_rope_range(&self.rope, 0..block_start);
        let (mut stage, mut at_start, mut indented) =
            (String::with_capacity(16 * 1024), true, 0usize);
        for chunk in self.rope.chunks_in_range(block_start..block_end) {
            let (bytes, mut pos) = (chunk.as_bytes(), 0usize);
            while pos < bytes.len() {
                if at_start {
                    push_block_stage(&mut stage, &mut builder, "\t");
                    indented += 1;
                    at_start = false;
                }
                if let Some(rel) = find_byte(&bytes[pos..], b'\n') {
                    let end = pos + rel + 1;
                    push_block_stage(&mut stage, &mut builder, &chunk[pos..end]);
                    pos = end;
                    at_start = true;
                } else {
                    push_block_stage(&mut stage, &mut builder, &chunk[pos..]);
                    break;
                }
            }
        }
        if indented < num_lines {
            push_block_stage(&mut stage, &mut builder, "\t");
        }
        if !stage.is_empty() {
            builder.append(&stage);
        }
        builder.append_rope_range(&self.rope, block_end..orig_len);

        let (alloc, new_rope) = (builder.allocated_bytes(), builder.finish());
        let (s, e) = self.sel.ordered();
        let (ns, ne) = if s == e {
            (s + 1, s + 1)
        } else {
            (if s == block_start { s } else { s + 1 }, e + num_lines)
        };
        self.finish_block_edit(new_rope, alloc, first, last, ns, ne)
    }

    pub(crate) fn block_outdent(&mut self) -> EditOutcome {
        if !matches!(self.policy, EditPolicy::Document) {
            return EditOutcome::None;
        }
        self.ime_finalize_sync();
        let orig_len = self.rope.len_bytes();
        let (first, last) = self.block_line_range();
        let total_lines = self.rope.len_lines();
        let block_start = self.rope.line_to_byte(first);
        let last_line_start = self.rope.line_to_byte(last);
        let block_end = if last + 1 < total_lines {
            self.rope.line_to_byte(last + 1)
        } else {
            orig_len
        };

        let (mut builder, mut stage) = (None::<RopeBuilder>, String::new());
        let (mut first_removed, mut last_removed, mut total_removed) = (0usize, 0usize, 0usize);
        let (mut cur_line, mut cur_removed, mut strip_n, mut abs_pos) =
            (first, 0usize, 0i8, block_start);

        for chunk in self.rope.chunks_in_range(block_start..block_end) {
            let (bytes, mut pos) = (chunk.as_bytes(), 0usize);
            while pos < bytes.len() {
                if strip_n >= 0 {
                    let b = bytes[pos];
                    if (strip_n == 0 && b == b'\t') || b == b' ' {
                        if builder.is_none() {
                            let mut bld = RopeBuilder::new();
                            bld.append_rope_range(&self.rope, 0..abs_pos);
                            builder = Some(bld);
                            stage.reserve(16 * 1024);
                        }
                        cur_removed += 1;
                        total_removed += 1;
                        strip_n = if b == b'\t' || strip_n == 7 {
                            -1
                        } else {
                            strip_n + 1
                        };
                        pos += 1;
                        abs_pos += 1;
                        continue;
                    }
                    strip_n = -1;
                }
                if let Some(rel) = find_byte(&bytes[pos..], b'\n') {
                    let end = pos + rel + 1;
                    if let Some(bld) = builder.as_mut() {
                        push_block_stage(&mut stage, bld, &chunk[pos..end]);
                    }
                    if cur_line == first {
                        first_removed = cur_removed;
                    }
                    if cur_line == last {
                        last_removed = cur_removed;
                    }
                    abs_pos += end - pos;
                    pos = end;
                    cur_line += 1;
                    cur_removed = 0;
                    strip_n = 0;
                } else {
                    if let Some(bld) = builder.as_mut() {
                        push_block_stage(&mut stage, bld, &chunk[pos..]);
                    }
                    abs_pos += bytes.len() - pos;
                    break;
                }
            }
        }
        if cur_line == first {
            first_removed = cur_removed;
        }
        if cur_line == last {
            last_removed = cur_removed;
        }
        let Some(mut b) = builder else {
            return EditOutcome::None;
        };
        if !stage.is_empty() {
            b.append(&stage);
        }
        b.append_rope_range(&self.rope, block_end..orig_len);
        let (alloc, new_rope) = (b.allocated_bytes(), b.finish());
        let (s, e) = self.sel.ordered();
        let ns = block_start + (s - block_start).saturating_sub(first_removed);
        let ne = if s == e {
            ns
        } else {
            let rem_before_e = (total_removed - last_removed)
                + e.saturating_sub(last_line_start).min(last_removed);
            e.saturating_sub(rem_before_e).max(ns)
        };
        self.finish_block_edit(new_rope, alloc, first, last, ns, ne)
    }

    pub(crate) fn single_line_selection_for_find(&self) -> Option<String> {
        if self.sel.is_empty() {
            return None;
        }
        let (s, e) = self.sel.ordered();
        if self.rope.byte_to_line(s) != self.rope.byte_to_line(e) {
            return None;
        }
        let mut out = String::new();
        let mut scanned = 0usize;
        for chunk in self.rope.chunks_in_range(s..e) {
            for ch in chunk.chars() {
                if scanned >= 256 {
                    break;
                }
                scanned += 1;
                if ch == '\n' {
                    return None;
                }
                if ch != '\r' && ch != '\t' {
                    out.push(ch);
                }
            }
            if scanned >= 256 {
                break;
            }
        }
        (!out.is_empty()).then_some(out)
    }

    pub(crate) fn decode_paste_for(
        policy: EditPolicy,
        cur_len: usize,
        sel: SelRange,
        wide: &[u16],
    ) -> ClipboardPaste {
        let (s, e) = sel.ordered();
        match policy {
            EditPolicy::Document => {
                let max_insert = MAX_DOCUMENT_BYTES.max(cur_len) - (cur_len - (e - s));
                decode_clipboard_utf16_paste(wide, max_insert)
            }
            EditPolicy::SingleLine { digits_only } => {
                let budget = FIELD_MAX_BYTES.saturating_sub(cur_len.saturating_sub(e - s));
                let cap = FIELD_PASTE_CAP_BYTES.min(budget);
                let clean = admit_single_line_utf16(wide, digits_only, cap);
                if clean.is_empty() {
                    ClipboardPaste::Empty
                } else {
                    ClipboardPaste::Small(clean)
                }
            }
        }
    }

    pub(crate) fn apply_paste(&mut self, paste: ClipboardPaste) -> EditOutcome {
        self.ime_finalize_sync();
        let (s, e) = self.sel.ordered();
        match paste {
            ClipboardPaste::Empty => EditOutcome::None,
            ClipboardPaste::TooLarge => EditOutcome::LimitExceeded,
            ClipboardPaste::Small(text) => self.apply_range_edit(s, e, &text, None),
            ClipboardPaste::Large(rope, alloc) => self.insert_rope(rope, alloc),
        }
    }

    fn record_ime_commit_history(&mut self, comp: ImeComposition, new_len: usize) {
        if comp.replaced_len == new_len
            && ranges_eq(
                &self.rope,
                comp.start..comp.start + new_len,
                &comp.before_rope,
                comp.start..comp.start + comp.replaced_len,
            )
        {
            return;
        }
        if comp.replaced_len.saturating_add(new_len) < SNAPSHOT_THRESHOLD_BYTES {
            let deleted = comp
                .before_rope
                .slice_to_string(comp.start..comp.start + comp.replaced_len);
            let inserted = self.rope.slice_to_string(comp.start..comp.start + new_len);
            self.undo
                .record_single(comp.start, deleted, inserted, comp.prev_sel, self.sel, None);
        } else {
            let start_line = comp.before_rope.byte_to_line(comp.start);
            let before_end_line = comp
                .before_rope
                .byte_to_line(comp.start + comp.replaced_len);
            let after_end_line = self.rope.byte_to_line(comp.start + new_len);
            let mem = comp.replaced_len.saturating_add(new_len);
            self.undo.record_snapshot(UndoSnapshot {
                before: comp.before_rope,
                after: self.rope.clone(),
                start_line,
                before_end_line,
                after_end_line,
                before_sel: comp.prev_sel,
                after_sel: self.sel,
                mem_bytes: mem,
            });
        }
    }

    pub(crate) fn ime_commit_result(&mut self, result: &str) -> EditOutcome {
        let Some(comp) = self.ime.take() else {
            let (s, e) = self.sel.ordered();
            let text = admit_text(self.policy, result, self.rope.len_bytes(), e - s);
            if text.is_empty() {
                return EditOutcome::None;
            }
            return self.apply_range_edit(s, e, &text, None);
        };

        let text = admit_text(
            self.policy,
            result,
            comp.before_rope.len_bytes(),
            comp.replaced_len,
        );
        let limit = MAX_DOCUMENT_BYTES.max(comp.before_rope.len_bytes());
        if comp.before_rope.len_bytes() - comp.replaced_len + text.len() > limit {
            self.ime = Some(comp);
            return EditOutcome::LimitExceeded;
        }

        let old_lines = self.rope.len_lines();
        let start_line = self.rope.byte_to_line(comp.start);
        let old_end_line = self.rope.byte_to_line(comp.start + comp.len);
        self.rope
            .replace_bytes(comp.start..comp.start + comp.len, &text);
        let new_end_line = self.rope.byte_to_line(comp.start + text.len());
        self.sel = SelRange::caret(comp.start + text.len());
        self.undo.break_coalescing();
        self.record_ime_commit_history(comp, text.len());
        self.finish_span(start_line, old_end_line, new_end_line, old_lines)
    }

    pub(crate) fn ime_update_preedit(
        &mut self,
        preedit: &str,
        cursor_utf8: usize,
        mut clauses: Vec<ImeClause>,
    ) -> EditOutcome {
        let (base_len, replaced_len) = match &self.ime {
            Some(c) => (c.before_rope.len_bytes(), c.replaced_len),
            None => {
                let (s, e) = self.sel.ordered();
                (self.rope.len_bytes(), e - s)
            }
        };
        let text = admit_text(self.policy, preedit, base_len, replaced_len);
        if text.is_empty() {
            return self.ime_cancel();
        }
        let had_comp = self.ime.is_some();
        let mut comp = match self.ime.take() {
            Some(c) => c,
            None => {
                self.undo.break_coalescing();
                let (s, e) = self.sel.ordered();
                ImeComposition {
                    start: s,
                    len: e - s,
                    before_rope: self.rope.clone(),
                    replaced_len: e - s,
                    prev_sel: self.sel,
                    clauses: Vec::new(),
                }
            }
        };
        let limit = MAX_DOCUMENT_BYTES.max(comp.before_rope.len_bytes());
        if comp.before_rope.len_bytes() - comp.replaced_len + text.len() > limit {
            if had_comp {
                self.ime = Some(comp);
            }
            return EditOutcome::LimitExceeded;
        }
        let old_lines = self.rope.len_lines();
        let start_line = self.rope.byte_to_line(comp.start);
        let old_end_line = self.rope.byte_to_line(comp.start + comp.len);
        self.rope
            .replace_bytes(comp.start..comp.start + comp.len, &text);
        let new_end_line = self.rope.byte_to_line(comp.start + text.len());
        comp.len = text.len();
        for clause in &mut clauses {
            clause.start = comp.start + text.floor_char_boundary(clause.start.min(text.len()));
            clause.end = comp.start + text.floor_char_boundary(clause.end.min(text.len()));
        }
        comp.clauses = clauses;
        let rel_cursor = text.floor_char_boundary(cursor_utf8.min(text.len()));
        self.sel = SelRange::caret(comp.start + rel_cursor);
        self.ime = Some(comp);
        self.finish_span(start_line, old_end_line, new_end_line, old_lines)
    }

    pub(crate) fn ime_cancel(&mut self) -> EditOutcome {
        let Some(comp) = self.ime.take() else {
            return EditOutcome::None;
        };
        let old_lines = self.rope.len_lines();
        let start_line = self.rope.byte_to_line(comp.start);
        let old_end_line = self.rope.byte_to_line(comp.start + comp.len);
        self.rope = comp.before_rope;
        let new_end_line = self.rope.byte_to_line(comp.start + comp.replaced_len);
        self.sel = comp.prev_sel;
        self.finish_span(start_line, old_end_line, new_end_line, old_lines)
    }

    pub(crate) fn ime_finalize_sync(&mut self) -> bool {
        let Some(comp) = self.ime.take() else {
            return false;
        };
        let len = comp.len;
        self.sel = SelRange::caret((comp.start + len).min(self.rope.len_bytes()));
        self.undo.break_coalescing();
        self.record_ime_commit_history(comp, len);
        true
    }

    pub(crate) fn select_all(&mut self) {
        self.ime_finalize_sync();
        self.undo.break_coalescing();
        self.sel = SelRange {
            anchor: 0,
            head: self.rope.len_bytes(),
        };
    }

    pub(crate) fn set_caret_or_extend(&mut self, pos: usize, extend: bool) {
        if extend {
            self.sel.head = pos;
        } else {
            self.sel = SelRange::caret(pos);
        }
    }

    pub(crate) fn move_horizontal(&mut self, right: bool, word: bool, extend: bool) -> EditOutcome {
        self.ime_finalize_sync();
        self.undo.break_coalescing();
        if !extend && !self.sel.is_empty() && !word {
            let (s, e) = self.sel.ordered();
            self.sel = SelRange::caret(if right { e } else { s });
            return EditOutcome::RevealOnly;
        }
        let next = match (right, word) {
            (true, true) => self.rope.next_word(self.sel.head),
            (true, false) => self.rope.next_grapheme(self.sel.head),
            (false, true) => self.rope.prev_word(self.sel.head),
            (false, false) => self.rope.prev_grapheme(self.sel.head),
        };
        self.set_caret_or_extend(next, extend);
        EditOutcome::RevealOnly
    }

    pub(crate) fn move_doc_edge(&mut self, to_end: bool, extend: bool) -> EditOutcome {
        self.ime_finalize_sync();
        self.undo.break_coalescing();
        let pos = if to_end { self.rope.len_bytes() } else { 0 };
        self.set_caret_or_extend(pos, extend);
        EditOutcome::RevealOnly
    }

    pub(crate) fn mouse_down_at(&mut self, pos: usize, click_count: u8, shift: bool) -> DragMode {
        self.ime_finalize_sync();
        self.undo.break_coalescing();
        match click_count {
            2 => {
                let (ws, we) = self.rope.word_span_at(pos);
                self.sel = SelRange {
                    anchor: ws,
                    head: we,
                };
                DragMode::Word(ws, we)
            }
            3 => {
                let (ls, le) = self.rope.line_span_at(pos);
                self.sel = SelRange {
                    anchor: ls,
                    head: le,
                };
                DragMode::Line(ls, le)
            }
            _ => {
                self.set_caret_or_extend(pos, shift);
                DragMode::Char
            }
        }
    }

    pub(crate) fn mouse_drag_to(&mut self, mode: DragMode, pos: usize) -> bool {
        let old = self.sel;
        match mode {
            DragMode::Char => self.sel.head = pos,
            DragMode::Word(ws, we) => {
                self.sel = if pos < ws {
                    SelRange {
                        anchor: we,
                        head: pos,
                    }
                } else if pos > we {
                    SelRange {
                        anchor: ws,
                        head: pos,
                    }
                } else {
                    SelRange {
                        anchor: ws,
                        head: we,
                    }
                };
            }
            DragMode::Line(ls, le) => {
                let (cl_s, cl_e) = self.rope.line_span_at(pos);
                self.sel = if cl_s < ls {
                    SelRange {
                        anchor: le,
                        head: cl_s,
                    }
                } else {
                    SelRange {
                        anchor: ls,
                        head: cl_e,
                    }
                };
            }
        }
        self.sel != old
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::rope::tests::assert_tree_invariants;

    #[test]
    fn single_line_utf16_admission_respects_surrogates_and_byte_cap() {
        let crlf: Vec<u16> = "hello\r\nworld".encode_utf16().collect();
        assert_eq!(admit_single_line_utf16(&crlf, false, 1024), "hello");

        let mut tricky: Vec<u16> = "ab🚀".encode_utf16().collect();
        tricky.push(0xD800);
        tricky.push(b'x' as u16);
        tricky.push(0xDC00);
        tricky.extend("cd\nignored".encode_utf16());
        assert_eq!(
            admit_single_line_utf16(&tricky, false, 1024),
            "ab🚀\u{FFFD}x\u{FFFD}cd"
        );
        assert_eq!(admit_single_line_utf16(&tricky, false, 5), "ab");
        assert_eq!(admit_single_line_utf16(&tricky, false, 6), "ab🚀");

        let mut tabbed: Vec<u16> = vec![b'\t' as u16; 100];
        tabbed.extend(std::iter::repeat_n(b'a' as u16, 931));
        tabbed.extend("🚀".encode_utf16());
        let admitted = admit_single_line_utf16(&tabbed, false, 1024);
        assert_eq!(admitted.len(), 935);
        assert!(admitted.ends_with('🚀'));

        let seeded = TextEdit::from_single_line("a\0b\nc", false, false);
        assert_eq!(seeded.text_string(), "a\0b");
    }

    #[test]
    fn decode_clipboard_utf16_paste_parity() {
        // Small CRLF + lone CR + trailing CR + surrogates + lone surrogates.
        let wide: Vec<u16> = vec![
            b'a' as u16,
            0x000D,
            0x000A,
            b'b' as u16,
            0x000D,
            0xD83D,
            0xDE00, // 😀
            0xDC00, // lone low -> U+FFFD
            0xD800, // lone high -> U+FFFD
            0x000D, // trailing CR -> \n
        ];
        match decode_clipboard_utf16_paste(&wide, 1024) {
            ClipboardPaste::Small(s) => assert_eq!(s, "a\nb\n😀\u{FFFD}\u{FFFD}\n"),
            _ => panic!("expected Small"),
        }
        assert!(matches!(
            decode_clipboard_utf16_paste(&[b'x' as u16; 100], 10),
            ClipboardPaste::TooLarge
        ));
        let large: Vec<u16> = vec![b'z' as u16; 80_000];
        match decode_clipboard_utf16_paste(&large, 100_000) {
            ClipboardPaste::Large(rope, alloc) => {
                assert_eq!(rope.len_bytes(), 80_000);
                assert_eq!(alloc, 80_000);
                assert_tree_invariants(&rope);
            }
            _ => panic!("expected Large"),
        }
    }

    #[test]
    fn single_line_enforces_16kib_cap_on_grapheme_boundaries() {
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}"; // 25 bytes
        let mut init = "a".repeat(FIELD_MAX_BYTES - 10);
        init.push_str(family);
        let edit = TextEdit::from_single_line(&init, false, false);
        assert_eq!(edit.rope().len_bytes(), FIELD_MAX_BYTES - 10);
        assert!(edit.text_string().ends_with('a'));

        let mut edit = TextEdit::from_single_line("", false, false);
        let chunk = "e\u{0301}".repeat(300); // 900 bytes of 3-byte grapheme clusters
        for _ in 0..30 {
            let _ = edit.insert_text(&chunk, false);
            assert!(edit.rope().len_bytes() <= FIELD_MAX_BYTES);
        }
        assert_eq!(edit.rope().len_bytes(), FIELD_MAX_BYTES - (FIELD_MAX_BYTES % 3));
        assert!(edit.insert_text("zz", false).is_edited());
        assert_eq!(edit.rope().len_bytes(), FIELD_MAX_BYTES);
        edit.set_sel(SelRange {
            anchor: FIELD_MAX_BYTES - 2,
            head: FIELD_MAX_BYTES,
        });
        assert_eq!(edit.insert_text(family, false), EditOutcome::None);
        assert_eq!(
            edit.sel(),
            SelRange {
                anchor: FIELD_MAX_BYTES - 2,
                head: FIELD_MAX_BYTES,
            }
        );

        assert_eq!(
            edit.ime_update_preedit(family, family.len(), vec![]),
            EditOutcome::None
        );
        assert!(!edit.is_composing());
        assert_eq!(
            edit.sel(),
            SelRange {
                anchor: FIELD_MAX_BYTES - 2,
                head: FIELD_MAX_BYTES,
            }
        );

        edit.set_sel(SelRange {
            anchor: FIELD_MAX_BYTES - 30,
            head: FIELD_MAX_BYTES,
        });
        assert!(edit.ime_update_preedit(family, family.len(), vec![]).is_edited());
        assert!(edit.is_composing());
        assert!(edit.rope().len_bytes() <= FIELD_MAX_BYTES);
        let big_res = "😀".repeat(20); // 80 bytes -> capped to 28 bytes (7 emoji)
        assert!(edit.ime_commit_result(&big_res).is_edited());
        assert!(!edit.is_composing());
        assert_eq!(edit.rope().len_bytes(), FIELD_MAX_BYTES - 2);
    }

    #[test]
    fn block_outdent_preserves_state_across_leaf_chunk_seams() {
        let mut edit = TextEdit::new(EditPolicy::Document);
        // Position lines right across an 8 KiB leaf boundary so leading spaces/tabs split across chunks.
        let pad_len = 8192 - 4;
        let mut doc = "a".repeat(pad_len - 1);
        doc.push('\n');
        doc.push_str("    ");
        doc.push_str("  \tkeep_tab_after_spaces\n");
        doc.push_str(&"b".repeat(8192 - 28));
        doc.push('\n');
        doc.push_str("     ");
        doc.push_str("     ten_spaces\n");
        doc.push_str("\t  tab_only\n");
        doc.push_str("   \n");
        doc.push_str("no_indent");

        let expected = doc
            .split('\n')
            .map(|l| {
                if let Some(rest) = l.strip_prefix('\t') {
                    rest
                } else {
                    let n = l.bytes().take(8).take_while(|&b| b == b' ').count();
                    &l[n..]
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        edit.load_rope(Rope::from_str(&doc));
        assert!(edit.rope().chunks().count() >= 2);
        edit.select_all();
        assert!(edit.block_outdent().is_edited());
        assert_eq!(edit.rope().to_string(), expected);
        assert_eq!(edit.sel().ordered(), (0, expected.len()));
        assert!(edit.undo().is_edited());
        assert_eq!(edit.rope().to_string(), doc);
    }

    #[test]
    fn ime_finalize_sync_large_identical_replacement_stays_clean() {
        use crate::platform::mem::PageBuf;
        use crate::text::rope::SLAB_BYTES;

        let mut edit = TextEdit::new(EditPolicy::Document);
        let body = "01234567abcdef\n".repeat(SLAB_BYTES / 15);
        let mut b = RopeBuilder::new();
        b.append_slab(PageBuf::from_str_exact(&body));
        let saved_version = edit.load_rope(b.finish());
        let is_dirty = |e: &TextEdit| e.is_composing() || e.current_version() != saved_version;
        assert!(!is_dirty(&edit));

        let span = 80 * 1024;
        let slice = edit.rope().slice_to_string(0..span);
        edit.set_sel(SelRange {
            anchor: 0,
            head: span,
        });
        assert!(edit.ime_update_preedit(&slice, slice.len(), vec![]).is_edited());
        assert!(is_dirty(&edit));
        assert!(edit.ime_finalize_sync());
        assert!(
            !edit.can_undo(),
            "identical >= 64 KiB IME replacement must record 0 undo entries"
        );
        assert!(!is_dirty(&edit), "doc must return clean after identical IME replacement");
    }
}
