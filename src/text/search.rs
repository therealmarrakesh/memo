use std::cell::OnceCell;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::text::MAX_DOCUMENT_BYTES;
use crate::text::rope::{Rope, RopeBuilder};

pub(crate) const MAX_SEARCH_QUERY_BYTES: usize = 16 * 1024;

const SEARCH_STEP_BYTES: usize = 64 * 1024;
const MATCH_CANCEL_POLL_MASK: usize = 4095;

// Sorted 22-entry Unicode Simple Case Folding exception table where char::to_lowercase()
// does not produce the 1:1 Simple Case Fold target.
const SIMPLE_FOLD_TABLE: [(char, char); 22] = [
    ('\u{00B5}', '\u{03BC}'),
    ('\u{017F}', 's'),
    ('\u{0345}', '\u{03B9}'),
    ('\u{03C2}', '\u{03C3}'),
    ('\u{03D0}', '\u{03B2}'),
    ('\u{03D1}', '\u{03B8}'),
    ('\u{03D5}', '\u{03C6}'),
    ('\u{03D6}', '\u{03C0}'),
    ('\u{03F0}', '\u{03BA}'),
    ('\u{03F1}', '\u{03C1}'),
    ('\u{03F5}', '\u{03B5}'),
    ('\u{1C80}', '\u{0432}'),
    ('\u{1C81}', '\u{0434}'),
    ('\u{1C82}', '\u{043E}'),
    ('\u{1C83}', '\u{0441}'),
    ('\u{1C84}', '\u{0442}'),
    ('\u{1C85}', '\u{0442}'),
    ('\u{1C86}', '\u{044A}'),
    ('\u{1C87}', '\u{0463}'),
    ('\u{1C88}', '\u{A64B}'),
    ('\u{1E9B}', '\u{1E61}'),
    ('\u{1FBE}', '\u{03B9}'),
];

#[inline]
fn simple_case_fold(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    if let Ok(idx) = SIMPLE_FOLD_TABLE.binary_search_by_key(&c, |&(from, _)| from) {
        return SIMPLE_FOLD_TABLE[idx].1;
    }
    let mut it = c.to_lowercase();
    match (it.next(), it.next()) {
        (Some(lo), None) => lo,
        _ => c,
    }
}

#[inline]
fn max_folded_utf8_len(c: char) -> usize {
    match c {
        'k' => 3,
        's' => 2,
        _ if c.is_ascii() => 1,
        _ => c.len_utf8().max(3),
    }
}

#[inline]
fn min_folded_utf8_len(c: char) -> usize {
    if c.is_ascii() { 1 } else { 2 }
}

