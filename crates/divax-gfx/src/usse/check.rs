//! Cross-checks of decoded programs against what their GXP header declares: the compiler wrote
//! down how many primary attributes, secondary attributes and temporaries each program uses, so a
//! misread operand shows up as a register outside those counts.

use super::*;
use crate::gxp::Program;

/// What one program's check found.
#[derive(Debug, Default)]
pub struct Report {
    pub decoded: usize,
    pub errors: Vec<Error>,
    /// Registers outside the declared counts, and branches outside the program.
    pub violations: Vec<String>,
    /// Register references compared with a declared count.
    pub compared: usize,
    /// The highest register touched per bank, plus one: PA, SA, temporaries.
    pub used: [u32; 3],
}

fn touch(
    report: &mut Report,
    program: &Program,
    inst: &Inst,
    op: &Operand,
    channels: u8,
    shift: i32,
) {
    let (slot, limit) = match op.bank {
        Bank::PrimAttr => (0, u32::from(program.primary_regs)),
        Bank::SecAttr => (1, u32::from(program.secondary_regs)),
        Bank::Temp => (2, program.temp_regs),
        _ => return,
    };
    for c in (0..4u32).filter(|c| channels & (1 << c) != 0) {
        let reg = i32::from(op.num) + shift + (c * op.ty.size() / 4) as i32;
        // C10 packs three components in a register; its layout is not checked past the first.
        if op.ty == Type::C10 && c > 0 {
            continue;
        }
        report.compared += 1;
        report.used[slot] = report.used[slot].max(reg.max(-1).wrapping_add(1) as u32);
        if reg < 0 || reg as u32 >= limit {
            report.violations.push(format!(
                "{:016x} {inst}: {:?} {reg} (bildirilen {limit})",
                inst.word, op.bank
            ));
        }
    }
}

/// Which register components a source reads: its swizzle through the instruction's source mask.
fn read_channels(op: &Operand, mask: u8) -> u8 {
    (0..4)
        .filter(|i| mask & (1 << i) != 0)
        .filter_map(|i| match op.swizzle[i] {
            Chan::X => Some(1),
            Chan::Y => Some(2),
            Chan::Z => Some(4),
            Chan::W => Some(8),
            _ => None,
        })
        .fold(0, |a, b| a | b)
}

fn walk(report: &mut Report, program: &Program, inst: &Inst, steps: &[[i32; 17]; 4]) {
    if let Op::Dual { first, second } = &inst.op {
        walk(report, program, first, steps);
        walk(report, program, second, steps);
        return;
    }
    let mut mask = inst.mask;
    for i in 0..inst.repeat.count {
        if let Some(d) = &inst.dest {
            match inst.op {
                Op::Load { count, .. } => {
                    for k in 0..i32::from(count) {
                        let bytes = k * d.ty.size() as i32;
                        touch(report, program, inst, d, 1, bytes / 4);
                    }
                }
                // What a sample writes depends on the sampler.
                Op::Sample { .. } => touch(report, program, inst, d, 1, 0),
                _ => {
                    let shift = match inst.op {
                        Op::DotRotate { .. } => 0,
                        _ => exec::step(inst, d, 3, i, steps),
                    };
                    touch(report, program, inst, d, mask, shift);
                }
            }
        }
        if matches!(inst.op, Op::DotRotate { .. }) {
            mask = ((mask << 1) | (mask >> 3)) & 0xF;
        }
        for (slot, s) in inst.src.iter().enumerate() {
            let Some(s) = s else { continue };
            // The sampler of SMP is four registers of texture words; its LOD or gradient has
            // its own extent.
            if matches!(inst.op, Op::Sample { .. }) && slot > 0 {
                continue;
            }
            let channels = match inst.op {
                // Two sources of two components: the selectors x and y are the first's, z and w
                // the second's x and y.
                Op::Pack { use_src2: true, .. } => {
                    let picked = inst.src[1].map_or(0, |s| read_channels(&s, inst.src_mask));
                    if slot == 1 {
                        picked & 0b11
                    } else {
                        picked >> 2
                    }
                }
                _ => read_channels(s, inst.src_mask),
            };
            touch(
                report,
                program,
                inst,
                s,
                channels,
                exec::step(inst, s, slot, i, steps),
            );
        }
    }
}

pub fn check(program: &Program) -> Report {
    let mut report = Report::default();
    for (code, secondary) in [(&program.primary, false), (&program.secondary, true)] {
        let mut steps = [[0i32; 17]; 4];
        for row in &mut steps {
            for (i, s) in row.iter_mut().enumerate() {
                *s = i as i32;
            }
        }
        for (pc, &word) in code.iter().enumerate() {
            let inst = match decode(word, secondary) {
                Ok(inst) => inst,
                Err(e) => {
                    report.errors.push(e);
                    continue;
                }
            };
            report.decoded += 1;
            match &inst.op {
                Op::Smlsi { .. } | Op::Smbo { .. } => exec::set_steps(&inst.op, &mut steps),
                Op::Branch { offset, .. } => {
                    let target = pc as i64 + i64::from(*offset);
                    report.compared += 1;
                    if target < 0 || target > code.len() as i64 {
                        report
                            .violations
                            .push(format!("{word:016x} branch target {target}"));
                    }
                }
                _ => walk(&mut report, program, &inst, &steps),
            }
        }
    }
    report
}
