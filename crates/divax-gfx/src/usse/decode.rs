//! Instruction words to operands and operations.

use super::raw::{self, Form};
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// No encoding matches.
    Unmatched(u64),
    /// The encoding is known but has no semantics here.
    NoSemantics(&'static str, u64),
    /// A field holds a value with no meaning.
    Invalid(&'static str, &'static str, u64),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Unmatched(w) => write!(f, "{w:016x}: no encoding"),
            Error::NoSemantics(form, w) => write!(f, "{w:016x}: {form} is not decoded yet"),
            Error::Invalid(form, what, w) => write!(f, "{w:016x}: {form}: invalid {what}"),
        }
    }
}

const ONCE: Repeat = Repeat {
    count: 1,
    mode: RepeatMode::Slmsi,
    scale: [2; 4],
};

/// The fields of one word, and whether it belongs to the secondary program.
struct Fields {
    form: &'static Form,
    word: u64,
    secondary: bool,
}

/// How a register number is widened: doubled (vector) operands, and the number's width after
/// doubling, which decides where the temporaries end and the internal registers begin.
type Width = (bool, u8);

impl Fields {
    fn get(&self, name: &str) -> u32 {
        self.form.get(self.word, name)
    }

    fn flag(&self, name: &str) -> bool {
        self.get(name) != 0
    }

    fn invalid(&self, what: &'static str) -> Error {
        Error::Invalid(self.form.name, what, self.word)
    }

    /// `decode_dest` / `decode_src*`: widen the number, find the internal registers at the top of
    /// the temporaries, split the special bank, and place the secondary program's registers in SA.
    fn register(&self, bank: Option<Bank>, num: u32, (double, bits): Width) -> Operand {
        // `None` is the special bank: constants, or globals with bit 6 set.
        let mut num = num;
        if double && bank.is_some() && bank != Some(Bank::Immediate) {
            num = (num << 1) & 0xFF;
        }
        let mut bank = match bank {
            Some(b) => b,
            None if num & 0x40 != 0 => {
                num &= !0x40;
                Bank::Global
            }
            None => Bank::Constant,
        };
        let limit = (1u32 << bits) - if double { 8 } else { 4 };
        if bank == Bank::Temp && num >= limit {
            num = (num - limit) >> u32::from(double);
            bank = Bank::Internal;
        }
        if self.secondary && !matches!(bank, Bank::Internal | Bank::Constant | Bank::Immediate) {
            bank = Bank::SecAttr;
        }
        Operand {
            bank,
            num: num as u16,
            swizzle: XYZW,
            neg: false,
            abs: false,
            ty: Type::F32,
            gpi: false,
        }
    }

    fn dest(&self, num: &str, bank: &str, ext: bool, w: Width) -> Operand {
        let bank = match (ext, self.get(bank)) {
            (false, 0) => Some(Bank::Temp),
            (false, 1) => Some(Bank::Output),
            (false, 2) => Some(Bank::PrimAttr),
            (false, _) => Some(Bank::Indexed1),
            (true, 0) => Some(Bank::SecAttr),
            (true, 1) => None,
            (true, 2) => Some(Bank::Index),
            (true, _) => Some(Bank::Indexed2),
        };
        self.register(bank, self.get(num), w)
    }

    fn src0(&self, num: &str, bank: &str, ext: bool, w: Width) -> Operand {
        let bank = match (ext, self.get(bank)) {
            (false, 0) => Bank::Temp,
            (false, _) => Bank::PrimAttr,
            (true, 0) => Bank::Output,
            (true, _) => Bank::SecAttr,
        };
        self.register(Some(bank), self.get(num), w)
    }

    fn src12_bank(&self, bank: &str, ext: bool) -> Option<Bank> {
        match (ext, self.get(bank)) {
            (false, 0) => Some(Bank::Temp),
            (false, 1) => Some(Bank::Output),
            (false, 2) => Some(Bank::PrimAttr),
            (false, _) => Some(Bank::SecAttr),
            (true, 0) => Some(Bank::Indexed1),
            (true, 1) => None,
            (true, 2) => Some(Bank::Immediate),
            (true, _) => Some(Bank::Indexed2),
        }
    }

    fn src12(&self, num: &str, bank: &str, ext: bool, w: Width) -> Operand {
        self.register(self.src12_bank(bank, ext), self.get(num), w)
    }

    fn internal(&self, num: u32) -> Operand {
        Operand {
            gpi: true,
            ..self.register(Some(Bank::Internal), num, (false, 7))
        }
    }

    /// The 3-bit predicate of most instructions.
    fn ext_pred(&self) -> Pred {
        match self.get("pred") {
            0 => Pred::Always,
            p @ 1..=4 => Pred::If(p as u8 - 1),
            p @ 5..=6 => Pred::IfNot(p as u8 - 5),
            _ => Pred::PerComponent,
        }
    }

    /// The 3-bit predicate of vector instructions.
    fn vec_pred(&self) -> Pred {
        match self.get("pred") {
            0 => Pred::Always,
            p @ 1..=3 => Pred::If(p as u8 - 1),
            p @ 4..=6 => Pred::IfNot(p as u8 - 4),
            _ => Pred::PerComponent,
        }
    }

    /// The 2-bit predicate of integer instructions.
    fn short_pred(&self) -> Pred {
        match self.get("pred") {
            0 => Pred::Always,
            1 => Pred::If(0),
            2 => Pred::If(1),
            _ => Pred::IfNot(0),
        }
    }

    fn repeat(&self, scale: [u8; 4]) -> Repeat {
        Repeat {
            count: self.get("repeat_count") as u8 + 1,
            mode: RepeatMode::Slmsi,
            scale,
        }
    }

    fn repeat_mode(&self) -> RepeatMode {
        match self.get("repeat_mode") {
            0 => RepeatMode::External,
            1 => RepeatMode::Internal,
            2 => RepeatMode::Both,
            _ => RepeatMode::Slmsi,
        }
    }

    fn inst(&self, op: Op, pred: Pred) -> Inst {
        Inst {
            word: self.word,
            form: self.form.name,
            op,
            pred,
            dest: None,
            src: [None; 3],
            mask: 0,
            src_mask: 0,
            repeat: ONCE,
        }
    }
}

