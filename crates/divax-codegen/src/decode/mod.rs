//! Decode ARM and Thumb-2 instructions into [`crate::ir::Insn`].
//!
//! The decoders are written straight from the ARM Architecture Reference Manual and are kept
//! independent of the reference interpreter: `interp` decodes again from raw halfwords, so a bug
//! shared by both sides would still show up as a divergence in the golden tests.

pub mod common;
pub mod neon;
pub mod thumb;
pub mod vfp;

pub use crate::ir::ItState;
pub use common::{expand_imm, reg, sext, shift_type};
pub use thumb::{DecodeError, decode_thumb};

// tests are in thumb.rs and arm.rs
