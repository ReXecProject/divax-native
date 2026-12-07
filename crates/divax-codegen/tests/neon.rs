//! Advanced SIMD semantics on real encodings from the game's text: decode, execute, compare with
//! values worked out by hand from the ARM ARM. Every encoding's reading was confirmed with
//! Capstone.

use divax_codegen::decode::decode_thumb;
use divax_codegen::exec::Exec;
use divax_codegen::ir::ItState;
use divax_rt::{Cpu, GuestMemory};

const PC: u32 = 0x100;

fn run(cpu: &mut Cpu, mem: &mut GuestMemory, low: u16, high: u16) {
    let decoded = decode_thumb(low, high, PC, ItState::default())
        .unwrap_or_else(|e| panic!("0x{low:04x} 0x{high:04x} does not decode: {e:?}"));
    Exec::new(cpu, mem, PC)
        .exec(&decoded.insn)
        .unwrap_or_else(|e| panic!("0x{low:04x} 0x{high:04x} ({:?}): {e:?}", decoded.insn));
}

fn machine() -> (Cpu, GuestMemory) {
    (Cpu::new(), GuestMemory::new(0x1_0000).unwrap())
}

/// Two single-precision lanes: `a` low, `b` high.
fn f2(a: f32, b: f32) -> u64 {
    (u64::from(b.to_bits()) << 32) | u64::from(a.to_bits())
}

#[test]
fn float_vector_arithmetic() {
    let (mut cpu, mut mem) = machine();
    cpu.d[18] = f2(1.5, -2.0);
    cpu.d[19] = f2(2.0, 3.0);
    run(&mut cpu, &mut mem, 0xff42, 0x2db3); // vmul.f32 d18, d18, d19
    assert_eq!(cpu.d[18], f2(3.0, -6.0));
    cpu.d[16] = f2(1.0, 2.0);
    cpu.d[8] = f2(0.5, 0.25);
    run(&mut cpu, &mut mem, 0xef40, 0x0d88); // vadd.f32 d16, d16, d8
    assert_eq!(cpu.d[16], f2(1.5, 2.25));
    cpu.d[20] = f2(2.0, 4.0);
    cpu.d[8] = f2(3.0, 99.0);
    run(&mut cpu, &mut mem, 0xefe4, 0x49c8); // vmul.f32 d20, d20, d8[0]
    assert_eq!(cpu.d[20], f2(6.0, 12.0));
}

#[test]
fn compare_with_zero_and_select() {
    let (mut cpu, mut mem) = machine();
    cpu.d[16] = f2(-1.0, 5.0);
    run(&mut cpu, &mut mem, 0xfff9, 0x2420); // vcgt.f32 d18, d16, #0
    assert_eq!(cpu.d[18], 0xFFFF_FFFF_0000_0000);
    // vbsl d16, d19, d17 : d16 is the mask, bits from d19 where set, d17 where clear.
    cpu.d[16] = cpu.d[18];
    cpu.d[19] = f2(10.0, 20.0);
    cpu.d[17] = f2(30.0, 40.0);
    run(&mut cpu, &mut mem, 0xff53, 0x01b1);
    assert_eq!(cpu.d[16], f2(30.0, 20.0));
}

#[test]
fn immediates_and_duplicates() {
    let (mut cpu, mut mem) = machine();
    cpu.d[16] = u64::MAX;
    run(&mut cpu, &mut mem, 0xefc0, 0x0010); // vmov.i32 d16, #0
    assert_eq!(cpu.d[16], 0);
    run(&mut cpu, &mut mem, 0xef87, 0x9f10); // vmov.f32 d9, #1.0
    assert_eq!(cpu.d[9], f2(1.0, 1.0));
    cpu.r[0] = 0x1234_5678;
    run(&mut cpu, &mut mem, 0xee81, 0x0b90); // vdup.32 d17, r0
    assert_eq!(cpu.d[17], 0x1234_5678_1234_5678);
    cpu.d[0] = 0xAAAA_AAAA_0BAD_F00D;
    run(&mut cpu, &mut mem, 0xffb4, 0xac00); // vdup.32 d10, d0[0]
    assert_eq!(cpu.d[10], 0x0BAD_F00D_0BAD_F00D);
}

#[test]
fn reciprocal_newton_step_converges() {
    let (mut cpu, mut mem) = machine();
    cpu.d[16] = f2(2.0, 4.0);
    run(&mut cpu, &mut mem, 0xfffb, 0x2520); // vrecpe.f32 d18, d16
    assert_eq!(cpu.d[18] as u32, 0x3EFF_8000); // 0.4990234375
    run(&mut cpu, &mut mem, 0xef42, 0x3fb0); // vrecps.f32 d19, d18, d16 = 2 - d18*d16
    let x = f32::from_bits(cpu.d[18] as u32);
    assert_eq!(cpu.d[19] as u32, (2.0 - x * 2.0).to_bits());
}

#[test]
fn conversions_and_shifts() {
    let (mut cpu, mut mem) = machine();
    cpu.d[17] = ((-7i32 as u32 as u64) << 32) | 3;
    run(&mut cpu, &mut mem, 0xfffb, 0x1621); // vcvt.f32.s32 d17, d17
    assert_eq!(cpu.d[17], f2(3.0, -7.0));
    cpu.d[16] = 0x8000_0000_0001_0000;
    run(&mut cpu, &mut mem, 0xeff0, 0x0030); // vshr.s32 d16, d16, #16
    assert_eq!(cpu.d[16], 0xFFFF_8000_0000_0001);
    // vshl.u64 d1, d28, d18 : d28 shifted by the signed low byte of d18.
    cpu.d[28] = 0x10;
    cpu.d[18] = 0xFF; // -1: shift right by one
    run(&mut cpu, &mut mem, 0xff32, 0x14ac);
    assert_eq!(cpu.d[1], 0x8);
    cpu.d[4] = 0x0003_0002_0001_FFFF;
    cpu.d[11] = 0x0001_0001_0001_0001;
    run(&mut cpu, &mut mem, 0xffd4, 0x000b); // vaddl.u16 q8, d4, d11
    assert_eq!(
        (cpu.d[16], cpu.d[17]),
        (0x0000_0002_0001_0000, 0x0000_0004_0000_0003)
    );
}

#[test]
fn lane_loads_and_stores() {
    let (mut cpu, mut mem) = machine();
    cpu.r[1] = 0x2000;
    mem.write_u32(0x2000, 0x4049_0FDB).unwrap();
    run(&mut cpu, &mut mem, 0xf9e1, 0x1c8f); // vld1.32 {d17[]}, [r1]
    assert_eq!(cpu.d[17], 0x4049_0FDB_4049_0FDB);
    cpu.r[0] = 0x3000;
    cpu.d[16] = 0x1111_1111_2222_2222;
    run(&mut cpu, &mut mem, 0xf9c0, 0x080f); // vst1.32 {d16[0]}, [r0]
    assert_eq!(mem.read_u32(0x3000), Some(0x2222_2222));
    assert_eq!(mem.read_u32(0x3004), Some(0), "only one lane is stored");
    cpu.r[3] = 0x4000;
    cpu.d[8] = 0xAB;
    cpu.d[9] = 0xCD;
    run(&mut cpu, &mut mem, 0xf983, 0x810f); // vst2.8 {d8[0], d9[0]}, [r3]
    assert_eq!(mem.read_u16(0x4000), Some(0xCDAB));
}