fn swizzle(text: &str) -> Swizzle {
    let mut out = [Chan::Undefined; 4];
    for (o, c) in out.iter_mut().zip(text.bytes()) {
        *o = match c {
            b'x' => Chan::X,
            b'y' => Chan::Y,
            b'z' => Chan::Z,
            b'w' => Chan::W,
            b'0' => Chan::Zero,
            b'1' => Chan::One,
            b'2' => Chan::Two,
            b'H' => Chan::Half,
            _ => Chan::Undefined,
        };
    }
    out
}

const CHANNELS: [Chan; 8] = [
    Chan::X,
    Chan::Y,
    Chan::Z,
    Chan::W,
    Chan::Zero,
    Chan::One,
    Chan::Two,
    Chan::Half,
];

/// Swizzle tables of `decode_vec34_swizzle` (three-component rows end in x).
const V4: [&str; 16] = [
    "xxxx", "yyyy", "zzzz", "wwww", "xyzw", "yzww", "xyzz", "xxyz", "xyxy", "xywz", "zxyw", "zwzw",
    "yzxz", "xxyy", "xzww", "xyz1",
];
const V4_EXT: [&str; 16] = [
    "yzxw", "zwxy", "xzwy", "yyww", "wyzw", "wzwz", "xyzx", "zzww", "xwzx", "yyyx", "yyyz", "xzyw",
    "xxxy", "zyxw", "yyzz", "zzzy",
];
const V3: [&str; 16] = [
    "xxxx", "yyyx", "zzzx", "wwwx", "xyzx", "yzwx", "xxyx", "xyxx", "yyxx", "yyzx", "zxyx", "xzyx",
    "yzxx", "zyxx", "zzyx", "xy1x",
];
const V3_EXT: [&str; 16] = [
    "xyyx", "yxyx", "xxzx", "yxxx", "xy0x", "x10x", "000x", "111x", "HHHx", "222x", "x00x", "????",
    "????", "????", "????", "????",
];
/// And those of `decode_dual_swizzle`.
const DUAL_V4: [&str; 16] = [
    "xxxx", "yyyy", "zzzz", "wwww", "xyzw", "yzww", "xyzz", "xxyz", "xyxy", "xywz", "zxyw", "zwzw",
    "0000", "HHHH", "1111", "2222",
];
const DUAL_V4_EXT: [&str; 16] = [
    "yzxw", "zwxy", "xzwy", "yyww", "wyzw", "wzwz", "xyzx", "zzww", "xwzx", "yyyx", "yyyz", "zwzw",
    "yzxz", "xxyy", "xzww", "xyz1",
];
const DUAL_V3: [&str; 16] = [
    "xxxx", "yyyx", "zzzx", "wwwx", "xyzx", "yzwx", "xxyx", "xyxx", "yyxx", "yyzx", "zxyx", "xzyx",
    "000x", "HHHx", "111x", "222x",
];
const DUAL_V3_EXT: [&str; 16] = [
    "xyyx", "yxyx", "xxzx", "yxxx", "xy0x", "x10x", "xzyx", "yzxx", "zyxx", "zzyx", "xy1x", "????",
    "????", "????", "????", "????",
];

fn vec34(code: u32, ext: bool, vec4: bool) -> Swizzle {
    let table = match (vec4, ext) {
        (true, false) => &V4,
        (true, true) => &V4_EXT,
        (false, false) => &V3,
        (false, true) => &V3_EXT,
    };
    swizzle(table[code as usize & 15])
}

fn dual_swizzle(code: u32, ext: bool, vec4: bool) -> Swizzle {
    let table = match (vec4, ext) {
        (true, false) => &DUAL_V4,
        (true, true) => &DUAL_V4_EXT,
        (false, false) => &DUAL_V3,
        (false, true) => &DUAL_V3_EXT,
    };
    swizzle(table[code as usize & 15])
}

fn modifier(op: &mut Operand, bits: u32) {
    op.neg = bits & 1 != 0;
    op.abs = bits & 2 != 0;
}

/// `decode_write_mask`: outside the internal registers an F32 write covers x and y, and an F16
/// write covers component pairs.
fn write_mask(bank: Bank, mask: u32, f16: bool) -> u8 {
    let plain = !matches!(
        bank,
        Bank::PrimAttr | Bank::SecAttr | Bank::Output | Bank::Internal | Bank::Temp
    );
    if bank == Bank::Internal || (f16 && plain) {
        return mask as u8;
    }
    if f16 {
        (if mask & 1 != 0 { 0b0011 } else { 0 }) | (if mask & 4 != 0 { 0b1100 } else { 0 })
    } else {
        mask as u8 & 0b11
    }
}

/// Decode a word of the primary program, or (`secondary`) of the secondary one.
pub fn decode(word: u64, secondary: bool) -> Result<Inst, Error> {
    let form = raw::form(word).ok_or(Error::Unmatched(word))?;
    let f = Fields {
        form,
        word,
        secondary,
    };
    match form.name {
        "VMAD2" => Ok(vmad2(&f)),
        "V32NMAD" | "V16NMAD" => Ok(vnmad(&f)),
        "VMAD" => Ok(vmad(&f)),
        "VDP" => Ok(vdp(&f)),
        "VDUAL" => vdual(&f),
        "VCOMP" => vcomp(&f),
        "VMOV" => vmov(&f),
        "VPCK" => Ok(vpck(&f)),
        "VTST" => vtst(&f),
        "VBW" => vbw(&f),
        "I16MAD" => Ok(i16mad(&f)),
        "I32MAD" => Ok(i32mad(&f)),
        "SMP" => smp(&f),
        "VLDST" => vldst(&f),
        "LIMM" => Ok(limm(&f)),
        "BR" => br(&f),
        "KILL" => Ok(kill(&f)),
        "SMLSI" => Ok(smlsi(&f)),
        "SMBO" => Ok(smbo(&f)),
        "PHAS" => Ok(f.inst(Op::Phase, Pred::Always)),
        "NOP" => Ok(f.inst(Op::Nop, Pred::Always)),
        "SPEC" => Ok(f.inst(Op::Spec, Pred::Always)),
        name => Err(Error::NoSemantics(name, word)),
    }
}

