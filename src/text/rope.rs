use std::borrow::Cow;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use crate::platform::mem::{OFFLOAD_DROP_BYTES, PageBuf, offload_drop, should_offload_drop};
use crate::text::uax29;

pub(crate) const SLAB_BYTES: usize = 512 * 1024;
pub(crate) const SPARSE_REUSE_MIN_BYTES: usize = 128 * 1024;
pub(crate) const SNAPSHOT_THRESHOLD_BYTES: usize = 64 * 1024;

const SLAB_MIN_BYTES: usize = 64 * 1024;
const SLAB_SPLIT_TRIGGER_BYTES: usize = 8196;
const SLAB_SPLIT_BALANCED_BYTES: usize = 12288;
const SPARSE_SPINE_ACCOUNT_BYTES: usize = 4096;
const LEAF_BUILD_BYTES: usize = 8192;
const LEAF_MAX_BYTES: usize = 16384;
const DETACH_BYTES: usize = 4096;
const MAX_CHILDREN: usize = 16;
const MIN_CHILDREN: usize = 8;
const MAX_TREE_DEPTH: usize = 12;

const WORD_WINDOW_STEPS: [usize; 3] = [4096, 32 * 1024, 256 * 1024];
const WORD_WINDOW_MARGIN: usize = 16;
const MAX_GRAPHEME_SCAN_BYTES: usize = 64 * 1024;

pub(crate) fn utf16_units_to_utf8_offset(s: &str, u16_pos: usize) -> usize {
    let mut u16_count = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        if u16_count >= u16_pos {
            return byte_idx;
        }
        u16_count += ch.len_utf16();
    }
    s.len()
}

pub(crate) fn ranges_eq(a: &Rope, ra: Range<usize>, b: &Rope, rb: Range<usize>) -> bool {
    let la = a.len_bytes();
    let lb = b.len_bytes();
    if ra.start > la
        || ra.end > la
        || ra.start > ra.end
        || rb.start > lb
        || rb.end > lb
        || rb.start > rb.end
        || ra.end - ra.start != rb.end - rb.start
        || a.snap_char_floor(ra.start) != ra.start
        || a.snap_char_floor(ra.end) != ra.end
        || b.snap_char_floor(rb.start) != rb.start
        || b.snap_char_floor(rb.end) != rb.end
    {
        return false;
    }
    if ra.start == ra.end {
        return true;
    }
    let mut ia = a.chunks_in_range(ra);
    let mut ib = b.chunks_in_range(rb);
    let mut sa: &[u8] = &[];
    let mut sb: &[u8] = &[];
    loop {
        if sa.is_empty() {
            match ia.next() {
                Some(c) => sa = c.as_bytes(),
                None => return sb.is_empty() && ib.next().is_none(),
            }
        }
        if sb.is_empty() {
            match ib.next() {
                Some(c) => sb = c.as_bytes(),
                None => return false,
            }
        }
        let n = sa.len().min(sb.len());
        if sa[..n] != sb[..n] {
            return false;
        }
        sa = &sa[n..];
        sb = &sb[n..];
    }
}

pub(crate) fn normalize_line_endings_lf_cow(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct TextInfo {
    bytes: usize,
    chars: usize,
    newlines: usize,
}

impl TextInfo {
    fn add(self, other: Self) -> Self {
        Self {
            bytes: self.bytes + other.bytes,
            chars: self.chars + other.chars,
            newlines: self.newlines + other.newlines,
        }
    }

    fn sub(self, other: Self) -> Self {
        Self {
            bytes: self.bytes - other.bytes,
            chars: self.chars - other.chars,
            newlines: self.newlines - other.newlines,
        }
    }
}

#[derive(Clone)]
enum LeafBuf {
    // Invariant: DETACH_BYTES <= (end - start) <= LEAF_MAX_BYTES; both char boundaries in slab.
    Slice {
        slab: Arc<PageBuf>,
        start: u32,
        end: u32,
    },
    // Invariant: 1 <= text.len() <= LEAF_MAX_BYTES.
    Owned(Arc<String>),
}

#[derive(Clone)]
struct Leaf {
    buf: LeafBuf,
    chars: u16,
    newlines: u16,
    plain_ascii_or_lf: bool,
}

#[derive(Clone)]
enum Child {
    Branch(Arc<Branch>),
    Leaf(Leaf),
}

#[derive(Clone)]
struct Branch {
    len: u8,
    height: u8,
    plain_ascii_or_lf: bool,
    info: TextInfo,
    bytes: [usize; MAX_CHILDREN],
    chars: [usize; MAX_CHILDREN],
    newlines: [usize; MAX_CHILDREN],
    children: [Option<Child>; MAX_CHILDREN],
}

#[derive(Clone, Default)]
pub(crate) struct Rope {
    root: Option<Child>,
}

#[inline]
fn nl_mask_u64(w: u64) -> u64 {
    let x = w ^ 0x0A0A_0A0A_0A0A_0A0A;
    !(((x & 0x7F7F_7F7F_7F7F_7F7F).wrapping_add(0x7F7F_7F7F_7F7F_7F7F)) | x | 0x7F7F_7F7F_7F7F_7F7F)
}

fn count_nl_bytes(bytes: &[u8]) -> usize {
    let (chunks, rem) = bytes.as_chunks::<8>();
    let mut nls = 0usize;
    for c in chunks {
        nls += nl_mask_u64(u64::from_ne_bytes(*c)).count_ones() as usize;
    }
    nls + rem.iter().filter(|&&b| b == b'\n').count()
}

fn nth_nl_byte(bytes: &[u8], total_nl: usize, need: usize) -> usize {
    if need == 0 || need > total_nl {
        return bytes.len();
    }
    if need <= total_nl / 2 {
        let (chunks, rem) = bytes.as_chunks::<8>();
        let (mut rem_need, mut off) = (need, 0usize);
        for c in chunks {
            let mut m = nl_mask_u64(u64::from_le_bytes(*c));
            let cnt = m.count_ones() as usize;
            if cnt >= rem_need {
                for _ in 1..rem_need { m &= m - 1; }
                return off + (m.trailing_zeros() as usize >> 3) + 1;
            }
            rem_need -= cnt;
            off += 8;
        }
        rem.iter().enumerate().filter(|&(_, &b)| b == b'\n').nth(rem_need - 1)
            .map_or(bytes.len(), |(i, _)| off + i + 1)
    } else {
        let (head, rchunks) = bytes.as_rchunks::<8>();
        let (mut from_end, mut off) = (total_nl - need + 1, bytes.len());
        for c in rchunks.iter().rev() {
            off -= 8;
            let mut m = nl_mask_u64(u64::from_le_bytes(*c));
            let cnt = m.count_ones() as usize;
            if cnt >= from_end {
                for _ in 1..from_end { m ^= 1u64 << (63 - m.leading_zeros()); }
                return off + ((63 - m.leading_zeros() as usize) >> 3) + 1;
            }
            from_end -= cnt;
        }
        head.iter().enumerate().rev().filter(|&(_, &b)| b == b'\n').nth(from_end - 1)
            .map_or(bytes.len(), |(i, _)| i + 1)
    }
}

fn count_chars_bytes(bytes: &[u8]) -> usize {
    let mut chars = 0usize;
    for &b in bytes {
        chars += usize::from((b & 0xC0) != 0x80);
    }
    chars
}

fn bytes_plain_ascii_or_lf(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b == b'\n' || (0x20..=0x7E).contains(&b))
}

fn count_text_info(s: &str) -> TextInfo {
    let bytes = s.as_bytes();
    if s.is_ascii() {
        TextInfo {
            bytes: bytes.len(),
            chars: bytes.len(),
            newlines: count_nl_bytes(bytes),
        }
    } else {
        let mut chars = 0usize;
        let mut newlines = 0usize;
        for &b in bytes {
            chars += usize::from((b & 0xC0) != 0x80);
            newlines += usize::from(b == b'\n');
        }
        TextInfo {
            bytes: bytes.len(),
            chars,
            newlines,
        }
    }
}

impl Leaf {
    fn from_buf(buf: LeafBuf) -> Self {
        let s = match &buf {
            LeafBuf::Slice { slab, start, end } => &slab.as_str()[*start as usize..*end as usize],
            LeafBuf::Owned(text) => text.as_str(),
        };
        debug_assert!(!s.is_empty() && s.len() <= LEAF_MAX_BYTES);
        let info = count_text_info(s);
        let plain_ascii_or_lf = bytes_plain_ascii_or_lf(s.as_bytes());
        Self {
            buf,
            chars: info.chars as u16,
            newlines: info.newlines as u16,
            plain_ascii_or_lf,
        }
    }

    fn as_str(&self) -> &str {
        match &self.buf {
            LeafBuf::Slice { slab, start, end } => &slab.as_str()[*start as usize..*end as usize],
            LeafBuf::Owned(text) => text.as_str(),
        }
    }

    fn len_bytes(&self) -> usize {
        match &self.buf {
            LeafBuf::Slice { start, end, .. } => (*end - *start) as usize,
            LeafBuf::Owned(text) => text.len(),
        }
    }

    fn info(&self) -> TextInfo {
        TextInfo {
            bytes: self.len_bytes(),
            chars: self.chars as usize,
            newlines: self.newlines as usize,
        }
    }

    fn raw_slice(&self) -> RawSlice<'_> {
        match &self.buf {
            LeafBuf::Slice { slab, start, end } => RawSlice::Slab {
                buf: slab.as_ref(),
                start: *start as usize,
                end: *end as usize,
            },
            LeafBuf::Owned(text) => RawSlice::Owned(text.as_str()),
        }
    }
}

fn make_slice_leaf(slab: &Arc<PageBuf>, start: u32, end: u32) -> Option<Child> {
    if start >= end {
        return None;
    }
    let s = &slab.as_str()[start as usize..end as usize];
    if s.len() < DETACH_BYTES {
        Some(Child::from_owned_string(s.to_owned()))
    } else {
        Some(Child::Leaf(Leaf::from_buf(LeafBuf::Slice {
            slab: Arc::clone(slab),
            start,
            end,
        })))
    }
}

