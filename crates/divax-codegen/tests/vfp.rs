//! VFP semantics on real encodings: decode with the Thumb decoder, execute, and compare with
//! values worked out by hand. Every encoding's reading was confirmed with Capstone; most are
//! words from the game's own text.

use divax_codegen::decode::decode_thumb;
use divax_codegen::exec::Exec;
use divax_codegen::ir::ItState;
use divax_rt::vfp::FPSCR_VITA_INITIAL;
use divax_rt::{Cpu, GuestMemory};

const PC: u32 = 0x100;
const BASE: u32 = 0x2000;

fn machine() -> (Cpu, GuestMemory) {
    let mut cpu = Cpu::new();
    cpu.r[13] = 0x8000;
    cpu.fpscr = FPSCR_VITA_INITIAL;
    (cpu, GuestMemory::new(0x1_0000).unwrap())
}

fn run(cpu: &mut Cpu, mem: &mut GuestMemory, low: u16, high: u16) {
    let decoded = decode_thumb(low, high, PC, ItState::default())
        .unwrap_or_else(|e| panic!("0x{low:04x} 0x{high:04x} does not decode: {e:?}"));
    Exec::new(cpu, mem, PC)
        .exec(&decoded.insn)
        .unwrap_or_else(|e| panic!("0x{low:04x} 0x{high:04x} ({:?}): {e:?}", decoded.insn));
}

fn f(value: f32) -> u32 {
    value.to_bits()
}

#[test]
fn load_immediate_and_multiply_accumulate() {
    let (mut cpu, mut mem) = machine();
    cpu.r[10] = BASE;
    mem.write_u32(BASE + 0xdc, f(1.5)).unwrap();
    run(&mut cpu, &mut mem, 0xed9a, 0x0a37); // vldr s0, [sl, #0xdc]
    assert_eq!(cpu.s(0), f(1.5));
    run(&mut cpu, &mut mem, 0xeef7, 0x1a00); // vmov.f32 s3, #1.0
    assert_eq!(cpu.s(3), f(1.0));
    cpu.set_s(1, f(1.0));
    cpu.set_s(3, f(2.0));
    cpu.set_s(17, f(3.0));
    run(&mut cpu, &mut mem, 0xee41, 0x0aa8); // vmla.f32 s1, s3, s17
    assert_eq!(cpu.s(1), f(7.0));
    cpu.set_s(24, f(1.0));
    cpu.set_s(19, f(2.0));
    cpu.set_s(23, f(4.0));
    run(&mut cpu, &mut mem, 0xee19, 0xcaab); // vnmls.f32 s24, s19, s23 = -1 + 8
    assert_eq!(cpu.s(24), f(7.0));
    cpu.set_s(1, f(1.0));
    cpu.set_s(2, f(4.0));
    run(&mut cpu, &mut mem, 0xeec0, 0x0a81); // vdiv.f32 s1, s1, s2
    assert_eq!(cpu.s(1), f(0.25));
}

#[test]
fn compare_then_branch_flags() {
    let (mut cpu, mut mem) = machine();
    cpu.set_s(1, f(1.0));
    cpu.set_s(3, f(2.0));
    run(&mut cpu, &mut mem, 0xeef4, 0x0a61); // vcmp.f32 s1, s3
    assert_eq!(cpu.fpscr >> 28, 0b1000, "less than: N");
    assert_eq!(cpu.cpsr >> 28, 0, "VCMP alone leaves the CPSR alone");
    run(&mut cpu, &mut mem, 0xeef1, 0xfa10); // vmrs APSR_nzcv, fpscr
    assert_eq!(cpu.cpsr >> 28, 0b1000);
    assert!(cpu.condition(0xB), "blt is taken");
    cpu.set_s(1, 0x8000_0000);
    run(&mut cpu, &mut mem, 0xeef5, 0x0a40); // vcmp.f32 s1, #0  (-0 == +0)
    assert_eq!(cpu.fpscr >> 28, 0b0110);
}