const VECTOR: Width = (true, 7);
const SCALAR: Width = (false, 7);

fn vmad2(f: &Fields) -> Inst {
    const S0: [&str; 8] = [
        "xxxx", "yyyy", "zzzz", "wwww", "xyzw", "yzxw", "xyww", "zwxy",
    ];
    const S1: [&str; 8] = [
        "xxxx", "yyyy", "zzzz", "wwww", "xyzw", "xyyz", "yyww", "wyzw",
    ];
    const S2: [&str; 8] = [
        "xxxx", "yyyy", "zzzz", "wwww", "xyzw", "xzww", "xxyz", "xyzz",
    ];
    let f16 = f.flag("dat_fmt");
    let ty = if f16 { Type::F16 } else { Type::F32 };
    let mut dest = f.dest("dest_n", "dest_bank", false, VECTOR);
    let mut s0 = f.src0("src0_n", "src0_bank", false, VECTOR);
    let mut s1 = f.src12("src1_n", "src1_bank", f.flag("src1_bank_ext"), VECTOR);
    let mut s2 = f.src12("src2_n", "src2_bank", f.flag("src2_bank_ext"), VECTOR);
    s0.swizzle = swizzle(S0[(f.get("src0_swiz_bits01") | f.get("src0_swiz_bits2") << 2) as usize]);
    s1.swizzle = swizzle(S1[(f.get("src1_swiz_bits01") | f.get("src1_swiz_bit2") << 2) as usize]);
    s2.swizzle = swizzle(S2[f.get("src2_swiz") as usize]);
    s0.abs = f.flag("src0_abs");
    modifier(&mut s1, f.get("src1_mod"));
    modifier(&mut s2, f.get("src2_mod"));
    for o in [&mut dest, &mut s0, &mut s1, &mut s2] {
        o.ty = ty;
    }
    let mask = write_mask(dest.bank, f.get("dest_mask"), f16);
    Inst {
        dest: Some(dest),
        src: [Some(s0), Some(s1), Some(s2)],
        mask,
        src_mask: mask,
        // The two-bit field counts like the extended predicate.
        ..f.inst(
            Op::Alu {
                op: Alu::Mad,
                components: 4,
            },
            f.ext_pred(),
        )
    }
}

fn vnmad(f: &Fields) -> Inst {
    let ty = if f.form.name == "V32NMAD" {
        Type::F32
    } else {
        Type::F16
    };
    let op = [
        Alu::Mul,
        Alu::Add,
        Alu::Frc,
        Alu::Dsx,
        Alu::Dsy,
        Alu::Min,
        Alu::Max,
        Alu::Dot,
    ][f.get("op2") as usize];
    let mut dest = f.dest("dest_n", "dest_bank_sel", f.flag("dest_bank_ext"), VECTOR);
    let mut s1 = f.src12("src1_n", "src1_bank_sel", f.flag("src1_bank_ext"), VECTOR);
    let mut s2 = f.src12("src2_n", "src2_bank_sel", f.flag("src2_bank_ext"), VECTOR);
    modifier(&mut s1, f.get("src1_mod"));
    s2.abs = f.flag("src2_mod");
    let code = f.get("src1_swiz_0_6")
        | f.get("src1_swiz_7_8") << 7
        | f.get("src1_swiz_9") << 9
        | f.get("src1_swiz_10_11") << 10;
    for (i, c) in s1.swizzle.iter_mut().enumerate() {
        *c = CHANNELS[(code >> (3 * i)) as usize & 7];
    }
    s2.swizzle = vec34(f.get("src2_swiz"), false, true);
    for o in [&mut dest, &mut s1, &mut s2] {
        o.ty = ty;
    }
    let mask = f.get("dest_mask") as u8;
    Inst {
        dest: Some(dest),
        src: [None, Some(s1), Some(s2)],
        mask,
        src_mask: if op == Alu::Dot { 0b1111 } else { mask },
        ..f.inst(Op::Alu { op, components: 4 }, f.vec_pred())
    }
}

fn vmad(f: &Fields) -> Inst {
    let vec4 = f.flag("opcode2");
    let dest = f.dest("dest_n", "dest_bank", f.flag("dest_use_bank_ext"), VECTOR);
    let mut s0 = f.internal(f.get("gpi0_n"));
    let mut s1 = f.src12("src1_n", "src1_bank", f.flag("src1_bank_ext"), VECTOR);
    let mut s2 = f.internal(f.get("gpi1_n"));
    s0.swizzle = vec34(f.get("gpi0_swiz"), f.flag("gpi0_swiz_ext"), vec4);
    s1.swizzle = vec34(f.get("src1_swiz"), f.flag("src1_swiz_ext"), vec4);
    s2.swizzle = vec34(f.get("gpi1_swiz"), f.flag("gpi1_swiz_ext"), vec4);
    (s0.neg, s0.abs) = (f.flag("gpi0_neg"), f.flag("gpi0_abs"));
    (s1.neg, s1.abs) = (f.flag("src1_neg"), f.flag("src1_abs"));
    (s2.neg, s2.abs) = (f.flag("gpi1_neg"), f.flag("gpi1_abs"));
    let mask = f.get("write_mask") as u8;
    Inst {
        dest: Some(dest),
        src: [Some(s0), Some(s1), Some(s2)],
        mask,
        src_mask: mask,
        repeat: Repeat {
            mode: f.repeat_mode(),
            ..f.repeat([2, 2, 2, 4])
        },
        ..f.inst(
            Op::Alu {
                op: Alu::Mad,
                components: if vec4 { 4 } else { 3 },
            },
            f.vec_pred(),
        )
    }
}

