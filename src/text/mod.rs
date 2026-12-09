pub(crate) mod edit;
pub(crate) mod rope;
pub(crate) mod search;
pub(crate) mod uax29;
mod undo;

pub(crate) const MAX_DOCUMENT_BYTES: usize = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SelRange {
    pub anchor: usize,
    pub head: usize,
}

impl SelRange {
    pub(crate) fn caret(pos: usize) -> Self {
        Self {
            anchor: pos,
            head: pos,
        }
    }

    pub(crate) fn ordered(self) -> (usize, usize) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub(crate) fn is_empty(self) -> bool {
        self.anchor == self.head
    }
}

pub(crate) fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let splat = u64::from(needle) * LO;
    let (chunks, tail) = haystack.as_chunks::<8>();
    for (ci, chunk) in chunks.iter().enumerate() {
        let word = u64::from_le_bytes(*chunk) ^ splat;
        let mask = word.wrapping_sub(LO) & !word & HI;
        if mask != 0 {
            let lane = (mask.trailing_zeros() >> 3) as usize;
            return Some(ci * 8 + lane);
        }
    }
    let base = chunks.len() * 8;
    for (i, &b) in tail.iter().enumerate() {
        if b == needle {
            return Some(base + i);
        }
    }
    None
}
