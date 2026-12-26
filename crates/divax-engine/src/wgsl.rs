//! USSE programs as WGSL, for the Vulkan renderer (Linux), which compiles them to SPIR-V with
//! naga. A line-for-line sibling of [`crate::msl`]: the meaning of every operation is the
//! interpreter's ([`crate::usse::exec`]), registers become local variables, and the secondary
//! program is run once by the interpreter, its results arriving in `sa`.
//!
//! Clip space is WebGPU's (y up, as Metal's); naga flips y for Vulkan when writing SPIR-V.
//!
//! Every buffer is a `array<u32>` storage buffer, so a draw needs no vertex input state and
//! reads the game's data as the game laid it out:
//!
//! | binding | vertex                     | binding | fragment                  |
//! | ------- | -------------------------- | ------- | ------------------------- |
//! | 0       | `sa`: SA words             | 20      | `sa`                      |
//! | 1       | `info`: [`vertex_info`]    | 21      | `info`: [`fragment_info`] |
//! | 2       | `ub`: uniform buffer       | 22      | `ub`                      |
//! | 3 + n   | `v{n}`: vertex stream n    | 24 + u  | `x{u}`: texture unit u    |
//! |         |                            | 40 + u  | `m{u}`: sampler unit u    |
//!
//! A buffer bound at an offset the device cannot take is bound lower, and the rest of the way
//! is in `info` (in bytes for streams, in words for the uniform buffer).

use crate::gxp::{self, Category, Program};
use crate::raster::{self, Feed, POINTER_BASE, SLOT_FOG, SLOT_TEXCOORD, SLOTS};
use crate::stream::VertexProgram;
use crate::usse::exec::{self, Code, Steps, lanes, packing, scale_of, step};
use crate::usse::{Alu, Bank, Chan, Cond, Inst, Op, Operand, Pred, Type, constants};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// First binding of the vertex streams.
pub const STREAM_BINDINGS: u32 = 3;
/// Vertex streams a program may read.
pub const MAX_STREAMS: u32 = 16;
/// The vertex stage's attribute words again, as a uniform buffer (see [`uniform_vertex_attributes`]).
pub const VERTEX_UNIFORM_SA: u32 = STREAM_BINDINGS + MAX_STREAMS;
/// First binding of the fragment stage's buffers.
pub const FRAGMENT_BINDINGS: u32 = 20;
/// The fragment stage's attribute words again, as a uniform buffer (see [`uniform_attributes`]).
pub const FRAGMENT_UNIFORM_SA: u32 = FRAGMENT_BINDINGS + 3;
/// First binding of the textures, and of their samplers.
pub const TEXTURE_BINDINGS: u32 = 24;
pub const SAMPLER_BINDINGS: u32 = 40;
/// Texture units a program may sample.
pub const MAX_UNITS: u32 = 16;

/// Word offsets in the vertex stage's `info` buffer.
pub mod vertex_info {
    /// Viewport offset x, y, z (f32 bits).
    pub const OFFSET: usize = 0;
    /// Viewport scale x, y, z (f32 bits).
    pub const SCALE: usize = 3;
    /// Surface width, height (f32 bits).
    pub const SIZE: usize = 6;
    /// Words in the uniform buffer.
    pub const WORDS: usize = 8;
    /// Where the uniform buffer starts in `ub`, in words.
    pub const UB_BASE: usize = 9;
    /// Where each stream starts in its binding, in bytes.
    pub const STREAM_BASE: usize = 10;
    pub const LEN: usize = STREAM_BASE + super::MAX_STREAMS as usize;
}

/// Word offsets in the fragment stage's `info` buffer.
pub mod fragment_info {
    pub const WORDS: usize = 0;
    /// 1 / render scale (f32 bits): fragment positions in the console's pixels.
    pub const INV_SCALE: usize = 1;
    pub const UB_BASE: usize = 2;
    pub const LEN: usize = 4;
}

const PRELUDE: &str = "
fn fb(b: u32) -> f32 { return bitcast<f32>(b); }
fn nan(v: f32) -> bool { return (bitcast<u32>(v) & 0x7fffffffu) > 0x7f800000u; }
fn fin(v: f32) -> f32 { return select(v, 0.0, (bitcast<u32>(v) & 0x7f800000u) == 0x7f800000u); }
fn uf16(b: u32) -> f32 { return unpack2x16float(b & 0xFFFFu).x; }
fn h16(v: f32) -> f32 { return select(clamp(v, -65504.0, 65504.0), 0.0, nan(v) || bitcast<u32>(v) == 0x7f800000u); }
fn pf16(v: f32) -> u32 { return pack2x16float(vec2<f32>(h16(v), 0.0)) & 0xFFFFu; }
fn uc10(b: u32) -> f32 { return max(f32(extractBits(bitcast<i32>(b), 0u, 10u)) / 255.0, -2.0); }
fn pc10(v: f32) -> u32 {
  if (nan(v)) { return 0u; }
  return bitcast<u32>(i32(round(clamp(v, -2.0, 2.0) * 255.0))) & 0x3FFu;
}
fn pu(v: f32, hi: f32) -> u32 { if (nan(v)) { return 0u; } return u32(min(max(v, 0.0), hi)); }
fn pi(v: f32, lo: f32, hi: f32) -> u32 {
  if (nan(v)) { return 0u; }
  return bitcast<u32>(i32(clamp(v, lo, hi)));
}
fn texp(v: f32) -> f32 { return select(exp2(v), 1.0, nan(v)); }
fn shl(a: u32, n: u32) -> u32 { return select(0u, a << (n & 31u), n < 32u); }
fn shr(a: u32, n: u32) -> u32 { return select(0u, a >> (n & 31u), n < 32u); }
fn rotl(a: u32, n: u32) -> u32 { let k = n & 31u; return (a << k) | (a >> ((32u - k) & 31u)); }
fn rotl16(a: u32, n: u32) -> u32 {
  let x = a & 0xFFFFu; let k = n & 15u;
  return ((x << k) | (x >> ((16u - k) & 15u))) & 0xFFFFu;
}
fn sext8(b: u32) -> u32 { return bitcast<u32>(extractBits(bitcast<i32>(b), 0u, 8u)); }
fn sext16(b: u32) -> u32 { return bitcast<u32>(extractBits(bitcast<i32>(b), 0u, 16u)); }
fn load(base: u32, words: u32, address: u32) -> u32 {
  let at = address >> 2u;
  if (at < words) { return ub[base + at]; }
  return 0u;
}
";

