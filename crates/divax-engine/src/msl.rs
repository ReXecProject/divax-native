//! USSE programs as Metal Shading Language. The meaning of every operation is the interpreter's
//! ([`crate::usse::exec`]); registers become local variables, so the Metal compiler sees plain
//! dataflow. The secondary program is not translated: it depends on nothing per vertex or fragment,
//! so the interpreter runs it once and its secondary attributes arrive in buffer 0.
//!
//! A vertex function `vmain` reads: buffer 0 SA words, 1 [`VIEW`], 2 the uniform buffer, 3 + n
//! vertex stream n. A fragment function `fmain` reads buffer 0 SA words, 1 the uniform buffer's
//! word count, 2 the uniform buffer, and texture/sampler n for texture unit n.

use crate::gxp::{self, Category, Program};
use crate::raster::{self, Feed, POINTER_BASE, SLOT_FOG, SLOT_TEXCOORD, SLOTS};
use crate::stream::VertexProgram;
use crate::usse::exec::{self, Code, Steps, lanes, packing, scale_of, step};
use crate::usse::{Alu, Bank, Chan, Cond, Inst, Op, Operand, Pred, Type, constants};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// First buffer index of the vertex streams.
pub const STREAM_BUFFERS: u32 = 3;

const PRELUDE: &str = "#include <metal_stdlib>
using namespace metal;
struct View { packed_float3 offset; packed_float3 scale; packed_float2 size; uint words; };
struct FragInfo { uint words; float inv_scale; };
inline float uf16(uint b) { return float(as_type<half>(ushort(b))); }
inline uint pf16(float v) { return (isnan(v) || (isinf(v) && v > 0.0f)) ? 0u : uint(as_type<ushort>(half(clamp(v, -65504.0f, 65504.0f)))); }
inline float uc10(uint b) { return fmax(float(extract_bits(int(b), 0, 10)) / 255.0f, -2.0f); }
inline uint pc10(float v) { return isnan(v) ? 0u : uint(int(rint(clamp(v, -2.0f, 2.0f) * 255.0f))) & 0x3FFu; }
inline uint pu(float v, float hi) { return uint(fmin(fmax(v, 0.0f), hi)); }
inline uint pi(float v, float lo, float hi) { return isnan(v) ? 0u : uint(int(clamp(v, lo, hi))); }
inline float texp(float v) { return isnan(v) ? 1.0f : exp2(v); }
inline uint shl(uint a, uint n) { return n < 32u ? a << n : 0u; }
inline uint shr(uint a, uint n) { return n < 32u ? a >> n : 0u; }
inline uint load(device const uint* ub, uint words, uint address) {
  uint at = address >> 2; return at < words ? ub[at] : 0u;
}
";

fn unsupported(what: impl Into<String>) -> String {
    what.into()
}

/// A float literal MSL reads back exactly.
fn literal(v: f32) -> String {
    format!("as_type<float>(0x{:08x}u)", v.to_bits())
}

static MIPMAPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sample mip chains from now on (`divax-metal` enables this unless `DIVAX_MIPMAPS=0`).
pub fn set_mipmaps(on: bool) {
    MIPMAPS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Texture LOD bias for guest samples (`DIVAX_LOD_BIAS`, default 0).
fn lod_bias() -> f32 {
    static BIAS: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *BIAS.get_or_init(|| {
        std::env::var("DIVAX_LOD_BIAS")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .map_or(0.0, |b| b.clamp(-16.0, 16.0))
    })
}

/// A fragment shader's read of texture `unit` at `at`.
fn sample(unit: u32, at: &str) -> String {
    if MIPMAPS.load(std::sync::atomic::Ordering::Relaxed) {
        let bias = lod_bias();
        if bias != 0.0 {
            format!("x{unit}.sample(m{unit}, {at}, bias({}))", literal(bias))
        } else {
            format!("x{unit}.sample(m{unit}, {at})")
        }
    } else {
        format!("x{unit}.sample(m{unit}, {at}, level(0.0f))")
    }
}

#[derive(Default)]
struct Gen {
    body: String,
    /// Registers used: bank letter and number.
    used: BTreeSet<(char, i32)>,
    /// SA register of a dependent sampler → texture unit.
    samplers: BTreeMap<u16, u32>,
    /// Texture units whose natural type is F16.
    natural_f16: u32,
    /// Texture units whose texture is a cube.
    cubes: u32,
    units: BTreeSet<u32>,
    fragment: bool,
    /// Inside the block dispatcher of a program with branches.
    blocks: bool,
    loads: bool,
}

type Fetched = Result<(String, Type), f32>;

impl Gen {
    fn reg(&mut self, bank: Bank, n: i32) -> Result<String, String> {
        let letter = match bank {
            Bank::Temp => 'r',
            Bank::PrimAttr => 'p',
            Bank::SecAttr => 's',
            Bank::Output => 'o',
            Bank::Internal => 'i',
            _ => return Err(unsupported("register bank")),
        };
        let limit = if bank == Bank::Internal { 16 } else { 256 };
        if !(0..limit).contains(&n) {
            return Err(format!("{bank:?} {n} missing"));
        }
        self.used.insert((letter, n));
        Ok(format!("{letter}{n}"))
    }

    fn read_bits(&mut self, bank: Bank, n: i32, c: u32, ty: Type) -> Result<String, String> {
        let (per, bits) = packing(ty);
        let word = self.reg(bank, n + (c / per) as i32)?;
        Ok(if bits == 32 {
            word
        } else {
            format!("extract_bits({word}, {}, {bits})", c % per * bits)
        })
    }

    fn write_bits(
        &mut self,
        bank: Bank,
        n: i32,
        c: u32,
        ty: Type,
        value: &str,
    ) -> Result<(), String> {
        let (per, bits) = packing(ty);
        let word = self.reg(bank, n + (c / per) as i32)?;
        let line = if bits == 32 {
            format!("{word} = {value};")
        } else {
            format!(
                "{word} = insert_bits({word}, {value}, {}, {bits});",
                c % per * bits
            )
        };
        self.body.push_str(&line);
        Ok(())
    }

    fn fetch(&mut self, op: &Operand, i: usize, shift: i32) -> Result<Fetched, String> {
        let c = match op.swizzle[i] {
            Chan::X => 0,
            Chan::Y => 1,
            Chan::Z => 2,
            Chan::W => 3,
            Chan::Zero => return Ok(Err(0.0)),
            Chan::One => return Ok(Err(1.0)),
            Chan::Two => return Ok(Err(2.0)),
            Chan::Half => return Ok(Err(0.5)),
            Chan::Undefined => return Err(unsupported("undefined swizzle")),
        };
        match op.bank {
            Bank::Constant => {
                let n = usize::from(op.num);
                let bits = match op.ty {
                    Type::F32 | Type::U32 | Type::I32 if c == 1 => constants::F32_Y.get(n),
                    Type::F32 | Type::U32 | Type::I32 => constants::F32_X.get(n),
                    Type::F16 => constants::F16[c as usize].get(n),
                    _ => return Err(unsupported("constant type")),
                };
                let bits = bits.ok_or("no constant")?;
                let ty = if op.ty == Type::F16 { Type::F32 } else { op.ty };
                Ok(Ok((format!("0x{bits:08x}u"), ty)))
            }
            Bank::Immediate => Ok(if op.ty.is_float() {
                Err(f32::from(op.num))
            } else {
                Ok((format!("{}u", op.num), op.ty))
            }),
            Bank::Global => Err(unsupported("global register")),
            _ => {
                let (n, ty) = exec::Machine::place(op, shift);
                Ok(Ok((self.read_bits(op.bank, n, c, ty)?, ty)))
            }
        }
    }

    fn float(&mut self, op: &Operand, i: usize, shift: i32) -> Result<String, String> {
        let v = match self.fetch(op, i, shift)? {
            Ok((bits, ty)) => unpack(&bits, ty),
            Err(v) => literal(v),
        };
        let v = if op.abs { format!("fabs({v})") } else { v };
        Ok(if op.neg { format!("(-{v})") } else { v })
    }

    fn int(&mut self, op: &Operand, i: usize, shift: i32) -> Result<String, String> {
        let v = match self.fetch(op, i, shift)? {
            Ok((bits, Type::I8)) => format!("uint(extract_bits(int({bits}), 0, 8))"),
            Ok((bits, Type::I16)) => format!("uint(extract_bits(int({bits}), 0, 16))"),
            Ok((bits, _)) => bits,
            Err(v) => format!("{}u", v as u32),
        };
        Ok(if op.neg { format!("(0u - {v})") } else { v })
    }

    fn store(&mut self, op: &Operand, i: usize, shift: i32, v: &str) -> Result<(), String> {
        let (n, ty) = exec::Machine::place(op, shift);
        self.write_bits(op.bank, n, i as u32, ty, &pack(v, ty))
    }

    fn store_bits(&mut self, op: &Operand, i: usize, shift: i32, v: &str) -> Result<(), String> {
        let (n, ty) = exec::Machine::place(op, shift);
        self.write_bits(op.bank, n, i as u32, ty, v)
    }

    /// Declare `t{name}{lane}` with the results of an ALU instruction.
    fn alu(
        &mut self,
        inst: &Inst,
        op: Alu,
        i: u8,
        steps: &Steps,
        name: &str,
    ) -> Result<(), String> {
        let src: Vec<(Operand, i32)> = exec::operands(inst)
            .map(|(slot, s)| (*s, step(inst, s, slot, i, steps)))
            .collect();
        let get = |g: &mut Self, n: usize, lane: usize| -> Result<String, String> {
            let (s, shift) = src.get(n).ok_or("missing source")?;
            g.float(s, lane, *shift)
        };
        let mut out: [String; 4] = std::array::from_fn(|_| "0.0f".to_string());
        match op {
            Alu::Dot | Alu::Ssq => {
                let mut sum = String::from("0.0f");
                for lane in lanes(inst.src_mask) {
                    let a = get(self, 0, lane)?;
                    let b = if op == Alu::Ssq {
                        a.clone()
                    } else {
                        get(self, 1, lane)?
                    };
                    sum = format!("({sum} + {a} * {b})");
                }
                let _ = write!(self.body, "float t{name} = {sum};");
                out = std::array::from_fn(|_| format!("t{name}"));
            }
            Alu::Mad => {
                for lane in lanes(inst.src_mask) {
                    let (a, b) = (get(self, 0, lane)?, get(self, 1, lane)?);
                    out[lane] = format!("fma({a}, {b}, {})", get(self, 2, lane)?);
                }
            }
            Alu::Rcp | Alu::Rsq | Alu::Log | Alu::Exp => {
                let lane = lanes(inst.src_mask).next().unwrap_or(0);
                let v = binary(op, &get(self, 0, lane)?, "0.0f")?;
                let _ = write!(self.body, "float t{name} = {v};");
                out = std::array::from_fn(|_| format!("t{name}"));
            }
            _ => {
                let two = src.len() > 1;
                for lane in lanes(inst.src_mask) {
                    let a = get(self, 0, lane)?;
                    let b = if two {
                        get(self, 1, lane)?
                    } else {
                        "0.0f".into()
                    };
                    out[lane] = match op {
                        Alu::Dsx if self.fragment => format!("dfdx({a})"),
                        Alu::Dsy if self.fragment => format!("dfdy({a})"),
                        _ => binary(op, &a, &b)?,
                    };
                }
                if inst.src_mask == 1 {
                    out = std::array::from_fn(|_| out[0].clone());
                }
            }
        }
        for (lane, v) in out.iter().enumerate() {
            let _ = write!(self.body, "float t{name}{lane} = {v};");
        }
        Ok(())
    }

    fn instruction(&mut self, inst: &Inst, steps: &Steps) -> Result<(), String> {
        if let Op::Dual { first, second } = &inst.op {
            for (half, name) in [(first, "a"), (second, "b")] {
                let Op::Alu { op, .. } = half.op else {
                    return Err(unsupported("dual-issue operation"));
                };
                self.alu(half, op, 0, steps, name)?;
            }
            for (half, name) in [(first, "a"), (second, "b")] {
                if let Some(d) = &half.dest {
                    for lane in lanes(half.mask) {
                        self.store(d, lane, 0, &format!("t{name}{lane}"))?;
                    }
                }
            }
            return Ok(());
        }
        let mut mask = inst.mask;
        for i in 0..inst.repeat.count {
            let shift = |op: &Operand, slot: usize| step(inst, op, slot, i, steps);
            let dest = inst.dest.as_ref();
            self.body.push('{');
            match &inst.op {
                Op::Alu { op, .. } => {
                    self.alu(inst, *op, i, steps, "a")?;
                    if let Some(d) = dest {
                        for lane in lanes(mask) {
                            self.store(d, lane, shift(d, 3), &format!("ta{lane}"))?;
                        }
                    }
                }
                Op::DotRotate { .. } => {
                    self.alu(inst, Alu::Dot, i, steps, "a")?;
                    if let Some(d) = dest {
                        for lane in lanes(mask) {
                            self.store(d, lane, 0, &format!("ta{lane}"))?;
                        }
                    }
                    mask = ((mask << 1) | (mask >> 3)) & 0xF;
                }
                Op::Move { select } => {
                    let (Some(d), Some(a)) = (dest, &inst.src[1]) else {
                        return Err(unsupported("move"));
                    };
                    for lane in lanes(mask) {
                        let float = a.ty.is_float();
                        let ty = if float { "float" } else { "uint" };
                        let pick = |g: &mut Self, s: &Operand, slot| {
                            if float {
                                g.float(s, lane, shift(s, slot))
                            } else {
                                g.int(s, lane, shift(s, slot))
                            }
                        };
                        let mut v = pick(self, a, 1)?;
                        if let (Some(cond), Some(t), Some(b)) = (select, &inst.src[0], &inst.src[2])
                        {
                            if b.ty.is_float() != float {
                                return Err(unsupported("mixed select"));
                            }
                            let t = self.float(t, lane, shift(t, 0))?;
                            v = format!(
                                "(({t} {} 0.0f) ? {v} : {})",
                                symbol(*cond),
                                pick(self, b, 2)?
                            );
                        }
                        let _ = write!(self.body, "{ty} t{lane} = {v};");
                    }
                    for lane in lanes(mask) {
                        let name = format!("t{lane}");
                        if a.ty.is_float() {
                            self.store(d, lane, shift(d, 3), &name)?;
                        } else {
                            self.store_bits(d, lane, shift(d, 3), &name)?;
                        }
                    }
                }
                Op::Pack { scale, use_src2 } => {
                    self.pack_op(inst, mask, *scale, *use_src2, &shift)?;
                }
                Op::Test {
                    alu,
                    cond,
                    predicate,
                    channel,
                } => {
                    let (Some(a), Some(b)) = (&inst.src[1], &inst.src[2]) else {
                        return Err(unsupported("test"));
                    };
                    let lane = usize::from(*channel);
                    let (l, r) = if *alu == Alu::Dot {
                        // A test's dot product is always of four components.
                        let mut sum = String::from("0.0f");
                        for lane in 0..4 {
                            let (x, y) = (self.float(a, lane, 0)?, self.float(b, lane, 0)?);
                            sum = format!("({sum} + {x} * {y})");
                        }
                        (sum, "0.0f".into())
                    } else if a.ty.is_float() {
                        let (x, y) = (self.float(a, lane, 0)?, self.float(b, lane, 0)?);
                        if *alu == Alu::Sub {
                            (x, y)
                        } else {
                            (binary(*alu, &x, &y)?, "0.0f".into())
                        }
                    } else {
                        let (x, y) = (self.int(a, lane, 0)?, self.int(b, lane, 0)?);
                        let sign = if matches!(a.ty, Type::I8 | Type::I16 | Type::I32) {
                            "int"
                        } else {
                            "uint"
                        };
                        let symbol = match alu {
                            Alu::Sub => None,
                            Alu::Add => Some("+"),
                            Alu::And => Some("&"),
                            Alu::Or => Some("|"),
                            Alu::Xor => Some("^"),
                            _ => return Err(unsupported("integer test")),
                        };
                        match symbol {
                            None => (format!("{sign}({x})"), format!("{sign}({y})")),
                            Some(s) => (format!("{sign}({x} {s} {y})"), format!("{sign}(0)")),
                        }
                    };
                    let _ = write!(self.body, "q{predicate} = {l} {} {r};", symbol(*cond));
                }
                Op::Bitwise {
                    op,
                    immediate,
                    rotate,
                    invert,
                } => {
                    let (Some(d), Some(a)) = (dest, &inst.src[1]) else {
                        return Err(unsupported("bitwise operation"));
                    };
                    let x = self.int(a, 0, shift(a, 1))?;
                    let y = match (immediate, &inst.src[2]) {
                        (Some(v), _) => format!("{v}u"),
                        (None, Some(b)) => {
                            let v = self.int(b, 0, shift(b, 2))?;
                            let v = if d.ty == Type::U16 {
                                format!("uint(rotate(ushort({v}), ushort({})))", rotate & 15)
                            } else {
                                format!("rotate(uint({v}), {rotate}u)")
                            };
                            if *invert { format!("(~{v})") } else { v }
                        }
                        _ => return Err(unsupported("bitwise operation")),
                    };
                    let v = match op {
                        Alu::And => format!("{x} & {y}"),
                        Alu::Or => format!("{x} | {y}"),
                        Alu::Xor => format!("{x} ^ {y}"),
                        Alu::Shl => format!("shl({x}, {y})"),
                        Alu::Shr => format!("shr({x}, {y})"),
                        Alu::Asr => format!("uint(int({x}) >> min({y}, 31u))"),
                        Alu::Rol => format!("rotate(uint({x}), uint({y}))"),
                        _ => return Err(unsupported("bitwise operation")),
                    };
                    self.store_bits(d, 0, shift(d, 3), &format!("({v})"))?;
                }
                Op::IMad { high, .. } => {
                    let (Some(d), [Some(a), Some(b), Some(c)]) = (dest, &inst.src) else {
                        return Err(unsupported("integer multiply"));
                    };
                    let x = self.int(a, usize::from(high[0]), shift(a, 0))?;
                    let y = self.int(b, usize::from(high[1]), shift(b, 1))?;
                    let z = self.int(c, usize::from(high[2]), shift(c, 2))?;
                    self.store_bits(d, 0, shift(d, 3), &format!("({x} * {y} + {z})"))?;
                }
                Op::Load { count, moe_expand } => {
                    let (Some(d), [Some(a), Some(b), Some(c)]) = (dest, &inst.src) else {
                        return Err(unsupported("load"));
                    };
                    if d.ty.size() != 4 {
                        return Err(unsupported("load format"));
                    }
                    let bias = if b.bank == Bank::Immediate {
                        0
                    } else {
                        0x1_0000
                    };
                    let (a, b, c) = (self.int(a, 0, 0)?, self.int(b, 0, 0)?, self.int(c, 0, 0)?);
                    let extra = if *moe_expand { 0 } else { 4 };
                    let fixed = (extra as u32).wrapping_sub(bias).wrapping_sub(POINTER_BASE);
                    let _ = write!(self.body, "uint at = {a} + {b} + {c} + {fixed}u;");
                    self.loads = true;
                    for k in 0..i32::from(*count) {
                        let v = format!("load(ub, words, at + {}u)", 4 * k);
                        self.store_bits(d, 0, k, &v)?;
                    }
                }
                Op::Sample { dim, sb_mode, .. } => {
                    let (Some(d), Some(a), Some(s)) = (dest, &inst.src[0], &inst.src[1]) else {
                        return Err(unsupported("sampling"));
                    };
                    if *sb_mode != 0 || !self.fragment {
                        return Err(unsupported("sampling mode"));
                    }
                    let unit = *self.samplers.get(&s.num).ok_or("sampler")?;
                    self.units.insert(unit);
                    let u = self.float(a, 0, 0)?;
                    let v = if *dim > 1 {
                        self.float(a, 1, 0)?
                    } else {
                        "0.0f".into()
                    };
                    let cube = self.cubes >> unit & 1 != 0;
                    let at = match (*dim, cube) {
                        (3, true) => format!("float3({u}, {v}, {})", self.float(a, 2, 0)?),
                        (3, false) | (_, true) => return Err(unsupported("cube texture")),
                        _ => format!("float2({u}, {v})"),
                    };
                    let mut d = *d;
                    if d.ty == Type::Sampler {
                        d.ty = self.natural(unit);
                    }
                    let _ = write!(
                        self.body,
                        "float4 x = {};",
                        sample(unit, &at)
                    );
                    for lane in 0..4 {
                        let v = format!("x[{lane}]");
                        let v = if d.ty.is_float() {
                            v
                        } else {
                            format!("rint({v} * {:.1}f)", scale_of(d.ty))
                        };
                        self.store(&d, lane, 0, &v)?;
                    }
                }
                Op::LoadImmediate { value } => {
                    if let Some(d) = dest {
                        self.store_bits(d, 0, 0, &format!("{value}u"))?;
                    }
                }
                _ => return Err(unsupported(inst.form)),
            }
            self.body.push('}');
        }
        Ok(())
    }

    fn natural(&self, unit: u32) -> Type {
        if self.natural_f16 & (1 << unit) != 0 {
            Type::F16
        } else {
            Type::U8
        }
    }

    fn pack_op(
        &mut self,
        inst: &Inst,
        mask: u8,
        scale: bool,
        use_src2: bool,
        shift: &dyn Fn(&Operand, usize) -> i32,
    ) -> Result<(), String> {
        let (Some(d), Some(a)) = (&inst.dest, &inst.src[1]) else {
            return Err(unsupported("conversion"));
        };
        let mut float = [false; 4];
        for lane in lanes(mask) {
            let mut from = (*a, 1);
            if use_src2
                && let Some(b) = &inst.src[2]
                && matches!(a.swizzle[lane], Chan::Z | Chan::W)
            {
                let mut b = *b;
                b.swizzle[lane] = if a.swizzle[lane] == Chan::Z {
                    Chan::X
                } else {
                    Chan::Y
                };
                from = (b, 2);
            }
            let (s, slot) = from;
            float[lane] = s.ty.is_float() || d.ty.is_float();
            let v = if float[lane] {
                let v = self.float(&s, lane, shift(&s, slot))?;
                match (s.ty.is_float(), d.ty.is_float()) {
                    (false, true) if scale => {
                        format!("fmax({v} / {:.1}f, -1.0f)", scale_of(s.ty))
                    }
                    (true, false) if scale => {
                        let low = if matches!(d.ty, Type::I8 | Type::I16) {
                            "-1.0f"
                        } else {
                            "0.0f"
                        };
                        format!("rint(clamp({v}, {low}, 1.0f) * {:.1}f)", scale_of(d.ty))
                    }
                    _ => v,
                }
            } else {
                self.int(&s, lane, shift(&s, slot))?
            };
            let ty = if float[lane] { "float" } else { "uint" };
            let _ = write!(self.body, "{ty} t{lane} = {v};");
        }
        for lane in lanes(mask) {
            let name = format!("t{lane}");
            if float[lane] {
                self.store(d, lane, shift(d, 3), &name)?;
            } else {
                self.store_bits(d, lane, shift(d, 3), &name)?;
            }
        }
        Ok(())
    }

    /// The whole primary program. `quit` ends the function early (a discarded fragment).
    fn program(&mut self, code: &Code, quit: &str) -> Result<(), String> {
        let count = code.0.len();
        let target = |pc: usize, offset: i32| -> Result<usize, String> {
            usize::try_from(pc as i64 + i64::from(offset))
                .ok()
                .filter(|t| *t <= count)
                .ok_or_else(|| "branch target".to_string())
        };
        // Basic blocks start at branch targets and after branches.
        let mut leaders = BTreeSet::new();
        for (pc, inst) in code.0.iter().enumerate() {
            if let Op::Branch { offset, link } = inst.op {
                if link {
                    return Err(unsupported("branch with link"));
                }
                leaders.insert(target(pc, offset)?);
                leaders.insert(pc + 1);
            }
        }
        self.blocks = !leaders.is_empty();
        if self.blocks {
            leaders.insert(0);
            let _ = write!(
                self.body,
                "uint pc = 0u;\nfor (uint guard = 0u; guard < 100000u && pc < {count}u; guard++) {{ switch (pc) {{\n"
            );
        }
        // Register steps are fixed at each instruction; a branch must not bring others along.
        let mut steps = exec::default_steps();
        let mut steps_at: Vec<Steps> = Vec::with_capacity(count + 1);
        for (pc, inst) in code.0.iter().enumerate() {
            steps_at.push(steps);
            if self.blocks && leaders.contains(&pc) {
                if pc != 0 {
                    let _ = writeln!(self.body, "pc = {pc}u; break; }}");
                }
                let _ = writeln!(self.body, "case {pc}u: {{");
            }
            let guard = match inst.pred {
                Pred::Always => None,
                Pred::If(p) => Some(format!("q{p}")),
                Pred::IfNot(p) => Some(format!("!q{p}")),
                Pred::PerComponent => return Err(unsupported("per-component predicate")),
            };
            match &inst.op {
                Op::Smlsi { .. } | Op::Smbo { .. } => {
                    if guard.is_some() {
                        return Err(unsupported("conditional step"));
                    }
                    exec::set_steps(&inst.op, &mut steps);
                    continue;
                }
                Op::Phase | Op::Nop | Op::Spec => continue,
                _ => {}
            }
            if let Some(g) = &guard {
                let _ = write!(self.body, "if ({g}) ");
            }
            self.body.push('{');
            match &inst.op {
                Op::Branch { offset, .. } => {
                    let _ = write!(self.body, "pc = {}u; break;", target(pc, *offset)?);
                }
                Op::Kill => self.body.push_str(quit),
                _ => self.instruction(inst, &steps)?,
            }
            self.body.push_str("}\n");
        }
        steps_at.push(steps);
        let steps_observed = |start: usize| -> bool {
            for inst in &code.0[start..] {
                match &inst.op {
                    Op::Smlsi { .. } | Op::Smbo { .. } => return false,
                    Op::Branch { .. } => return true,
                    _ if inst.repeat.count > 1 => return true,
                    _ => {}
                }
            }
            false
        };
        for (pc, inst) in code.0.iter().enumerate() {
            if let Op::Branch { offset, .. } = inst.op {
                let t = target(pc, offset)?;
                if t < count && steps_at[t] != steps_at[pc] && steps_observed(t) {
                    return Err(unsupported("steps that vary by branch"));
                }
            }
        }
        if self.blocks {
            let _ = write!(
                self.body,
                "pc = {count}u; break; }}\ndefault: pc = {count}u; break;\n}} }}\n"
            );
        }
        Ok(())
    }

    /// Declarations of every register the body uses.
    fn declarations(&self) -> String {
        let mut out = String::new();
        for (letter, n) in &self.used {
            let start = if *letter == 's' {
                format!("sa[{n}]")
            } else {
                "0u".into()
            };
            let _ = writeln!(out, "uint {letter}{n} = {start};");
        }
        out.push_str("bool q0 = false, q1 = false, q2 = false, q3 = false;\n");
        out
    }
}

fn symbol(c: Cond) -> &'static str {
    match c {
        Cond::Ne => "!=",
        Cond::Eq => "==",
        Cond::Lt => "<",
        Cond::Le => "<=",
        Cond::Gt => ">",
        Cond::Ge => ">=",
    }
}

