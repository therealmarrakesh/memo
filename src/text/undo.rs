use std::collections::VecDeque;

use crate::platform::mem::{OFFLOAD_DROP_BYTES, offload_drop, should_offload_drop};
use crate::text::SelRange;
use crate::text::rope::{Rope, SNAPSHOT_THRESHOLD_BYTES};

const MAX_UNDO_ENTRIES: usize = 1000;
const MAX_UNDO_BYTES: usize = 32 * 1024 * 1024;
const MAX_COALESCE_COUNT: u32 = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CoalesceKind {
    Insert,
    Backspace,
    Delete,
}

struct CoalesceState {
    kind: CoalesceKind,
    count: u32,
    rev_deleted: Vec<char>,
}

enum UndoPayload {
    Delta {
        offset: usize,
        deleted: String,
        inserted: String,
        coalesce: Option<CoalesceState>,
    },
    Snapshot {
        before: Rope,
        after: Rope,
        start_line: usize,
        before_end_line: usize,
        after_end_line: usize,
    },
}

struct UndoEntry {
    payload: UndoPayload,
    before_sel: SelRange,
    after_sel: SelRange,
    after_ver: u64,
    mem_bytes: usize,
}

impl UndoEntry {
    fn finalize_coalesce(&mut self) {
        if let UndoPayload::Delta {
            deleted, coalesce, ..
        } = &mut self.payload
            && let Some(state) = coalesce.take()
            && !state.rev_deleted.is_empty()
        {
            let mut prefix: String = state.rev_deleted.into_iter().rev().collect();
            prefix.push_str(deleted);
            *deleted = prefix;
        }
    }
}

#[derive(Default)]
struct UndoAccounting {
    regular_mem_bytes: usize,
    heavy_snapshots: usize,
}

impl UndoAccounting {
    fn add(&mut self, mem: usize) {
        if mem > MAX_UNDO_BYTES {
            self.heavy_snapshots += 1;
        } else {
            self.regular_mem_bytes = self.regular_mem_bytes.saturating_add(mem);
        }
    }

    fn sub(&mut self, mem: usize) {
        if mem > MAX_UNDO_BYTES {
            self.heavy_snapshots = self.heavy_snapshots.saturating_sub(1);
        } else {
            self.regular_mem_bytes = self.regular_mem_bytes.saturating_sub(mem);
        }
    }

    fn is_heavy(&self) -> bool {
        self.regular_mem_bytes >= OFFLOAD_DROP_BYTES || self.heavy_snapshots > 0
    }

    fn clear(&mut self) {
        self.regular_mem_bytes = 0;
        self.heavy_snapshots = 0;
    }
}

pub(super) struct UndoStack {
    undo: VecDeque<UndoEntry>,
    redo: Vec<UndoEntry>,
    base_version: u64,
    next_version: u64,
    undo_acct: UndoAccounting,
    redo_acct: UndoAccounting,
    max_entries: usize,
}

impl Default for UndoStack {
    fn default() -> Self {
        Self::new()
    }
}

pub(super) struct UndoSnapshot {
    pub before: Rope,
    pub after: Rope,
    pub start_line: usize,
    pub before_end_line: usize,
    pub after_end_line: usize,
    pub before_sel: SelRange,
    pub after_sel: SelRange,
    pub mem_bytes: usize,
}

impl UndoStack {
    pub(super) fn new() -> Self {
        Self::with_max_entries(MAX_UNDO_ENTRIES)
    }

    pub(super) fn with_max_entries(max_entries: usize) -> Self {
        Self {
            undo: VecDeque::new(),
            redo: Vec::new(),
            base_version: 1,
            next_version: 2,
            undo_acct: UndoAccounting::default(),
            redo_acct: UndoAccounting::default(),
            max_entries: max_entries.max(1),
        }
    }

    pub(super) fn current_version(&self) -> u64 {
        self.undo.back().map_or(self.base_version, |e| e.after_ver)
    }