impl Child {
    fn from_owned_string(text: String) -> Self {
        debug_assert!(!text.is_empty() && text.len() <= LEAF_MAX_BYTES);
        Self::Leaf(Leaf::from_buf(LeafBuf::Owned(Arc::new(text))))
    }

    fn is_plain_ascii_or_lf(&self) -> bool {
        match self {
            Self::Branch(br) => br.plain_ascii_or_lf,
            Self::Leaf(leaf) => leaf.plain_ascii_or_lf,
        }
    }

    fn height(&self) -> u8 {
        match self {
            Self::Branch(br) => br.height,
            Self::Leaf(_) => 0,
        }
    }

    fn info(&self) -> TextInfo {
        match self {
            Self::Branch(br) => br.info,
            Self::Leaf(leaf) => leaf.info(),
        }
    }
}

impl Branch {
    fn new(height: u8) -> Self {
        Self {
            len: 0,
            height,
            plain_ascii_or_lf: true,
            info: TextInfo::default(),
            bytes: [0; MAX_CHILDREN],
            chars: [0; MAX_CHILDREN],
            newlines: [0; MAX_CHILDREN],
            children: std::array::from_fn(|_| None),
        }
    }

    fn recompute_plain_ascii(&mut self) {
        self.plain_ascii_or_lf = (0..self.len as usize)
            .all(|i| self.children[i].as_ref().unwrap().is_plain_ascii_or_lf());
    }

    fn push(&mut self, child: Child) {
        let i = self.len as usize;
        debug_assert!(i < MAX_CHILDREN);
        debug_assert_eq!(child.height() + 1, self.height);
        let ci = child.info();
        self.plain_ascii_or_lf &= child.is_plain_ascii_or_lf();
        self.bytes[i] = ci.bytes;
        self.chars[i] = ci.chars;
        self.newlines[i] = ci.newlines;
        self.children[i] = Some(child);
        self.info = self.info.add(ci);
        self.len += 1;
    }

    fn pop_last(&mut self) -> Child {
        debug_assert!(self.len > 0);
        let i = (self.len - 1) as usize;
        let child = self.children[i].take().unwrap();
        let ci = TextInfo {
            bytes: self.bytes[i],
            chars: self.chars[i],
            newlines: self.newlines[i],
        };
        self.bytes[i] = 0;
        self.chars[i] = 0;
        self.newlines[i] = 0;
        self.info = self.info.sub(ci);
        self.len -= 1;
        if !self.plain_ascii_or_lf && !child.is_plain_ascii_or_lf() {
            self.recompute_plain_ascii();
        }
        child
    }

    fn remove_first(&mut self) -> Child {
        debug_assert!(self.len > 0);
        let child = self.children[0].take().unwrap();
        let ci = TextInfo {
            bytes: self.bytes[0],
            chars: self.chars[0],
            newlines: self.newlines[0],
        };
        let n = self.len as usize;
        for i in 1..n {
            self.bytes[i - 1] = self.bytes[i];
            self.chars[i - 1] = self.chars[i];
            self.newlines[i - 1] = self.newlines[i];
            self.children[i - 1] = self.children[i].take();
        }
        self.bytes[n - 1] = 0;
        self.chars[n - 1] = 0;
        self.newlines[n - 1] = 0;
        self.info = self.info.sub(ci);
        self.len -= 1;
        if !self.plain_ascii_or_lf && !child.is_plain_ascii_or_lf() {
            self.recompute_plain_ascii();
        }
        child
    }

    fn insert_first(&mut self, child: Child) {
        let n = self.len as usize;
        debug_assert!(n < MAX_CHILDREN);
        debug_assert_eq!(child.height() + 1, self.height);
        for i in (0..n).rev() {
            self.bytes[i + 1] = self.bytes[i];
            self.chars[i + 1] = self.chars[i];
            self.newlines[i + 1] = self.newlines[i];
            self.children[i + 1] = self.children[i].take();
        }
        let ci = child.info();
        self.plain_ascii_or_lf &= child.is_plain_ascii_or_lf();
        self.bytes[0] = ci.bytes;
        self.chars[0] = ci.chars;
        self.newlines[0] = ci.newlines;
        self.children[0] = Some(child);
        self.info = self.info.add(ci);
        self.len += 1;
    }

    fn pair(a: Child, b: Child) -> Child {
        let mut br = Self::new(a.height() + 1);
        br.push(a);
        br.push(b);
        Child::Branch(Arc::new(br))
    }

    fn wrap_children(height: u8, items: impl IntoIterator<Item = Child>) -> Option<Child> {
        let mut it = items.into_iter();
        let first = it.next()?;
        let Some(second) = it.next() else {
            return Some(first);
        };
        let mut br = Self::new(height);
        br.push(first);
        br.push(second);
        for c in it {
            br.push(c);
        }
        Some(Child::Branch(Arc::new(br)))
    }
}

fn concat_leaves(a: Child, b: Child) -> (Child, Option<Child>) {
    let (Child::Leaf(la), Child::Leaf(lb)) = (a, b) else {
        unreachable!("concat_leaves expects Leaf children");
    };
    match (la.buf, lb.buf) {
        (
            LeafBuf::Slice {
                slab: sa,
                start: s0,
                end: e0,
            },
            LeafBuf::Slice {
                slab: sb,
                start: s1,
                end: e1,
            },
        ) if Arc::ptr_eq(&sa, &sb) && e0 == s1 && (e1 - s0) as usize <= LEAF_MAX_BYTES => (
            Child::Leaf(Leaf {
                buf: LeafBuf::Slice {
                    slab: sa,
                    start: s0,
                    end: e1,
                },
                chars: la.chars + lb.chars,
                newlines: la.newlines + lb.newlines,
                plain_ascii_or_lf: la.plain_ascii_or_lf && lb.plain_ascii_or_lf,
            }),
            None,
        ),
        (LeafBuf::Owned(mut ta), LeafBuf::Owned(tb)) if ta.len() + tb.len() <= DETACH_BYTES => {
            Arc::make_mut(&mut ta).push_str(&tb);
            (
                Child::Leaf(Leaf {
                    buf: LeafBuf::Owned(ta),
                    chars: la.chars + lb.chars,
                    newlines: la.newlines + lb.newlines,
                    plain_ascii_or_lf: la.plain_ascii_or_lf && lb.plain_ascii_or_lf,
                }),
                None,
            )
        }
        (ba, bb) => (
            Child::Leaf(Leaf { buf: ba, ..la }),
            Some(Child::Leaf(Leaf { buf: bb, ..lb })),
        ),
    }
}

fn concat_same_height_branches(a: Arc<Branch>, b: Arc<Branch>) -> (Child, Option<Child>) {
    let len_a = a.len as usize;
    let len_b = b.len as usize;
    let total = len_a + len_b;
    if total <= MAX_CHILDREN {
        let mut out = Arc::unwrap_or_clone(a);
        let mut b_owned = Arc::unwrap_or_clone(b);
        for i in 0..len_b {
            out.push(b_owned.children[i].take().unwrap());
        }
        return (Child::Branch(Arc::new(out)), None);
    }
    if len_a < MIN_CHILDREN || len_b < MIN_CHILDREN {
        let height = a.height;
        let mut a_owned = Arc::unwrap_or_clone(a);
        let mut b_owned = Arc::unwrap_or_clone(b);
        let left_n = total / 2;
        let mut left = Branch::new(height);
        let mut right = Branch::new(height);
        let mut idx = 0usize;
        for i in 0..len_a {
            let c = a_owned.children[i].take().unwrap();
            if idx < left_n {
                left.push(c);
            } else {
                right.push(c);
            }
            idx += 1;
        }
        for i in 0..len_b {
            let c = b_owned.children[i].take().unwrap();
            if idx < left_n {
                left.push(c);
            } else {
                right.push(c);
            }
            idx += 1;
        }
        return (
            Child::Branch(Arc::new(left)),
            Some(Child::Branch(Arc::new(right))),
        );
    }
    (Child::Branch(a), Some(Child::Branch(b)))
}

fn concat_right_spine(left: Child, right: Child, h_r: u8) -> (Child, Option<Child>) {
    let Child::Branch(br_arc) = left else {
        unreachable!("concat_right_spine expects Branch");
    };
    let mut br = Arc::unwrap_or_clone(br_arc);
    let last = br.pop_last();
    let (a, b_opt) = if br.height == h_r + 1 {
        if h_r == 0 {
            concat_leaves(last, right)
        } else {
            let (Child::Branch(la), Child::Branch(rb)) = (last, right) else {
                unreachable!("same-height branches expected");
            };
            concat_same_height_branches(la, rb)
        }
    } else {
        concat_right_spine(last, right, h_r)
    };

    br.push(a);
    let Some(b) = b_opt else {
        return (Child::Branch(Arc::new(br)), None);
    };
    if (br.len as usize) < MAX_CHILDREN {
        br.push(b);
        return (Child::Branch(Arc::new(br)), None);
    }

    let height = br.height;
    let mut left_br = Branch::new(height);
    let mut right_br = Branch::new(height);
    for i in 0..MAX_CHILDREN {
        let c = br.children[i].take().unwrap();
        if i < MIN_CHILDREN {
            left_br.push(c);
        } else {
            right_br.push(c);
        }
    }
    right_br.push(b);
    (
        Child::Branch(Arc::new(left_br)),
        Some(Child::Branch(Arc::new(right_br))),
    )
}

fn concat_left_spine(left: Child, right: Child, h_l: u8) -> (Child, Option<Child>) {
    let Child::Branch(br_arc) = right else {
        unreachable!("concat_left_spine expects Branch");
    };
    let mut br = Arc::unwrap_or_clone(br_arc);
    let first = br.remove_first();
    let (a, b_opt) = if br.height == h_l + 1 {
        if h_l == 0 {
            concat_leaves(left, first)
        } else {
            let (Child::Branch(la), Child::Branch(rb)) = (left, first) else {
                unreachable!("same-height branches expected");
            };
            concat_same_height_branches(la, rb)
        }
    } else {
        concat_left_spine(left, first, h_l)
    };

    let Some(b) = b_opt else {
        br.insert_first(a);
        return (Child::Branch(Arc::new(br)), None);
    };
    if (br.len as usize) + 2 <= MAX_CHILDREN {
        br.insert_first(b);
        br.insert_first(a);
        return (Child::Branch(Arc::new(br)), None);
    }

    let height = br.height;
    let rem = br.len as usize;
    let mut left_br = Branch::new(height);
    let mut right_br = Branch::new(height);
    left_br.push(a);
    left_br.push(b);
    for i in 0..rem {
        let c = br.children[i].take().unwrap();
        if (left_br.len as usize) < MIN_CHILDREN {
            left_br.push(c);
        } else {
            right_br.push(c);
        }
    }
    (
        Child::Branch(Arc::new(left_br)),
        Some(Child::Branch(Arc::new(right_br))),
    )
}