fn unsupported(what: impl Into<String>) -> String {
    what.into()
}

/// A float literal read back exactly (also NaN and infinity, which WGSL constants refuse).
fn literal(v: f32) -> String {
    if v.is_finite() && v == v.trunc() && v.abs() < 1e7 {
        format!("{v:.1}")
    } else {
        format!("fb(0x{:08x}u)", v.to_bits())
    }
}

/// Whether fragment shaders let the GPU pick a texture's mip level, as the console does
/// (a renderer that uploads mip chains turns it on); otherwise they read the top level.
static MIPMAPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sample mip chains from now on (see [`MIPMAPS`]).
pub fn set_mipmaps(on: bool) {
    MIPMAPS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Texture LOD bias for guest samples (`DIVAX_LOD_BIAS`, default 0 = the
/// guest's own choice): negative values pick higher-detail mip levels than
/// the footprints ask for. Emitted in the shader (`textureSampleBias`), the
/// one mechanism every backend has — D3D12 has no sampler bias at all.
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
            format!("textureSampleBias(x{unit}, m{unit}, {at}, {})", literal(bias))
        } else {
            format!("textureSample(x{unit}, m{unit}, {at})")
        }
    } else {
        format!("textureSampleLevel(x{unit}, m{unit}, {at}, 0.0)")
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
    blocks: bool,
    loads: bool,
    /// Per-instruction counter: temporary names carry it so instructions need
    /// no bare `{ }` scoping blocks (FXC mishandles those inside switch cases).
    serial: u32,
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
            format!("extractBits({word}, {}u, {bits}u)", c % per * bits)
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
                "{word} = insertBits({word}, {value}, {}u, {bits}u);",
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
        let v = if op.abs { format!("abs({v})") } else { v };
        Ok(if op.neg { format!("(-{v})") } else { v })
    }

    fn int(&mut self, op: &Operand, i: usize, shift: i32) -> Result<String, String> {
        let v = match self.fetch(op, i, shift)? {
            Ok((bits, Type::I8)) => format!("sext8({bits})"),
            Ok((bits, Type::I16)) => format!("sext16({bits})"),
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
        let s = self.serial;
        let src: Vec<(Operand, i32)> = exec::operands(inst)
            .map(|(slot, s2)| (*s2, step(inst, s2, slot, i, steps)))
            .collect();
        let get = |g: &mut Self, n: usize, lane: usize| -> Result<String, String> {
            let (s, shift) = src.get(n).ok_or("missing source")?;
            g.float(s, lane, *shift)
        };
        let mut out: [String; 4] = std::array::from_fn(|_| "0.0".to_string());
        match op {
            Alu::Dot | Alu::Ssq => {
                let mut sum = String::from("0.0");
                for lane in lanes(inst.src_mask) {
                    let a = get(self, 0, lane)?;
                    let b = if op == Alu::Ssq {
                        a.clone()
                    } else {
                        get(self, 1, lane)?
                    };
                    sum = format!("({sum} + {a} * {b})");
                }
                let _ = write!(self.body, "let t{s}{name}: f32 = {sum};");
                out = std::array::from_fn(|_| format!("t{s}{name}"));
            }
            Alu::Mad => {
                for lane in lanes(inst.src_mask) {
                    let (a, b) = (get(self, 0, lane)?, get(self, 1, lane)?);
                    out[lane] = format!("fma({a}, {b}, {})", get(self, 2, lane)?);
                }
            }
            Alu::Rcp | Alu::Rsq | Alu::Log | Alu::Exp => {
                let lane = lanes(inst.src_mask).next().unwrap_or(0);
                let v = binary(op, &get(self, 0, lane)?, "0.0")?;
                let _ = write!(self.body, "let t{s}{name}: f32 = {v};");
                out = std::array::from_fn(|_| format!("t{s}{name}"));
            }
            _ => {
                let two = src.len() > 1;
                for lane in lanes(inst.src_mask) {
                    let a = get(self, 0, lane)?;
                    let b = if two {
                        get(self, 1, lane)?
                    } else {
                        "0.0".into()
                    };
                    out[lane] = match op {
                        Alu::Dsx if self.fragment => format!("dpdx({a})"),
                        Alu::Dsy if self.fragment => format!("dpdy({a})"),
                        _ => binary(op, &a, &b)?,
                    };
                }
                if inst.src_mask == 1 {
                    out = std::array::from_fn(|_| out[0].clone());
                }
            }
        }
        for (lane, v) in out.iter().enumerate() {
            let _ = write!(self.body, "let t{s}{name}{lane}: f32 = {v};");
        }
        Ok(())
    }

    fn instruction(&mut self, inst: &Inst, steps: &Steps) -> Result<(), String> {
        self.serial += 1;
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
                        self.store(d, lane, 0, &format!("t{s}{name}{lane}", s = self.serial))?;
                    }
                }
            }
            return Ok(());
        }
        let mut mask = inst.mask;
        for i in 0..inst.repeat.count {
            let shift = |op: &Operand, slot: usize| step(inst, op, slot, i, steps);
            let dest = inst.dest.as_ref();
            self.serial += 1;
            let ser = self.serial;
            match &inst.op {
                Op::Alu { op, .. } => {
                    self.alu(inst, *op, i, steps, "a")?;
                    if let Some(d) = dest {
                        for lane in lanes(mask) {
                            self.store(d, lane, shift(d, 3), &format!("t{}a{lane}", self.serial))?;
                        }
                    }
                }
                Op::DotRotate { .. } => {
                    self.alu(inst, Alu::Dot, i, steps, "a")?;
                    if let Some(d) = dest {
                        for lane in lanes(mask) {
                            self.store(d, lane, 0, &format!("t{}a{lane}", self.serial))?;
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
                        let ty = if float { "f32" } else { "u32" };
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
                                "select({}, {v}, {t} {} 0.0)",
                                pick(self, b, 2)?,
                                symbol(*cond)
                            );
                        }
                        let _ = write!(self.body, "let t{}_{lane}: {ty} = {v};", self.serial);
                    }
                    for lane in lanes(mask) {
                        let name = format!("t{}_{lane}", self.serial);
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
                        let mut sum = String::from("0.0");
                        for lane in 0..4 {
                            let (x, y) = (self.float(a, lane, 0)?, self.float(b, lane, 0)?);
                            sum = format!("({sum} + {x} * {y})");
                        }
                        (sum, "0.0".into())
                    } else if a.ty.is_float() {
                        let (x, y) = (self.float(a, lane, 0)?, self.float(b, lane, 0)?);
                        if *alu == Alu::Sub {
                            (x, y)
                        } else {
                            (binary(*alu, &x, &y)?, "0.0".into())
                        }
                    } else {
                        let (x, y) = (self.int(a, lane, 0)?, self.int(b, lane, 0)?);
                        let signed = matches!(a.ty, Type::I8 | Type::I16 | Type::I32);
                        let cast = |v: String| {
                            if signed {
                                format!("bitcast<i32>({v})")
                            } else {
                                format!("u32({v})")
                            }
                        };
                        let zero = if signed { "0i" } else { "0u" };
                        let symbol = match alu {
                            Alu::Sub => None,
                            Alu::Add => Some("+"),
                            Alu::And => Some("&"),
                            Alu::Or => Some("|"),
                            Alu::Xor => Some("^"),
                            _ => return Err(unsupported("integer test")),
                        };
                        match symbol {
                            None => (cast(x), cast(y)),
                            Some(s) => (cast(format!("{x} {s} {y}")), zero.to_string()),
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
                                format!("rotl16({v}, {}u)", rotate & 15)
                            } else {
                                format!("rotl({v}, {rotate}u)")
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
                        Alu::Asr => format!("bitcast<u32>(bitcast<i32>({x}) >> min({y}, 31u))"),
                        Alu::Rol => format!("rotl({x}, {y})"),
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
                    let _ = write!(self.body, "let at{ser}: u32 = {a} + {b} + {c} + {fixed}u;");
                    self.loads = true;
                    let n = i32::from(*count);
                    if n > 1 {
                        // One bounds check for the whole run, then plain reads the driver can
                        // merge (a bone's matrix is twelve words): per-word checks cost phone
                        // GPUs a branch and a compare for every word of every vertex.
                        let _ = write!(self.body, "let lw{ser}: u32 = at{ser} >> 2u;");
                        for k in 0..n {
                            let _ = write!(self.body, "var ld{ser}_{k}: u32;");
                        }
                        let _ = write!(self.body, "if (lw{ser} + {n}u <= words) {{");
                        for k in 0..n {
                            let _ = write!(self.body, "ld{ser}_{k} = ub[ub_base + lw{ser} + {k}u];");
                        }
                        let _ = write!(self.body, "}} else {{");
                        for k in 0..n {
                            let _ = write!(self.body, "ld{ser}_{k} = load(ub_base, words, at{ser} + {}u);", 4 * k);
                        }
                        let _ = write!(self.body, "}}");
                        for k in 0..n {
                            self.store_bits(d, 0, k, &format!("ld{ser}_{k}"))?;
                        }
                    } else {
                        let v = format!("load(ub_base, words, at{ser})");
                        self.store_bits(d, 0, 0, &v)?;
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
                        "0.0".into()
                    };
                    let cube = self.cubes >> unit & 1 != 0;
                    let at = match (*dim, cube) {
                        (3, true) => format!("vec3<f32>({u}, {v}, {})", self.float(a, 2, 0)?),
                        (3, false) | (_, true) => return Err(unsupported("cube texture")),
                        _ => format!("vec2<f32>({u}, {v})"),
                    };
                    let mut d = *d;
                    if d.ty == Type::Sampler {
                        d.ty = self.natural(unit);
                    }
                    let _ = write!(self.body, "let x{ser} = {};", sample(unit, &at));
                    for lane in 0..4 {
                        let v = format!("x{ser}[{lane}]");
                        let v = if d.ty.is_float() {
                            v
                        } else {
                            format!("round({v} * {:.1})", scale_of(d.ty))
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
                        format!("max({v} / {:.1}, -1.0)", scale_of(s.ty))
                    }
                    (true, false) if scale => {
                        let low = if matches!(d.ty, Type::I8 | Type::I16) {
                            "-1.0"
                        } else {
                            "0.0"
                        };
                        format!("round(clamp({v}, {low}, 1.0) * {:.1})", scale_of(d.ty))
                    }
                    _ => v,
                }
            } else {
                self.int(&s, lane, shift(&s, slot))?
            };
            let ty = if float[lane] { "f32" } else { "u32" };
            let _ = write!(self.body, "let t{}_{lane}: {ty} = {v};", self.serial);
        }
        for lane in lanes(mask) {
            let name = format!("t{}_{lane}", self.serial);
            if float[lane] {
                self.store(d, lane, shift(d, 3), &name)?;
            } else {
                self.store_bits(d, lane, shift(d, 3), &name)?;
            }
        }
        Ok(())
    }

    /// The whole primary program. `quit` ends the invocation early (a discarded fragment).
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
            // Blocks assign the next pc to `npc`, copied to `pc` after the chain.
            // An if-else chain, not a switch: FXC fails ("internal error:
            // l-value expected") on assignments inside switch cases in a loop
            // in the large translated programs these loops become.
            let _ = write!(
                self.body,
                "var pc: u32 = 0u;\nfor (var guard: u32 = 0u; guard < 100000u && pc < {count}u; guard++) {{ var npc: u32 = pc;\n"
            );
        }
        // Register steps are fixed at each instruction; a branch must not bring others along.
        let mut steps = exec::default_steps();
        let mut steps_at: Vec<Steps> = Vec::with_capacity(count + 1);
        // Whether the current case already ends in a branch (so the fallthrough
        // assignment at the next leader must not be emitted again).
        let mut terminated = false;
        for (pc, inst) in code.0.iter().enumerate() {
            steps_at.push(steps);
            if self.blocks && leaders.contains(&pc) {
                if pc != 0 {
                    if !terminated {
                        let _ = writeln!(self.body, "npc = {pc}u;");
                    }
                    let _ = writeln!(self.body, "}} else if (pc == {pc}u) {{");
                } else {
                    let _ = writeln!(self.body, "if (pc == 0u) {{");
                }
                terminated = false;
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
            if let Op::Branch { offset, .. } = &inst.op {
                // A predicated branch assigns the next pc on both paths with a
                // select; the if-else chain then needs no break or fallthrough.
                let t = target(pc, *offset)?;
                match &guard {
                    None => {
                        let _ = write!(self.body, "npc = {t}u;\n");
                    }
                    Some(g) => {
                        let next = leaders.range(pc + 1..).next().copied().unwrap_or(count);
                        let _ = write!(
                            self.body,
                            "npc = select({next}u, {t}u, {g});\n"
                        );
                    }
                }
                terminated = true;
                continue;
            }
            if let Some(g) = &guard {
                let _ = write!(self.body, "if ({g}) {{");
            }
            match &inst.op {
                Op::Kill => self.body.push_str(quit),
                _ => self.instruction(inst, &steps)?,
            }
            if guard.is_some() {
                self.body.push_str("}\n");
            }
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
            if !terminated {
                let _ = write!(self.body, "npc = {count}u; ");
            }
            let _ = write!(
                self.body,
                "}} else {{ npc = {count}u; }} pc = npc; }}\n"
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
            let _ = writeln!(out, "var {letter}{n}: u32 = {start};");
        }
        out.push_str("var q0 = false; var q1 = false; var q2 = false; var q3 = false;\n");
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
        Alu::Min => format!("min({a}, {b})"),
        Alu::Max => format!("max({a}, {b})"),
        Alu::Rcp => format!("(1.0 / {a})"),
        Alu::Rsq => format!("(1.0 / sqrt(max({a}, 0.0)))"),
        Alu::Log => format!("log2(max({a}, 0.0))"),
        Alu::Exp => format!("texp({a})"),
        Alu::Mov => a.to_string(),
        _ => return Err(format!("operation {op:?}")),
    })
}