    pub(super) fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub(super) fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub(super) fn break_coalescing(&mut self) {
        if let Some(last) = self.undo.back_mut() {
            last.finalize_coalesce();
        }
    }

    fn alloc_version(&mut self) -> u64 {
        let v = self.next_version;
        self.next_version = self.next_version.wrapping_add(1).max(1);
        v
    }

    fn is_heavy(&self) -> bool {
        self.undo_acct
            .regular_mem_bytes
            .saturating_add(self.redo_acct.regular_mem_bytes)
            >= OFFLOAD_DROP_BYTES
            || self.undo_acct.heavy_snapshots > 0
            || self.redo_acct.heavy_snapshots > 0
    }

    fn clear_redo(&mut self) {
        if self.redo.is_empty() {
            return;
        }
        self.break_coalescing();
        let heavy = self.redo_acct.is_heavy();
        self.redo_acct.clear();
        let old = std::mem::take(&mut self.redo);
        if should_offload_drop() && heavy {
            offload_drop(old);
        }
    }

    fn evict_if_needed(&mut self) {
        while self.undo.len() > 1
            && (self.undo.len() > self.max_entries
                || self.undo_acct.regular_mem_bytes > MAX_UNDO_BYTES
                || self.undo_acct.heavy_snapshots > 1)
        {
            let evicted = self.undo.pop_front().expect("undo non-empty");
            self.undo_acct.sub(evicted.mem_bytes);
            self.base_version = evicted.after_ver;
        }
    }

    pub(super) fn record_single(
        &mut self,
        offset: usize,
        deleted: String,
        inserted: String,
        before_sel: SelRange,
        after_sel: SelRange,
        coalesce_kind: Option<CoalesceKind>,
    ) {
        self.clear_redo();

        let mut coalesced = None;
        if let Some(kind) = coalesce_kind
            && let Some(last) = self.undo.back_mut()
            && let UndoPayload::Delta {
                offset: prev_off,
                deleted: prev_del,
                inserted: prev_ins,
                coalesce: Some(state),
            } = &mut last.payload
            && state.kind == kind
            && state.count < MAX_COALESCE_COUNT
        {
            let old_mem = last.mem_bytes;
            let merged = match kind {
                CoalesceKind::Insert
                    if deleted.is_empty() && offset == *prev_off + prev_ins.len() =>
                {
                    let added = inserted.len();
                    prev_ins.push_str(&inserted);
                    last.mem_bytes += added;
                    true
                }
                CoalesceKind::Backspace
                    if inserted.is_empty() && offset + deleted.len() == *prev_off =>
                {
                    let added = deleted.len();
                    *prev_off = offset;
                    state.rev_deleted.extend(deleted.chars().rev());
                    last.mem_bytes += added;
                    true
                }
                CoalesceKind::Delete if inserted.is_empty() && offset == *prev_off => {
                    let added = deleted.len();
                    prev_del.push_str(&deleted);
                    last.mem_bytes += added;
                    true
                }
                _ => false,
            };
            if merged {
                state.count += 1;
                last.after_sel = after_sel;
                coalesced = Some((old_mem, last.mem_bytes));
            }
        }
        if let Some((old_mem, new_mem)) = coalesced {
            let v = self.alloc_version();
            if let Some(last) = self.undo.back_mut() {
                last.after_ver = v;
            }
            self.undo_acct.sub(old_mem);
            self.undo_acct.add(new_mem);
            self.evict_if_needed();
            return;
        }

        self.break_coalescing();
        let after_ver = self.alloc_version();
        let mem = deleted.len() + inserted.len() + 64;
        let (stored_del, coalesce) = match coalesce_kind {
            Some(CoalesceKind::Backspace) => (
                String::new(),
                Some(CoalesceState {
                    kind: CoalesceKind::Backspace,
                    count: 1,
                    rev_deleted: deleted.chars().rev().collect(),
                }),
            ),
            Some(kind) => (
                deleted,
                Some(CoalesceState {
                    kind,
                    count: 1,
                    rev_deleted: Vec::new(),
                }),
            ),
            None => (deleted, None),
        };
        self.undo_acct.add(mem);
        self.undo.push_back(UndoEntry {
            payload: UndoPayload::Delta {
                offset,
                deleted: stored_del,
                inserted,
                coalesce,
            },
            before_sel,
            after_sel,
            after_ver,
            mem_bytes: mem,
        });
        self.evict_if_needed();
    }

