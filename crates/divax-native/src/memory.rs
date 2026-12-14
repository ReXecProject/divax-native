//! Memory blocks: the kernel's `sceKernelAllocMemBlock` family, answered from a host-side table
//! over the guest's memory-block address range.
//!
//! The engine allocates its large pools (graphics heaps, render-target driver memory, sound and
//! movie buffers) this way. Its links to Alloc (`0x81449580`), GetBase (`0x81449570`) and Free
//! (`0x81449560`) are bound here; the boot layer's import table and its thread stacks use the
//! same table and range.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

use divax_rt::{Cpu, GuestMemory, exec::GuestFn};

use crate::guest::w32;
use crate::heap::Heap;

/// The guest range memory blocks (and guest thread stacks) come from. Its size
/// is a host-scaled budget ([`range_size`]): the range is sparse address space
/// (pages stay unbacked until the guest touches them), so on a big machine it
/// grows to just below the main thread's stack under the bundled modules'
/// base, letting the engine's pools take what high-resolution packs ask for.
/// On small machines it stays the size it always was.
pub const START: u32 = 0x9000_0000;
/// The range never grows past here: below the main stack at `0xE000_0000`.
const SIZE_CEIL: u32 = 0x4FF0_0000;
/// And never shrinks below the original range.
const SIZE_FLOOR: u32 = 0x2F00_0000;

/// The memblock range's size for this machine: an eighth of RAM clamped to
/// [`SIZE_FLOOR`, [`SIZE_CEIL`]], or `DIVAX_POOL_MB` outright (still clamped
/// to the ceiling the address layout allows).
fn range_size() -> u32 {
    static SIZE: OnceLock<u32> = OnceLock::new();
    *SIZE.get_or_init(|| {
        clamp_pool_range(
            std::env::var("DIVAX_POOL_MB")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok()),
            divax_engine::system_memory_bytes(),
        )
    })
}

fn clamp_pool_range(override_mb: Option<u64>, ram_bytes: Option<u64>) -> u32 {
    let want = match override_mb {
        Some(mb) => (mb.clamp(64, 8192) << 20) as u64,
        None => match ram_bytes {
            Some(total) => total / 8,
            None => u64::from(SIZE_FLOOR),
        },
    };
    want.clamp(u64::from(SIZE_FLOOR), u64::from(SIZE_CEIL)) as u32
}

const ERROR_INVALID_ARGUMENT: u32 = 0x8002_0005;
const ERROR_ILLEGAL_ADDR: u32 = 0x8002_0006;
const ERROR_INVALID_UID: u32 = 0x8002_4501;
const ERROR_ILLEGAL_MEMBLOCK_SIZE: u32 = 0x8002_4B05;
const ERROR_NO_FREE_PHYSICAL_PAGE_CDRAM: u32 = 0x8002_4309;
const ERROR_NO_MEMORY: u32 = 0x8002_710B;
const ERROR_BLOCK_ERROR: u32 = 0x8002_0D0C;
const PHYMEMPART_MASK: u32 = 0x00F0_0000;
const PHYMEMPART_CDRAM: u32 = 0x0040_0000;
const PHYMEMPART_PHYCONT: u32 = 0x0080_0000;
/// `SceKernelAllocMemBlockOpt::attr` bit: `alignment` is set.
const HAS_ALIGNMENT: u32 = 4;

/// A block: base, size, name.
type Block = (u32, u32, String);

struct Blocks {
    space: Heap,
    blocks: HashMap<u32, Block>,
    next_uid: u32,
    /// Ranges that were ever handed out (sorted, merged). Memory outside them was never touched
    /// and is still the host's zero pages, so a new block there needs no clearing.
    used: Vec<(u32, u32)>,
}

impl Blocks {
    /// Mark `[base, base + size)` handed out; returns the parts of it that were used before.
    fn take(&mut self, base: u32, size: u32) -> Vec<(u32, u32)> {
        let end = base + size;
        let before: Vec<(u32, u32)> = self
            .used
            .iter()
            .filter(|&&(s, e)| s < end && e > base)
            .map(|&(s, e)| (s.max(base), e.min(end)))
            .collect();
        let (mut s, mut e) = (base, end);
        self.used.retain(|&(us, ue)| {
            if us <= e && ue >= s {
                s = s.min(us);
                e = e.max(ue);
                false
            } else {
                true
            }
        });
        let at = self.used.partition_point(|&(us, _)| us < s);
        self.used.insert(at, (s, e));
        before
    }
}