fn unpack(bits: &str, ty: Type) -> String {
    match ty {
        Type::F32 | Type::Sampler => format!("fb({bits})"),
        Type::F16 => format!("uf16({bits})"),
        Type::C10 => format!("uc10({bits})"),
        Type::I8 => format!("f32(bitcast<i32>(sext8({bits})))"),
        Type::I16 => format!("f32(bitcast<i32>(sext16({bits})))"),
        Type::I32 => format!("f32(bitcast<i32>({bits}))"),
        Type::U8 | Type::O8 | Type::U16 | Type::U32 => format!("f32({bits})"),
    }
}

fn pack(v: &str, ty: Type) -> String {
    match ty {
        Type::F32 | Type::Sampler => format!("bitcast<u32>(f32({v}))"),
        Type::F16 => format!("pf16({v})"),
        Type::C10 => format!("pc10({v})"),
        Type::I8 => format!("pi({v}, -128.0, 127.0)"),
        Type::U8 | Type::O8 => format!("pu({v}, 255.0)"),
        Type::I16 => format!("pi({v}, -32768.0, 32767.0)"),
        Type::U16 => format!("pu({v}, 65535.0)"),
        Type::I32 => format!("pi({v}, -2147483648.0, 2147483520.0)"),
        Type::U32 => format!("pu({v}, 4294967040.0)"),
    }
}