    pub(super) fn record_snapshot(&mut self, snap: UndoSnapshot) {
        self.clear_redo();
        self.break_coalescing();
        let after_ver = self.alloc_version();
        let mem = snap.mem_bytes.max(4096);
        self.undo_acct.add(mem);
        self.undo.push_back(UndoEntry {
            payload: UndoPayload::Snapshot {
                before: snap.before,
                after: snap.after,
                start_line: snap.start_line,
                before_end_line: snap.before_end_line,
                after_end_line: snap.after_end_line,
            },
            before_sel: snap.before_sel,
            after_sel: snap.after_sel,
            after_ver,
            mem_bytes: mem,
        });
        self.evict_if_needed();
    }

    pub(super) fn undo(&mut self, rope: &mut Rope) -> Option<UndoEdit> {
        let mut entry = self.undo.pop_back()?;
        self.undo_acct.sub(entry.mem_bytes);
        entry.finalize_coalesce();
        let (start_line, old_end_line, new_end_line) = match &entry.payload {
            UndoPayload::Delta {
                offset,
                deleted,
                inserted,
                ..
            } => {
                let start = rope.byte_to_line(*offset);
                let old_end = rope.byte_to_line((*offset + inserted.len()).min(rope.len_bytes()));
                rope.replace_bytes(*offset..*offset + inserted.len(), deleted);
                let new_end = rope.byte_to_line((*offset + deleted.len()).min(rope.len_bytes()));
                (start, old_end, new_end)
            }
            UndoPayload::Snapshot {
                before,
                start_line,
                before_end_line,
                after_end_line,
                ..
            } => {
                *rope = before.clone();
                (*start_line, *after_end_line, *before_end_line)
            }
        };
        let sel = entry.before_sel;
        self.redo_acct.add(entry.mem_bytes);
        self.redo.push(entry);
        Some(UndoEdit {
            sel,
            start_line,
            old_end_line,
            new_end_line,
        })
    }

    pub(super) fn redo(&mut self, rope: &mut Rope) -> Option<UndoEdit> {
        let entry = self.redo.pop()?;
        self.redo_acct.sub(entry.mem_bytes);
        let (start_line, old_end_line, new_end_line) = match &entry.payload {
            UndoPayload::Delta {
                offset,
                deleted,
                inserted,
                ..
            } => {
                let start = rope.byte_to_line(*offset);
                let old_end = rope.byte_to_line((*offset + deleted.len()).min(rope.len_bytes()));
                rope.replace_bytes(*offset..*offset + deleted.len(), inserted);
                let new_end = rope.byte_to_line((*offset + inserted.len()).min(rope.len_bytes()));
                (start, old_end, new_end)
            }
            UndoPayload::Snapshot {
                after,
                start_line,
                before_end_line,
                after_end_line,
                ..
            } => {
                *rope = after.clone();
                (*start_line, *before_end_line, *after_end_line)
            }
        };
        let sel = entry.after_sel;
        self.undo_acct.add(entry.mem_bytes);
        self.undo.push_back(entry);
        Some(UndoEdit {
            sel,
            start_line,
            old_end_line,
            new_end_line,
        })
    }
}