fn concat(left: Child, right: Child) -> Child {
    let h_l = left.height();
    let h_r = right.height();
    let (a, b_opt) = if h_l == h_r {
        if h_l == 0 {
            concat_leaves(left, right)
        } else {
            let (Child::Branch(la), Child::Branch(rb)) = (left, right) else {
                unreachable!("same-height branches expected");
            };
            concat_same_height_branches(la, rb)
        }
    } else if h_l > h_r {
        concat_right_spine(left, right, h_r)
    } else {
        concat_left_spine(left, right, h_l)
    };
    match b_opt {
        Some(b) => Branch::pair(a, b),
        None => a,
    }
}

fn concat_opt(a: Option<Child>, b: Option<Child>) -> Option<Child> {
    match (a, b) {
        (Some(l), Some(r)) => Some(concat(l, r)),
        (Some(l), None) => Some(l),
        (None, Some(r)) => Some(r),
        (None, None) => None,
    }
}

fn split(node: Child, byte_idx: usize) -> (Option<Child>, Option<Child>) {
    if byte_idx == 0 {
        return (None, Some(node));
    }
    let total = node.info().bytes;
    if byte_idx >= total {
        return (Some(node), None);
    }
    match node {
        Child::Leaf(leaf) => {
            let mid = leaf.as_str().floor_char_boundary(byte_idx);
            match leaf.buf {
                LeafBuf::Owned(text) => {
                    let l = (mid > 0).then(|| Child::from_owned_string(text[..mid].to_owned()));
                    let r = (mid < text.len())
                        .then(|| Child::from_owned_string(text[mid..].to_owned()));
                    (l, r)
                }
                LeafBuf::Slice { slab, start, end } => {
                    let abs_mid = start + mid as u32;
                    (
                        make_slice_leaf(&slab, start, abs_mid),
                        make_slice_leaf(&slab, abs_mid, end),
                    )
                }
            }
        }
        Child::Branch(br_arc) => {
            let mut br = Arc::unwrap_or_clone(br_arc);
            let n = br.len as usize;
            let height = br.height;
            let mut acc = 0usize;
            let mut split_i = n - 1;
            for i in 0..n {
                if byte_idx < acc + br.bytes[i] {
                    split_i = i;
                    break;
                }
                acc += br.bytes[i];
            }
            let target = br.children[split_i].take().unwrap();
            let (mid_l, mid_r) = split(target, byte_idx - acc);
            let left_prefix =
                Branch::wrap_children(height, (0..split_i).map(|i| br.children[i].take().unwrap()));
            let right_suffix = Branch::wrap_children(
                height,
                (split_i + 1..n).map(|i| br.children[i].take().unwrap()),
            );
            (
                concat_opt(left_prefix, mid_l),
                concat_opt(mid_r, right_suffix),
            )
        }
    }
}

fn splice_range(root: Option<Child>, start: usize, end: usize, mid: Option<Child>) -> Option<Child> {
    let (left, rest) = match root {
        Some(r) => split(r, start),
        None => (None, None),
    };
    let (_, right) = match rest {
        Some(r) => split(r, end - start),
        None => (None, None),
    };
    concat_opt(concat_opt(left, mid), right)
}

fn rightmost_owned_fits(mut node: &Child, ins_len: usize) -> bool {
    loop {
        match node {
            Child::Branch(br) => {
                node = br.children[(br.len - 1) as usize].as_ref().unwrap();
            }
            Child::Leaf(leaf) => {
                return matches!(&leaf.buf, LeafBuf::Owned(t) if t.len() + ins_len <= LEAF_MAX_BYTES);
            }
        }
    }
}

fn find_in_place_child(
    br: &Branch,
    start: usize,
    end: usize,
    ins_len: usize,
) -> Option<(usize, usize)> {
    let n = br.len as usize;
    let total = br.info.bytes;
    let mut acc = 0usize;
    let mut idx = n - 1;
    if start < total {
        for i in 0..n {
            let child_end = acc + br.bytes[i];
            if start < child_end {
                idx = i;
                break;
            }
            if start == end
                && start == child_end
                && rightmost_owned_fits(br.children[i].as_ref().unwrap(), ins_len)
            {
                return Some((i, acc));
            }
            acc = child_end;
        }
    } else {
        for i in 0..(n - 1) {
            acc += br.bytes[i];
        }
    }
    if end > acc + br.bytes[idx] {
        return None;
    }
    Some((idx, acc))
}

fn can_edit_in_place(node: &Child, start: usize, end: usize, ins_len: usize) -> bool {
    match node {
        Child::Leaf(leaf) => {
            let len = leaf.len_bytes();
            if end > len {
                return false;
            }
            let new_len = len - (end - start) + ins_len;
            new_len > 0
                && new_len <= LEAF_MAX_BYTES
                && (matches!(leaf.buf, LeafBuf::Slice { .. }) || len - end <= 512 || len <= 2048)
        }
        Child::Branch(br) => {
            let Some((idx, acc)) = find_in_place_child(br, start, end, ins_len) else {
                return false;
            };
            can_edit_in_place(
                br.children[idx].as_ref().unwrap(),
                start - acc,
                end - acc,
                ins_len,
            )
        }
    }
}

fn edit_in_place(
    node: &mut Child,
    start: usize,
    end: usize,
    insert: &str,
) -> (TextInfo, TextInfo) {
    match node {
        Child::Leaf(leaf) => {
            let del_info = count_text_info(&leaf.as_str()[start..end]);
            let ins_info = count_text_info(insert);
            match &mut leaf.buf {
                LeafBuf::Owned(text) => {
                    Arc::make_mut(text).replace_range(start..end, insert);
                }
                LeafBuf::Slice { slab, start: s0, end: e0 } => {
                    let sl = &slab.as_str()[*s0 as usize..*e0 as usize];
                    let mut buf = String::with_capacity(sl.len() - (end - start) + insert.len());
                    buf.push_str(&sl[..start]);
                    buf.push_str(insert);
                    buf.push_str(&sl[end..]);
                    leaf.buf = LeafBuf::Owned(Arc::new(buf));
                }
            }
            leaf.chars =
                (leaf.chars as isize + ins_info.chars as isize - del_info.chars as isize) as u16;
            leaf.newlines =
                (leaf.newlines as isize + ins_info.newlines as isize - del_info.newlines as isize)
                    as u16;
            if leaf.plain_ascii_or_lf {
                leaf.plain_ascii_or_lf = bytes_plain_ascii_or_lf(insert.as_bytes());
            } else if start < end {
                leaf.plain_ascii_or_lf = bytes_plain_ascii_or_lf(leaf.as_str().as_bytes());
            }
            (ins_info, del_info)
        }
        Child::Branch(br_arc) => {
            let (idx, acc) = find_in_place_child(br_arc, start, end, insert.len())
                .expect("can_edit_in_place verified branch path");
            let br = Arc::make_mut(br_arc);
            let child = br.children[idx].as_mut().unwrap();
            let (ins, del) = edit_in_place(child, start - acc, end - acc, insert);
            let child_plain = child.is_plain_ascii_or_lf();
            br.bytes[idx] = br.bytes[idx] + ins.bytes - del.bytes;
            br.chars[idx] = br.chars[idx] + ins.chars - del.chars;
            br.newlines[idx] = br.newlines[idx] + ins.newlines - del.newlines;
            br.info = br.info.add(ins).sub(del);
            if !child_plain {
                br.plain_ascii_or_lf = false;
            } else if !br.plain_ascii_or_lf {
                br.recompute_plain_ascii();
            }
            (ins, del)
        }
    }
}

#[derive(Clone, Copy)]
enum RawSlice<'a> {
    Slab {
        buf: &'a PageBuf,
        start: usize,
        end: usize,
    },
    Owned(&'a str),
}

pub(crate) struct ChunkIter<'a, const REV: bool> {
    stack: [Option<(&'a Branch, u8)>; MAX_TREE_DEPTH],
    depth: u8,
    peeked: Option<RawSlice<'a>>,
    edge_trim: usize,
    remaining: usize,
}

pub(crate) type Chunks<'a> = ChunkIter<'a, false>;
pub(crate) type ChunksRev<'a> = ChunkIter<'a, true>;

impl<'a, const REV: bool> ChunkIter<'a, REV> {
    fn empty() -> Self {
        Self {
            stack: [None; MAX_TREE_DEPTH],
            depth: 0,
            peeked: None,
            edge_trim: 0,
            remaining: 0,
        }
    }

    fn pop_raw_leaf(&mut self) -> Option<RawSlice<'a>> {
        while self.depth > 0 {
            let top = (self.depth - 1) as usize;
            let (br, cursor) = self.stack[top]?;
            let child_opt = if REV {
                if cursor > 0 {
                    let prev_idx = (cursor - 1) as usize;
                    self.stack[top] = Some((br, prev_idx as u8));
                    br.children[prev_idx].as_ref()
                } else {
                    None
                }
            } else if (cursor as usize) < (br.len as usize) {
                self.stack[top] = Some((br, cursor + 1));
                br.children[cursor as usize].as_ref()
            } else {
                None
            };
            if let Some(mut node) = child_opt {
                loop {
                    match node {
                        Child::Branch(child_br) => {
                            let (next_cur, pick) = if REV {
                                let last = (child_br.len - 1) as usize;
                                (last as u8, last)
                            } else {
                                (1u8, 0usize)
                            };
                            self.stack[self.depth as usize] = Some((child_br.as_ref(), next_cur));
                            self.depth += 1;
                            node = child_br.children[pick].as_ref()?;
                        }
                        Child::Leaf(leaf) => return Some(leaf.raw_slice()),
                    }
                }
            } else {
                self.depth -= 1;
            }
        }
        None
    }
}