fn blocks() -> MutexGuard<'static, Blocks> {
    static BLOCKS: OnceLock<Mutex<Blocks>> = OnceLock::new();
    BLOCKS
        .get_or_init(|| {
            Mutex::new(Blocks {
                space: Heap::new(START, range_size()),
                blocks: HashMap::new(),
                next_uid: 0x0001_0001,
                used: Vec::new(),
            })
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn name_at(mem: &GuestMemory, ptr: u32) -> String {
    let bytes: Vec<u8> = (0..32)
        .map_while(|i| mem.read_u8(ptr + i).filter(|&b| b != 0))
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `SceUID sceKernelAllocMemBlock(name, type, size, opt)`. Size and alignment follow PS Vita
/// SceSysmem rules: the size is a multiple of 4 KiB (256 KiB for CDRAM, 1 MiB for physically
/// contiguous memory), and the options may raise the alignment. The block reads as zero.
pub fn alloc(mem: &mut GuestMemory, name: u32, kind: u32, size: u32, opt: u32) -> u32 {
    if name == 0 {
        return ERROR_ILLEGAL_ADDR;
    }
    let (minimum, size_error) = match kind & PHYMEMPART_MASK {
        PHYMEMPART_CDRAM => (0x4_0000, ERROR_NO_FREE_PHYSICAL_PAGE_CDRAM),
        PHYMEMPART_PHYCONT => (0x10_0000, ERROR_INVALID_ARGUMENT),
        _ => (0x1000, ERROR_ILLEGAL_MEMBLOCK_SIZE),
    };
    if size == 0 {
        return ERROR_INVALID_ARGUMENT;
    }
    if !size.is_multiple_of(minimum) {
        return size_error;
    }
    let mut align = minimum;
    if opt != 0 {
        let (Some(attr), Some(requested)) = (mem.read_u32(opt + 4), mem.read_u32(opt + 8)) else {
            return ERROR_ILLEGAL_ADDR;
        };
        if attr & HAS_ALIGNMENT != 0 {
            if requested != 0 && !requested.is_power_of_two() {
                return ERROR_INVALID_ARGUMENT;
            }
            align = align.max(requested);
        }
    }
    let name = name_at(mem, name);
    let (uid, reused) = {
        let mut b = blocks();
        let Some(base) = b.space.alloc(size, align) else {
            return ERROR_NO_MEMORY;
        };
        let uid = b.next_uid;
        b.next_uid += 2;
        b.blocks.insert(uid, (base, size, name));
        (uid, b.take(base, size))
    };
    // Blocks read as zero. Never-used memory already does (and stays unbacked until the game
    // touches it); only ranges a freed block left behind are cleared.
    for (start, end) in reused {
        mem.reuse(start, end - start);
        let _ = mem.fill_zero(start, end - start);
    }
    uid
}

/// The base of a block, if `uid` is one.
pub fn base(uid: u32) -> Option<u32> {
    blocks().blocks.get(&uid).map(|b| b.0)
}

/// `int sceKernelFreeMemBlock(uid)`. The block's pages go back to the system.
pub fn free(mem: &GuestMemory, uid: u32) -> u32 {
    let mut b = blocks();
    match b.blocks.remove(&uid) {
        Some((base, size, _)) => {
            b.space.free(base);
            mem.release(base, size);
            0
        }
        None => ERROR_INVALID_UID,
    }
}

/// `SceUID sceKernelFindMemBlockByAddr(addr, size)`: the block holding `addr`.
pub fn find(addr: u32) -> u32 {
    blocks()
        .blocks
        .iter()
        .find(|(_, (base, size, _))| (*base..base.wrapping_add(*size)).contains(&addr))
        .map_or(ERROR_BLOCK_ERROR, |(uid, _)| *uid)
}

/// Address space from the memory-block range for something that is not a block (a guest
/// thread's stack), 4 KiB aligned.
pub fn alloc_space(size: u32) -> Option<u32> {
    blocks().space.alloc(size, 0x1000)
}

/// The engine's link to `sceKernelAllocMemBlock`.
pub fn alloc_link(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = alloc(m, c.r[0], c.r[1], c.r[2], c.r[3]);
}

/// The engine's link to `sceKernelGetMemBlockBase(uid, base)`.
pub fn base_link(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = match base(c.r[0]) {
        Some(base) if c.r[1] != 0 => {
            w32(m, c.r[1], base);
            0
        }
        Some(_) => ERROR_ILLEGAL_ADDR,
        None => ERROR_INVALID_UID,
    };
}

/// `sceKernelFindMemBlockByAddr(addr, size)`.
pub fn find_link(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = find(c.r[0]);
}

/// The engine's link to `sceKernelFreeMemBlock`.
pub fn free_link(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = free(m, c.r[0]);
}

pub static ENGINE: &[(u32, GuestFn)] = &[
    (0x8144_9580, alloc_link),
    (0x8144_9570, base_link),
    (0x8144_9560, free_link),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guest::r32;

    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn blocks_are_aligned_zeroed_found_and_freed() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // The whole block range is backed (lazily, by the host's zeroed pages).
        let mut mem = GuestMemory::new((START + range_size()) as usize).unwrap();
        // A name and an options block asking for 64 KiB alignment.
        let (name, opt) = (0x100, 0x200);
        mem.write_bytes(name, b"pool\0").unwrap();
        w32(&mut mem, opt + 4, HAS_ALIGNMENT);
        w32(&mut mem, opt + 8, 0x1_0000);

        assert_eq!(
            alloc(&mut mem, name, 0x0c20_d060, 0x1001, 0),
            ERROR_ILLEGAL_MEMBLOCK_SIZE
        );
        assert_eq!(
            alloc(&mut mem, 0, 0x0c20_d060, 0x1000, 0),
            ERROR_ILLEGAL_ADDR
        );
        let uid = alloc(&mut mem, name, 0x0c20_d060, 0x2000, opt);
        let base = base(uid).expect("a block");
        assert_eq!(base % 0x1_0000, 0);
        assert_eq!(r32(&mem, base + 0x1ffc), 0);
        assert_eq!(find(base + 0x1fff), uid);
        w32(&mut mem, base + 0x1ffc, 0xdead_beef);
        assert_eq!(free(&mem, uid), 0);
        assert_eq!(free(&mem, uid), ERROR_INVALID_UID);
        assert_eq!(super::base(uid), None);

        // A block over the freed range reads as zero again.
        let again = alloc(&mut mem, name, 0x0c20_d060, 0x2000, opt);
        let base2 = super::base(again).expect("a block");
        assert_eq!(base2, base, "the freed range is reused");
        assert_eq!(r32(&mem, base2 + 0x1ffc), 0);
    }

    #[test]
    fn used_ranges_merge() {
        let mut b = Blocks {
            space: Heap::new(START, range_size()),
            blocks: HashMap::new(),
            next_uid: 1,
            used: Vec::new(),
        };
        assert!(b.take(0x1000, 0x1000).is_empty());
        assert!(b.take(0x3000, 0x1000).is_empty());
        assert_eq!(
            b.take(0x1800, 0x2000),
            vec![(0x1800, 0x2000), (0x3000, 0x3800)]
        );
        assert_eq!(b.used, vec![(0x1000, 0x4000)]);
    }

    #[test]
    fn pool_range_scales_with_ram_between_floor_and_ceiling() {
        // Unknown RAM: the original range, unchanged.
        assert_eq!(clamp_pool_range(None, None), SIZE_FLOOR);
        // Small machine: the floor. Big machine: the layout ceiling.
        assert_eq!(clamp_pool_range(None, Some(4 << 30)), SIZE_FLOOR);
        assert_eq!(clamp_pool_range(None, Some(64 << 30)), SIZE_CEIL);
        assert_eq!(
            clamp_pool_range(None, Some(16 << 30)),
            SIZE_CEIL,
            "16 GiB / 8 still reaches the ceiling"
        );
        // The override wins over RAM but never past the ceiling.
        assert_eq!(clamp_pool_range(Some(4096), Some(4 << 30)), SIZE_CEIL);
        assert_eq!(clamp_pool_range(Some(800), None), 800 << 20);
    }

    #[test]
    fn a_block_bigger_than_the_old_range_fits_when_the_budget_allows() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if range_size() <= 0x3200_0000 {
            return; // small machine: the old range is the budget
        }
        let mut mem = GuestMemory::new((START + range_size()) as usize).unwrap();
        let name = 0x100;
        mem.write_bytes(name, b"big\0").unwrap();
        let uid = alloc(&mut mem, name, 0, 0x3200_0000, 0);
        let base = base(uid).expect("800 MiB block");
        assert_eq!(r32(&mem, base + 0x1ffc), 0);
        assert_eq!(free(&mem, uid), 0);
    }
}