fn binary(op: Alu, a: &str, b: &str) -> Result<String, String> {
    Ok(match op {
        Alu::Mul => format!("({a} * {b})"),
        Alu::Add => format!("({a} + {b})"),
        Alu::Sub => format!("({a} - {b})"),
        Alu::Frc | Alu::SubFlr => format!("({a} - floor({b}))"),
        Alu::Min => format!("fmin({a}, {b})"),
        Alu::Max => format!("fmax({a}, {b})"),
        Alu::Rcp => format!("(1.0f / {a})"),
        Alu::Rsq => format!("(1.0f / sqrt(fmax({a}, 0.0f)))"),
        Alu::Log => format!("log2(fmax({a}, 0.0f))"),
        Alu::Exp => format!("texp({a})"),
        Alu::Mov => a.to_string(),
        _ => return Err(format!("operation {op:?}")),
    })
}

fn unpack(bits: &str, ty: Type) -> String {
    match ty {
        Type::F32 | Type::Sampler => format!("as_type<float>({bits})"),
        Type::F16 => format!("uf16({bits})"),
        Type::C10 => format!("uc10({bits})"),
        Type::I8 => format!("float(extract_bits(int({bits}), 0, 8))"),
        Type::I16 => format!("float(extract_bits(int({bits}), 0, 16))"),
        Type::I32 => format!("float(int({bits}))"),
        Type::U8 | Type::O8 | Type::U16 | Type::U32 => format!("float({bits})"),
    }
}

