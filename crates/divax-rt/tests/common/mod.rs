//! Shared by the generated NEON form tests: random registers, the interpreter as reference.

use divax_rt::fast::FloatMode;
use divax_rt::neon::{self, Neon};
use divax_rt::{Cpu, GuestMemory};

/// xorshift64*: deterministic, no dependencies.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// One 32-bit lane: plain floats, specials (zeros, infinities, NaNs, denormals) and raw bits.
    fn lane(&mut self) -> u32 {
        const SPECIAL: [u32; 12] = [
            0, 0x8000_0000, 0x7F80_0000, 0xFF80_0000, 0x7FC0_0000, 0x7F80_0001, 1, 0x8000_0001,
            0x3F80_0000, 0xBF80_0000, 0x0080_0000, 0x7F7F_FFFF,
        ];
        let r = self.next();
        match r % 8 {
            0 => SPECIAL[(r >> 8) as usize % SPECIAL.len()],
            1..=4 => ((r >> 16) as f32 / 65536.0 - 32768.0).to_bits(),
            _ => (r >> 32) as u32,
        }
    }
}

fn is_nan(x: u32) -> bool {
    x & 0x7F80_0000 == 0x7F80_0000 && x & 0x007F_FFFF != 0
}

/// Equal, or both NaN in the same 32-bit lane (host NaN payloads differ from ARM's default NaN,
/// as in scalar VFP code).
fn same(a: u64, b: u64) -> bool {
    (0..2).all(|k| {
        let (x, y) = ((a >> (32 * k)) as u32, (b >> (32 * k)) as u32);
        x == y || (is_nan(x) && is_nan(y))
    })
}

pub fn check_all(cases: &[(Neon, fn(&mut Cpu, *mut u8))]) {
    let _mode = FloatMode::guest();
    let mut mem = GuestMemory::new(1 << 16).unwrap();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut failures = Vec::new();
    for (op, host) in cases {
        for _ in 0..400 {
            let mut c = Cpu::default();
            for k in 0..32 {
                c.d[k] = u64::from(rng.lane()) | (u64::from(rng.lane()) << 32);
            }
            let mut want = c.clone();
            neon::exec(&mut want, &mut mem, op).unwrap();
            let mut got = c.clone();
            host(&mut got, mem.base());
            if let Some(k) = (0..32).find(|&k| !same(got.d[k], want.d[k])) {
                failures.push(format!(
                    "{op:?}: d{k} = {:016x}, interpreter {:016x} (inputs d4 {:016x} d5 {:016x} d8 {:016x})",
                    got.d[k], want.d[k], c.d[4], c.d[5], c.d[8]
                ));
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{} of {} forms differ:\n{}", failures.len(), cases.len(), failures.join("\n"));
}