impl<'a, const REV: bool> Iterator for ChunkIter<'a, REV> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        if self.remaining == 0 {
            return None;
        }
        let first = match self.peeked.take() {
            Some(r) => r,
            None => self.pop_raw_leaf()?,
        };
        let trim = std::mem::take(&mut self.edge_trim);
        match first {
            RawSlice::Owned(mut s) => {
                if trim > 0 {
                    s = if REV { &s[..s.len() - trim] } else { &s[trim..] };
                }
                let take = s.len().min(self.remaining);
                self.remaining -= take;
                Some(if REV {
                    &s[s.len() - take..]
                } else {
                    &s[..take]
                })
            }
            RawSlice::Slab {
                buf,
                mut start,
                mut end,
            } => {
                if trim > 0 {
                    if REV {
                        end -= trim;
                    } else {
                        start += trim;
                    }
                }
                if end - start >= self.remaining {
                    let take = self.remaining;
                    self.remaining = 0;
                    return Some(if REV {
                        &buf.as_str()[end - take..end]
                    } else {
                        &buf.as_str()[start..start + take]
                    });
                }
                while end - start < self.remaining {
                    let Some(nxt) = self.pop_raw_leaf() else {
                        break;
                    };
                    match nxt {
                        RawSlice::Slab {
                            buf: b2,
                            start: s2,
                            end: e2,
                        } if std::ptr::eq(buf, b2) && ((!REV && end == s2) || (REV && e2 == start)) => {
                            if REV {
                                let floor_start = end.saturating_sub(self.remaining);
                                if s2 <= floor_start {
                                    start = floor_start;
                                    break;
                                }
                                start = s2;
                            } else {
                                let cap_end = start.saturating_add(self.remaining);
                                if e2 >= cap_end {
                                    end = cap_end;
                                    break;
                                }
                                end = e2;
                            }
                        }
                        other => {
                            self.peeked = Some(other);
                            break;
                        }
                    }
                }
                let take = (end - start).min(self.remaining);
                self.remaining -= take;
                Some(if REV {
                    &buf.as_str()[end - take..end]
                } else {
                    &buf.as_str()[start..start + take]
                })
            }
        }
    }
}

impl Rope {
    pub(crate) fn new() -> Self {
        Self { root: None }
    }

    pub(crate) fn from_str(s: &str) -> Self {
        if s.is_empty() {
            return Self::new();
        }
        if s.len() <= LEAF_BUILD_BYTES {
            let mut owned = String::with_capacity((s.len() + LEAF_BUILD_BYTES).min(LEAF_MAX_BYTES));
            owned.push_str(s);
            return Self {
                root: Some(Child::from_owned_string(owned)),
            };
        }
        let mut b = RopeBuilder::new();
        b.append(s);
        b.finish()
    }

    pub(crate) fn len_bytes(&self) -> usize {
        self.root.as_ref().map_or(0, |r| r.info().bytes)
    }

    pub(crate) fn len_chars(&self) -> usize {
        self.root.as_ref().map_or(0, |r| r.info().chars)
    }

    pub(crate) fn len_lines(&self) -> usize {
        self.root.as_ref().map_or(0, |r| r.info().newlines) + 1
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    pub(crate) fn byte(&self, byte_idx: usize) -> Option<u8> {
        if byte_idx >= self.len_bytes() {
            return None;
        }
        let (chunk, chunk_start) = self.chunk_at_byte(byte_idx);
        chunk.as_bytes().get(byte_idx - chunk_start).copied()
    }

    pub(crate) fn byte_to_line(&self, byte_idx: usize) -> usize {
        let len = self.len_bytes();
        let target = byte_idx.min(len);
        if target == 0 {
            return 0;
        }
        let Some(mut node) = self.root.as_ref() else {
            return 0;
        };
        if node.info().newlines == 0 {
            return 0;
        }
        if target == len {
            return node.info().newlines;
        }
        let mut acc_bytes = 0usize;
        let mut acc_nl = 0usize;
        loop {
            match node {
                Child::Branch(br) => {
                    let n = br.len as usize;
                    for i in 0..n {
                        if target < acc_bytes + br.bytes[i] {
                            node = br.children[i].as_ref().unwrap();
                            break;
                        }
                        acc_bytes += br.bytes[i];
                        acc_nl += br.newlines[i];
                    }
                }
                Child::Leaf(leaf) => {
                    if leaf.newlines == 0 {
                        return acc_nl;
                    }
                    let bytes = leaf.as_str().as_bytes();
                    let rel = target - acc_bytes;
                    return if rel <= bytes.len() / 2 {
                        acc_nl + count_nl_bytes(&bytes[..rel])
                    } else {
                        acc_nl + leaf.newlines as usize - count_nl_bytes(&bytes[rel..])
                    };
                }
            }
        }
    }

    pub(crate) fn line_to_byte(&self, line_idx: usize) -> usize {
        if line_idx == 0 {
            return 0;
        }
        if line_idx >= self.len_lines() {
            return self.len_bytes();
        }
        let Some(mut node) = self.root.as_ref() else {
            return 0;
        };
        let mut acc_bytes = 0usize;
        let mut acc_nl = 0usize;
        loop {
            match node {
                Child::Branch(br) => {
                    let n = br.len as usize;
                    for i in 0..n {
                        if acc_nl + br.newlines[i] >= line_idx {
                            node = br.children[i].as_ref().unwrap();
                            break;
                        }
                        acc_bytes += br.bytes[i];
                        acc_nl += br.newlines[i];
                    }
                }
                Child::Leaf(leaf) => {
                    return acc_bytes
                        + nth_nl_byte(
                            leaf.as_str().as_bytes(),
                            leaf.newlines as usize,
                            line_idx - acc_nl,
                        );
                }
            }
        }
    }

    pub(crate) fn line_range(&self, line_idx: usize) -> (usize, usize) {
        let lines = self.len_lines();
        let line_idx = line_idx.min(lines.saturating_sub(1));
        let start = self.line_to_byte(line_idx);
        let content_end = if line_idx + 1 < lines {
            self.line_to_byte(line_idx + 1) - 1
        } else {
            self.len_bytes()
        };
        (start, content_end)
    }

    pub(crate) fn line_len_bytes(&self, line_idx: usize) -> usize {
        let (s, e) = self.line_range(line_idx);
        e - s
    }

    pub(crate) fn byte_to_char(&self, byte_idx: usize) -> usize {
        let len = self.len_bytes();
        let target = byte_idx.min(len);
        if target == 0 {
            return 0;
        }
        let Some(mut node) = self.root.as_ref() else {
            return 0;
        };
        if target == len {
            return node.info().chars;
        }
        let mut acc_bytes = 0usize;
        let mut acc_chars = 0usize;
        loop {
            match node {
                Child::Branch(br) => {
                    let n = br.len as usize;
                    for i in 0..n {
                        if target < acc_bytes + br.bytes[i] {
                            node = br.children[i].as_ref().unwrap();
                            break;
                        }
                        acc_bytes += br.bytes[i];
                        acc_chars += br.chars[i];
                    }
                }
                Child::Leaf(leaf) => {
                    let s = leaf.as_str();
                    let snapped = s.floor_char_boundary(target - acc_bytes);
                    if s.len() == leaf.chars as usize {
                        return acc_chars + snapped;
                    }
                    return acc_chars + count_chars_bytes(&s.as_bytes()[..snapped]);
                }
            }
        }
    }

    pub(crate) fn is_plain_ascii_range(&self, range: Range<usize>) -> bool {
        let len = self.len_bytes();
        let start = range.start.min(len);
        let end = range.end.min(len);
        if start >= end {
            return true;
        }
        let Some(root) = self.root.as_ref() else {
            return true;
        };
        if root.is_plain_ascii_or_lf() {
            return true;
        }
        let mut budget: usize = 64 * 1024;
        fn check_node(node: &Child, start: usize, end: usize, budget: &mut usize) -> bool {
            if node.is_plain_ascii_or_lf() {
                return true;
            }
            match node {
                Child::Branch(br) => {
                    let n = br.len as usize;
                    let mut acc = 0usize;
                    for i in 0..n {
                        let cb = br.bytes[i];
                        let child_end = acc + cb;
                        if child_end > start && acc < end {
                            let sub_s = start.saturating_sub(acc);
                            let sub_e = (end - acc).min(cb);
                            if !check_node(br.children[i].as_ref().unwrap(), sub_s, sub_e, budget) {
                                return false;
                            }
                        }
                        acc = child_end;
                        if acc >= end {
                            break;
                        }
                    }
                    true
                }
                Child::Leaf(leaf) => {
                    let n = end - start;
                    if n > *budget {
                        return false;
                    }
                    *budget -= n;
                    bytes_plain_ascii_or_lf(&leaf.as_str().as_bytes()[start..end])
                }
            }
        }
        check_node(root, start, end, &mut budget)
    }

    pub(crate) fn chunk_at_byte(&self, byte_idx: usize) -> (&str, usize) {
        let Some(mut node) = self.root.as_ref() else {
            return ("", 0);
        };
        let len = node.info().bytes;
        let target = byte_idx.min(len);
        let mut acc = 0usize;
        loop {
            match node {
                Child::Branch(br) => {
                    let n = br.len as usize;
                    if target < len {
                        for i in 0..n {
                            if target < acc + br.bytes[i] {
                                node = br.children[i].as_ref().unwrap();
                                break;
                            }
                            acc += br.bytes[i];
                        }
                    } else {
                        for i in 0..(n - 1) {
                            acc += br.bytes[i];
                        }
                        node = br.children[n - 1].as_ref().unwrap();
                    }
                }
                Child::Leaf(leaf) => return (leaf.as_str(), acc),
            }
        }
    }

    fn snap_char_dir(&self, byte_idx: usize, ceil: bool) -> usize {
        let Some(root) = self.root.as_ref() else {
            return 0;
        };
        let info = root.info();
        let b = byte_idx.min(info.bytes);
        if b == 0 || b == info.bytes || info.bytes == info.chars {
            return b;
        }
        let (chunk, s) = self.chunk_at_byte(b);
        s + if ceil { chunk.ceil_char_boundary(b - s) } else { chunk.floor_char_boundary(b - s) }
    }

    pub(crate) fn snap_char_floor(&self, byte_idx: usize) -> usize {
        self.snap_char_dir(byte_idx, false)
    }

    pub(crate) fn snap_char_ceil(&self, byte_idx: usize) -> usize {
        self.snap_char_dir(byte_idx, true)
    }

    pub(crate) fn chunks(&self) -> Chunks<'_> {
        self.chunks_in_range(0..self.len_bytes())
    }