fn vdp(f: &Fields) -> Inst {
    let vec4 = f.flag("opcode2");
    let dest = f.dest("dest_n", "dest_bank", f.flag("dest_use_bank_ext"), VECTOR);
    let mut s1 = f.src12("src1_n", "src1_bank", f.flag("src1_bank_ext"), VECTOR);
    let mut s2 = f.internal(f.get("gpi0_n"));
    s1.swizzle = ["src1_swiz_x", "src1_swiz_y", "src1_swiz_z", "src1_swiz_w"]
        .map(|n| CHANNELS[f.get(n) as usize]);
    (s1.neg, s1.abs) = (f.flag("src1_neg"), f.flag("src1_abs"));
    s2.swizzle = vec34(f.get("gpi0_swiz"), false, vec4);
    s2.abs = f.flag("gpi0_abs");
    Inst {
        dest: Some(dest),
        src: [None, Some(s1), Some(s2)],
        mask: f.get("write_mask") as u8,
        src_mask: if vec4 { 0b1111 } else { 0b0111 },
        repeat: Repeat {
            mode: f.repeat_mode(),
            ..f.repeat([2; 4])
        },
        ..f.inst(
            Op::DotRotate {
                components: if vec4 { 4 } else { 3 },
            },
            f.vec_pred(),
        )
    }
}

fn vcomp(f: &Fields) -> Result<Inst, Error> {
    let ty = |code| match code {
        0 => Ok(Type::F32),
        1 => Ok(Type::F16),
        2 => Ok(Type::C10),
        _ => Err(f.invalid("type")),
    };
    let op = [Alu::Rcp, Alu::Rsq, Alu::Log, Alu::Exp][f.get("op2") as usize];
    let mut dest = f.dest("dest_n", "dest_bank", f.flag("dest_bank_ext"), (true, 8));
    let mut s1 = f.src12("src1_n", "src1_bank", f.flag("src1_bank_ext"), (true, 8));
    modifier(&mut s1, f.get("src1_mod"));
    s1.ty = ty(f.get("src_type"))?;
    dest.ty = ty(f.get("dest_type"))?;
    Ok(Inst {
        dest: Some(dest),
        src: [None, Some(s1), None],
        mask: f.get("write_mask") as u8,
        src_mask: 1 << f.get("src_comp"),
        repeat: f.repeat([2; 4]),
        ..f.inst(Op::Alu { op, components: 1 }, f.ext_pred())
    })
}

fn vmov(f: &Fields) -> Result<Inst, Error> {
    let ty = [
        Type::I8,
        Type::I16,
        Type::I32,
        Type::C10,
        Type::F16,
        Type::F32,
        Type::U8,
        Type::U16,
    ][f.get("move_data_type") as usize];
    let vector = ty.is_float();
    let w = if vector { VECTOR } else { (false, 6) };
    let mut dest = f.dest("dest_n", "dest_bank_sel", f.flag("dest_bank_ext"), w);
    let mut s1 = f.src12("src1_n", "src1_bank_sel", f.flag("src1_bank_ext"), w);
    let mask = match ty {
        Type::F16 | Type::F32 => write_mask(dest.bank, f.get("dest_mask"), ty == Type::F16),
        Type::C10 => f.get("dest_mask") as u8,
        _ => 1,
    };
    if vector {
        s1.swizzle = vec34(f.get("src0_swiz"), false, true);
    }
    dest.ty = ty;
    s1.ty = ty;
    let move_type = f.get("move_type");
    let mut src = [None, Some(s1), None];
    let select = match move_type {
        0 => None,
        1 | 2 => {
            let ext = f.flag("end_or_src0_bank_ext");
            let mut s0 = f.src0("src0_n", "src0_bank_sel", ext, w);
            let mut s2 = f.src12("src2_n", "src2_bank_sel", f.flag("src2_bank_ext"), w);
            s0.ty = if move_type == 2 { Type::U8 } else { ty };
            s2.ty = ty;
            if f.flag("src0_comp_sel") {
                s0.swizzle = s1.swizzle;
            }
            s2.swizzle = s1.swizzle;
            src = [Some(s0), Some(s1), Some(s2)];
            Some(
                [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le]
                    [(f.get("test_bit_2") << 1 | f.get("test_bit_1")) as usize],
            )
        }
        _ => return Err(f.invalid("move type")),
    };
    let step = if matches!(ty, Type::F16 | Type::F32) {
        2
    } else {
        1
    };
    Ok(Inst {
        dest: Some(dest),
        src,
        mask,
        src_mask: mask,
        repeat: f.repeat([step; 4]),
        ..f.inst(Op::Move { select }, f.ext_pred())
    })
}

fn vpck(f: &Fields) -> Inst {
    const TYPES: [Type; 8] = [
        Type::U8,
        Type::I8,
        Type::O8,
        Type::U16,
        Type::I16,
        Type::F16,
        Type::F32,
        Type::C10,
    ];
    let to = TYPES[f.get("dest_fmt") as usize];
    let from = TYPES[f.get("src_fmt") as usize];
    let mut dest = f.dest("dest_n", "dest_bank_sel", f.flag("dest_bank_ext"), SCALAR);
    let s1_bank = f.src12_bank("src1_bank_sel", f.flag("src1_bank_ext"));
    let mut s1 = if from.is_float() {
        f.register(s1_bank, f.get("src1_n"), VECTOR)
    } else {
        // Integer sources are addressed in single registers.
        f.register(
            s1_bank,
            f.get("comp0_sel_bit1") | f.get("src1_n") << 1,
            SCALAR,
        )
    };
    let mut s2 = f.src12("src2_n", "src2_bank_sel", f.flag("src2_bank_ext"), VECTOR);
    dest.ty = to;
    s1.ty = from;
    s2.ty = from;
    let high = if from == Type::F32 {
        f.get("comp0_sel_bit1")
    } else {
        f.get("src2_n") & 1
    };
    let select = [
        f.get("comp_sel_0_bit0") | high << 1,
        f.get("comp_sel_1"),
        f.get("comp_sel_2"),
        f.get("comp_sel_3"),
    ]
    .map(|c| CHANNELS[c as usize]);
    s1.swizzle = select;
    let mask = f.get("dest_mask") as u8;
    let scale = f.flag("scale");
    // Two F32 sources feed the selection unless the plain x, xy, ... of one register is meant.
    let contiguous = matches!(mask, 0b1 | 0b11 | 0b111 | 0b1111);
    let count = mask.count_ones() as usize;
    let same = s1.num == s2.num && s1.bank == s2.bank;
    let use_src2 = from == Type::F32
        && s2.bank != Bank::Immediate
        && (select[..count] != XYZW[..count] || !same || !contiguous);
    // Integer conversions take their selectors in the order of the written components.
    let bytes = from == Type::U8 || to == Type::U8;
    let in_place = (from.is_float() && to.is_float()) || (scale && bytes);
    if !in_place {
        let mut taken = 0;
        for i in (0..4).filter(|i| mask & (1 << i) != 0) {
            s1.swizzle[i] = if bytes && mask == 0b1111 {
                select[i % 2]
            } else {
                taken += 1;
                select[taken - 1]
            };
        }
    }
    let step = if from.is_float() { 2 } else { 1 };
    Inst {
        dest: Some(dest),
        src: [None, Some(s1), use_src2.then_some(s2)],
        mask,
        src_mask: mask,
        repeat: f.repeat([1, step, step, 1]),
        ..f.inst(Op::Pack { scale, use_src2 }, f.ext_pred())
    }
}

