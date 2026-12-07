//! Semantics tests for the 32-bit Thumb-2 forms: addressing modes, block transfers, long
//! multiply, 16-bit immediates and bitfields.
//!
//! The random golden test in `golden.rs` drives the 16-bit decoder end to end. These tests pin the
//! pieces the 32-bit additions introduced, where a wrong writeback rule or field position is easy
//! to miss and expensive to debug on real code.

use divax_codegen::decode::decode_thumb;
use divax_codegen::exec::{Exec, ExecResult};
use divax_codegen::ir::ItState;
use divax_rt::{Cpu, GuestMemory};

const PC: u32 = 0x8100_0000;
const BASE: u32 = 0x2000;

fn machine() -> (Cpu, GuestMemory) {
    let mut cpu = Cpu::new();
    let mut mem = GuestMemory::new(0x1_0000).unwrap();
    #[allow(unused_mut)]
    let _ = &mut mem;
    cpu.r[0] = 0x1111_1111;
    cpu.r[1] = 0x2222_2222;
    cpu.r[2] = 0x3333_3333;
    cpu.r[6] = BASE;
    cpu.r[13] = 0x8000;
    cpu.r[15] = PC;
    (cpu, mem)
}

/// Decode `(low, high)` and execute it, returning the executor's outcome.
fn run(cpu: &mut Cpu, mem: &mut GuestMemory, low: u16, high: u16) -> ExecResult {
    let decoded = decode_thumb(low, high, cpu.pc(), ItState::default())
        .unwrap_or_else(|e| panic!("decode failed for 0x{low:04x}{high:04x}: {e:?}"));
    let mut exec = Exec::new(cpu, mem, PC);
    exec.exec(&decoded.insn)
        .unwrap_or_else(|e| panic!("exec failed for 0x{low:04x}{high:04x}: {e:?}"))
}

#[test]
fn ldr_word_immediate_offset() {
    let (mut cpu, mut mem) = machine();
    mem.write_u32(BASE + 0x15c, 0xDEAD_BEEF).unwrap();
    // ldr.w r0, [r6, #0x15c]   (verified against capstone)
    run(&mut cpu, &mut mem, 0xf8d6, 0x015c);
    assert_eq!(cpu.r[0], 0xDEAD_BEEF);
    assert_eq!(cpu.r[6], BASE, "plain offset must not write back");
}

#[test]
fn ldr_byte_and_halfword_sizes() {
    let (mut cpu, mut mem) = machine();
    mem.write_u8(BASE + 4, 0xAB).unwrap();
    mem.write_u16(BASE + 8, 0xCDEF).unwrap();
    // ldrb.w r0, [r6, #4] ; ldrh.w r1, [r6, #8]
    run(&mut cpu, &mut mem, 0xf896, 0x0004);
    assert_eq!(cpu.r[0], 0xAB);
    run(&mut cpu, &mut mem, 0xf8b6, 0x1008);
    assert_eq!(cpu.r[1], 0xCDEF);
}

#[test]
fn preindexed_store_writes_back_the_effective_address() {
    let (mut cpu, mut mem) = machine();
    // str r0, [r6, #4]!  (capstone). `f8c6 0f04` would be `str.w r0, [r6, #0xf04]`: bit 7 of the
    // first halfword selects the 12-bit positive form, so the indexed forms have it clear.
    run(&mut cpu, &mut mem, 0xf846, 0x0f04);
    assert_eq!(cpu.r[6], BASE + 4, "pre-indexed store updates the base");
    assert_eq!(mem.read_u32(BASE + 4), Some(0x1111_1111));
}

#[test]
fn movw_and_movt_compose_a_32_bit_constant() {
    let (mut cpu, mut mem) = machine();
    // movw r0, #0xd928 ; movt r0, #0x8165  (real encodings from the game's text)
    run(&mut cpu, &mut mem, 0xf64d, 0x1028);
    assert_eq!(cpu.r[0], 0x0000_D928);
    run(&mut cpu, &mut mem, 0xf2c8, 0x1065);
    assert_eq!(cpu.r[0], 0x8165_D928, "MOVT keeps the low halfword");
}

#[test]
fn addw_is_a_plain_addition() {
    let (mut cpu, mut mem) = machine();
    // addw r8, r5, #0xeec  (real encoding)
    cpu.r[5] = 0x0000_1000;
    run(&mut cpu, &mut mem, 0xf605, 0x68ec);
    assert_eq!(cpu.r[8], 0x0000_1EEC);
}