fn pack(v: &str, ty: Type) -> String {
    match ty {
        Type::F32 | Type::Sampler => format!("as_type<uint>(float({v}))"),
        Type::F16 => format!("pf16({v})"),
        Type::C10 => format!("pc10({v})"),
        Type::I8 => format!("pi({v}, -128.0f, 127.0f)"),
        Type::U8 | Type::O8 => format!("pu({v}, 255.0f)"),
        Type::I16 => format!("pi({v}, -32768.0f, 32767.0f)"),
        Type::U16 => format!("pu({v}, 65535.0f)"),
        Type::I32 => format!("pi({v}, -2147483648.0f, 2147483520.0f)"),
        Type::U32 => format!("pu({v}, 4294967040.0f)"),
    }
}

/// Component `c` of a register as a number, normalised integers as 0..1.
fn component(g: &mut Gen, bank: Bank, n: u32, c: u32, ty: Type) -> Result<String, String> {
    let v = unpack(&g.read_bits(bank, n as i32, c, ty)?, ty);
    Ok(match ty {
        Type::U8 | Type::I8 | Type::U16 | Type::I16 => format!("{v} / {:.1}f", scale_of(ty)),
        _ => v,
    })
}

/// A translated function.
pub struct Function {
    pub source: String,
    /// Words of SA it reads.
    pub sa_words: u32,
    /// It reads the uniform buffer.
    pub loads: bool,
    /// Texture units it samples.
    pub units: Vec<u32>,
    /// Vertex stream indices the translated vertex shader reads.
    pub streams: Vec<u16>,
}