fn vtst(f: &Fields) -> Result<Inst, Error> {
    let (sel, code) = (f.get("alu_sel"), f.get("alu_op"));
    let float = if f.flag("prec") { Type::F32 } else { Type::F16 };
    let (alu, ty) = match (sel, code) {
        (0, 2) => (Alu::Add, float),
        (0, 3) => (Alu::Frc, float),
        (0, 4) => (Alu::Rcp, float),
        (0, 5) => (Alu::Rsq, float),
        (0, 6) => (Alu::Log, float),
        (0, 7) => (Alu::Exp, float),
        (0, 8) => (Alu::Dot, float),
        (0, 9) => (Alu::Min, float),
        (0, 10) => (Alu::Max, float),
        (0, 11) => (Alu::Dsx, float),
        (0, 12) => (Alu::Dsy, float),
        (0, 13) => (Alu::Mul, float),
        (0, 14) => (Alu::Sub, float),
        (1, 6) => (Alu::Add, Type::I16),
        (1, 7) => (Alu::Sub, Type::I16),
        (1, 8) => (Alu::Mul, Type::I16),
        (1, 9) => (Alu::Add, Type::U16),
        (1, 10) => (Alu::Sub, Type::U16),
        (1, 11) => (Alu::Mul, Type::U16),
        (1, 12) => (Alu::Add, Type::I32),
        (1, 13) => (Alu::Add, Type::U32),
        (1, 14) => (Alu::Sub, Type::I32),
        (1, 15) => (Alu::Sub, Type::U32),
        (3, 0) => (Alu::And, Type::U32),
        (3, 1) => (Alu::Or, Type::U32),
        (3, 2) => (Alu::Xor, Type::U32),
        (3, 3) => (Alu::Shl, Type::U32),
        (3, 4) => (Alu::Shr, Type::U32),
        (3, 5) => (Alu::Rol, Type::U32),
        (3, 7) => (Alu::Asr, Type::U32),
        _ => return Err(f.invalid("test operation")),
    };
    // Sign test 0 leaves only the zero test: zero_test 1 is "zero", otherwise "not zero".
    let equal = f.get("zero_test") == 1;
    let cond = match (f.get("sign_test"), equal) {
        (0, false) => Cond::Ne,
        (0, true) => Cond::Eq,
        (1, false) => Cond::Lt,
        (1, true) => Cond::Le,
        (2, false) => Cond::Gt,
        (2, true) => Cond::Ge,
        _ => return Err(f.invalid("sign test")),
    };
    let channel = f.get("chan_cc") as u8;
    if channel >= 4 {
        return Err(f.invalid("channel merge"));
    }
    let w = if sel == 0 { (true, 8) } else { SCALAR };
    let mut s1 = f.src12("src1_n", "src1_bank", f.flag("src1_ext"), w);
    let mut s2 = f.src12("src2_n", "src2_bank", f.flag("src2_ext"), w);
    (s1.ty, s2.ty) = (ty, ty);
    s1.neg = f.flag("src1_neg");
    if f.flag("src2_vscomp") && sel == 0 {
        s2.swizzle = [Chan::X; 4];
    }
    Ok(Inst {
        src: [None, Some(s1), Some(s2)],
        src_mask: 1 << channel,
        ..f.inst(
            Op::Test {
                alu,
                cond,
                predicate: f.get("pdst_n") as u8,
                channel,
            },
            f.ext_pred(),
        )
    })
}

fn vbw(f: &Fields) -> Result<Inst, Error> {
    let op = match (f.get("op1"), f.flag("op2")) {
        (0b010, false) => Alu::And,
        (0b010, true) => Alu::Or,
        (0b011, _) => Alu::Xor,
        (0b100, false) => Alu::Shl,
        (0b100, true) => Alu::Rol,
        (0b101, false) => Alu::Shr,
        (0b101, true) => Alu::Asr,
        _ => return Err(f.invalid("bitwise operation")),
    };
    let ty = if f.flag("bitwise_partial") {
        Type::U16
    } else {
        Type::U32
    };
    let mut dest = f.dest("dest_n", "dest_bank", f.flag("dest_ext"), SCALAR);
    let mut s1 = f.src12("src1_n", "src1_bank", f.flag("src1_ext"), SCALAR);
    let mut s2 = f.src12("src2_n", "src2_bank", f.flag("src2_ext"), SCALAR);
    for o in [&mut dest, &mut s1, &mut s2] {
        o.ty = ty;
    }
    let rotate = f.get("src2_rot");
    let invert = f.flag("src2_invert");
    let immediate = (s2.bank == Bank::Immediate).then(|| {
        let value = f.get("src2_n") | f.get("src2_sel") << 7 | f.get("src2_exth") << 14;
        let value = if ty == Type::U16 {
            u32::from((value as u16).rotate_left(rotate & 15))
        } else {
            value.rotate_left(rotate)
        };
        let value = if invert { !value } else { value };
        if ty == Type::U16 {
            value & 0xFFFF
        } else {
            value
        }
    });
    let src2 = immediate.is_none().then_some(s2);
    Ok(Inst {
        dest: Some(dest),
        src: [None, Some(s1), src2],
        mask: 1,
        src_mask: 1,
        repeat: f.repeat([1; 4]),
        ..f.inst(
            Op::Bitwise {
                op,
                immediate,
                rotate: rotate as u8,
                invert,
            },
            f.ext_pred(),
        )
    })
}