#[test]
fn ldm_loads_and_writes_back() {
    let (mut cpu, mut mem) = machine();
    mem.write_u32(BASE, 0xAAAA_AAAA).unwrap();
    mem.write_u32(BASE + 4, 0xBBBB_BBBB).unwrap();
    // ldm.w r6!, {r0, r1}: bit 4 = L, bit 5 = W.
    run(&mut cpu, &mut mem, 0xe8b6, 0x0003);
    assert_eq!(cpu.r[0], 0xAAAA_AAAA);
    assert_eq!(cpu.r[1], 0xBBBB_BBBB);
    assert_eq!(
        cpu.r[6],
        BASE + 8,
        "writeback advances past the second word"
    );
}

#[test]
fn stm_stores_the_register_list() {
    let (mut cpu, mut mem) = machine();
    // stm.w r6!, {r0, r1}
    run(&mut cpu, &mut mem, 0xe8a6, 0x0003);
    assert_eq!(mem.read_u32(BASE), Some(0x1111_1111));
    assert_eq!(mem.read_u32(BASE + 4), Some(0x2222_2222));
    assert_eq!(cpu.r[6], BASE + 8);
}

#[test]
fn umull_writes_a_64_bit_product_to_a_pair() {
    let (mut cpu, mut mem) = machine();
    cpu.r[5] = 0xFFFF_FFFF;
    cpu.r[0] = 0x0000_0002;
    // umull r2, r3, r5, r0  (real encoding 0xfba52300) -> 0x1_FFFF_FFFE in r3:r2
    run(&mut cpu, &mut mem, 0xfba5, 0x2300);
    assert_eq!(cpu.r[2], 0xFFFF_FFFE);
    assert_eq!(cpu.r[3], 0x0000_0001);
}

#[test]
fn bfc_clears_a_field() {
    let (mut cpu, mut mem) = machine();
    cpu.r[3] = 0xFFFF_FFFF;
    // bfc r3, #0, #0x14  (real encoding 0xf36f0313) clears the low 20 bits
    run(&mut cpu, &mut mem, 0xf36f, 0x0313);
    assert_eq!(cpu.r[3], 0xFFF0_0000);
}

#[test]
fn ubfx_extracts_a_field() {
    let (mut cpu, mut mem) = machine();
    cpu.r[8] = 0x1234_5678;
    // ubfx lr, r8, #0, #0xf  (real encoding 0xf3c80e0e) keeps the low 15 bits
    run(&mut cpu, &mut mem, 0xf3c8, 0x0e0e);
    assert_eq!(cpu.r[14], 0x0000_5678);
}

#[test]
fn strd_stores_a_register_pair() {
    let (mut cpu, mut mem) = machine();
    // strd fp, sl, [sp]  (real encoding 0xe9cdba00)
    cpu.r[11] = 0xAAAA_AAAA;
    cpu.r[10] = 0xBBBB_BBBB;
    run(&mut cpu, &mut mem, 0xe9cd, 0xba00);
    assert_eq!(mem.read_u32(0x8000), Some(0xAAAA_AAAA));
    assert_eq!(mem.read_u32(0x8004), Some(0xBBBB_BBBB));
}

#[test]
fn conditional_32bit_branch_respects_flags() {
    let (mut cpu, mut mem) = machine();
    cpu.set_flag(Cpu::Z, true);
    // beq.w with a forward offset
    let outcome = run(&mut cpu, &mut mem, 0xf000, 0x8008);
    assert!(
        matches!(outcome, ExecResult::Branched { .. }),
        "BEQ must be taken when Z=1"
    );
}

#[test]
fn every_32bit_form_that_decodes_also_executes() {
    // Sweep a slice of the real instruction space: anything the decoder accepts must not panic
    // and must produce a defined outcome. This catches IR variants the executor forgot.
    let (mut cpu, mut mem) = machine();
    let mut decoded_count = 0u32;
    for low in [
        0xe8a6u16, 0xe8b6, 0xe9d6, 0xe9c6, 0xea4f, 0xeb0f, 0xf04f, 0xf240, 0xf2c0, 0xf36f, 0xf3c5,
        0xf846, 0xf8c6, 0xf8d6, 0xfa0f, 0xfb80, 0xfba0,
    ] {
        for high in [0x0000u16, 0x0001, 0x2301, 0x0b04] {
            let Ok(decoded) = decode_thumb(low, high, PC, ItState::default()) else {
                continue;
            };
            decoded_count += 1;
            let mut exec = Exec::new(&mut cpu, &mut mem, PC);
            // An out-of-bounds access is a legitimate outcome; a panic is not.
            let _ = exec.exec(&decoded.insn);
        }
    }
    assert!(
        decoded_count > 20,
        "expected the sweep to decode real forms, got {decoded_count}"
    );
}

// ---- Regressions found by checking the decoder's IR choice against Capstone ------------------