#[inline]
fn is_cancelled(cancel: Option<(&AtomicU64, u64)>) -> bool {
    cancel.is_some_and(|(flag, id)| flag.load(Ordering::Relaxed) != id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SearchMatch {
    pub start: usize,
    pub end: usize,
    pub wrapped: bool,
}

pub(crate) struct ReplaceAllOutput {
    pub rope: Rope,
    pub count: usize,
    pub any_changed: bool,
    pub new_head: usize,
    pub allocated_bytes: usize,
    pub first_changed_line: usize,
    pub before_last_line: usize,
    pub after_last_line: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchOutcome {
    Found(SearchMatch),
    NotFound,
    Cancelled,
}

impl SearchOutcome {
    pub(crate) fn into_match(self) -> Option<SearchMatch> {
        match self {
            Self::Found(m) => Some(m),
            Self::NotFound | Self::Cancelled => None,
        }
    }
}

pub(crate) enum ReplaceAllOutcome {
    Done(ReplaceAllOutput),
    TooLarge,
    Cancelled,
}

fn build_kmp_lps<T: Eq>(pat: &[T]) -> Vec<usize> {
    let mut lps = vec![0usize; pat.len()];
    let mut len = 0usize;
    let mut i = 1usize;
    while i < pat.len() {
        if pat[i] == pat[len] {
            len += 1;
            lps[i] = len;
            i += 1;
        } else if len > 0 {
            len = lps[len - 1];
        } else {
            lps[i] = 0;
            i += 1;
        }
    }
    lps
}

enum SearchPlan<'a> {
    Exact(&'a str),
    AsciiCi {
        lower: Vec<u8>,
        has_sk: bool,
        folded: OnceCell<(Vec<char>, Vec<usize>)>,
        rev_folded: OnceCell<(Vec<char>, Vec<usize>)>,
        max_overlap: usize,
    },
    UnicodeFolded {
        folded: Vec<char>,
        lps: Vec<usize>,
        rev_folded: OnceCell<(Vec<char>, Vec<usize>)>,
        max_overlap: usize,
    },
}

impl SearchPlan<'_> {
    fn folded_pat(&self) -> (&[char], &[usize]) {
        match self {
            SearchPlan::AsciiCi { lower, folded, .. } => {
                let (f, l) = folded.get_or_init(|| {
                    let f: Vec<char> = lower.iter().map(|&b| b as char).collect();
                    let l = build_kmp_lps(&f);
                    (f, l)
                });
                (f, l)
            }
            SearchPlan::UnicodeFolded { folded, lps, .. } => (folded, lps),
            SearchPlan::Exact(_) => unreachable!(),
        }
    }

    fn rev_folded_pat(&self) -> (&[char], &[usize]) {
        match self {
            SearchPlan::AsciiCi {
                lower, rev_folded, ..
            } => {
                let (r, l) = rev_folded.get_or_init(|| {
                    let r: Vec<char> = lower.iter().rev().map(|&b| b as char).collect();
                    let l = build_kmp_lps(&r);
                    (r, l)
                });
                (r, l)
            }
            SearchPlan::UnicodeFolded {
                folded, rev_folded, ..
            } => {
                let (r, l) = rev_folded.get_or_init(|| {
                    let r: Vec<char> = folded.iter().rev().copied().collect();
                    let l = build_kmp_lps(&r);
                    (r, l)
                });
                (r, l)
            }
            SearchPlan::Exact(_) => unreachable!(),
        }
    }
}

struct CompiledQuery<'a> {
    plan: SearchPlan<'a>,
    min_match_bytes: usize,
    max_match_bytes: usize,
}

impl<'a> CompiledQuery<'a> {
    fn new(query: &'a str, match_case: bool) -> Option<Self> {
        if query.is_empty() || query.len() > MAX_SEARCH_QUERY_BYTES {
            return None;
        }
        if match_case {
            return Some(Self {
                plan: SearchPlan::Exact(query),
                min_match_bytes: query.len(),
                max_match_bytes: query.len(),
            });
        }
        if query.is_ascii() {
            let lower: Vec<u8> = query.bytes().map(|b| b.to_ascii_lowercase()).collect();
            let has_sk = lower.iter().any(|&b| b == b's' || b == b'k');
            let max_match_bytes: usize = lower
                .iter()
                .map(|&b| match b {
                    b'k' => 3,
                    b's' => 2,
                    _ => 1,
                })
                .sum();
            let min_match_bytes = lower.len();
            let max_overlap = max_match_bytes.saturating_sub(1);
            return Some(Self {
                plan: SearchPlan::AsciiCi {
                    lower,
                    has_sk,
                    folded: OnceCell::new(),
                    rev_folded: OnceCell::new(),
                    max_overlap,
                },
                min_match_bytes,
                max_match_bytes,
            });
        }
        let folded: Vec<char> = query.chars().map(simple_case_fold).collect();
        let lps = build_kmp_lps(&folded);
        let max_match_bytes: usize = folded.iter().map(|&c| max_folded_utf8_len(c)).sum();
        let min_match_bytes: usize = folded.iter().map(|&c| min_folded_utf8_len(c)).sum();
        let max_overlap = max_match_bytes.saturating_sub(1);
        Some(Self {
            plan: SearchPlan::UnicodeFolded {
                folded,
                lps,
                rev_folded: OnceCell::new(),
                max_overlap,
            },
            min_match_bytes,
            max_match_bytes,
        })
    }

    fn max_overlap(&self) -> usize {
        match &self.plan {
            SearchPlan::Exact(s) => s.len().saturating_sub(1),
            SearchPlan::AsciiCi { max_overlap, .. } | SearchPlan::UnicodeFolded { max_overlap, .. } => {
                *max_overlap
            }
        }
    }
}

const LO_BITS: u64 = 0x0101_0101_0101_0101;
const HI_BITS: u64 = 0x8080_8080_8080_8080;

#[inline]
fn has_zero_byte(v: u64) -> u64 {
    v.wrapping_sub(LO_BITS) & !v & HI_BITS
}

#[inline]
fn byte_matches_ci(b: u8, lo: u8, is_alpha: bool) -> bool {
    if is_alpha { (b | 0x20) == lo } else { b == lo }
}

fn find_byte_dir<const REV: bool>(hay: &[u8], lo: u8, is_alpha: bool) -> Option<usize> {
    let or_mask = if is_alpha { 0x2020_2020_2020_2020 } else { 0 };
    let target = u64::from(lo) * LO_BITS;
    if REV {
        let (rem, chunks) = hay.as_rchunks::<8>();
        let mut end = hay.len();
        for &chunk in chunks.iter().rev() {
            end -= 8;
            // Big-endian byte order puts chunk[7] in byte 0 so trailing_zeros finds the
            // rightmost true zero without false borrows from lower-index zero bytes.
            let word = u64::from_be_bytes(chunk);
            let m = has_zero_byte((word | or_mask) ^ target);
            if m != 0 {
                return Some(end + 7 - (m.trailing_zeros() / 8) as usize);
            }
        }
        for i in (0..rem.len()).rev() {
            if byte_matches_ci(rem[i], lo, is_alpha) {
                return Some(i);
            }
        }
        None
    } else {
        let (chunks, rem) = hay.as_chunks::<8>();
        let mut off = 0usize;
        for &chunk in chunks {
            let word = u64::from_le_bytes(chunk);
            let m = has_zero_byte((word | or_mask) ^ target);
            if m != 0 {
                return Some(off + (m.trailing_zeros() / 8) as usize);
            }
            off += 8;
        }
        for (i, &b) in rem.iter().enumerate() {
            if byte_matches_ci(b, lo, is_alpha) {
                return Some(off + i);
            }
        }
        None
    }
}

fn kmp_ascii_ci<const REV: bool>(hay: &[u8], lower: &[u8]) -> Option<usize> {
    let m = lower.len();
    if m == 0 || hay.len() < m {
        return None;
    }
    let pat: Vec<u8> = if REV {
        lower.iter().rev().copied().collect()
    } else {
        lower.to_vec()
    };
    let lps = build_kmp_lps(&pat);
    let mut j = 0usize;
    let n = hay.len();
    for step in 0..n {
        let b = if REV { hay[n - 1 - step] } else { hay[step] }.to_ascii_lowercase();
        while j > 0 && b != pat[j] {
            j = lps[j - 1];
        }
        if b == pat[j] {
            j += 1;
            if j == m {
                return Some(if REV { n - 1 - step } else { step + 1 - m });
            }
        }
    }
    None
}

#[inline]
fn pick_ascii_anchor(lower: &[u8]) -> usize {
    lower
        .iter()
        .position(|&b| !matches!(b, b' ' | b'e' | b'a' | b't' | b'o' | b'i' | b'n'))
        .unwrap_or(0)
}

fn find_ascii_ci_dir<const REV: bool>(hay: &[u8], lower: &[u8]) -> Option<usize> {
    let m = lower.len();
    if m == 0 || hay.len() < m {
        return None;
    }
    let anchor = pick_ascii_anchor(lower);
    let anchor_b = lower[anchor];
    let is_alpha = anchor_b.is_ascii_lowercase();
    if m == 1 {
        return find_byte_dir::<REV>(hay, anchor_b, is_alpha);
    }

    let mut lo = 0usize;
    let mut hi = hay.len() - m + 1;
    let mut work = 0usize;
    let work_limit = hay.len().saturating_mul(2).saturating_add(256);

    while lo < hi {
        let scan = &hay[lo + anchor..hi + anchor];
        let rel = find_byte_dir::<REV>(scan, anchor_b, is_alpha)?;
        let cand = lo + rel;
        let slice = &hay[cand..cand + m];
        let mut matched = true;
        if slice[0].to_ascii_lowercase() != lower[0]
            || slice[m - 1].to_ascii_lowercase() != lower[m - 1]
        {
            work += 2;
            matched = false;
        } else {
            for k in 1..m - 1 {
                work += 1;
                if slice[k].to_ascii_lowercase() != lower[k] {
                    matched = false;
                    break;
                }
            }
        }
        if matched {
            return Some(cand);
        }
        if REV {
            hi = cand;
        } else {
            lo = cand + 1;
        }
        if work > work_limit && lo < hi {
            return kmp_ascii_ci::<REV>(&hay[lo..hi + m - 1], lower).map(|r| lo + r);
        }
    }
    None
}

fn rfind_exact_slice(hay: &str, needle: &str, max_start_excl: usize) -> Option<usize> {
    let m = needle.len();
    if m == 0 || max_start_excl == 0 || hay.len() < m {
        return None;
    }
    let last_start = (hay.len() - m).min(max_start_excl - 1);
    let fb_end = hay.floor_char_boundary(last_start + m);
    if fb_end < m {
        return None;
    }
    hay[..fb_end].rfind(needle)
}

fn rfind_unicode_folded_slice(
    hay: &str,
    rev_pat: &[char],
    lps_rev: &[usize],
    ring: &mut Vec<usize>,
    max_start_excl: usize,
) -> Option<(usize, usize)> {
    let m = rev_pat.len();
    if m == 0 || max_start_excl == 0 || hay.is_empty() {
        return None;
    }
    if ring.len() < m {
        ring.resize(m, 0);
    }
    let mut j = 0usize;
    for (step, (byte_pos, ch)) in hay.char_indices().rev().enumerate() {
        ring[step % m] = byte_pos + ch.len_utf8();
        let fc = simple_case_fold(ch);
        while j > 0 && fc != rev_pat[j] {
            j = lps_rev[j - 1];
        }
        if fc == rev_pat[j] {
            j += 1;
            if j == m {
                let start = byte_pos;
                let end = ring[(step + 1) % m];
                if start < max_start_excl {
                    return Some((start, end));
                }
                j = lps_rev[j - 1];
            }
        }
    }
    None
}

enum ScanControl {
    Continue,
    Stop,
    Cancelled,
}

#[derive(Clone, Copy)]
struct SliceScan<'a> {
    sub: &'a str,
    sub_base: usize,
    max_abs_start_excl: usize,
    overlapping: bool,
    cancel: Option<(&'a AtomicU64, u64)>,
}

fn scan_fixed_matches(
    scan: SliceScan<'_>,
    m: usize,
    mut find_next: impl FnMut(&str) -> Option<usize>,
    on_match: &mut impl FnMut(usize, usize) -> ScanControl,
) -> ScanControl {
    let mut off = 0usize;
    let mut matches_seen = 0usize;
    while off + m <= scan.sub.len() && scan.sub_base + off < scan.max_abs_start_excl {
        let Some(rel) = find_next(&scan.sub[off..]) else {
            break;
        };
        let ms = scan.sub_base + off + rel;
        if ms >= scan.max_abs_start_excl {
            break;
        }
        match on_match(ms, ms + m) {
            ScanControl::Continue => {}
            other => return other,
        }
        matches_seen += 1;
        if (matches_seen & MATCH_CANCEL_POLL_MASK) == 0 && is_cancelled(scan.cancel) {
            return ScanControl::Cancelled;
        }
        off = if scan.overlapping {
            let step = scan.sub[off + rel..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
            off + rel + step
        } else {
            off + rel + m
        };
    }
    ScanControl::Continue
}

fn scan_slice_forward(
    plan: &SearchPlan<'_>,
    scan: SliceScan<'_>,
    min_abs_start: usize,
    ring: &mut Vec<usize>,
    on_match: &mut impl FnMut(usize, usize) -> ScanControl,
) -> ScanControl {
    let start_rel = min_abs_start.saturating_sub(scan.sub_base);
    if start_rel >= scan.sub.len() || scan.sub_base + start_rel >= scan.max_abs_start_excl {
        return ScanControl::Continue;
    }
    let start_rel = scan.sub.ceil_char_boundary(start_rel);
    if start_rel >= scan.sub.len() || scan.sub_base + start_rel >= scan.max_abs_start_excl {
        return ScanControl::Continue;
    }
    let sub = &scan.sub[start_rel..];
    let slice = SliceScan {
        sub,
        sub_base: scan.sub_base + start_rel,
        ..scan
    };

    match plan {
        SearchPlan::Exact(needle) => {
            scan_fixed_matches(slice, needle.len(), |s| s.find(needle), on_match)
        }
        SearchPlan::AsciiCi { lower, has_sk, .. } if !*has_sk || sub.is_ascii() => {
            scan_fixed_matches(
                slice,
                lower.len(),
                |s| find_ascii_ci_dir::<false>(s.as_bytes(), lower),
                on_match,
            )
        }
        _ => {
            let (folded, lps) = plan.folded_pat();
            scan_unicode_folded_slice(slice, folded, lps, ring, on_match)
        }
    }
}

fn scan_unicode_folded_slice(
    scan: SliceScan<'_>,
    folded: &[char],
    lps: &[usize],
    ring: &mut Vec<usize>,
    on_match: &mut impl FnMut(usize, usize) -> ScanControl,
) -> ScanControl {
    let m = folded.len();
    if ring.len() < m {
        ring.resize(m, 0);
    }
    let mut j = 0usize;
    let mut matches_seen = 0usize;

    for (char_idx, (byte_pos, ch)) in scan.sub.char_indices().enumerate() {
        ring[char_idx % m] = byte_pos;
        let fc = simple_case_fold(ch);
        while j > 0 && fc != folded[j] {
            j = lps[j - 1];
        }
        if fc == folded[j] {
            j += 1;
            if j == m {
                let start_rel = ring[(char_idx + 1) % m];
                let ms = scan.sub_base + start_rel;
                if ms >= scan.max_abs_start_excl {
                    return ScanControl::Continue;
                }
                let me = scan.sub_base + byte_pos + ch.len_utf8();
                match on_match(ms, me) {
                    ScanControl::Continue => {}
                    other => return other,
                }
                matches_seen += 1;
                if (matches_seen & MATCH_CANCEL_POLL_MASK) == 0 && is_cancelled(scan.cancel) {
                    return ScanControl::Cancelled;
                }
                j = if scan.overlapping { lps[j - 1] } else { 0 };
            }
        }
    }
    ScanControl::Continue
}

fn rfind_slice(
    plan: &SearchPlan<'_>,
    hay: &str,
    abs_base: usize,
    max_abs_start_excl: usize,
    ring: &mut Vec<usize>,
) -> Option<(usize, usize)> {
    if max_abs_start_excl <= abs_base || hay.is_empty() {
        return None;
    }
    let max_rel = max_abs_start_excl.saturating_sub(abs_base);
    match plan {
        SearchPlan::Exact(needle) => {
            let s = rfind_exact_slice(hay, needle, max_rel)?;
            Some((abs_base + s, abs_base + s + needle.len()))
        }
        SearchPlan::AsciiCi { lower, has_sk, .. } if !*has_sk || hay.is_ascii() => {
            let m = lower.len();
            if m == 0 || max_rel == 0 || hay.len() < m {
                return None;
            }
            let last_start = (hay.len() - m).min(max_rel - 1);
            let s = find_ascii_ci_dir::<true>(&hay.as_bytes()[..last_start + m], lower)?;
            Some((abs_base + s, abs_base + s + m))
        }
        _ => {
            let (rev_pat, lps_rev) = plan.rev_folded_pat();
            let (s, e) = rfind_unicode_folded_slice(hay, rev_pat, lps_rev, ring, max_rel)?;
            Some((abs_base + s, abs_base + e))
        }
    }
}

fn scan_rope_forward(
    rope: &Rope,
    compiled: &CompiledQuery<'_>,
    range: Range<usize>,
    max_abs_start_excl: usize,
    overlapping: bool,
    cancel: Option<(&AtomicU64, u64)>,
    mut on_match: impl FnMut(usize, usize) -> ScanControl,
) -> ScanControl {
    if range.start >= range.end || range.start >= max_abs_start_excl {
        return ScanControl::Continue;
    }
    let max_overlap = compiled.max_overlap();
    let mut seam = String::new();
    let mut ring = Vec::new();
    let mut seam_abs_start = range.start;
    let mut min_next_start = range.start;
    let mut abs_pos = range.start;

    let mut scan = |hay: &str, base: usize, limit: usize| -> ScanControl {
        scan_slice_forward(
            &compiled.plan,
            SliceScan {
                sub: hay,
                sub_base: base,
                max_abs_start_excl: limit,
                overlapping,
                cancel,
            },
            min_next_start,
            &mut ring,
            &mut |s, e| {
                if !overlapping {
                    min_next_start = e;
                }
                on_match(s, e)
            },
        )
    };

    for chunk in rope.chunks_in_range(range) {
        let mut c_off = 0usize;
        while c_off < chunk.len() {
            if is_cancelled(cancel) {
                return ScanControl::Cancelled;
            }
            let step_end = if chunk.len() - c_off > SEARCH_STEP_BYTES {
                chunk.floor_char_boundary(c_off + SEARCH_STEP_BYTES)
            } else {
                chunk.len()
            };
            let piece = &chunk[c_off..step_end];
            let piece_start = abs_pos;
            c_off = step_end;
            abs_pos += piece.len();

            if piece.len() < max_overlap {
                if seam.is_empty() {
                    seam_abs_start = piece_start;
                }
                seam.push_str(piece);
                if seam.len() >= SEARCH_STEP_BYTES + max_overlap {
                    let cut = seam.floor_char_boundary(seam.len() - max_overlap);
                    let ctrl = scan(&seam, seam_abs_start, max_abs_start_excl.min(seam_abs_start + cut));
                    if !matches!(ctrl, ScanControl::Continue) {
                        return ctrl;
                    }
                    seam.drain(..cut);
                    seam_abs_start += cut;
                }
                continue;
            }

            if !seam.is_empty() {
                if max_overlap > 0 {
                    let take = piece.ceil_char_boundary(max_overlap.min(piece.len()));
                    seam.push_str(&piece[..take]);
                }
                let ctrl = scan(&seam, seam_abs_start, max_abs_start_excl.min(piece_start));
                if !matches!(ctrl, ScanControl::Continue) {
                    return ctrl;
                }
                seam.clear();
            }

            if piece_start >= max_abs_start_excl {
                return ScanControl::Continue;
            }
            let ctrl = scan(piece, piece_start, max_abs_start_excl);
            if !matches!(ctrl, ScanControl::Continue) {
                return ctrl;
            }

            if max_overlap > 0 {
                let tail_off = piece.floor_char_boundary(piece.len() - max_overlap);
                seam.push_str(&piece[tail_off..]);
                seam_abs_start = piece_start + tail_off;
            }
        }
    }

    if !seam.is_empty() && seam_abs_start < max_abs_start_excl {
        return scan(&seam, seam_abs_start, max_abs_start_excl);
    }
    ScanControl::Continue
}

enum RfindOutcome {
    Found(usize, usize),
    NotFound,
    Cancelled,
}

fn rfind_rope_range(
    rope: &Rope,
    compiled: &CompiledQuery<'_>,
    range: Range<usize>,
    max_abs_start_excl: usize,
    cancel: Option<(&AtomicU64, u64)>,
) -> RfindOutcome {
    if range.start >= range.end || range.start >= max_abs_start_excl {
        return RfindOutcome::NotFound;
    }
    let max_overlap = compiled.max_overlap();
    let mut seam = String::new();
    let mut stitch = String::new();
    let mut ring = Vec::new();
    let mut seam_abs_start = range.end;
    let mut abs_end = range.end;

    for chunk in rope.chunks_in_range_rev(range) {
        let mut c_end = chunk.len();
        while c_end > 0 {
            if is_cancelled(cancel) {
                return RfindOutcome::Cancelled;
            }
            let c_start = if c_end > SEARCH_STEP_BYTES {
                chunk.ceil_char_boundary(c_end - SEARCH_STEP_BYTES)
            } else {
                0
            };
            let piece = &chunk[c_start..c_end];
            let piece_end = abs_end;
            let piece_start = piece_end - piece.len();
            c_end = c_start;
            abs_end = piece_start;

            if piece.len() < max_overlap {
                stitch.clear();
                stitch.reserve(piece.len() + seam.len());
                stitch.push_str(piece);
                stitch.push_str(&seam);
                std::mem::swap(&mut seam, &mut stitch);
                seam_abs_start = piece_start;

                if seam.len() >= SEARCH_STEP_BYTES + max_overlap {
                    if let Some((s, e)) = rfind_slice(
                        &compiled.plan,
                        &seam,
                        seam_abs_start,
                        max_abs_start_excl,
                        &mut ring,
                    ) {
                        return RfindOutcome::Found(s, e);
                    }
                    let keep = seam.ceil_char_boundary(max_overlap.min(seam.len()));
                    seam.truncate(keep);
                }
                continue;
            }

            if !seam.is_empty() {
                let tail_off = piece.floor_char_boundary(piece.len() - max_overlap);
                stitch.clear();
                stitch.reserve((piece.len() - tail_off) + seam.len());
                stitch.push_str(&piece[tail_off..]);
                stitch.push_str(&seam);
                let stitch_base = piece_start + tail_off;
                if let Some((s, e)) = rfind_slice(
                    &compiled.plan,
                    &stitch,
                    stitch_base,
                    max_abs_start_excl,
                    &mut ring,
                ) {
                    return RfindOutcome::Found(s, e);
                }
                seam.clear();
            }

            if piece_start < max_abs_start_excl
                && let Some((s, e)) = rfind_slice(
                    &compiled.plan,
                    piece,
                    piece_start,
                    max_abs_start_excl,
                    &mut ring,
                )
            {
                return RfindOutcome::Found(s, e);
            }

            if max_overlap > 0 {
                let keep = piece.ceil_char_boundary(max_overlap.min(piece.len()));
                seam.push_str(&piece[..keep]);
                seam_abs_start = piece_start;
            }
        }
    }

    if !seam.is_empty()
        && let Some((s, e)) = rfind_slice(
            &compiled.plan,
            &seam,
            seam_abs_start,
            max_abs_start_excl,
            &mut ring,
        )
    {
        return RfindOutcome::Found(s, e);
    }
    RfindOutcome::NotFound
}

pub(crate) fn rope_range_matches_query(
    rope: &Rope,
    range: Range<usize>,
    query: &str,
    match_case: bool,
) -> bool {
    let Some(compiled) = CompiledQuery::new(query, match_case) else {
        return false;
    };
    let len = rope.len_bytes();
    if range.start > len
        || range.end > len
        || range.start > range.end
        || rope.snap_char_floor(range.start) != range.start
        || rope.snap_char_floor(range.end) != range.end
    {
        return false;
    }
    let rlen = range.end - range.start;
    if rlen < compiled.min_match_bytes || rlen > compiled.max_match_bytes {
        return false;
    }
    if match_case {
        return rope.range_eq_str(range, query);
    }
    let mut q_chars = query.chars().map(simple_case_fold);
    for chunk in rope.chunks_in_range(range) {
        for ch in chunk.chars() {
            if q_chars.next() != Some(simple_case_fold(ch)) {
                return false;
            }
        }
    }
    q_chars.next().is_none()
}

fn find_first_forward(
    rope: &Rope,
    compiled: &CompiledQuery<'_>,
    range: Range<usize>,
    max_start_excl: usize,
    wrapped: bool,
    cancel: Option<(&AtomicU64, u64)>,
) -> SearchOutcome {
    let mut found = None;
    let ctrl = scan_rope_forward(rope, compiled, range, max_start_excl, true, cancel, |start, end| {
        found = Some(SearchMatch { start, end, wrapped });
        ScanControl::Stop
    });
    if matches!(ctrl, ScanControl::Cancelled) {
        SearchOutcome::Cancelled
    } else if let Some(m) = found {
        SearchOutcome::Found(m)
    } else {
        SearchOutcome::NotFound
    }
}

pub(crate) fn find_in_rope(
    rope: &Rope,
    query: &str,
    from: usize,
    forward: bool,
    match_case: bool,
    wrap_around: bool,
    cancel: Option<(&AtomicU64, u64)>,
) -> SearchOutcome {
    let Some(compiled) = CompiledQuery::new(query, match_case) else {
        return SearchOutcome::NotFound;
    };
    let len = rope.len_bytes();
    if len < compiled.min_match_bytes {
        return SearchOutcome::NotFound;
    }
    let from = rope.snap_char_floor(from.min(len));
    let overlap_end = rope.snap_char_ceil(from.saturating_add(compiled.max_match_bytes).min(len));

    if forward {
        match find_first_forward(rope, &compiled, from..len, len, false, cancel) {
            SearchOutcome::NotFound => {}
            other => return other,
        }
        if !wrap_around || from == 0 {
            return SearchOutcome::NotFound;
        }
        find_first_forward(rope, &compiled, 0..overlap_end, from, true, cancel)
    } else {
        if from > 0 {
            match rfind_rope_range(rope, &compiled, 0..overlap_end, from, cancel) {
                RfindOutcome::Cancelled => return SearchOutcome::Cancelled,
                RfindOutcome::Found(start, end) => {
                    return SearchOutcome::Found(SearchMatch {
                        start,
                        end,
                        wrapped: false,
                    });
                }
                RfindOutcome::NotFound => {}
            }
        }
        if !wrap_around || from >= len {
            return SearchOutcome::NotFound;
        }
        match rfind_rope_range(rope, &compiled, from..len, len, cancel) {
            RfindOutcome::Cancelled => SearchOutcome::Cancelled,
            RfindOutcome::Found(start, end) => SearchOutcome::Found(SearchMatch {
                start,
                end,
                wrapped: true,
            }),
            RfindOutcome::NotFound => SearchOutcome::NotFound,
        }
    }
}

fn replace_all_in_rope_with_limit(
    rope: &Rope,
    query: &str,
    replacement: &str,
    orig_head: usize,
    match_case: bool,
    cancel: Option<(&AtomicU64, u64)>,
    max_file_bytes: usize,
) -> ReplaceAllOutcome {
    let orig_len = rope.len_bytes();
    let clamped_head = rope.snap_char_floor(orig_head.min(orig_len));
    let noop = |count: usize| {
        ReplaceAllOutcome::Done(ReplaceAllOutput {
            rope: rope.clone(),
            count,
            any_changed: false,
            new_head: clamped_head,
            allocated_bytes: 0,
            first_changed_line: 0,
            before_last_line: 0,
            after_last_line: 0,
        })
    };

    let Some(compiled) = CompiledQuery::new(query, match_case) else {
        return noop(0);
    };
    if orig_len < compiled.min_match_bytes {
        return noop(0);
    }
    if match_case && query == replacement {
        let mut count = 0usize;
        let ctrl = scan_rope_forward(rope, &compiled, 0..orig_len, orig_len, false, cancel, |_, _| {
            count += 1;
            ScanControl::Continue
        });
        if matches!(ctrl, ScanControl::Cancelled) {
            return ReplaceAllOutcome::Cancelled;
        }
        return noop(count);
    }

    let limit = max_file_bytes.max(orig_len);
    let always_grows = replacement.len() > compiled.max_match_bytes;
    let mut builder = RopeBuilder::new();
    let mut cursor = 0usize;
    let mut out_len = 0usize;
    let mut count = 0usize;
    let mut any_changed = false;
    let mut new_head = clamped_head;
    let mut head_mapped = false;
    let mut first_changed_start: Option<usize> = None;
    let mut last_changed_end_before = 0usize;
    let mut last_changed_end_after = 0usize;
    let mut too_large = false;

    let ctrl = scan_rope_forward(
        rope,
        &compiled,
        0..orig_len,
        orig_len,
        false,
        cancel,
        |ms, me| {
            let gap = ms - cursor;
            let next_out_len = out_len.saturating_add(gap).saturating_add(replacement.len());
            if next_out_len > limit
                || (always_grows && next_out_len.saturating_add(orig_len - me) > limit)
            {
                too_large = true;
                return ScanControl::Stop;
            }
            if !head_mapped {
                if clamped_head <= ms {
                    new_head = out_len + (clamped_head - cursor);
                    head_mapped = true;
                } else if clamped_head <= me {
                    new_head = next_out_len;
                    head_mapped = true;
                }
            }
            let changed = !rope.range_eq_str(ms..me, replacement);
            count += 1;
            if changed {
                if !any_changed {
                    first_changed_start = Some(ms);
                    any_changed = true;
                    builder.append_rope_range(rope, 0..ms);
                } else {
                    builder.append_rope_range(rope, cursor..ms);
                }
                last_changed_end_before = me;
                last_changed_end_after = next_out_len;
            } else if any_changed {
                builder.append_rope_range(rope, cursor..ms);
            }
            if any_changed {
                builder.append(replacement);
            }
            cursor = me;
            out_len = next_out_len;
            ScanControl::Continue
        },
    );

    if matches!(ctrl, ScanControl::Cancelled) {
        return ReplaceAllOutcome::Cancelled;
    }
    if too_large {
        return ReplaceAllOutcome::TooLarge;
    }
    if !any_changed {
        return noop(count);
    }

    let tail = orig_len - cursor;
    if out_len.saturating_add(tail) > limit {
        return ReplaceAllOutcome::TooLarge;
    }
    if !head_mapped {
        new_head = out_len + clamped_head.saturating_sub(cursor);
    }
    if cursor < orig_len {
        builder.append_rope_range(rope, cursor..orig_len);
    }
    let allocated_bytes = builder.allocated_bytes();
    let out_rope = builder.finish();
    let first_changed_line = rope.byte_to_line(first_changed_start.unwrap());
    let before_last_line = rope.byte_to_line(last_changed_end_before);
    let after_last_line = out_rope.byte_to_line(last_changed_end_after);

    ReplaceAllOutcome::Done(ReplaceAllOutput {
        rope: out_rope,
        count,
        any_changed: true,
        new_head,
        allocated_bytes,
        first_changed_line,
        before_last_line,
        after_last_line,
    })
}

pub(crate) fn replace_all_in_rope(
    rope: &Rope,
    query: &str,
    replacement: &str,
    orig_head: usize,
    match_case: bool,
    cancel: Option<(&AtomicU64, u64)>,
) -> ReplaceAllOutcome {
    replace_all_in_rope_with_limit(
        rope,
        query,
        replacement,
        orig_head,
        match_case,
        cancel,
        MAX_DOCUMENT_BYTES,
    )
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::rope::SLAB_BYTES;

    #[test]
    fn query_cap_cross_seam_kelvin_and_rfind_edges() {
        let rope = Rope::from_str("hello world");
        let over = "a".repeat(MAX_SEARCH_QUERY_BYTES + 1);
        assert_eq!(find_in_rope(&rope, &over, 0, true, false, true, None), SearchOutcome::NotFound);
        assert_eq!(find_in_rope(&rope, &over, 0, false, true, true, None), SearchOutcome::NotFound);
        assert!(!rope_range_matches_query(&rope, 0..5, &over, false));
        match replace_all_in_rope(&rope, &over, "x", 0, false, None) {
            ReplaceAllOutcome::Done(out) => {
                assert_eq!(out.count, 0);
                assert!(!out.any_changed);
            }
            _ => panic!("expected noop Done for > 16 KiB query"),
        }

        // rfind_exact_slice edge cases (max_rel == 0, hay.len() < m, mid-UTF-8 truncation).
        assert_eq!(rfind_exact_slice("abc", "a", 0), None);
        assert_eq!(rfind_exact_slice("ab", "abc", 2), None);
        assert_eq!(rfind_exact_slice("a😀b", "a", 2), Some(0));
        assert_eq!(rfind_exact_slice("a😀b", "😀", 2), Some(1));

        // Cross-seam "kka" <-> "\u{212A}\u{212A}a" across an 8 KiB leaf seam and a 512 KiB slab seam.
        let mut s_leaf = "x".repeat(8190);
        let seam_start = s_leaf.len();
        s_leaf.push_str("\u{212A}\u{212A}a");
        let seam_end = s_leaf.len();
        s_leaf.push_str(&"y".repeat(2000));
        let r_leaf = Rope::from_str(&s_leaf);
        assert_eq!(
            find_in_rope(&r_leaf, "kka", 0, true, false, false, None),
            SearchOutcome::Found(SearchMatch {
                start: seam_start,
                end: seam_end,
                wrapped: false,
            })
        );
        // Backward with inside-match overlap (from inside the match!)
        assert_eq!(
            find_in_rope(&r_leaf, "kka", seam_start + 3, false, false, false, None),
            SearchOutcome::Found(SearchMatch {
                start: seam_start,
                end: seam_end,
                wrapped: false,
            })
        );

        // 512 KiB slab seam with \u{212A} before seam and \u{212A}a after seam.
        let mut slab1 = "z".repeat(SLAB_BYTES - 3);
        let slab_m_start = slab1.len();
        slab1.push('\u{212A}');
        assert_eq!(slab1.len(), SLAB_BYTES);
        let mut slab2 = String::with_capacity(SLAB_BYTES);
        slab2.push_str("\u{212A}a");
        slab2.push_str(&"z".repeat(SLAB_BYTES - 4));
        let mut b = RopeBuilder::new();
        b.append(&slab1);
        b.append(&slab2);
        let r_slab = b.finish();
        assert_eq!(
            find_in_rope(&r_slab, "kka", 0, true, false, false, None),
            SearchOutcome::Found(SearchMatch {
                start: slab_m_start,
                end: slab_m_start + 7,
                wrapped: false,
            })
        );
        assert_eq!(
            find_in_rope(&r_slab, "kka", r_slab.len_bytes(), false, false, false, None),
            SearchOutcome::Found(SearchMatch {
                start: slab_m_start,
                end: slab_m_start + 7,
                wrapped: false,
            })
        );
    }

    #[test]
    fn changed_only_line_bounds_sparse_reuse_and_limits() {
        // Case-insensitive matches already identical to replacement -> count > 0, any_changed = false.
        let doc = "foo\nline1\nfoo\nline3\nfoo\n";
        let rope = Rope::from_str(doc);
        match replace_all_in_rope(&rope, "FOO", "foo", 0, false, None) {
            ReplaceAllOutcome::Done(out) => {
                assert_eq!(out.count, 3);
                assert!(!out.any_changed);
            }
            _ => panic!("expected Done"),
        }
        // Only line 2 changes when lines 0 and 4 already match replacement "FOO" exactly:
        let doc2 = "FOO\nline1\nfoo\nline3\nFOO\n";
        let rope2 = Rope::from_str(doc2);
        match replace_all_in_rope(&rope2, "foo", "FOO", 0, false, None) {
            ReplaceAllOutcome::Done(out) => {
                assert_eq!(out.count, 3);
                assert!(out.any_changed);
                assert_eq!(out.first_changed_line, 2);
                assert_eq!(out.before_last_line, 2);
                assert_eq!(out.after_last_line, 2);
                assert_eq!(out.rope.to_string(), "FOO\nline1\nFOO\nline3\nFOO\n");
            }
            _ => panic!("expected Done"),
        }
        // Multi-line expansion bounds: line 2 expands into lines 2..=4.
        let doc3 = "line0\nline1\nfoo\nline3\n";
        let rope3 = Rope::from_str(doc3);
        match replace_all_in_rope(&rope3, "foo", "a\nb\nc", 0, true, None) {
            ReplaceAllOutcome::Done(out) => {
                assert_eq!(out.count, 1);
                assert!(out.any_changed);
                assert_eq!(out.first_changed_line, 2);
                assert_eq!(out.before_last_line, 2);
                assert_eq!(out.after_last_line, 4);
            }
            _ => panic!("expected Done"),
        }

        // Sparse slab reuse: 2 matches inside a 512 KiB slab allocate < 16 KiB.
        let mut big = "a".repeat(SLAB_BYTES);
        big.replace_range(160_000..160_003, "XYZ");
        big.replace_range(340_000..340_003, "XYZ");
        let mut b = RopeBuilder::new();
        b.append(&big);
        let big_rope = b.finish();
        match replace_all_in_rope(&big_rope, "xyz", "123", 160_001, false, None) {
            ReplaceAllOutcome::Done(out) => {
                assert_eq!(out.count, 2);
                assert!(out.any_changed);
                assert_eq!(out.new_head, 160_003);
                assert!(out.allocated_bytes < 16 * 1024, "alloc={}", out.allocated_bytes);
            }
            _ => panic!("expected Done"),
        }

        // Expansion past limit returns TooLarge; shrinking past limit succeeds.
        let r = Rope::from_str("aaaa");
        assert!(matches!(
            replace_all_in_rope_with_limit(&r, "a", "bb", 0, true, None, 6),
            ReplaceAllOutcome::TooLarge
        ));
        match replace_all_in_rope_with_limit(&r, "aa", "b", 0, true, None, 2) {
            ReplaceAllOutcome::Done(out) => {
                assert_eq!(out.rope.to_string(), "bb");
            }
            _ => panic!("shrinking on oversized doc must succeed"),
        }
    }

    #[test]
    fn overlapping_wrap_around_and_mid_utf8_range_match() {
        let r = Rope::from_str("ababa");
        assert_eq!(
            find_in_rope(&r, "aba", 0, true, true, true, None),
            SearchOutcome::Found(SearchMatch { start: 0, end: 3, wrapped: false })
        );
        assert_eq!(
            find_in_rope(&r, "aba", 1, true, true, true, None),
            SearchOutcome::Found(SearchMatch { start: 2, end: 5, wrapped: false })
        );
        assert_eq!(
            find_in_rope(&r, "aba", 3, true, true, true, None),
            SearchOutcome::Found(SearchMatch { start: 0, end: 3, wrapped: true })
        );
        assert_eq!(
            find_in_rope(&r, "aba", 2, false, true, true, None),
            SearchOutcome::Found(SearchMatch { start: 0, end: 3, wrapped: false })
        );
        assert_eq!(
            find_in_rope(&r, "aba", 1, false, true, true, None),
            SearchOutcome::Found(SearchMatch { start: 0, end: 3, wrapped: false })
        );
        assert_eq!(
            find_in_rope(&r, "aba", 0, false, true, true, None),
            SearchOutcome::Found(SearchMatch { start: 2, end: 5, wrapped: true })
        );

        // Mid-UTF-8 indices must return false without panicking.
        let emo = Rope::from_str("a😀b");
        assert!(!rope_range_matches_query(&emo, 2..5, "😀", false));
        assert!(!rope_range_matches_query(&emo, 1..3, "x", true));
        assert!(!rope_range_matches_query(&emo, Range { start: 4, end: 1 }, "a", false));
        assert!(rope_range_matches_query(&emo, 1..5, "😀", false));
    }

}