fn i16mad(f: &Fields) -> Inst {
    let mode = f.get("mode");
    let signed = mode & 2 != 0;
    let saturate = mode & 1 != 0;
    let (wide, ty16, ty8) = if signed {
        (Type::I32, Type::I16, Type::I8)
    } else {
        (Type::U32, Type::U16, Type::U8)
    };
    let fmt = |v: u32| match v {
        0 => (ty8, false),
        1 => (ty16, false),
        2 => (ty16, true),
        _ => (ty8, true),
    };
    let (s1_ty, s1_hi) = fmt(f.get("src1_format"));
    let (s2_ty, s2_hi) = fmt(f.get("src2_format"));
    let mut dest = f.dest("dest_n", "dest_bank", f.flag("dest_bank_ext"), SCALAR);
    let mut s0 = f.src0("src0_n", "src0_bank", false, SCALAR);
    let mut s1 = f.src12("src1_n", "src1_bank", f.flag("src1_bank_ext"), SCALAR);
    let mut s2 = f.src12("src2_n", "src2_bank", f.flag("src2_bank_ext"), SCALAR);
    dest.ty = wide;
    s0.ty = ty16;
    s1.ty = s1_ty;
    s2.ty = s2_ty;
    s2.neg = f.flag("src2_neg");
    Inst {
        dest: Some(dest),
        src: [Some(s0), Some(s1), Some(s2)],
        mask: 1,
        src_mask: 1,
        repeat: f.repeat([1; 4]),
        ..f.inst(
            Op::IMad {
                high: [false, s1_hi, s2_hi],
                saturate,
            },
            f.short_pred(),
        )
    }
}

fn i32mad(f: &Fields) -> Inst {
    let signed = f.flag("is_signed");
    let (wide, narrow) = if signed {
        (Type::I32, Type::I16)
    } else {
        (Type::U32, Type::U16)
    };
    let wide_src2 = f.get("src2_type") == 2;
    let mut dest = f.dest("dest_n", "dest_bank", f.flag("dest_bank_ext"), SCALAR);
    let mut s0 = f.src0("src0_n", "src0_bank", false, SCALAR);
    let mut s1 = f.src12("src1_n", "src1_bank", f.flag("src1_bank_ext"), SCALAR);
    let mut s2 = f.src12("src2_n", "src2_bank", f.flag("src2_bank_ext"), SCALAR);
    dest.ty = wide;
    (s0.ty, s1.ty) = (narrow, narrow);
    s2.ty = if wide_src2 { wide } else { narrow };
    Inst {
        dest: Some(dest),
        src: [Some(s0), Some(s1), Some(s2)],
        mask: 1,
        src_mask: 1,
        repeat: f.repeat([1; 4]),
        ..f.inst(
            Op::IMad {
                high: [
                    f.flag("src0_high"),
                    f.flag("src1_high"),
                    f.flag("src2_high") && !wide_src2,
                ],
                saturate: f.flag("is_sat"),
            },
            f.short_pred(),
        )
    }
}

fn smp(f: &Fields) -> Result<Inst, Error> {
    let coord = match f.get("src0_type") {
        0 => Type::F32,
        1 => Type::F16,
        2 => Type::C10,
        _ => return Err(f.invalid("coordinate type")),
    };
    let bank = if f.flag("dest_use_pa") {
        Bank::PrimAttr
    } else {
        Bank::Temp
    };
    let mut dest = f.register(Some(bank), f.get("dest_n"), (false, 8));
    dest.ty = match f.get("fconv_type") {
        2 => Type::F16,
        3 => Type::F32,
        _ => Type::Sampler,
    };
    let mut s0 = f.src0("src0_n", "src0_bank", f.flag("src0_ext"), (true, 8));
    s0.ty = coord;
    let s1 = f.src12("src1_n", "src1_bank", f.flag("src1_ext"), (true, 8));
    let lod_mode = f.get("lod_mode") as u8;
    let mut s2 = f.src12("src2_n", "src2_bank", f.flag("src2_ext"), (true, 8));
    s2.ty = coord;
    let dim = f.get("dim") as u8 + 1;
    Ok(Inst {
        dest: Some(dest),
        src: [Some(s0), Some(s1), (lod_mode != 0).then_some(s2)],
        // The sampler's component count decides what is written.
        mask: 0b1111,
        src_mask: match dim {
            1 => 0b0001,
            3 => 0b0111,
            _ => 0b0011,
        },
        ..f.inst(
            Op::Sample {
                dim,
                lod_mode,
                sb_mode: f.get("sb_mode") as u8,
            },
            f.ext_pred(),
        )
    })
}

fn vldst(f: &Fields) -> Result<Inst, Error> {
    let store = match f.get("op1") {
        1 => false,
        2 => true,
        _ => return Err(f.invalid("memory operation")),
    };
    let ty = match f.get("data_type") {
        0 => Type::F32,
        1 => Type::I16,
        2 => Type::I8,
        _ => return Err(f.invalid("memory type")),
    };
    let mut s0 = f.src0("src0_n", "src0_bank", f.flag("src0_bank_ext"), SCALAR);
    let mut s1 = f.src12("src1_n", "src1_bank", f.flag("src1_bank_ext"), SCALAR);
    let mut s2 = f.src12("src2_n", "src2_bank", f.flag("src2_bank_ext"), SCALAR);
    (s0.ty, s1.ty, s2.ty) = (Type::I32, Type::I32, Type::I32);
    // Immediate offsets count elements.
    if s1.bank == Bank::Immediate {
        s1.num *= ty.size() as u16;
    }
    let count = f.get("mask_count") as u8 + 1;
    let moe_expand = f.flag("moe_expand");
    let mut inst = if store {
        s2.ty = ty;
        Inst {
            repeat: Repeat {
                count,
                mode: RepeatMode::Slmsi,
                scale: [1; 4],
            },
            ..f.inst(Op::Store { count, moe_expand }, f.ext_pred())
        }
    } else {
        let bank = if f.flag("dest_bank_primattr") {
            Bank::PrimAttr
        } else {
            Bank::Temp
        };
        let mut dest = f.register(Some(bank), f.get("dest_n"), (false, 8));
        dest.ty = ty;
        Inst {
            dest: Some(dest),
            mask: 1,
            ..f.inst(Op::Load { count, moe_expand }, f.ext_pred())
        }
    };
    inst.src = [Some(s0), Some(s1), Some(s2)];
    inst.src_mask = 1;
    Ok(inst)
}

