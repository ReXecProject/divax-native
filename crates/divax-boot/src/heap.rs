//! A guest-address allocator: hands out ranges of guest memory for `malloc` and friends.
//!
//! The bookkeeping lives on the host (two ordered maps), not in guest memory, so a guest that
//! writes past an allocation cannot corrupt it. First fit over address-ordered free ranges, with
//! neighbours merged on free; every block is 16-byte aligned (what the Vita's allocator gives and
//! what NEON loads with alignment hints expect).

use std::collections::BTreeMap;

pub struct Heap {
    /// Free ranges: start → size.
    free: BTreeMap<u32, u32>,
    /// Live blocks: start → size.
    used: BTreeMap<u32, u32>,
}

pub const ALIGN: u32 = 16;

fn round_up(value: u32, align: u32) -> Option<u32> {
    value.checked_add(align - 1).map(|v| v & !(align - 1))
}

impl Heap {
    /// A heap over `[start, start + size)`.
    pub fn new(start: u32, size: u32) -> Self {
        let mut free = BTreeMap::new();
        free.insert(start, size);
        Self {
            free,
            used: BTreeMap::new(),
        }
    }

    /// Allocate `size` bytes aligned to `align` (a power of two, at least [`ALIGN`]).
    pub fn alloc(&mut self, size: u32, align: u32) -> Option<u32> {
        let align = align.max(ALIGN);
        let size = round_up(size.max(1), ALIGN)?;
        let (block, start, len) = self.free.iter().find_map(|(&start, &len)| {
            let aligned = round_up(start, align)?;
            let end = aligned.checked_add(size)?;
            (end <= start + len).then_some((aligned, start, len))
        })?;
        self.free.remove(&start);
        if block > start {
            self.free.insert(start, block - start);
        }
        let end = block + size;
        if end < start + len {
            self.free.insert(end, start + len - end);
        }
        self.used.insert(block, size);
        Some(block)
    }

    /// Release a block returned by [`Heap::alloc`]; anything else is ignored.
    pub fn free(&mut self, block: u32) -> bool {
        let Some(size) = self.used.remove(&block) else {
            return false;
        };
        let (mut start, mut len) = (block, size);
        // Merge with the free range after it, then with the one before it.
        if let Some(next) = self.free.remove(&(start + len)) {
            len += next;
        }
        if let Some((&prev, &prev_len)) = self.free.range(..start).next_back()
            && prev + prev_len == start
        {
            self.free.remove(&prev);
            start = prev;
            len += prev_len;
        }
        self.free.insert(start, len);
        true
    }

    /// The size of a live block.
    pub fn size_of(&self, block: u32) -> Option<u32> {
        self.used.get(&block).copied()
    }

    pub fn used_bytes(&self) -> u64 {
        self.used.values().map(|&s| u64::from(s)).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_free_and_merge() {
        let mut heap = Heap::new(0x1000, 0x1000);
        let a = heap.alloc(10, 16).unwrap();
        let b = heap.alloc(100, 16).unwrap();
        let c = heap.alloc(1, 256).unwrap();
        assert_eq!(a, 0x1000);
        assert_eq!(b, 0x1010);
        assert_eq!(c % 256, 0);
        assert!(heap.free(b));
        assert!(!heap.free(b), "double free is refused");
        assert!(heap.free(a));
        assert!(heap.free(c));
        // Everything merged back into one range.
        assert_eq!(heap.free.len(), 1);
        assert_eq!(heap.alloc(0x1000, 16), Some(0x1000));
        assert_eq!(heap.alloc(1, 16), None);
    }
}