    fn chunks_in_range_dir<const REV: bool>(&self, range: Range<usize>) -> ChunkIter<'_, REV> {
        let Some(mut node) = self.root.as_ref() else {
            return ChunkIter::empty();
        };
        let len = node.info().bytes;
        let raw_end = range.end.min(len);
        let raw_start = range.start.min(raw_end);
        if raw_start >= raw_end {
            return ChunkIter::empty();
        }
        let start = self.snap_char_floor(raw_start);
        let end = self.snap_char_ceil(raw_end).max(start);
        if start >= end {
            return ChunkIter::empty();
        }
        let target = if REV { end - 1 } else { start };
        assert!(
            (node.height() as usize) < MAX_TREE_DEPTH,
            "rope height exceeds MAX_TREE_DEPTH"
        );
        let mut stack = [None; MAX_TREE_DEPTH];
        let mut depth = 0u8;
        let mut acc = 0usize;
        loop {
            match node {
                Child::Branch(br) => {
                    let n = br.len as usize;
                    for i in 0..n {
                        if target < acc + br.bytes[i] {
                            let cur = if REV { i as u8 } else { (i + 1) as u8 };
                            stack[depth as usize] = Some((br.as_ref(), cur));
                            depth += 1;
                            node = br.children[i].as_ref().unwrap();
                            break;
                        }
                        acc += br.bytes[i];
                    }
                }
                Child::Leaf(leaf) => {
                    let edge_trim = if REV {
                        (acc + leaf.len_bytes()) - end
                    } else {
                        start - acc
                    };
                    return ChunkIter {
                        stack,
                        depth,
                        peeked: Some(leaf.raw_slice()),
                        edge_trim,
                        remaining: end - start,
                    };
                }
            }
        }
    }

    pub(crate) fn chunks_in_range(&self, range: Range<usize>) -> Chunks<'_> {
        self.chunks_in_range_dir::<false>(range)
    }

    pub(crate) fn chunks_in_range_rev(&self, range: Range<usize>) -> ChunksRev<'_> {
        self.chunks_in_range_dir::<true>(range)
    }

    pub(crate) fn slice_to_string(&self, range: Range<usize>) -> String {
        let start = self.snap_char_floor(range.start);
        let end = self.snap_char_ceil(range.end).max(start);
        if start == end {
            return String::new();
        }
        let mut out = String::with_capacity(end - start);
        for chunk in self.chunks_in_range(start..end) {
            out.push_str(chunk);
        }
        out
    }

    pub(crate) fn slice_char_count(&self, range: Range<usize>) -> usize {
        let start = self.snap_char_floor(range.start);
        let end = self.snap_char_ceil(range.end).max(start);
        if start == end {
            return 0;
        }
        self.byte_to_char(end) - self.byte_to_char(start)
    }

    pub(crate) fn range_eq_str(&self, range: Range<usize>, s: &str) -> bool {
        let len = self.len_bytes();
        if range.start > len
            || range.end > len
            || range.start > range.end
            || range.end - range.start != s.len()
            || self.snap_char_floor(range.start) != range.start
            || self.snap_char_floor(range.end) != range.end
        {
            return false;
        }
        let mut rem = s.as_bytes();
        for chunk in self.chunks_in_range(range) {
            let bytes = chunk.as_bytes();
            if !rem.starts_with(bytes) {
                return false;
            }
            rem = &rem[bytes.len()..];
        }
        rem.is_empty()
    }

    fn normalize_replace_range(&self, range: Range<usize>) -> (usize, usize) {
        let len = self.len_bytes();
        let clamped_s = range.start.min(len);
        let start = self.snap_char_floor(clamped_s);
        let end = if range.start >= range.end {
            start
        } else {
            self.snap_char_ceil(range.end.min(len)).max(start)
        };
        (start, end)
    }

    pub(crate) fn replace_bytes(&mut self, range: Range<usize>, text: &str) {
        let (start, end) = self.normalize_replace_range(range);
        if start == end && text.is_empty() {
            return;
        }

        if self.root.is_none() {
            if text.len() <= LEAF_BUILD_BYTES {
                let mut buf = String::with_capacity(text.len().max(256).min(LEAF_MAX_BYTES));
                buf.push_str(text);
                self.root = Some(Child::from_owned_string(buf));
            } else {
                *self = Self::from_str(text);
            }
            return;
        }

        if let Some(root) = self.root.as_ref()
            && can_edit_in_place(root, start, end, text.len())
        {
            edit_in_place(self.root.as_mut().unwrap(), start, end, text);
            return;
        }

        let root = self.root.take();
        let mid = Self::from_str(text).root.take();
        self.root = splice_range(root, start, end, mid);
    }

    pub(crate) fn replace_with_rope(&mut self, range: Range<usize>, mut insert: Rope) {
        let len = self.len_bytes();
        let (start, end) = self.normalize_replace_range(range);
        if start == end && insert.is_empty() {
            return;
        }
        if start == 0 && end == len {
            *self = insert;
            return;
        }
        if let Some(Child::Leaf(ref ins_leaf)) = insert.root
            && let Some(root) = self.root.as_ref()
            && can_edit_in_place(root, start, end, ins_leaf.len_bytes())
        {
            edit_in_place(self.root.as_mut().unwrap(), start, end, ins_leaf.as_str());
            return;
        }
        let root = self.root.take();
        self.root = splice_range(root, start, end, insert.root.take());
    }

    pub(crate) fn byte_to_utf16_offset(&self, base_byte: usize, byte_idx: usize) -> usize {
        let len = self.len_bytes();
        let base = self.snap_char_floor(base_byte.min(len));
        let target = self.snap_char_floor(byte_idx.min(len));
        if target <= base {
            return 0;
        }
        let mut units = 0usize;
        for chunk in self.chunks_in_range(base..target) {
            if chunk.is_ascii() {
                units += chunk.len();
            } else {
                for ch in chunk.chars() {
                    units += ch.len_utf16();
                }
            }
        }
        units
    }

    pub(crate) fn utf16_offset_to_byte(&self, base_byte: usize, max_byte: usize, rel_u16: usize) -> usize {
        let len = self.len_bytes();
        let base = self.snap_char_floor(base_byte.min(len));
        let max_b = self.snap_char_ceil(max_byte.clamp(base, len)).min(len);
        if rel_u16 == 0 || base >= max_b {
            return base;
        }
        let mut rem_u16 = rel_u16;
        let mut byte_pos = base;
        for chunk in self.chunks_in_range(base..max_b) {
            if chunk.is_ascii() {
                if rem_u16 <= chunk.len() {
                    return byte_pos + rem_u16;
                }
                rem_u16 -= chunk.len();
                byte_pos += chunk.len();
            } else {
                for ch in chunk.chars() {
                    let u = ch.len_utf16();
                    byte_pos += ch.len_utf8();
                    if rem_u16 <= u {
                        // Ceiling semantics: landing mid-surrogate advances past the scalar.
                        return byte_pos;
                    }
                    rem_u16 -= u;
                }
            }
        }
        max_b
    }

    fn probe_grapheme<T>(
        &self,
        pos: usize,
        probe_byte: usize,
        require_interior: bool,
        mut check: impl FnMut(&str, usize, usize, bool, bool) -> Option<T>,
    ) -> Option<T> {
        let len = self.len_bytes();
        let (raw_chunk, raw_start) = self.chunk_at_byte(probe_byte);
        let raw_end = raw_start + raw_chunk.len();
        if !require_interior || pos > raw_start {
            let sub_lo = raw_chunk.floor_char_boundary(
                pos.saturating_sub(MAX_GRAPHEME_SCAN_BYTES)
                    .saturating_sub(raw_start),
            );
            let sub_hi = if require_interior {
                raw_chunk.len()
            } else {
                raw_chunk.ceil_char_boundary(
                    pos.saturating_add(MAX_GRAPHEME_SCAN_BYTES)
                        .saturating_sub(raw_start),
                )
            };
            let abs_lo = raw_start + sub_lo;
            let abs_hi = raw_start + sub_hi;
            if let Some(res) = check(
                &raw_chunk[sub_lo..sub_hi],
                abs_lo,
                pos - abs_lo,
                abs_lo == 0,
                abs_hi == len,
            ) {
                return Some(res);
            }
            if require_interior {
                if abs_lo > raw_start {
                    return None;
                }
            } else if (abs_lo == 0 || abs_lo > raw_start) && (abs_hi == len || abs_hi < raw_end) {
                return None;
            }
        }
        for half in [256usize, 4096, MAX_GRAPHEME_SCAN_BYTES] {
            let ws = self.snap_char_floor(pos.saturating_sub(half));
            let we = self.snap_char_ceil(pos.saturating_add(half).min(len));
            let window = self.slice_to_string(ws..we);
            if let Some(res) = check(&window, ws, pos - ws, ws == 0, we == len) {
                return Some(res);
            }
        }
        None
    }

    pub(crate) fn next_grapheme(&self, byte_idx: usize) -> usize {
        let len = self.len_bytes();
        let pos = self.snap_char_floor(byte_idx);
        if pos >= len {
            return len;
        }
        self.probe_grapheme(pos, pos, false, |s, abs_lo, rel, at_start, at_end| {
            uax29::next_grapheme_in_chunk(s, rel, at_start, at_end).map(|r| abs_lo + r)
        })
        .unwrap_or_else(|| self.snap_char_ceil((pos + 1).min(len)))
    }

    pub(crate) fn prev_grapheme(&self, byte_idx: usize) -> usize {
        let pos = self.snap_char_floor(byte_idx);
        if pos == 0 {
            return 0;
        }
        self.probe_grapheme(pos, pos - 1, false, |s, abs_lo, rel, at_start, _| {
            uax29::prev_grapheme_in_chunk(s, rel, at_start).map(|r| abs_lo + r)
        })
        .unwrap_or_else(|| self.snap_char_floor(pos.saturating_sub(1)))
    }

    pub(crate) fn snap_grapheme_floor(&self, byte_idx: usize) -> usize {
        let len = self.len_bytes();
        let pos = self.snap_char_floor(byte_idx);
        if pos == 0 || pos >= len {
            return pos;
        }
        match self.probe_grapheme(pos, pos, true, |s, _, rel, at_start, _| {
            uax29::is_grapheme_boundary_in_chunk(s, rel, at_start)
        }) {
            Some(false) => self.prev_grapheme(pos),
            _ => pos,
        }
    }

    fn line_word_window(
        &self,
        line_start: usize,
        line_end: usize,
        focus: usize,
        half: usize,
    ) -> (usize, usize, String) {
        let win_start = self
            .snap_char_floor(focus.saturating_sub(half).max(line_start))
            .max(line_start);
        let win_end = self
            .snap_char_ceil(focus.saturating_add(half).min(line_end))
            .min(line_end);
        (win_start, win_end, self.slice_to_string(win_start..win_end))
    }

    pub(crate) fn next_word(&self, byte_idx: usize) -> usize {
        let len = self.len_bytes();
        let pos = self.snap_char_floor(byte_idx);
        if pos >= len {
            return len;
        }
        if self.byte(pos) == Some(b'\n') {
            return pos + 1;
        }
        let line = self.byte_to_line(pos);
        let (line_start, line_end) = self.line_range(line);
        if pos >= line_end {
            return (line_end + 1).min(len);
        }

        let mut res = pos;
        for half in WORD_WINDOW_STEPS {
            let (win_start, win_end, window) = self.line_word_window(line_start, line_end, pos, half);
            res = win_start + uax29::next_word_in_line(&window, pos - win_start);
            if win_end == line_end || res.saturating_add(WORD_WINDOW_MARGIN) < win_end {
                break;
            }
        }
        res
    }

    pub(crate) fn prev_word(&self, byte_idx: usize) -> usize {
        let pos = self.snap_char_floor(byte_idx);
        if pos == 0 {
            return 0;
        }
        if self.byte(pos - 1) == Some(b'\n') {
            return pos - 1;
        }
        let line = self.byte_to_line(pos);
        let (line_start, line_end) = self.line_range(line);
        if pos <= line_start {
            return pos.saturating_sub(1);
        }

        let mut res = pos;
        for half in WORD_WINDOW_STEPS {
            let (win_start, _, window) = self.line_word_window(line_start, line_end, pos, half);
            res = win_start + uax29::prev_word_in_line(&window, pos - win_start);
            if win_start == line_start || res > win_start.saturating_add(WORD_WINDOW_MARGIN) {
                break;
            }
        }
        res
    }

    pub(crate) fn word_span_at(&self, byte_idx: usize) -> (usize, usize) {
        let pos = self.snap_char_floor(byte_idx);
        let line = self.byte_to_line(pos);
        let (line_start, line_end) = self.line_range(line);
        if line_start == line_end {
            return (line_start, line_start);
        }
        let target = if pos >= line_end {
            self.snap_grapheme_floor(line_end - 1)
        } else {
            self.snap_grapheme_floor(pos)
        }
        .max(line_start);
        let is_ws_grapheme = |s: &str, start: usize, end: usize| -> bool {
            let mut chars = s[start..end].chars();
            chars.next().is_some_and(uax29::is_horiz_ws) && chars.next().is_none()
        };
        let mut best = None;
        for half in WORD_WINDOW_STEPS {
            let (win_start, win_end, window) =
                self.line_word_window(line_start, line_end, target, half);
            let rel = target - win_start;
            let rel_end = uax29::next_grapheme_boundary(&window, rel);
            let span = if rel_end > rel && is_ws_grapheme(&window, rel, rel_end) {
                let mut left = rel;
                while left > 0 {
                    let prev = uax29::prev_grapheme_boundary(&window, left);
                    if prev == left || !is_ws_grapheme(&window, prev, left) {
                        break;
                    }
                    left = prev;
                }
                let mut right = rel_end;
                while right < window.len() {
                    let next = uax29::next_grapheme_boundary(&window, right);
                    if next == right || !is_ws_grapheme(&window, right, next) {
                        break;
                    }
                    right = next;
                }
                Some((win_start + left, win_start + right))
            } else {
                uax29::split_word_bound_indices(&window)
                    .find(|(i, seg)| rel >= *i && rel < i + seg.len())
                    .map(|(i, seg)| {
                        // Trim pure horizontal-ws graphemes from UAX #29 segments (e.g. WB3d+WB4
                        // `"  \u{0301}"`) so ws runs and non-ws tokens form a disjoint partition.
                        let mut seg_s = i;
                        let mut seg_e = i + seg.len();
                        while seg_s < rel {
                            let next = uax29::next_grapheme_boundary(&window, seg_s);
                            if next <= seg_s || next > rel || !is_ws_grapheme(&window, seg_s, next)
                            {
                                break;
                            }
                            seg_s = next;
                        }
                        while seg_e > rel_end {
                            let prev = uax29::prev_grapheme_boundary(&window, seg_e);
                            if prev >= seg_e
                                || prev < rel_end
                                || !is_ws_grapheme(&window, prev, seg_e)
                            {
                                break;
                            }
                            seg_e = prev;
                        }
                        (win_start + seg_s, win_start + seg_e)
                    })
            };
            if let Some((abs_s, abs_e)) = span {
                best = Some((abs_s, abs_e));
                let left_ok =
                    win_start == line_start || abs_s > win_start.saturating_add(WORD_WINDOW_MARGIN);
                let right_ok =
                    win_end == line_end || abs_e.saturating_add(WORD_WINDOW_MARGIN) < win_end;
                if left_ok && right_ok {
                    return (abs_s, abs_e);
                }
            } else if win_start == line_start && win_end == line_end {
                break;
            }
        }
        best.unwrap_or_else(|| (target, self.next_grapheme(target)))
    }

    pub(crate) fn line_span_at(&self, byte_idx: usize) -> (usize, usize) {
        let pos = self.snap_char_floor(byte_idx);
        let line = self.byte_to_line(pos);
        self.line_range(line)
    }
}