fn limm(f: &Fields) -> Inst {
    let value = f.get("imm_value_first_21bits")
        | f.get("imm_value_bits21to25") << 21
        | f.get("imm_value_bits26to31") << 26;
    let mut dest = f.dest("dest_num", "dest_bank", f.flag("dest_bank_ext"), SCALAR);
    dest.ty = Type::U32;
    Inst {
        dest: Some(dest),
        mask: 1,
        ..f.inst(Op::LoadImmediate { value }, f.ext_pred())
    }
}

fn br(f: &Fields) -> Result<Inst, Error> {
    let offset = f.get("br_off") as i32;
    // Bit 38 marks a relative branch: the offset is a signed 20-bit count.
    if f.get("br_type") == 0 {
        return Err(f.invalid("absolute branch"));
    }
    let offset = (offset << 12) >> 12;
    Ok(f.inst(
        Op::Branch {
            offset,
            link: f.flag("save_link"),
        },
        f.ext_pred(),
    ))
}

fn kill(f: &Fields) -> Inst {
    // The opposite of the short predicate: the fragment survives where it holds.
    let pred = match f.get("pred") {
        0 => Pred::Always,
        1 => Pred::IfNot(0),
        2 => Pred::IfNot(1),
        _ => Pred::If(0),
    };
    f.inst(Op::Kill, pred)
}

fn smlsi(f: &Fields) -> Inst {
    let inc = |mode: &str, value: &str| {
        let v = f.get(value);
        if f.flag(mode) {
            Increment::Offsets([0, 1, 2, 3].map(|i| ((v >> (2 * i)) & 3) as u8))
        } else {
            Increment::Step(v as u8 as i8)
        }
    };
    f.inst(
        Op::Smlsi {
            dest: inc("dest_inc_mode", "dest_inc"),
            src: [
                inc("src0_inc_mode", "src0_inc"),
                inc("src1_inc_mode", "src1_inc"),
                inc("src2_inc_mode", "src2_inc"),
            ],
        },
        Pred::Always,
    )
}

fn smbo(f: &Fields) -> Inst {
    f.inst(
        Op::Smbo {
            dest: f.get("dest_offset") as u16,
            src: ["src0_offset", "src1_offset", "src2_offset"].map(|n| f.get(n) as u16),
        },
        Pred::Always,
    )
}

/// Where each source of the two halves of a VDUAL comes from.
#[derive(Clone, Copy)]
enum Slot {
    Unified,
    Gpi(u8),
}