/// Every encoding below is a real word from the game's text, with Capstone's reading.
#[test]
fn signed_loads_sign_extend() {
    let (mut cpu, mut mem) = machine();
    mem.write_u8(BASE + 4, 0x80).unwrap();
    mem.write_u16(BASE + 0x4c, 0x8001).unwrap();
    cpu.r[1] = BASE;
    // ldrsb.w r1, [r6, #4]
    run(&mut cpu, &mut mem, 0xf996, 0x1004);
    assert_eq!(cpu.r[1], 0xFFFF_FF80);
    cpu.r[1] = BASE;
    // ldrsh.w r2, [r1, #0x4c]
    run(&mut cpu, &mut mem, 0xf9b1, 0x204c);
    assert_eq!(cpu.r[2], 0xFFFF_8001);
}

#[test]
fn negative_and_post_indexed_offsets() {
    let (mut cpu, mut mem) = machine();
    mem.write_u16(BASE - 2, 0x7FFE).unwrap();
    cpu.r[1] = BASE;
    // ldrsh r1, [r1, #-0x2]
    run(&mut cpu, &mut mem, 0xf931, 0x1c02);
    assert_eq!(cpu.r[1], 0x7FFE);
    mem.write_u8(BASE, 0xFF).unwrap();
    cpu.r[14] = BASE;
    // ldrsb r0, [lr], #1
    run(&mut cpu, &mut mem, 0xf91e, 0x0b01);
    assert_eq!((cpu.r[0], cpu.r[14]), (0xFFFF_FFFF, BASE + 1));
}

#[test]
fn wide_literal_load_is_relative_to_aligned_pc() {
    let (mut cpu, mut mem) = machine();
    // ldr.w r0, [pc, #0x10] at PC (word aligned): Align(PC + 4, 4) + 0x10.
    let target = PC + 4 + 0x10;
    let mut big = GuestMemory::new(0x1_0000).unwrap();
    let _ = &mut mem;
    let decoded = decode_thumb(0xf8df, 0x0010, PC, ItState::default()).unwrap();
    let divax_codegen::Insn::Load { rn, offset, .. } = decoded.insn else {
        panic!("not a load: {:?}", decoded.insn);
    };
    assert_eq!(rn, divax_codegen::ir::Reg::PC);
    assert_eq!(offset, divax_codegen::ir::AddrOffset::Imm(4 + 0x10));
    // Execute at a small address so the literal is inside the test memory.
    let pc = 0x1002;
    big.write_u32(((pc + 4) & !3) + 0x10, 0xCAFE_F00D).unwrap();
    let decoded = decode_thumb(0xf8df, 0x0010, pc, ItState::default()).unwrap();
    Exec::new(&mut cpu, &mut big, pc)
        .exec(&decoded.insn)
        .unwrap();
    assert_eq!(cpu.r[0], 0xCAFE_F00D);
    let _ = target;
}

#[test]
fn immediate_shifts_are_mov_not_orr() {
    let (mut cpu, mut mem) = machine();
    cpu.r[10] = 0x8000_0000;
    // asr.w fp, sl, #0x1f
    run(&mut cpu, &mut mem, 0xea4f, 0x7bea);
    assert_eq!(cpu.r[11], 0xFFFF_FFFF);
    cpu.r[12] = 3;
    // lsl.w r3, ip, #3
    run(&mut cpu, &mut mem, 0xea4f, 0x03cc);
    assert_eq!(cpu.r[3], 24);
}

#[test]
fn multiply_and_rotated_extend() {
    let (mut cpu, mut mem) = machine();
    cpu.r[2] = 6;
    cpu.r[3] = 7;
    cpu.r[0] = 100;
    // mla r0, r2, r3, r0
    run(&mut cpu, &mut mem, 0xfb02, 0x0003);
    assert_eq!(cpu.r[0], 142);
    cpu.r[0] = 0x0000_AB00;
    // uxtb.w r0, r0, ror #8
    run(&mut cpu, &mut mem, 0xfa5f, 0xf090);
    assert_eq!(cpu.r[0], 0xAB);
}

#[test]
fn thumb_expand_imm_patterns_and_carry() {
    // ThumbExpandImm: i:imm3:imm8 with the replication patterns and the rotated form.
    // mov.w r0, #0x00ab00ab ; mov.w r0, #0xab00ab00 ; mov.w r0, #0xabababab ; mov.w r0, #0x80000000
    let cases = [
        (0xf04f, 0x10ab, 0x00AB_00AB),
        (0xf04f, 0x20ab, 0xAB00_AB00),
        (0xf04f, 0x30ab, 0xABAB_ABAB),
        (0xf04f, 0x4000, 0x8000_0000),
        (0xf44f, 0x7080, 0x0000_0100),
    ];
    for (low, high, value) in cases {
        let (mut cpu, mut mem) = machine();
        run(&mut cpu, &mut mem, low, high);
        assert_eq!(cpu.r[0], value, "0x{low:04x} 0x{high:04x}");
    }
    // tst.w r0, #0x80000000 sets C from the rotated immediate.
    let (mut cpu, mut mem) = machine();
    cpu.cpsr = 0;
    run(&mut cpu, &mut mem, 0xf010, 0x4f00);
    assert!(cpu.flag(divax_rt::Cpu::C), "rotated immediate sets C");
}