impl From<&str> for Rope {
    fn from(s: &str) -> Self {
        Self::from_str(s)
    }
}

impl Drop for Rope {
    fn drop(&mut self) {
        let Some(root) = self.root.take() else {
            return;
        };
        if root.info().bytes >= OFFLOAD_DROP_BYTES
            && should_offload_drop()
            && let Child::Branch(arc) = root
            && let Some(branch) = Arc::into_inner(arc)
        {
            // Atomically claim unique ownership before offloading to avoid racing worker-thread Arc drops.
            offload_drop(branch);
        }
    }
}

impl fmt::Display for Rope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for chunk in self.chunks() {
            f.write_str(chunk)?;
        }
        Ok(())
    }
}

impl fmt::Debug for Rope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Rope(bytes={}, lines={})",
            self.len_bytes(),
            self.len_lines()
        )
    }
}

pub(crate) struct RopeBuilder {
    prefix: Option<Child>,
    levels: Vec<Branch>,
    pending_small: String,
    pending_slab: Option<PageBuf>,
    use_slabs: bool,
    allocated_bytes: usize,
}

impl Default for RopeBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl RopeBuilder {
    pub(crate) fn new() -> Self {
        Self {
            prefix: None,
            levels: Vec::new(),
            pending_small: String::new(),
            pending_slab: None,
            use_slabs: false,
            allocated_bytes: 0,
        }
    }

    pub(crate) fn allocated_bytes(&self) -> usize {
        self.allocated_bytes
    }

    fn push_leaf(&mut self, leaf: Child) {
        let mut node = leaf;
        let mut level = 0usize;
        loop {
            if level == self.levels.len() {
                self.levels.push(Branch::new((level + 1) as u8));
            }
            self.levels[level].push(node);
            if (self.levels[level].len as usize) < MAX_CHILDREN {
                break;
            }
            let full = std::mem::replace(&mut self.levels[level], Branch::new((level + 1) as u8));
            node = Child::Branch(Arc::new(full));
            level += 1;
        }
    }

    fn push_slab_leaves(&mut self, pb: PageBuf) {
        let len = pb.len();
        debug_assert!((SLAB_MIN_BYTES..=SLAB_BYTES).contains(&len));
        let slab = Arc::new(pb);
        let s = slab.as_str();
        let mut pos = 0usize;
        while len - pos > SLAB_SPLIT_TRIGGER_BYTES {
            let rem = len - pos;
            let cut = if rem < SLAB_SPLIT_BALANCED_BYTES {
                s.ceil_char_boundary(pos + rem / 2)
            } else {
                s.floor_char_boundary(pos + LEAF_BUILD_BYTES)
            };
            if let Some(leaf) = make_slice_leaf(&slab, pos as u32, cut as u32) {
                self.push_leaf(leaf);
            }
            pos = cut;
        }
        if let Some(leaf) = make_slice_leaf(&slab, pos as u32, len as u32) {
            self.push_leaf(leaf);
        }
    }

    fn push_small_str(&mut self, s: &str, with_headroom: bool) {
        let chunk_cap = if with_headroom {
            LEAF_BUILD_BYTES
        } else {
            LEAF_MAX_BYTES
        };
        let mut pos = 0usize;
        while pos < s.len() {
            let end = s.floor_char_boundary(pos.saturating_add(chunk_cap));
            let slice = &s[pos..end];
            let owned = if with_headroom {
                let mut buf = String::with_capacity((slice.len() + LEAF_BUILD_BYTES).min(LEAF_MAX_BYTES));
                buf.push_str(slice);
                buf
            } else {
                slice.to_owned()
            };
            self.push_leaf(Child::from_owned_string(owned));
            pos = end;
        }
    }

