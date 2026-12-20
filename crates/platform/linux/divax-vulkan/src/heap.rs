//! Device memory for images, carved out of a few large blocks.
//!
//! Every `VkDeviceMemory` is a kernel buffer object, and Intel's driver (ANV on i915) hands the
//! kernel the whole list of them with every queue submission: a submit costs time in proportion
//! to how many there are. One allocation per texture made that list several hundred long and each
//! submission ~0.25 ms of kernel time. Images now share 64 MiB blocks (larger ones keep their own
//! allocation), which keeps the list at a handful.
//!
//! Only optimally tiled images live here, so `bufferImageGranularity` never applies between
//! neighbours. The Vulkan context lives for the whole run, and so do the blocks.

use crate::context::Context;
use ash::vk;
use std::sync::Mutex;

/// Size of one shared block.
const BLOCK: u64 = 64 << 20;
/// Images larger than this get an allocation of their own.
const DEDICATED: u64 = BLOCK / 2;

/// A piece of device memory an image is bound to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Allocation {
    pub memory: vk::DeviceMemory,
    pub offset: u64,
    size: u64,
    /// Index of the block in its memory type's list; `None` for a dedicated allocation.
    block: Option<(u32, usize)>,
}

impl Allocation {
    /// No memory: for a decoder-owned image the renderer only views.
    pub(crate) fn null() -> Self {
        Self {
            memory: vk::DeviceMemory::null(),
            offset: 0,
            size: 0,
            block: None,
        }
    }
}

struct Block {
    memory: vk::DeviceMemory,
    /// Free ranges `(offset, size)`, sorted by offset, never adjacent.
    free: Vec<(u64, u64)>,
}

impl Block {
    fn take(&mut self, size: u64, align: u64) -> Option<u64> {
        let (i, at) = self.free.iter().enumerate().find_map(|(i, &(offset, len))| {
            let at = offset.next_multiple_of(align);
            (at + size <= offset + len).then_some((i, at))
        })?;
        let (offset, len) = self.free[i];
        let (before, after) = (at - offset, offset + len - (at + size));
        match (before, after) {
            (0, 0) => {
                self.free.remove(i);
            }
            (0, _) => self.free[i] = (at + size, after),
            (_, 0) => self.free[i] = (offset, before),
            _ => {
                self.free[i] = (offset, before);
                self.free.insert(i + 1, (at + size, after));
            }
        }
        Some(at)
    }

    fn give(&mut self, offset: u64, size: u64) {
        let i = self.free.partition_point(|&(o, _)| o < offset);
        self.free.insert(i, (offset, size));
        // Merge with the following range, then with the preceding one.
        if i + 1 < self.free.len() && self.free[i].0 + self.free[i].1 == self.free[i + 1].0 {
            self.free[i].1 += self.free[i + 1].1;
            self.free.remove(i + 1);
        }
        if i > 0 && self.free[i - 1].0 + self.free[i - 1].1 == self.free[i].0 {
            self.free[i - 1].1 += self.free[i].1;
            self.free.remove(i);
        }
    }

    fn empty(&self) -> bool {
        self.free.len() == 1 && self.free[0] == (0, BLOCK)
    }
}

/// Blocks by memory type. A freed slot is `None` and reused by the next new block.
static HEAP: Mutex<Vec<(u32, Vec<Option<Block>>)>> = Mutex::new(Vec::new());