fn vdual(f: &Fields) -> Result<Inst, Error> {
    use Slot::{Gpi, Unified};
    const OPS: [Option<Alu>; 16] = [
        Some(Alu::Mad),
        Some(Alu::Dot),
        Some(Alu::Ssq),
        Some(Alu::Mul),
        Some(Alu::Add),
        Some(Alu::Mov),
        Some(Alu::Rsq),
        Some(Alu::Rcp),
        Some(Alu::Mad),
        Some(Alu::Add),
        Some(Alu::Mul),
        Some(Alu::SubFlr),
        Some(Alu::Exp),
        Some(Alu::Log),
        None,
        None,
    ];
    let vec4 = f.flag("comp_count_type");
    let ext = f.flag("dual_op1_ext_vec3_or_has_w_vec4");
    let code1 = (u32::from(!vec4 && ext) << 3 | f.get("dual_op1")) as usize;
    let code2 = (u32::from(f.flag("dual_op2_ext")) << 3 | f.get("dual_op2")) as usize;
    let alu1 = OPS[code1].ok_or(f.invalid("first operation"))?;
    let alu2 = OPS[code2]
        .filter(|_| code2 != 0)
        .ok_or(f.invalid("second operation"))?;
    // Codes 0–5 work on vectors (dot products write one value), the others on scalars.
    let vector_load = |code: usize| code < 6;
    let vector_store = |code: usize| matches!(code, 0 | 3 | 4 | 5);
    let sources = |alu: Alu| match alu {
        Alu::Mad => 3usize,
        Alu::Dot | Alu::Mul | Alu::Add | Alu::SubFlr => 2,
        _ => 1,
    };
    let (n1, n2) = (sources(alu1), sources(alu2));
    let config = f.get("src_config");
    let layout1: &[Slot] = match (n1, config) {
        (1, 0) => &[Unified],
        (1, c) => [&[Gpi(0)] as &[Slot], &[Gpi(1)], &[Gpi(2)]][c as usize - 1],
        (2, 0) => &[Unified, Gpi(1)],
        (2, 1) => &[Gpi(0), Unified],
        (2, 2) => &[Gpi(0), Gpi(1)],
        (3, 0) => &[Unified, Gpi(1), Gpi(2)],
        (3, 1) => &[Gpi(0), Unified, Gpi(2)],
        (3, 2) => &[Gpi(0), Gpi(1), Unified],
        (3, _) => &[Gpi(0), Gpi(1), Gpi(2)],
        _ => return Err(f.invalid("source layout")),
    };
    let layout2: &[Slot] = match (n1, n2, config) {
        (1, 1, 0) => &[Gpi(0)],
        (1, 1, _) => &[Unified],
        (1, 2, 0) => &[Gpi(0), Gpi(1)],
        (1, 2, 1) => &[Unified, Gpi(1)],
        (1, 2, 2) => &[Gpi(0), Unified],
        (1, 2, _) => &[Gpi(1), Unified],
        (1, 3, 0) => &[Gpi(0), Gpi(1), Gpi(2)],
        (1, 3, 1) => &[Unified, Gpi(1), Gpi(2)],
        (1, 3, 2) => &[Gpi(0), Unified, Gpi(2)],
        (1, 3, _) => &[Gpi(0), Unified, Gpi(1)],
        (2, 1, 0) => &[Gpi(0)],
        (2, 1, 1) => &[Gpi(1)],
        (2, 1, 2) => &[Unified],
        (2, 2, 0) => &[Gpi(0), Gpi(2)],
        (2, 2, 1) => &[Gpi(1), Gpi(2)],
        (2, 2, 2) => &[Gpi(2), Unified],
        (3, 1, 0) => &[Gpi(0)],
        (3, 1, 1) => &[Gpi(1)],
        (3, 1, 2) => &[Gpi(2)],
        (3, 1, _) => &[Unified],
        _ => return Err(f.invalid("second source layout")),
    };
    let ty = if f.flag("type_f16") {
        Type::F16
    } else {
        Type::F32
    };
    let bit1 = f.flag("gpi2_slot_num_bit_1");
    let bit0 = f.flag("gpi2_slot_num_bit_0_or_unified_store_abs");
    let operands = |layout: &[Slot], vector: bool| -> [Option<Operand>; 3] {
        let mut out = [None; 3];
        for (o, from) in out.iter_mut().zip(layout) {
            let mut s = match from {
                Unified => {
                    let w = if vector { (true, 8) } else { SCALAR };
                    let mut s = f.src12(
                        "unified_store_slot_num",
                        "unified_store_slot_bank",
                        false,
                        w,
                    );
                    s.swizzle = dual_swizzle(f.get("unified_store_swizz"), n1 < 2 && bit1, vec4);
                    s.abs = n1 < 2 && bit0;
                    s.neg = f.flag("unified_store_neg");
                    s
                }
                Gpi(0) => {
                    let mut s = f.internal(f.get("gpi0_slot_num"));
                    s.swizzle = dual_swizzle(f.get("gpi0_swizz"), false, vec4);
                    s
                }
                Gpi(1) => {
                    let mut s = f.internal(f.get("gpi1_slot_num"));
                    s.swizzle = dual_swizzle(f.get("gpi1_swizz"), f.flag("gpi1_swizz_ext"), vec4);
                    s.neg = f.flag("gpi1_neg");
                    s
                }
                Gpi(_) => f.internal(if n1 >= 2 {
                    u32::from(bit1) << 1 | u32::from(bit0)
                } else {
                    2
                }),
            };
            s.ty = ty;
            *o = Some(s);
        }
        out
    };
    let first_unified = f.flag("prim_ustore");
    let unified_vector = vector_store(if first_unified { code1 } else { code2 });
    let w = if unified_vector { (true, 8) } else { SCALAR };
    let mut unified = f.dest("prim_dest_num", "prim_dest_bank", false, w);
    unified.ty = ty;
    let mut internal = f.internal(f.get("prim_dest_num_gpi_case"));
    internal.gpi = false;
    internal.ty = ty;
    // The unified half writes what its operation and type imply; the other half has the mask.
    let unified_mask = |code: usize, bank: Bank| match (bank, vector_store(code), ty) {
        (Bank::Internal, ..) => {
            if vec4 {
                0b1111
            } else {
                0b0111
            }
        }
        (_, true, Type::F16) => 0b1111,
        (_, true, _) => 0b0011,
        (_, false, Type::F16) => 0b0011,
        (_, false, _) => 0b0001,
    };
    let fixed = f.get("write_mask_non_gpi") as u8 | u8::from(vec4 && ext) << 3;
    let pred = match f.get("sv_pred") {
        0 => Pred::Always,
        1 => Pred::If(0),
        2 => Pred::IfNot(0),
        _ => Pred::PerComponent,
    };
    let half = |alu: Alu, code: usize, layout: &[Slot], is_unified: bool| {
        let dest = if is_unified { unified } else { internal };
        let mask = if is_unified {
            unified_mask(code, dest.bank)
        } else {
            fixed
        };
        Inst {
            dest: Some(dest),
            src: operands(layout, vector_load(code)),
            mask,
            src_mask: match (vector_load(code), alu) {
                (false, _) => 0b0001,
                (true, Alu::Dot | Alu::Ssq) => 0b1111 >> u8::from(!vec4),
                _ => mask,
            },
            ..f.inst(
                Op::Alu {
                    op: alu,
                    components: match (vector_load(code), vec4) {
                        (false, _) => 1,
                        (true, true) => 4,
                        (true, false) => 3,
                    },
                },
                pred,
            )
        }
    };
    let first = half(alu1, code1, layout1, first_unified);
    let second = half(alu2, code2, layout2, !first_unified);
    Ok(Inst {
        op: Op::Dual {
            first: Box::new(first),
            second: Box::new(second),
        },
        ..f.inst(Op::Nop, pred)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every encoding decodes or reports an error; no field name is wrong.
    #[test]
    fn every_form_decodes_without_panicking() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for form in raw::FORMS {
            let (mask, value) = form.mask_value();
            for _ in 0..2000 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let word = (state & !mask) | value;
                for secondary in [false, true] {
                    if let Ok(inst) = decode(word, secondary) {
                        let _ = inst.to_string();
                    }
                }
            }
        }
    }

    #[test]
    fn registers_at_the_top_of_the_temporaries_are_internal() {
        let word = raw::FORMS[0].mask_value().1;
        let f = Fields {
            form: &raw::FORMS[0],
            word,
            secondary: false,
        };
        let r = f.register(Some(Bank::Temp), 61, VECTOR);
        assert_eq!((r.bank, r.num), (Bank::Internal, 1));
        let r = f.register(Some(Bank::Temp), 59, VECTOR);
        assert_eq!((r.bank, r.num), (Bank::Temp, 118));
        let r = f.register(None, 0x41, VECTOR);
        assert_eq!((r.bank, r.num), (Bank::Global, 1));
        let s = Fields {
            secondary: true,
            ..f
        };
        assert_eq!(
            s.register(Some(Bank::PrimAttr), 3, SCALAR).bank,
            Bank::SecAttr
        );
    }

    #[test]
    fn write_masks_outside_the_internal_registers() {
        assert_eq!(write_mask(Bank::Output, 0b1111, false), 0b0011);
        assert_eq!(write_mask(Bank::Output, 0b0101, true), 0b1111);
        assert_eq!(write_mask(Bank::Internal, 0b1010, false), 0b1010);
    }
}