    fn flush_pending(&mut self, with_headroom: bool) {
        if !self.use_slabs {
            if self.pending_small.is_empty() {
                return;
            }
            let buf = std::mem::take(&mut self.pending_small);
            self.push_small_str(&buf, with_headroom);
            return;
        }

        let Some(pb) = self.pending_slab.take() else {
            return;
        };
        if pb.is_empty() {
            return;
        }
        let len = pb.len();
        if len == SLAB_BYTES {
            self.push_slab_leaves(pb);
        } else if len >= SLAB_MIN_BYTES {
            let exact = PageBuf::from_str_exact(pb.as_str());
            drop(pb);
            self.push_slab_leaves(exact);
        } else {
            self.push_small_str(pb.as_str(), with_headroom);
            drop(pb);
        }
    }

    fn drain_levels(&mut self) -> Option<Child> {
        let mut acc: Option<Child> = None;
        for br in self.levels.drain(..).rev() {
            if br.len == 0 {
                continue;
            }
            let node = if br.len == 1 {
                let mut owned = br;
                owned.children[0].take().unwrap()
            } else {
                Child::Branch(Arc::new(br))
            };
            acc = concat_opt(acc, Some(node));
        }
        acc
    }

    pub(crate) fn can_accept_direct_slab(&self) -> bool {
        self.pending_small.is_empty() && self.pending_slab.is_none()
    }

    pub(crate) fn append_slab(&mut self, pb: PageBuf) {
        assert!(self.can_accept_direct_slab());
        assert!(pb.len() >= SLAB_MIN_BYTES && pb.len() <= SLAB_BYTES);
        self.allocated_bytes += pb.len();
        self.use_slabs = true;
        if self.levels.capacity() < 4 {
            self.levels.reserve(4);
        }
        self.push_slab_leaves(pb);
    }

    pub(crate) fn append(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.allocated_bytes += s.len();
        if !self.use_slabs {
            if self.pending_small.len() + s.len() < SLAB_MIN_BYTES {
                self.pending_small.push_str(s);
                return;
            }
            self.use_slabs = true;
            if self.levels.capacity() < 4 {
                self.levels.reserve(4);
            }
            let mut pb = PageBuf::new(SLAB_BYTES);
            pb.push_str(&self.pending_small);
            self.pending_small = String::new();
            self.pending_slab = Some(pb);
        }

        let mut rem = s;
        while !rem.is_empty() {
            let pb = self
                .pending_slab
                .get_or_insert_with(|| PageBuf::new(SLAB_BYTES));
            let space = pb.remaining();
            if rem.len() <= space {
                pb.push_str(rem);
                if pb.len() == pb.cap() {
                    let full = self.pending_slab.take().unwrap();
                    self.push_slab_leaves(full);
                }
                break;
            }
            let take = rem.floor_char_boundary(space);
            if take == 0 {
                let full = self.pending_slab.take().unwrap();
                self.push_slab_leaves(full);
                continue;
            }
            pb.push_str(&rem[..take]);
            rem = &rem[take..];
            let full = self.pending_slab.take().unwrap();
            self.push_slab_leaves(full);
        }
    }

    pub(crate) fn append_rope_range(&mut self, src: &Rope, range: Range<usize>) {
        let len = src.len_bytes();
        let start = src.snap_char_floor(range.start.min(len));
        let end = src.snap_char_ceil(range.end.min(len)).max(start);
        if start >= end {
            return;
        }
        if end - start < SPARSE_REUSE_MIN_BYTES {
            for c in src.chunks_in_range(start..end) {
                self.append(c);
            }
            return;
        }
        // Account for copied B-tree spine paths / <4 KiB edge detaches in sparse snapshots.
        self.allocated_bytes = self.allocated_bytes.saturating_add(SPARSE_SPINE_ACCOUNT_BYTES);
        self.flush_pending(false);
        self.use_slabs = false;
        let flushed = self.drain_levels();
        self.prefix = concat_opt(self.prefix.take(), flushed);
        if let Some(root) = src.root.clone() {
            let (_, rest) = split(root, start);
            let (sub, _) = match rest {
                Some(r) => split(r, end - start),
                None => (None, None),
            };
            self.prefix = concat_opt(self.prefix.take(), sub);
        }
    }

    pub(crate) fn finish(mut self) -> Rope {
        self.flush_pending(true);
        let tail = self.drain_levels();
        self.allocated_bytes = 0;
        Rope {
            root: concat_opt(self.prefix.take(), tail),
        }
    }
}

