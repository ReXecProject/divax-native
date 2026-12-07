//! ARMv7 Thumb-2 (with VFPv3 and NEON) → Rust translation.
//!
//! The pipeline inside this crate:
//!
//! 1. [`decode`] — full operand decoding of ARM and Thumb-2 (16/32-bit) instructions into [`ir`].
//! 2. [`exec`] — an executor that runs [`ir`] on a [`divax_rt::Cpu`]; used by the golden tests and
//!    as the semantic definition of the IR.
//! 3. [`interp`] — an independent byte-level reference interpreter (its own decode, written from
//!    the architecture manual) used as the oracle in the golden tests.
//! 4. [`emit`] — Rust source emission: one `unsafe fn` per guest function, basic blocks as a flat
//!    `loop` + `match`.
//!
//! The meaning of each operation lives once, in `divax-rt` (`alu`, `ops`, `vfp`, `neon`): the
//! executor and the emitted Rust call the same functions. Encodings the game does not use decode as
//! [`ir::Insn::Unsupported`] and become a `trap` in the emitted code.

pub mod decode;
pub mod emit;
pub mod exec;
pub mod interp;
pub mod ir;
pub mod recomp;

pub use decode::{DecodeError, ItState, decode_thumb};
pub use ir::Insn;