fn finish(g: Gen, source: String) -> Function {
    let sa_words = g
        .used
        .iter()
        .filter(|(l, _)| *l == 's')
        .map(|(_, n)| *n as u32 + 1)
        .max()
        .unwrap_or(0);
    Function {
        source,
        sa_words,
        loads: g.loads,
        units: g.units.into_iter().collect(),
        streams: Vec::new(),
    }
}

/// A vertex program with the attribute layout it was patched with.
pub fn vertex(program: &Program, code: &Code, layout: &VertexProgram) -> Result<Function, String> {
    let mut g = Gen::default();
    let mut streams = BTreeSet::new();
    for p in program
        .parameters
        .iter()
        .filter(|p| p.category == Category::Attribute)
    {
        let Some(a) = layout
            .attributes
            .iter()
            .find(|a| u32::from(a.register) == p.resource_index)
        else {
            continue;
        };
        let ty = raster::type_of(p.kind).ok_or("attribute type")?;
        let stream = layout
            .streams
            .get(usize::from(a.stream))
            .ok_or("stream layout")?;
        streams.insert(a.stream);
        let n = if stream.index_source & 2 != 0 {
            "0u"
        } else {
            "vid"
        };
        let _ = writeln!(
            g.body,
            "{{ device const uchar* a = v{} + {n} * {}u + {}u;",
            a.stream, stream.stride, a.offset
        );
        for c in 0..u32::from(p.component_count.min(4)) {
            let v = if c < u32::from(a.components.min(4)) {
                let short = format!("uint(ushort(a[{}]) | ushort(a[{}]) << 8)", 2 * c, 2 * c + 1);
                let byte = format!("a[{c}]");
                match a.format {
                    9 => {
                        let b = |k: u32| format!("uint(a[{}]) << {}", 4 * c + k, 8 * k);
                        format!("as_type<float>({} | {} | {} | {})", b(0), b(1), b(2), b(3))
                    }
                    8 => format!("uf16({short})"),
                    0 => format!("float({byte})"),
                    1 => format!("float(char({byte}))"),
                    4 => format!("float({byte}) / 255.0f"),
                    5 => format!("fmax(float(char({byte})) / 127.0f, -1.0f)"),
                    2 => format!("float({short})"),
                    3 => format!("float(short({short}))"),
                    6 => format!("float({short}) / 65535.0f"),
                    7 => format!("fmax(float(short({short})) / 32767.0f, -1.0f)"),
                    other => return Err(format!("attribute format {other}")),
                }
            } else if c == 3 {
                "1.0f".into()
            } else {
                "0.0f".into()
            };
            let packed = pack(&v, ty);
            g.write_bits(Bank::PrimAttr, p.resource_index as i32, c, ty, &packed)?;
        }
        g.body.push_str("}\n");
    }
    g.program(code, "")?;
    // Outputs in register order: position, colours, fog, texture coordinates.
    let (vo1, vo2, _) = program.vertex_outputs.unwrap_or((0, 0, 0));
    let mut at = 0i32;
    let mut take = |g: &mut Gen, n: i32| -> Result<String, String> {
        let mut parts = Vec::new();
        for i in 0..4 {
            parts.push(if i < n {
                format!("as_type<float>({})", g.reg(Bank::Output, at + i)?)
            } else if i == 3 {
                "1.0f".into()
            } else {
                "0.0f".into()
            });
        }
        at += n;
        Ok(format!("float4({})", parts.join(", ")))
    };
    let position = take(&mut g, 4)?;
    let mut varyings: Vec<String> = vec!["float4(0.0f, 0.0f, 0.0f, 1.0f)".into(); SLOTS];
    for (slot, bit) in [(0, 0x800u32), (1, 0x400)] {
        if vo1 & bit != 0 {
            varyings[slot] = format!("clamp({}, 0.0f, 1.0f)", take(&mut g, 4)?);
        }
    }
    if vo1 & 0x200 != 0 {
        varyings[SLOT_FOG] = take(&mut g, 2)?;
    }
    for i in 0..10 {
        let n = [0, 2, 1, 3, 1, 3, 2, 4][((vo2 >> (3 * i)) & 7) as usize];
        if n != 0 {
            varyings[SLOT_TEXCOORD + i] = take(&mut g, n)?;
        }
    }
    let mut source = String::from(PRELUDE);
    source.push_str("struct VOut { float4 pos [[position]];");
    for i in 0..SLOTS {
        let _ = write!(source, " float4 v{i} [[user(v{i})]];");
    }
    source.push_str(" };\nvertex VOut vmain(uint vid [[vertex_id]], constant uint* sa [[buffer(0)]], constant View& view [[buffer(1)]], device const uint* ub [[buffer(2)]]");
    for s in &streams {
        let _ = write!(
            source,
            ", device const uchar* v{s} [[buffer({})]]",
            STREAM_BUFFERS + u32::from(*s)
        );
    }
    source.push_str(") {\nuint words = view.words; (void)words; (void)ub; (void)sa;\n");
    source.push_str(&g.declarations());
    source.push_str(&g.body);
    let _ = write!(
        source,
        "float4 c = {position};
VOut out;
float2 w = float2(view.offset[0], view.offset[1]) * c.w + float2(view.scale[0], view.scale[1]) * c.xy;
out.pos = float4(2.0f * w.x / view.size[0] - c.w, c.w - 2.0f * w.y / view.size[1], view.offset[2] * c.w + view.scale[2] * c.z, c.w);\n"
    );
    for (i, v) in varyings.iter().enumerate() {
        let _ = writeln!(source, "out.v{i} = {v};");
    }
    source.push_str("return out;\n}\n");
    let mut out = finish(g, source);
    out.streams = streams.into_iter().collect();
    Ok(out)
}