/// Component `c` of a register as a number, normalised integers as 0..1.
fn component(g: &mut Gen, bank: Bank, n: u32, c: u32, ty: Type) -> Result<String, String> {
    let v = unpack(&g.read_bits(bank, n as i32, c, ty)?, ty);
    Ok(match ty {
        Type::U8 | Type::I8 | Type::U16 | Type::I16 => format!("{v} / {:.1}", scale_of(ty)),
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
    /// Vertex streams it reads.
    pub streams: Vec<u32>,
}

fn finish(g: Gen, source: String, streams: Vec<u32>) -> Function {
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
        streams,
    }
}

fn buffers(source: &mut String, first: u32) {
    let _ = writeln!(
        source,
        "@group(0) @binding({}) var<storage, read> sa: array<u32>;\n\
         @group(0) @binding({}) var<storage, read> info: array<u32>;\n\
         @group(0) @binding({}) var<storage, read> ub: array<u32>;",
        first,
        first + 1,
        first + 2
    );
}

/// A vertex program with the attribute layout it was patched with.
pub fn vertex(program: &Program, code: &Code, layout: &VertexProgram) -> Result<Function, String> {
    use vertex_info as vi;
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
        if u32::from(a.stream) >= MAX_STREAMS {
            return Err(format!("vertex stream {}", a.stream));
        }
        streams.insert(u32::from(a.stream));
        let n = if stream.index_source & 2 != 0 {
            "0u"
        } else {
            "vid"
        };
        let s = a.stream;
        let _ = write!(
            g.body,
            "{{ let a: u32 = info[{}u] + {n} * {}u + {}u;",
            vi::STREAM_BASE + usize::from(s),
            stream.stride,
            a.offset
        );
        for c in 0..u32::from(p.component_count.min(4)) {
            let v = if c < u32::from(a.components.min(4)) {
                let short = format!("h{s}(a + {}u)", 2 * c);
                let byte = format!("b{s}(a + {c}u)");
                match a.format {
                    9 => format!("fb(w{s}(a + {}u))", 4 * c),
                    8 => format!("uf16({short})"),
                    0 => format!("f32({byte})"),
                    1 => format!("f32(bitcast<i32>(sext8({byte})))"),
                    4 => format!("f32({byte}) / 255.0"),
                    5 => format!("max(f32(bitcast<i32>(sext8({byte}))) / 127.0, -1.0)"),
                    2 => format!("f32({short})"),
                    3 => format!("f32(bitcast<i32>(sext16({short})))"),
                    6 => format!("f32({short}) / 65535.0"),
                    7 => format!("max(f32(bitcast<i32>(sext16({short}))) / 32767.0, -1.0)"),
                    other => return Err(format!("attribute format {other}")),
                }
            } else if c == 3 {
                "1.0".into()
            } else {
                "0.0".into()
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
                format!("fb({})", g.reg(Bank::Output, at + i)?)
            } else if i == 3 {
                "1.0".into()
            } else {
                "0.0".into()
            });
        }
        at += n;
        Ok(format!("vec4<f32>({})", parts.join(", ")))
    };
    let position = take(&mut g, 4)?;
    let mut varyings: Vec<String> = vec!["vec4<f32>(0.0, 0.0, 0.0, 1.0)".into(); SLOTS];
    for (slot, bit) in [(0, 0x800u32), (1, 0x400)] {
        if vo1 & bit != 0 {
            varyings[slot] = format!(
                "clamp({}, vec4<f32>(0.0), vec4<f32>(1.0))",
                take(&mut g, 4)?
            );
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
    let mut source = String::new();
    buffers(&mut source, 0);
    source.push_str(PRELUDE);
    for s in &streams {
        let _ = writeln!(
            source,
            "@group(0) @binding({}) var<storage, read> v{s}: array<u32>;\n\
             fn b{s}(o: u32) -> u32 {{ return (v{s}[o >> 2u] >> ((o & 3u) * 8u)) & 0xFFu; }}\n\
             fn h{s}(o: u32) -> u32 {{\n  let i = o >> 2u; let k = (o & 3u) * 8u;\n  \
             if (k <= 16u) {{ return (v{s}[i] >> k) & 0xFFFFu; }}\n  \
             return ((v{s}[i] >> 24u) | (v{s}[i + 1u] << 8u)) & 0xFFFFu;\n}}\n\
             fn w{s}(o: u32) -> u32 {{\n  let i = o >> 2u; let k = (o & 3u) * 8u;\n  \
             if (k == 0u) {{ return v{s}[i]; }}\n  return (v{s}[i] >> k) | (v{s}[i + 1u] << (32u - k));\n}}",
            STREAM_BINDINGS + s
        );
    }
    source.push_str("struct VOut { @builtin(position) pos: vec4<f32>,");
    for i in 0..SLOTS {
        let _ = write!(source, " @location({i}) v{i}: vec4<f32>,");
    }
    source.push_str(" };\n@vertex fn vmain(@builtin(vertex_index) vid: u32) -> VOut {\n");
    let _ = writeln!(
        source,
        "let words = info[{}]; let ub_base = info[{}];",
        vi::WORDS,
        vi::UB_BASE
    );
    source.push_str(&g.declarations());
    source.push_str(&g.body);
    let f = |i: usize| format!("fb(info[{i}])");
    let _ = write!(
        source,
        "let c = {position};
var out: VOut;
let w = vec2<f32>({}, {}) * c.w + vec2<f32>({}, {}) * c.xy;
out.pos = vec4<f32>(2.0 * w.x / {} - c.w, c.w - 2.0 * w.y / {}, {} * c.w + {} * c.z, c.w);\n",
        f(vi::OFFSET),
        f(vi::OFFSET + 1),
        f(vi::SCALE),
        f(vi::SCALE + 1),
        f(vi::SIZE),
        f(vi::SIZE + 1),
        f(vi::OFFSET + 2),
        f(vi::SCALE + 2),
    );
    for (i, v) in varyings.iter().enumerate() {
        let _ = writeln!(source, "out.v{i} = {v};");
    }
    source.push_str("return out;\n}\n");
    let source = if fast_f16() {
        source.replace(H16, "fn h16(v: f32) -> f32 { return v; }")
    } else {
        source
    };
    Ok(finish(g, source, streams.into_iter().collect()))
}

/// A fragment program; `natural_f16` has a bit for each texture unit bound to an F16 texture.
pub fn fragment(program: &Program, code: &Code, natural_f16: u32) -> Result<Function, String> {
    use fragment_info as fi;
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
                let _ = write!(g.body, "var v = vin.v{slot};");
                if *ty == Type::U8 {
                    g.body
                        .push_str("v = round(clamp(v, vec4<f32>(0.0), vec4<f32>(1.0)) * 255.0);");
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
                        0 | 1 => format!("(vin.pos[{c}] * inv_scale)"),
                        _ => format!("vin.pos[{c}]"),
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
                let q = divide.map_or("1.0".to_string(), |i| format!("vin.v{slot}[{i}]"));
                let ty = if *ty == Type::Sampler {
                    g.natural(*unit)
                } else {
                    *ty
                };
                let at = if cubes >> unit & 1 != 0 { "xyz" } else { "xy" };
                let scale = if ty == Type::U8 {
                    "x = round(x * 255.0);"
                } else {
                    ""
                };
                let _ = write!(
                    g.body,
                    "var x = {};{scale}",
                    sample(*unit, &format!("vin.v{slot}.{at} / {q}"))
                );
                for c in 0..4 {
                    let v = pack(&format!("x[{c}]"), ty);
                    g.write_bits(Bank::PrimAttr, *register as i32, c, ty, &v)?;
                }
            }
        }
        g.body.push_str("}\n");
    }
    g.program(code, "discard;")?;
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
    if g.units.iter().any(|&u| u >= MAX_UNITS) {
        return Err("texture unit out of range".into());
    }
    let mut source = String::new();
    buffers(&mut source, FRAGMENT_BINDINGS);
    source.push_str(PRELUDE);
    for u in &g.units {
        let kind = if cubes >> u & 1 != 0 { "cube" } else { "2d" };
        let _ = writeln!(
            source,
            "@group(0) @binding({}) var x{u}: texture_{kind}<f32>;\n\
             @group(0) @binding({}) var m{u}: sampler;",
            TEXTURE_BINDINGS + u,
            SAMPLER_BINDINGS + u
        );
    }
    source.push_str("struct FIn { @builtin(position) pos: vec4<f32>,");
    for i in &slots {
        let _ = write!(source, " @location({i}) v{i}: vec4<f32>,");
    }
    source.push_str(" };\n@fragment fn fmain(vin: FIn) -> @location(0) vec4<f32> {\n");
    let _ = writeln!(
        source,
        "let words = info[{}]; let inv_scale = fb(info[{}]); let ub_base = info[{}];",
        fi::WORDS,
        fi::INV_SCALE,
        fi::UB_BASE
    );
    source.push_str(&g.declarations());
    source.push_str(&g.body);
    let _ = write!(
        source,
        "let o = vec4<f32>({});\nreturn vec4<f32>(fin(o.x), fin(o.y), fin(o.z), fin(o.w));\n}}\n",
        color.join(", ")
    );
    let source = if exact_f16() {
        source
    } else {
        let names: Vec<String> = g.used.iter().map(|(l, n)| format!("{l}{n}")).collect();
        promote_f16(source, &names)
    };
    let source = if fast_f16() {
        source.replace(H16, "fn h16(v: f32) -> f32 { return v; }")
    } else {
        source
    };
    Ok(finish(g, source, Vec::new()))
}