impl Drop for UndoStack {
    fn drop(&mut self) {
        if (!self.undo.is_empty() || !self.redo.is_empty())
            && should_offload_drop()
            && self.is_heavy()
        {
            self.undo_acct.clear();
            self.redo_acct.clear();
            let undo = std::mem::take(&mut self.undo);
            let redo = std::mem::take(&mut self.redo);
            offload_drop((undo, redo));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct UndoEdit {
    pub sel: SelRange,
    pub start_line: usize,
    pub old_end_line: usize,
    pub new_end_line: usize,
}

pub(super) fn should_snapshot_edit(len_bytes: usize) -> bool {
    len_bytes >= SNAPSHOT_THRESHOLD_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_eviction_heavy_snapshot_and_old_end_line() {
        // Heavy snapshot cap: 1 heavy snapshot retained, second evicts first while keeping small edits.
        let mut stack = UndoStack::new();
        let mut r = Rope::from("hello");
        let saved_ver = stack.current_version();
        let b0 = r.clone();
        r.replace_bytes(5..5, "1");
        stack.record_snapshot(UndoSnapshot {
            before: b0,
            after: r.clone(),
            start_line: 0,
            before_end_line: 0,
            after_end_line: 0,
            before_sel: SelRange::caret(5),
            after_sel: SelRange::caret(6),
            mem_bytes: MAX_UNDO_BYTES + 1,
        });
        let b1 = r.clone();
        r.replace_bytes(6..6, "2");
        stack.record_snapshot(UndoSnapshot {
            before: b1,
            after: r.clone(),
            start_line: 0,
            before_end_line: 0,
            after_end_line: 0,
            before_sel: SelRange::caret(6),
            after_sel: SelRange::caret(7),
            mem_bytes: MAX_UNDO_BYTES + 1,
        });
        // First heavy snapshot was evicted -> base_version advanced past saved_ver!
        r.replace_bytes(7..7, "x");
        stack.record_single(
            7,
            String::new(),
            "x".to_owned(),
            SelRange::caret(7),
            SelRange::caret(8),
            None,
        );
        assert!(stack.undo(&mut r).is_some());
        assert_eq!(r.to_string(), "hello12");
        assert!(stack.undo(&mut r).is_some());
        assert_eq!(r.to_string(), "hello1");
        assert!(stack.undo(&mut r).is_none());
        assert_ne!(stack.current_version(), saved_ver, "truncated stack must not report clean");

        // UndoStack::{undo,redo} return true old_end_line (not total line count).
        let mut doc = Rope::from("l0\nl1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\n");
        let mut undo = UndoStack::new();
        let off = doc.line_to_byte(2);
        let ins = "A\nB\nC";
        doc.replace_bytes(off..off, ins);
        undo.record_single(
            off,
            String::new(),
            ins.to_owned(),
            SelRange::caret(off),
            SelRange::caret(off + ins.len()),
            None,
        );
        let e = undo.undo(&mut doc).unwrap();
        assert_eq!((e.start_line, e.new_end_line, e.old_end_line), (2, 2, 4));
        let e = undo.redo(&mut doc).unwrap();
        assert_eq!((e.start_line, e.new_end_line, e.old_end_line), (2, 4, 2));

        let before = doc.clone();
        doc.replace_bytes(off..doc.line_to_byte(5), "Z\n");
        undo.record_snapshot(UndoSnapshot {
            before,
            after: doc.clone(),
            start_line: 2,
            before_end_line: 4,
            after_end_line: 2,
            before_sel: SelRange::caret(off),
            after_sel: SelRange::caret(off + 2),
            mem_bytes: 128 * 1024,
        });
        let e = undo.undo(&mut doc).unwrap();
        assert_eq!((e.start_line, e.new_end_line, e.old_end_line), (2, 4, 2));
        let e = undo.redo(&mut doc).unwrap();
        assert_eq!((e.start_line, e.new_end_line, e.old_end_line), (2, 2, 4));
    }

    #[test]
    fn undo_coalescing_insert_backspace_rev_deleted_and_delete() {
        // 1. Contiguous Insert coalesces; non-contiguous offset or break_coalescing starts a new entry.
        let mut stack = UndoStack::new();
        let mut r = Rope::new();
        for (i, ch) in ["a", "b", "c"].into_iter().enumerate() {
            r.replace_bytes(i..i, ch);
            stack.record_single(
                i,
                String::new(),
                ch.to_owned(),
                SelRange::caret(i),
                SelRange::caret(i + 1),
                Some(CoalesceKind::Insert),
            );
        }
        r.replace_bytes(0..0, "X");
        stack.record_single(
            0,
            String::new(),
            "X".to_owned(),
            SelRange::caret(0),
            SelRange::caret(1),
            Some(CoalesceKind::Insert),
        );
        assert_eq!(r.to_string(), "Xabc");
        let e1 = stack.undo(&mut r).unwrap();
        assert_eq!(r.to_string(), "abc");
        assert_eq!(e1.sel, SelRange::caret(0));
        let e2 = stack.undo(&mut r).unwrap();
        assert_eq!(r.to_string(), "");
        assert_eq!(e2.sel, SelRange::caret(0));
        assert!(stack.undo(&mut r).is_none());
        assert!(stack.redo(&mut r).is_some());
        assert_eq!(r.to_string(), "abc");
        assert!(stack.redo(&mut r).is_some());
        assert_eq!(r.to_string(), "Xabc");

        // 2. Backspace coalescing accumulates multi-byte Unicode in `rev_deleted` in exact reverse order.
        let mut r = Rope::from("hié🚀!");
        let mut stack = UndoStack::new();
        let mut end = r.len_bytes();
        for _ in 0..3 {
            let start = r.snap_char_floor(end - 1);
            let del = r.slice_to_string(start..end);
            r.replace_bytes(start..end, "");
            stack.record_single(
                start,
                del,
                String::new(),
                SelRange::caret(end),
                SelRange::caret(start),
                Some(CoalesceKind::Backspace),
            );
            end = start;
        }
        assert_eq!(r.to_string(), "hi");
        let u = stack.undo(&mut r).unwrap();
        assert_eq!(r.to_string(), "hié🚀!");
        assert_eq!(u.sel, SelRange::caret("hié🚀!".len()));
        assert!(stack.undo(&mut r).is_none());
        let rd = stack.redo(&mut r).unwrap();
        assert_eq!(r.to_string(), "hi");
        assert_eq!(rd.sel, SelRange::caret(2));

        // 3. Forward Delete coalescing at fixed offset + MAX_COALESCE_COUNT split.
        let mut r = Rope::from("abcdef");
        let mut stack = UndoStack::new();
        for _ in 0..3 {
            let del = r.slice_to_string(1..2);
            r.replace_bytes(1..2, "");
            stack.record_single(
                1,
                del,
                String::new(),
                SelRange::caret(1),
                SelRange::caret(1),
                Some(CoalesceKind::Delete),
            );
        }
        assert_eq!(r.to_string(), "aef");
        assert!(stack.undo(&mut r).is_some());
        assert_eq!(r.to_string(), "abcdef");
        assert!(stack.undo(&mut r).is_none());

        let mut r = Rope::new();
        let mut stack = UndoStack::new();
        for i in 0..(MAX_COALESCE_COUNT as usize + 1) {
            r.replace_bytes(i..i, "z");
            stack.record_single(
                i,
                String::new(),
                "z".to_owned(),
                SelRange::caret(i),
                SelRange::caret(i + 1),
                Some(CoalesceKind::Insert),
            );
        }
        assert!(stack.undo(&mut r).is_some());
        assert_eq!(r.len_bytes(), MAX_COALESCE_COUNT as usize);
        assert!(stack.undo(&mut r).is_some());
        assert_eq!(r.len_bytes(), 0);
    }
}