/// A fragment program; `natural_f16` has a bit for each texture unit bound to an F16 texture.
pub fn fragment(program: &Program, code: &Code, natural_f16: u32) -> Result<Function, String> {
    let cubes = program.cubes();
    if program.flags & gxp::FLAG_FRAGCOLOR_USED != 0 {
        return Err("programmable blending".into());
    }
    let mut g = Gen {
        fragment: true,
        natural_f16,
        cubes,
        samplers: raster::dependent_samplers(program),
        ..Gen::default()
    };
    let mut slots = BTreeSet::new();
    for feed in &raster::feeds(program)? {
        g.body.push('{');
        match feed {
            Feed::Varying {
                register,
                slot,
                count,
                ty,
            } => {
                slots.insert(*slot);
                let _ = write!(g.body, "float4 v = in.v{slot};");
                if *ty == Type::U8 {
                    g.body.push_str("v = rint(clamp(v, 0.0f, 1.0f) * 255.0f);");
                }
                for c in 0..*count as u32 {
                    let v = pack(&format!("v[{c}]"), *ty);
                    g.write_bits(Bank::PrimAttr, *register as i32, c, *ty, &v)?;
                }
            }
            Feed::Position {
                register,
                count,
                ty,
            } => {
                for c in 0..*count as u32 {
                    let expr = match c {
                        0 | 1 => format!("(in.pos[{c}] * finfo.inv_scale)"),
                        _ => format!("in.pos[{c}]"),
                    };
                    let v = pack(&expr, *ty);
                    g.write_bits(Bank::PrimAttr, *register as i32, c, *ty, &v)?;
                }
            }
            Feed::Texel {
                register,
                unit,
                slot,
                divide,
                ty,
            } => {
                slots.insert(*slot);
                g.units.insert(*unit);
                let q = divide.map_or("1.0f".to_string(), |i| format!("in.v{slot}[{i}]"));
                let ty = if *ty == Type::Sampler {
                    g.natural(*unit)
                } else {
                    *ty
                };
                let at = if cubes >> unit & 1 != 0 { "xyz" } else { "xy" };
                let scale = if ty == Type::U8 {
                    "x = rint(x * 255.0f);"
                } else {
                    ""
                };
                let _ = write!(
                    g.body,
                    "float4 x = {};{scale}",
                    sample(*unit, &format!("in.v{slot}.{at} / {q}"))
                );
                for c in 0..4 {
                    let v = pack(&format!("x[{c}]"), ty);
                    g.write_bits(Bank::PrimAttr, *register as i32, c, ty, &v)?;
                }
            }
        }
        g.body.push_str("}\n");
    }
    // Demote to helper invocation without early return so 2x2 quad derivatives stay valid.
    g.program(code, "discard_fragment();")?;
    let (output, _) = program.fragment_output.ok_or("output type")?;
    let ty = raster::type_of(output).ok_or("output type")?;
    let bank = if program.flags & gxp::FLAG_NATIVECOLOR_USED != 0 {
        Bank::Output
    } else {
        Bank::PrimAttr
    };
    let mut color = Vec::new();
    for c in 0..4 {
        color.push(component(
            &mut g,
            bank,
            u32::from(program.fragment_output_start),
            c,
            ty,
        )?);
    }
    let mut source = String::from(PRELUDE);
    source.push_str("struct FIn { float4 pos [[position]];");
    for i in &slots {
        let _ = write!(source, " float4 v{i} [[user(v{i})]];");
    }
    source.push_str(" };\nfragment float4 fmain(FIn in [[stage_in]], constant uint* sa [[buffer(0)]], constant FragInfo& finfo [[buffer(1)]], device const uint* ub [[buffer(2)]]");
    for u in &g.units {
        let kind = if cubes >> u & 1 != 0 { "cube" } else { "2d" };
        let _ = write!(
            source,
            ", texture{kind}<float> x{u} [[texture({u})]], sampler m{u} [[sampler({u})]]"
        );
    }
    source
        .push_str(") {\nuint words = finfo.words; (void)words; (void)finfo; (void)ub; (void)sa;\n");
    source.push_str(&g.declarations());
    source.push_str(&g.body);
    let _ = write!(
        source,
        "float4 _out = float4({});\nreturn select(_out, float4(0.0f), !isfinite(_out));\n}}\n",
        color.join(", ")
    );
    Ok(finish(g, source))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prelude_clamps_f16_and_defines_frag_info() {
        assert!(PRELUDE.contains("clamp(v, -65504.0f, 65504.0f)"));
        assert!(PRELUDE.contains("(isnan(v) || (isinf(v) && v > 0.0f))"));
        assert!(PRELUDE.contains("struct FragInfo { uint words; float inv_scale; };"));
    }

    #[test]
    fn rsq_and_log_clamp_negative_inputs() {
        assert_eq!(binary(Alu::Rsq, "x", "x").unwrap(), "(1.0f / sqrt(fmax(x, 0.0f)))");
        assert_eq!(binary(Alu::Log, "x", "x").unwrap(), "log2(fmax(x, 0.0f))");
    }

    #[test]
    fn sample_respects_mipmaps_toggle() {
        let prev = MIPMAPS.load(std::sync::atomic::Ordering::Relaxed);
        set_mipmaps(false);
        assert_eq!(sample(0, "uv"), "x0.sample(m0, uv, level(0.0f))");
        set_mipmaps(true);
        let s = sample(1, "uv");
        assert!(s.starts_with("x1.sample(m1, uv"));
        assert!(!s.contains("level(0.0f)"));
        set_mipmaps(prev);
    }

    #[test]
    fn kill_does_not_return_early() {
        use crate::usse::RepeatMode;
        let code = Code(vec![Inst {
            word: 0,
            form: "kill",
            op: Op::Kill,
            pred: Pred::Always,
            dest: None,
            src: [None, None, None],
            mask: 0,
            src_mask: 0,
            repeat: crate::usse::Repeat {
                count: 1,
                mode: RepeatMode::External,
                scale: [0; 4],
            },
        }]);
        let mut g = Gen::default();
        g.program(&code, "discard_fragment();").unwrap();
        assert!(g.body.contains("discard_fragment();"));
        assert!(!g.body.contains("return float4(0.0f)"));
    }
}