impl Drop for RopeBuilder {
    fn drop(&mut self) {
        if self.allocated_bytes >= OFFLOAD_DROP_BYTES && should_offload_drop() {
            let prefix = self.prefix.take();
            let levels = std::mem::take(&mut self.levels);
            let pending_small = std::mem::take(&mut self.pending_small);
            let pending_slab = self.pending_slab.take();
            if prefix.is_some()
                || !levels.is_empty()
                || !pending_small.is_empty()
                || pending_slab.is_some()
            {
                offload_drop((prefix, levels, pending_small, pending_slab));
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::text) fn assert_tree_invariants(rope: &Rope) {
        fn check(node: &Child, is_root: bool) -> (TextInfo, u8, bool) {
            match node {
                Child::Leaf(leaf) => {
                    let s = leaf.as_str();
                    assert!(!s.is_empty(), "empty leaf");
                    assert!(s.len() <= LEAF_MAX_BYTES, "leaf overflow: {}", s.len());
                    if let LeafBuf::Slice { start, end, .. } = &leaf.buf {
                        let len = (*end - *start) as usize;
                        assert!(len >= DETACH_BYTES, "undettached slice < DETACH_BYTES: {len}");
                    }
                    let info = count_text_info(s);
                    assert_eq!(leaf.chars as usize, info.chars);
                    assert_eq!(leaf.newlines as usize, info.newlines);
                    let plain = bytes_plain_ascii_or_lf(s.as_bytes());
                    assert_eq!(leaf.plain_ascii_or_lf, plain);
                    (info, 0, plain)
                }
                Child::Branch(br) => {
                    let n = br.len as usize;
                    assert!(n <= MAX_CHILDREN);
                    if !is_root {
                        assert!(n >= MIN_CHILDREN, "underfull internal branch: {n}");
                    } else {
                        assert!(n >= 2, "degenerate root branch: {n}");
                    }
                    let mut sum = TextInfo::default();
                    let mut all_plain = true;
                    for i in 0..n {
                        let child = br.children[i].as_ref().expect("present child");
                        let (ci, ch, cp) = check(child, false);
                        assert_eq!(ch + 1, br.height);
                        assert_eq!(br.bytes[i], ci.bytes);
                        assert_eq!(br.chars[i], ci.chars);
                        assert_eq!(br.newlines[i], ci.newlines);
                        sum = sum.add(ci);
                        all_plain &= cp;
                    }
                    for i in n..MAX_CHILDREN {
                        assert!(br.children[i].is_none());
                    }
                    assert_eq!(br.info, sum);
                    assert_eq!(br.plain_ascii_or_lf, all_plain);
                    (sum, br.height, all_plain)
                }
            }
        }
        if let Some(root) = rope.root.as_ref() {
            check(root, true);
        }
    }

    fn root_height(rope: &Rope) -> u8 {
        rope.root.as_ref().map_or(0, Child::height)
    }

    #[test]
    fn push_slab_leaves_4byte_boundary_and_concat_slices() {
        for rem_tail in 8192usize..=8200 {
            let total = 8 * LEAF_BUILD_BYTES + rem_tail;
            assert!((SLAB_MIN_BYTES..=SLAB_BYTES).contains(&total));
            // Place a 4-byte emoji right at relative byte 4095 inside the final rem_tail.
            let tail_start = 8 * LEAF_BUILD_BYTES;
            let mut payload = "a".repeat(tail_start);
            payload.push_str(&"b".repeat(4095));
            payload.push('😀'); // bytes 4095..4099
            while payload.len() < total {
                payload.push('c');
            }
            let pb = PageBuf::from_str_exact(&payload);
            let mut b = RopeBuilder::new();
            b.append_slab(pb);
            let r = b.finish();
            assert_tree_invariants(&r);
            assert_eq!(r.to_string(), payload);
            // Coalescing iterator yields the entire slab as 1 contiguous chunk!
            let chunks: Vec<&str> = r.chunks().collect();
            assert_eq!(chunks.len(), 1);
            assert_eq!(chunks[0].len(), payload.len());
            let rev_chunks: Vec<&str> = r.chunks_in_range_rev(0..r.len_bytes()).collect();
            assert_eq!(rev_chunks.len(), 1);
            assert_eq!(rev_chunks[0].len(), payload.len());
        }

        // Verify concat_leaves merges contiguous Slice leaves up to LEAF_MAX_BYTES (16384).
        let text = "x".repeat(SLAB_MIN_BYTES);
        let slab = Arc::new(PageBuf::from_str_exact(&text));
        let a = make_slice_leaf(&slab, 0, 6000).unwrap();
        let b = make_slice_leaf(&slab, 6000, 12000).unwrap();
        let (merged, second) = concat_leaves(a, b);
        assert!(second.is_none(), "6000 + 6000 <= 16384 Slice must merge");
        assert_eq!(merged.info().bytes, 12000);
    }

    #[test]
    fn coalescing_chunks_repeated_slab_and_subranges() {
        // Two identical slabs in sequence must NOT falsely coalesce (end 524288 != start 0).
        let block = "abcd\n".repeat(SLAB_BYTES / 5);
        let r1 = {
            let mut b = RopeBuilder::new();
            b.append_slab(PageBuf::from_str_exact(&block));
            b.finish()
        };
        let mut r2 = r1.clone();
        r2.replace_with_rope(r1.len_bytes()..r1.len_bytes(), r1.clone());
        assert_tree_invariants(&r2);
        let fwd: Vec<&str> = r2.chunks().collect();
        assert_eq!(fwd.len(), 2, "two full slabs must yield 2 coalesced chunks");
        assert_eq!(fwd[0].len(), block.len());
        assert_eq!(fwd[1].len(), block.len());
        let rev: Vec<&str> = r2.chunks_in_range_rev(0..r2.len_bytes()).collect();
        assert_eq!(rev.len(), 2);
        assert_eq!(rev[0].len(), block.len());
        assert_eq!(rev[1].len(), block.len());

        // Subrange straddling slab seam + small Owned leaf in the middle.
        let mid_pos = block.len();
        r2.replace_bytes(mid_pos - 10..mid_pos + 10, "😀middle\n");
        assert_tree_invariants(&r2);
        let full = r2.to_string();
        for &(s, e) in &[
            (0, full.len()),
            (100, full.len() - 100),
            (mid_pos - 5000, mid_pos + 5000),
            (mid_pos - 20, mid_pos + 20),
        ] {
            let s = r2.snap_char_floor(s);
            let e = r2.snap_char_ceil(e);
            let f: String = r2.chunks_in_range(s..e).collect();
            let mut rv: Vec<&str> = r2.chunks_in_range_rev(s..e).collect();
            rv.reverse();
            let r_str: String = rv.into_iter().collect();
            assert_eq!(f, &full[s..e]);
            assert_eq!(r_str, &full[s..e]);
        }
    }

    #[test]
    fn plain_ascii_flag_restores_after_deleting_non_ascii() {
        let mut r = Rope::from_str(&"a".repeat(20_000));
        assert!(r.is_plain_ascii_range(0..r.len_bytes()));
        r.replace_bytes(10_000..10_000, "😀");
        assert!(!r.is_plain_ascii_range(0..r.len_bytes()));
        assert!(r.is_plain_ascii_range(0..10_000));
        r.replace_bytes(10_000..10_004, "");
        assert_tree_invariants(&r);
        assert!(r.is_plain_ascii_range(0..r.len_bytes()));
    }


    #[test]
    fn scale_512mib_shared_slab_edit_and_reverse_scan() {
        // 1,024 refs to a single 512 KiB slab = 512 MiB logical Rope in ~512 KiB physical RAM.
        let slab_text = "0123456789abcdef\n".repeat(SLAB_BYTES / 17);
        let mut b = RopeBuilder::new();
        b.append_slab(PageBuf::from_str_exact(&slab_text));
        let mut r = b.finish();
        for _ in 0..10 {
            let copy = r.clone();
            r.replace_with_rope(r.len_bytes()..r.len_bytes(), copy);
        }
        assert_eq!(r.len_bytes(), slab_text.len() * 1024);
        assert!(root_height(&r) <= 4, "height={}", root_height(&r));
        assert!(r.is_plain_ascii_range(0..r.len_bytes()));

        // Cursor edit at ~256 MiB: 1st keystroke materializes 1 leaf, next 100 are 0-alloc in-place.
        let mid = r.len_bytes() / 2;
        for i in 0..100usize {
            r.replace_bytes(mid + i..mid + i, "X");
        }
        assert!(r.range_eq_str(mid..mid + 100, &"X".repeat(100)));

        // Reverse scan near EOF returns immediately with coalesced slab chunk.
        let eof = r.len_bytes();
        let mut rev = r.chunks_in_range_rev(eof - 1024..eof);
        let tail = rev.next().unwrap();
        assert_eq!(tail.len(), 1024);
        assert!(rev.next().is_none());
    }

    #[test]
    fn ranges_eq_mid_utf8_safety_and_sparse_builder_accounting() {
        // Identical 512 KiB text built as a single slab vs 8 KiB Owned leaves.
        let body = "01234567😀abcdef\n".repeat(SLAB_BYTES / 19);
        let mut b = RopeBuilder::new();
        b.append_slab(PageBuf::from_str_exact(&body));
        let slab_rope = b.finish();

        let mut owned_rope = Rope::new();
        let mut pos = 0usize;
        while pos < body.len() {
            let end = body.floor_char_boundary((pos + 7000).min(body.len()));
            let at = owned_rope.len_bytes();
            owned_rope.replace_bytes(at..at, &body[pos..end]);
            pos = end;
        }
        assert!(ranges_eq(
            &slab_rope,
            0..slab_rope.len_bytes(),
            &owned_rope,
            0..owned_rope.len_bytes()
        ));
        let sub_s = slab_rope.snap_char_floor(12_345);
        let sub_e = slab_rope.snap_char_ceil(345_678);
        assert!(ranges_eq(&slab_rope, sub_s..sub_e, &owned_rope, sub_s..sub_e));
        assert!(!ranges_eq(&slab_rope, sub_s..sub_e, &owned_rope, 0..sub_e - sub_s));

        // Mid-UTF-8 byte indices return false in range_eq_str/ranges_eq and never panic in chunks.
        let r = Rope::from("a😀b");
        assert!(!r.range_eq_str(1..3, "xx"));
        assert!(!r.range_eq_str(2..5, "xxx"));
        assert!(!r.range_eq_str(Range { start: 4, end: 2 }, ""));
        assert!(!ranges_eq(&r, 2..5, &r, 2..5));
        let fwd: String = r.chunks_in_range(2..4).collect();
        assert_eq!(fwd, "😀");
        let rev: String = r.chunks_in_range_rev(2..4).collect();
        assert_eq!(rev, "😀");
        assert_eq!(r.byte(r.len_bytes()), None);

        // Sparse accounting: append_rope_range accounts 4096 per zero-copy splice (< 16 KiB for 2 gaps).
        let big = "a".repeat(SLAB_BYTES);
        let mut b = RopeBuilder::new();
        b.append_slab(PageBuf::from_str_exact(&big));
        let src = b.finish();
        let mut b2 = RopeBuilder::new();
        b2.append_rope_range(&src, 0..200_000);
        b2.append("Z");
        b2.append_rope_range(&src, 200_001..SLAB_BYTES);
        let alloc = b2.allocated_bytes();
        assert!((8192..16 * 1024).contains(&alloc), "unexpected sparse alloc: {alloc}");
        let dst = b2.finish();
        assert_tree_invariants(&dst);
        assert_eq!(dst.len_bytes(), SLAB_BYTES);
        assert_eq!(dst.byte(200_000), Some(b'Z'));
    }

    #[test]
    fn swar_count_and_nth_nl_byte_all_boundaries() {
        for len in 0..=40usize {
            let mut buf = vec![b'a'; len];
            for step in [1usize, 2, 3, 7, 8, 9] {
                buf.fill(b'a');
                let mut nl_pos = Vec::new();
                let mut i = 0;
                while i < len {
                    buf[i] = b'\n';
                    nl_pos.push(i + 1);
                    i += step;
                }
                assert_eq!(count_nl_bytes(&buf), nl_pos.len());
                for (k, &expected) in nl_pos.iter().enumerate() {
                    assert_eq!(
                        nth_nl_byte(&buf, nl_pos.len(), k + 1),
                        expected,
                        "len={len} step={step} need={}",
                        k + 1
                    );
                }
                assert_eq!(nth_nl_byte(&buf, nl_pos.len(), 0), len);
                assert_eq!(nth_nl_byte(&buf, nl_pos.len(), nl_pos.len() + 1), len);
            }
        }
        // Dense multi-word buffer with \x0B and 0x8A adjacent to \n (guards SWAR borrow hazards).
        let mut dense = Vec::with_capacity(512);
        let mut expected = Vec::new();
        for i in 0..512usize {
            if i % 5 == 0 || i % 8 == 7 || i % 17 == 0 {
                dense.push(b'\n');
                expected.push(i + 1);
            } else if i % 5 == 1 {
                dense.push(0x0B);
            } else if i % 5 == 2 {
                dense.push(0x8A);
            } else {
                dense.push(b'x');
            }
        }
        assert_eq!(count_nl_bytes(&dense), expected.len());
        for (k, &exp) in expected.iter().enumerate() {
            assert_eq!(nth_nl_byte(&dense, expected.len(), k + 1), exp);
        }
    }

    #[test]
    fn rope_navigation_uses_full_string_context() {
        let r = Rope::from_str("\u{1F1FA}\u{1F1F8}\u{1F1FA}\u{1F1F8}");
        assert_eq!(r.next_grapheme(0), 8);
        assert_eq!(r.next_grapheme(4), 8);
        assert_eq!(r.next_grapheme(8), 16);
        assert_eq!(r.prev_grapheme(16), 8);
        assert_eq!(r.prev_grapheme(8), 0);

        let r = Rope::from_str("don't 3.14");
        assert_eq!(r.prev_word(4), 0);
        assert_eq!(r.next_word(3), 6);
        assert_eq!(r.prev_word(8), 6);
        assert_eq!(r.next_word(7), 10);
        assert_eq!(r.word_span_at(3), (0, 5));
        assert_eq!(r.word_span_at(7), (6, 10));

        // Combining mark attached to horizontal whitespace must never split the grapheme cluster,
        // and word_span_at must form an exact disjoint partition across every byte on the line.
        let assert_partition = |s: &str| {
            let r = Rope::from_str(s);
            for i in 0..r.len_bytes() {
                let (lo, hi) = r.word_span_at(i);
                assert!(lo <= i && i < hi, "s={s:?} i={i} span=({lo},{hi})");
                for j in lo..hi {
                    assert_eq!(r.word_span_at(j), (lo, hi), "overlap in s={s:?} at {i} vs {j}");
                }
            }
        };

        let r = Rope::from_str("foo \u{0301}bar");
        assert_eq!(r.word_span_at(3), (3, 6));
        assert_eq!(r.word_span_at(4), (3, 6));

        let r = Rope::from_str("foo  \u{0301}bar");
        assert_eq!(r.word_span_at(3), (3, 4));
        assert_eq!(r.word_span_at(4), (4, 7));

        let r = Rope::from_str("foo \u{0301} bar");
        assert_eq!(r.word_span_at(3), (3, 6));
        assert_eq!(r.word_span_at(6), (6, 7));

        let r = Rope::from_str("a\u{0301}");
        assert_eq!(r.word_span_at(r.len_bytes()), (0, r.len_bytes()));

        for sample in [
            "don't 3.14",
            "foo \u{0301}bar",
            "foo  \u{0301}bar",
            "foo \u{0301} bar",
            "foo\t  \u{0301}  bar",
            "a\u{0301}",
        ] {
            assert_partition(sample);
        }
    }
}