/// `DIVAX_SHADER_EXACT=1`: keep every half-precision register packed as the console does.
fn exact_f16() -> bool {
    static EXACT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *EXACT.get_or_init(|| std::env::var_os("DIVAX_SHADER_EXACT").is_some_and(|v| v != "0"))
}

const H16: &str = "fn h16(v: f32) -> f32 { return select(clamp(v, -65504.0, 65504.0), 0.0, nan(v) || bitcast<u32>(v) == 0x7f800000u); }";

/// `DIVAX_SHADER_FAST=1` (on by default across all platforms; `0` turns it off): fragment shaders
/// skip clamping each half-precision result to the f16 range and turning NaN into 0 on every op.
/// The final colour written still has infinities and NaN made 0 by `fin()`. Saves several ALU ops
/// per instruction and lets Intel Gen9+ / Apple / mobile FP16 pipelines run at full throughput.
fn fast_f16() -> bool {
    static FAST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FAST.get_or_init(|| match std::env::var_os("DIVAX_SHADER_FAST") {
        Some(v) => v != "0",
        #[cfg(target_os = "macos")]
        None => divax_platform::kosmickrisp_fast_f16_default(),
        #[cfg(not(target_os = "macos"))]
        None => true,
    })
}

/// Registers only ever used as two half-precision numbers become two `f32` variables: no
/// packing into a word after each operation and unpacking before the next, which costs phone
/// GPUs more than the work itself. Values keep the f16 range (and NaN as 0) but not its
/// rounding. A register used any other way somewhere stays as it was.
fn promote_f16(mut source: String, names: &[String]) -> String {
    for name in names {
        if let Some(done) = promote_one(&source, name) {
            source = done;
        }
    }
    source
}