/// Memory for `needs` of type `kind`.
pub(crate) fn alloc(
    cx: &Context,
    needs: vk::MemoryRequirements,
    kind: u32,
) -> Result<Allocation, vk::Result> {
    let dedicated = || {
        // SAFETY: plain allocation on a live device.
        let memory = unsafe {
            cx.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(needs.size)
                    .memory_type_index(kind),
                None,
            )
        }?;
        Ok(Allocation {
            memory,
            offset: 0,
            size: needs.size,
            block: None,
        })
    };
    if needs.size > DEDICATED {
        return dedicated();
    }
    let align = needs.alignment.max(1);
    let mut heap = HEAP.lock().unwrap_or_else(|e| e.into_inner());
    let blocks = match heap.iter().position(|(k, _)| *k == kind) {
        Some(i) => &mut heap[i].1,
        None => {
            heap.push((kind, Vec::new()));
            &mut heap.last_mut().expect("just pushed").1
        }
    };
    for (i, block) in blocks.iter_mut().enumerate() {
        if let Some(b) = block
            && let Some(offset) = b.take(needs.size, align)
        {
            return Ok(Allocation {
                memory: b.memory,
                offset,
                size: needs.size,
                block: Some((kind, i)),
            });
        }
    }
    // SAFETY: plain allocation on a live device.
    let memory = match unsafe {
        cx.device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(BLOCK)
                .memory_type_index(kind),
            None,
        )
    } {
        Ok(m) => m,
        // Out of room for a whole block: the image may still fit on its own.
        Err(_) => {
            drop(heap);
            return dedicated();
        }
    };
    let mut block = Block {
        memory,
        free: vec![(0, BLOCK)],
    };
    let offset = block.take(needs.size, align).expect("a new block fits the image");
    let slot = match blocks.iter().position(Option::is_none) {
        Some(i) => {
            blocks[i] = Some(block);
            i
        }
        None => {
            blocks.push(Some(block));
            blocks.len() - 1
        }
    };
    Ok(Allocation {
        memory,
        offset,
        size: needs.size,
        block: Some((kind, slot)),
    })
}

/// Give `a` back. Its image must be destroyed already.
/// Memory imported for one image alone (a DMA-BUF): freed with the image.
pub(crate) fn imported(memory: vk::DeviceMemory) -> Allocation {
    Allocation {
        memory,
        offset: 0,
        size: 0,
        block: None,
    }
}

pub(crate) fn free(cx: &Context, a: Allocation) {
    let Some((kind, slot)) = a.block else {
        // SAFETY: the allocation was this image's own, and the image is gone.
        unsafe { cx.device.free_memory(a.memory, None) };
        return;
    };
    let mut heap = HEAP.lock().unwrap_or_else(|e| e.into_inner());
    let Some(blocks) = heap.iter_mut().find(|(k, _)| *k == kind).map(|(_, b)| b) else {
        return;
    };
    let Some(Some(block)) = blocks.get_mut(slot) else {
        return;
    };
    block.give(a.offset, a.size);
    // Keep one empty block per type for the next textures; return the others.
    if block.empty() {
        let empties = blocks.iter().flatten().filter(|b| b.empty()).count();
        if empties > 1
            && let Some(b) = blocks[slot].take()
        {
            // SAFETY: nothing is bound to an empty block.
            unsafe { cx.device.free_memory(b.memory, None) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block() -> Block {
        Block {
            memory: vk::DeviceMemory::null(),
            free: vec![(0, BLOCK)],
        }
    }

    #[test]
    fn takes_aligned_ranges_and_merges_them_back() {
        let mut b = block();
        let a = b.take(100, 1).unwrap();
        let c = b.take(1000, 4096).unwrap();
        let d = b.take(10, 256).unwrap();
        assert_eq!(a, 0);
        assert_eq!(c, 4096);
        // The first fit: the gap left before the aligned range.
        assert_eq!(d, 256);
        assert_eq!(b.free, vec![(100, 156), (266, 3830), (5096, BLOCK - 5096)]);
        b.give(c, 1000);
        b.give(a, 100);
        b.give(d, 10);
        assert!(b.empty());
    }

    #[test]
    fn a_full_block_refuses() {
        let mut b = block();
        assert_eq!(b.take(BLOCK, 1), Some(0));
        assert_eq!(b.take(1, 1), None);
        b.give(0, BLOCK);
        assert!(b.empty());
    }
}