#[test]
fn cmn_with_immediate_is_not_cmp() {
    let (mut cpu, mut mem) = machine();
    cpu.r[0] = 0xFFFF_FFFF;
    // cmn.w r0, #1 : 0xFFFFFFFF + 1 = 0 -> Z and C set.
    run(&mut cpu, &mut mem, 0xf110, 0x0f01);
    assert!(cpu.flag(divax_rt::Cpu::Z) && cpu.flag(divax_rt::Cpu::C));
}

// ---- Exclusive access ---------------------------------------------------------------------

/// The atomic increment the game's code uses: ldrex r0, [r1]; adds r0, #1; strex r2, r0, [r1].
#[test]
fn exclusive_increment_and_failure() {
    let (mut cpu, mut mem) = machine();
    cpu.r[1] = BASE;
    mem.write_u32(BASE, 41).unwrap();
    run(&mut cpu, &mut mem, 0xe851, 0x0f00); // ldrex r0, [r1]
    assert_eq!(cpu.r[0], 41);
    cpu.r[0] += 1;
    run(&mut cpu, &mut mem, 0xe841, 0x0200); // strex r2, r0, [r1]
    assert_eq!((cpu.r[2], mem.read_u32(BASE)), (0, Some(42)));
    // A second STREX without a new LDREX has no reservation and must fail.
    cpu.r[0] = 99;
    run(&mut cpu, &mut mem, 0xe841, 0x0200);
    assert_eq!((cpu.r[2], mem.read_u32(BASE)), (1, Some(42)));
    // CLREX releases a reservation.
    run(&mut cpu, &mut mem, 0xe851, 0x0f00);
    run(&mut cpu, &mut mem, 0xf3bf, 0x8f2f); // clrex
    run(&mut cpu, &mut mem, 0xe841, 0x0200);
    assert_eq!(cpu.r[2], 1);
}

#[test]
fn exclusive_sizes_and_offsets() {
    let (mut cpu, mut mem) = machine();
    cpu.r[1] = BASE;
    mem.write_u32(BASE, 0x1234_56F0).unwrap();
    run(&mut cpu, &mut mem, 0xe8d1, 0x0f4f); // ldrexb r0, [r1]
    assert_eq!(cpu.r[0], 0xF0);
    cpu.r[4] = 0x0F;
    run(&mut cpu, &mut mem, 0xe8c1, 0x4f40); // strexb r0, r4, [r1]
    assert_eq!((cpu.r[0], mem.read_u32(BASE)), (0, Some(0x1234_560F)));
    run(&mut cpu, &mut mem, 0xe8d1, 0x0f5f); // ldrexh r0, [r1]
    assert_eq!(cpu.r[0], 0x560F);
    cpu.r[2] = BASE;
    mem.write_u32(BASE + 4, 7).unwrap();
    run(&mut cpu, &mut mem, 0xe852, 0x1f01); // ldrex r1, [r2, #4]
    assert_eq!(cpu.r[1], 7);
    // ldrexd r0, r1, [r2] ; strexd r3, r2, r1, [r4]
    mem.write_u64(BASE + 8, 0xAAAA_BBBB_CCCC_DDDD).unwrap();
    cpu.r[2] = BASE + 8;
    run(&mut cpu, &mut mem, 0xe8d2, 0x017f);
    assert_eq!((cpu.r[0], cpu.r[1]), (0xCCCC_DDDD, 0xAAAA_BBBB));
    cpu.r[4] = BASE + 8;
    cpu.r[2] = 0x1111_1111;
    cpu.r[1] = 0x2222_2222;
    run(&mut cpu, &mut mem, 0xe8c4, 0x2173);
    assert_eq!(
        (cpu.r[3], mem.read_u64(BASE + 8)),
        (0, Some(0x2222_2222_1111_1111))
    );
}

#[test]
fn multiply_subtract() {
    let (mut cpu, mut mem) = machine();
    cpu.r[0] = 3;
    cpu.r[4] = 7;
    cpu.r[5] = 100;
    // mls r0, r0, r4, r5 (from the game, 0x813a3ec8): r0 = r5 - r0 * r4
    run(&mut cpu, &mut mem, 0xfb00, 0x5014);
    assert_eq!(cpu.r[0], 79);
}