fn promote_one(source: &str, r: &str) -> Option<String> {
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    // Writes: `r = insertBits(r, pf16(E), 0u, 16u);` (or 16u) → `r__0 = h16(E);`.
    let write = format!("{r} = insertBits({r}, pf16(");
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(at) = rest.find(&write) {
        if at > 0 && is_ident(rest.as_bytes()[at - 1]) {
            out.push_str(&rest[..at + write.len()]);
            rest = &rest[at + write.len()..];
            continue;
        }
        let tail = &rest[at + write.len()..];
        // The end of pf16's argument.
        let mut depth = 1;
        let mut end = None;
        for (i, c) in tail.bytes().enumerate() {
            match c {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let end = end?;
        let expr = &tail[..end];
        let after = &tail[end..];
        let half = if after.starts_with("), 0u, 16u);") {
            0
        } else if after.starts_with("), 16u, 16u);") {
            1
        } else {
            return None;
        };
        let skip = if half == 0 { 12 } else { 13 };
        out.push_str(&rest[..at]);
        let _ = write!(out, "{r}__{half} = h16({expr});");
        rest = &after[skip..];
    }
    out.push_str(rest);
    // Reads.
    let mut text = out
        .replace(&format!("uf16(extractBits({r}, 0u, 16u))"), &format!("{r}__0"))
        .replace(&format!("uf16(extractBits({r}, 16u, 16u))"), &format!("{r}__1"));
    // The declaration.
    let decl = format!("var {r}: u32 = ");
    let at = text.find(&decl)?;
    if at > 0 && is_ident(text.as_bytes()[at - 1]) {
        return None;
    }
    let semi = at + text[at..].find(';')?;
    let init = text[at + decl.len()..semi].to_string();
    let declared = if init == "0u" {
        format!("var {r}__0: f32 = 0.0; var {r}__1: f32 = 0.0")
    } else {
        format!(
            "var {r}__0: f32 = uf16(extractBits({init}, 0u, 16u)); \
             var {r}__1: f32 = uf16(extractBits({init}, 16u, 16u))"
        )
    };
    text.replace_range(at..semi, &declared);
    // Any other use of the word: not promotable.
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(i) = text[from..].find(r) {
        let i = from + i;
        let before = i > 0 && is_ident(bytes[i - 1]);
        let after = bytes.get(i + r.len()).is_some_and(|&c| is_ident(c));
        if !before && !after {
            return None;
        }
        from = i + r.len();
    }
    Some(text)
}

/// A fragment shader that reads its attribute words only at fixed places reads them from a
/// uniform buffer at [`FRAGMENT_UNIFORM_SA`] instead of the storage buffer: phone GPUs (Mali)
/// load uniforms with fixed offsets into registers before the shader runs, where each storage
/// read is a memory access for every pixel. The buffer bound there must hold the words rounded
/// up to a multiple of four. A shader that indexes them any other way is returned as it was.
pub fn uniform_attributes(source: &str) -> String {
    uniform_attributes_at(source, FRAGMENT_BINDINGS, FRAGMENT_UNIFORM_SA)
}

/// Move fixed `sa[k]` reads in a vertex shader from storage binding `0` to uniform buffer
/// [`VERTEX_UNIFORM_SA`], cutting SSBO loads per vertex on high-poly scenes (e.g. Diva X).
pub fn uniform_vertex_attributes(source: &str) -> String {
    uniform_attributes_at(source, 0, VERTEX_UNIFORM_SA)
}

fn uniform_attributes_at(source: &str, src_binding: u32, dst_binding: u32) -> String {
    let decl = format!("@group(0) @binding({src_binding}) var<storage, read> sa: array<u32>;");
    if !source.contains(&decl) {
        return source.to_string();
    }
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len() + source.len() / 8);
    let mut most = None::<u32>;
    let mut from = 0;
    let mut search = 0;
    while let Some(i) = source[search..].find("sa[") {
        let i = search + i;
        search = i + 3;
        if i > 0 && is_ident(bytes[i - 1]) {
            continue;
        }
        let rest = &source[i + 3..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || !rest[digits..].starts_with(']') {
            return source.to_string();
        }
        let Ok(k) = rest[..digits].parse::<u32>() else {
            return source.to_string();
        };
        most = Some(most.map_or(k, |m| m.max(k)));
        out.push_str(&source[from..i]);
        let _ = write!(out, "sau[{}][{}]", k / 4, k % 4);
        from = i + 3 + digits + 1;
        search = from;
    }
    out.push_str(&source[from..]);
    let Some(most) = most else {
        return source.to_string();
    };
    out.replacen(
        &decl,
        &format!(
            "@group(0) @binding({dst_binding}) var<uniform> sau: array<vec4<u32>, {}>;",
            most / 4 + 1
        ),
        1,
    )
}

/// The pass that shows a surface in the window: a triangle over the screen, sampled linearly.
pub const SHOW: &str = "
@group(0) @binding(0) var shown: texture_2d<f32>;
@group(0) @binding(1) var lin: sampler;
struct O { @builtin(position) p: vec4<f32>, @location(0) t: vec2<f32>, };
@vertex fn vshow(@builtin(vertex_index) i: u32) -> O {
  let t = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
  var o: O;
  o.p = vec4<f32>(t.x * 2.0 - 1.0, 1.0 - t.y * 2.0, 0.0, 1.0);
  o.t = t;
  return o;
}
@fragment fn fshow(i: O) -> @location(0) vec4<f32> {
  return vec4<f32>(textureSampleLevel(shown, lin, i.t, 0.0).rgb, 1.0);
}
@fragment fn fover(i: O) -> @location(0) vec4<f32> {
  return textureSampleLevel(shown, lin, i.t, 0.0);
}
";

/// The show shader with edge anti-aliasing in the present pass (on by default; `DIVAX_FXAA=0`
/// turns it off): luma contrast detection over the cross neighbourhood followed by two directional
/// taps (clean-room implementation of public-domain fast approximate edge anti-aliasing); the
/// overlay entry (`fover`) is unchanged.
const SHOW_FXAA: &str = "
@group(0) @binding(0) var shown: texture_2d<f32>;
@group(0) @binding(1) var lin: sampler;
struct O { @builtin(position) p: vec4<f32>, @location(0) t: vec2<f32>, };
@vertex fn vshow(@builtin(vertex_index) i: u32) -> O {
  let t = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
  var o: O;
  o.p = vec4<f32>(t.x * 2.0 - 1.0, 1.0 - t.y * 2.0, 0.0, 1.0);
  o.t = t;
  return o;
}
fn fxaa_lum(c: vec3<f32>) -> f32 { return dot(c, vec3<f32>(0.299, 0.587, 0.114)); }
fn fxaa_at(t: vec2<f32>) -> vec3<f32> { return textureSampleLevel(shown, lin, t, 0.0).rgb; }
@fragment fn fshow(i: O) -> @location(0) vec4<f32> {
  let texel = 1.0 / vec2<f32>(textureDimensions(shown));
  let c = fxaa_at(i.t);
  let lc = fxaa_lum(c);
  let ln = fxaa_lum(fxaa_at(i.t + vec2<f32>(0.0, -texel.y)));
  let ls = fxaa_lum(fxaa_at(i.t + vec2<f32>(0.0, texel.y)));
  let le = fxaa_lum(fxaa_at(i.t + vec2<f32>(texel.x, 0.0)));
  let lw = fxaa_lum(fxaa_at(i.t + vec2<f32>(-texel.x, 0.0)));
  let lmin = min(lc, min(min(ln, ls), min(le, lw)));
  let lmax = max(lc, max(max(ln, ls), max(le, lw)));
  let range = lmax - lmin;
  // FXAA_REDUCE_MIN / FXAA_REDUCE_MUL: below this contrast there is no edge
  // worth blurring (also keeps text and HUD crisp).
  if (range < max(lmax * 0.25, 1.0 / 128.0)) {
    return vec4<f32>(c, 1.0);
  }
  var dir = vec2<f32>(-((ln + ls) - 2.0 * lc), (le + lw) - 2.0 * lc);
  let dir_reduce = max((ln + ls + le + lw) * 0.03125, 1.0 / 128.0);
  let rcp = 1.0 / (min(abs(dir.x), abs(dir.y)) + dir_reduce);
  dir = clamp(dir * rcp, vec2<f32>(-8.0), vec2<f32>(8.0)) * texel;
  let a = (fxaa_at(i.t + dir * (1.0 / 3.0 - 0.5)) + fxaa_at(i.t + dir * (2.0 / 3.0 - 0.5))) * 0.5;
  let b = a * 0.5 + (fxaa_at(i.t + dir * -0.5) + fxaa_at(i.t + dir * 0.5)) * 0.25;
  let bmin = min(a, vec3<f32>(lmin));
  let bmax = max(a, vec3<f32>(lmax));
  let lum_b = fxaa_lum(b);
  if (lum_b < bmin.r || lum_b > bmax.r) {
    return vec4<f32>(a, 1.0);
  }
  return vec4<f32>(b, 1.0);
}
@fragment fn fover(i: O) -> @location(0) vec4<f32> {
  return textureSampleLevel(shown, lin, i.t, 0.0);
}
";

static DEFAULT_FXAA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Set the process default for present-pass FXAA when `DIVAX_FXAA` is unset.
pub fn set_default_fxaa(on: bool) {
    DEFAULT_FXAA.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// The show shader for this run: [`SHOW_FXAA`] by default on discrete/Apple GPUs (or plain
/// single-tap [`SHOW`] when the backend disables it via [`set_default_fxaa`]); `DIVAX_FXAA=1`/`0`
/// always overrides.
pub fn show_shader() -> std::borrow::Cow<'static, str> {
    static ENV: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    let on = match *ENV.get_or_init(|| std::env::var_os("DIVAX_FXAA").map(|v| v != "0")) {
        Some(v) => v,
        None => DEFAULT_FXAA.load(std::sync::atomic::Ordering::Relaxed),
    };
    if on {
        std::borrow::Cow::Borrowed(SHOW_FXAA)
    } else {
        std::borrow::Cow::Borrowed(SHOW)
    }
}

#[cfg(test)]
mod show_tests {
    use super::*;

    #[test]
    fn anti_aliasing_is_the_default_present_shader() {
        if std::env::var_os("DIVAX_FXAA").is_none() {
            assert!(show_shader().contains("fxaa_lum"));
        }
    }
}

/// NV12/I420 planes to RGBA8 on the GPU (`fyuv601`/`fyuv709`: two-plane NV12; the `_3p`
/// entries: three-plane I420), so a video frame is never converted on the CPU.
pub const YUV: &str = "
@group(0) @binding(0) var ytex: texture_2d<f32>;
@group(0) @binding(1) var ysamp: sampler;
@group(0) @binding(2) var utex: texture_2d<f32>;
@group(0) @binding(3) var usamp: sampler;
@group(0) @binding(4) var vtex: texture_2d<f32>;
@group(0) @binding(5) var vsamp: sampler;
struct O { @builtin(position) p: vec4<f32>, @location(0) t: vec2<f32>, };
@vertex fn vshow(@builtin(vertex_index) i: u32) -> O {
  let t = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
  var o: O;
  o.p = vec4<f32>(t.x * 2.0 - 1.0, 1.0 - t.y * 2.0, 0.0, 1.0);
  o.t = t;
  return o;
}
fn luma(y: f32) -> f32 {
  // Studio swing (16..235): the console's video.
  return max(y - 16.0 / 255.0, 0.0) * (255.0 / 219.0);
}
fn rgb601(c: f32, u: f32, v: f32) -> vec4<f32> {
  return vec4<f32>(clamp(c + 1.596027 * v, 0.0, 1.0),
                   clamp(c - 0.391762 * u - 0.812968 * v, 0.0, 1.0),
                   clamp(c + 2.017232 * u, 0.0, 1.0), 1.0);
}
fn rgb709(c: f32, u: f32, v: f32) -> vec4<f32> {
  return vec4<f32>(clamp(c + 1.792741 * v, 0.0, 1.0),
                   clamp(c - 0.213249 * u - 0.532909 * v, 0.0, 1.0),
                   clamp(c + 2.112402 * u, 0.0, 1.0), 1.0);
}
fn c01(x: f32) -> f32 { return x - 128.0 / 255.0; }
@fragment fn fyuv601(i: O) -> @location(0) vec4<f32> {
  let uv = textureSampleLevel(utex, usamp, i.t, 0.0).rg;
  return rgb601(luma(textureSampleLevel(ytex, ysamp, i.t, 0.0).r), c01(uv.r), c01(uv.g));
}
@fragment fn fyuv709(i: O) -> @location(0) vec4<f32> {
  let uv = textureSampleLevel(utex, usamp, i.t, 0.0).rg;
  return rgb709(luma(textureSampleLevel(ytex, ysamp, i.t, 0.0).r), c01(uv.r), c01(uv.g));
}
@fragment fn fyuv601_3p(i: O) -> @location(0) vec4<f32> {
  let u = textureSampleLevel(utex, usamp, i.t, 0.0).r;
  let v = textureSampleLevel(vtex, vsamp, i.t, 0.0).r;
  return rgb601(luma(textureSampleLevel(ytex, ysamp, i.t, 0.0).r), c01(u), c01(v));
}
@fragment fn fyuv709_3p(i: O) -> @location(0) vec4<f32> {
  let u = textureSampleLevel(utex, usamp, i.t, 0.0).r;
  let v = textureSampleLevel(vtex, vsamp, i.t, 0.0).r;
  return rgb709(luma(textureSampleLevel(ytex, ysamp, i.t, 0.0).r), c01(u), c01(v));
}
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_attribute_reads_move_to_a_uniform_buffer() {
        let mut head = String::new();
        buffers(&mut head, FRAGMENT_BINDINGS);
        let src = format!("{head}let a = sa[5]; let b = usa[2]; let c = sa[12];");
        let out = uniform_attributes(&src);
        assert!(out.contains("var<uniform> sau: array<vec4<u32>, 4>;"));
        assert!(out.contains("let a = sau[1][1]; let b = usa[2]; let c = sau[3][0];"));
        assert!(!out.contains("var<storage, read> sa:"));
        let dynamic = format!("{head}let a = sa[i];");
        assert_eq!(uniform_attributes(&dynamic), dynamic);
    }

    #[test]
    fn literals_are_exact_and_never_constant_nan() {
        assert_eq!(literal(2.0), "2.0");
        assert_eq!(literal(0.5), "fb(0x3f000000u)");
        assert!(literal(f32::NAN).starts_with("fb(0x"));
        assert!(literal(f32::INFINITY).starts_with("fb(0x"));
    }

    // The layouts fit, checked when the tests compile.
    const _: () = {
        assert!(vertex_info::LEN == 26);
        assert!(fragment_info::LEN > fragment_info::UB_BASE);
        assert!(STREAM_BINDINGS + MAX_STREAMS <= VERTEX_UNIFORM_SA);
        assert!(VERTEX_UNIFORM_SA < FRAGMENT_BINDINGS);
        assert!(FRAGMENT_UNIFORM_SA < TEXTURE_BINDINGS);
        assert!(TEXTURE_BINDINGS + MAX_UNITS <= SAMPLER_BINDINGS);
    };
}