#[test]
fn conversions() {
    let (mut cpu, mut mem) = machine();
    cpu.set_s(16, f(-2.75));
    run(&mut cpu, &mut mem, 0xeefd, 0x0ac8); // vcvt.s32.f32 s1, s16 (toward zero)
    assert_eq!(cpu.s(1), (-2i32) as u32);
    run(&mut cpu, &mut mem, 0xeef8, 0x0ae0); // vcvt.f32.s32 s1, s1
    assert_eq!(cpu.s(1), f(-2.0));
    cpu.set_s(0, f(0.1));
    run(&mut cpu, &mut mem, 0xeef7, 0x0ac0); // vcvt.f64.f32 d16, s0
    assert_eq!(cpu.d[16], f64::from(0.1f32).to_bits());
}

#[test]
fn doubles_and_core_transfers() {
    let (mut cpu, mut mem) = machine();
    cpu.d[17] = 1.25f64.to_bits();
    cpu.d[18] = 2.5f64.to_bits();
    run(&mut cpu, &mut mem, 0xee71, 0x0ba2); // vadd.f64 d16, d17, d18
    assert_eq!(cpu.d[16], 3.75f64.to_bits());
    run(&mut cpu, &mut mem, 0xec51, 0x0b30); // vmov r0, r1, d16
    let bits = 3.75f64.to_bits();
    assert_eq!((cpu.r[0], cpu.r[1]), (bits as u32, (bits >> 32) as u32));
    cpu.r[1] = f(9.0);
    run(&mut cpu, &mut mem, 0xee00, 0x1a10); // vmov s0, r1
    run(&mut cpu, &mut mem, 0xee10, 0x0a10); // vmov r0, s0
    assert_eq!(cpu.r[0], f(9.0));
}

#[test]
fn vpush_vpop_round_trip() {
    let (mut cpu, mut mem) = machine();
    cpu.set_s(16, f(16.0));
    cpu.set_s(17, f(17.0));
    run(&mut cpu, &mut mem, 0xed2d, 0x8a02); // vpush {s16, s17}
    assert_eq!(cpu.r[13], 0x8000 - 8);
    assert_eq!(mem.read_u32(0x8000 - 8), Some(f(16.0)));
    assert_eq!(mem.read_u32(0x8000 - 4), Some(f(17.0)));
    cpu.set_s(16, 0);
    cpu.set_s(17, 0);
    run(&mut cpu, &mut mem, 0xecbd, 0x8a02); // vpop {s16, s17}
    assert_eq!(
        (cpu.s(16), cpu.s(17), cpu.r[13]),
        (f(16.0), f(17.0), 0x8000)
    );
}

#[test]
fn vita_fpscr_flushes_denormals() {
    let (mut cpu, mut mem) = machine();
    // With the Vita's FZ, 1e-40 (a denormal) reads as zero: 1e-40 + 1e-40 == +0.
    cpu.set_s(3, f(1e-40));
    cpu.set_s(17, f(1.0));
    cpu.set_s(1, f(1e-40));
    run(&mut cpu, &mut mem, 0xee41, 0x0aa8); // vmla.f32 s1, s3, s17
    assert_eq!(cpu.s(1), 0);
    // Without FZ the same operation keeps the denormals.
    cpu.fpscr = 0;
    cpu.set_s(1, f(1e-40));
    run(&mut cpu, &mut mem, 0xee41, 0x0aa8);
    assert_eq!(cpu.s(1), f(1e-40) * 2);
}

#[test]
fn vfp_inside_an_it_block_is_conditional() {
    let (mut cpu, mut mem) = machine();
    // it eq ; vmoveq.f32 s3, #1.0 — with Z clear the move must not happen.
    let it = decode_thumb(0xbf08, 0, PC, ItState::default()).unwrap();
    let inside = decode_thumb(0xeef7, 0x1a00, PC + 2, it.next_it).unwrap();
    cpu.cpsr = 0;
    Exec::new(&mut cpu, &mut mem, PC + 2)
        .exec(&inside.insn)
        .unwrap();
    assert_eq!(cpu.s(3), 0);
}
