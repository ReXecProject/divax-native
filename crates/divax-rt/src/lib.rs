//! Runtime state for recompiled PS Vita code.
//!
//! Two pieces live here, in the order generated code meets them:
//!
//! 1. [`memory`] — the guest address space. One flat block (4 GiB on a real run, smaller in
//!    tests); a guest address is just an offset into it, so generated code indexes through a
//!    single `*mut u8` base with no translation table.
//! 2. [`cpu`] — the [`Cpu`] register file the generated `unsafe fn`s operate on: r0–r15 and the
//!    CPSR flags, with ARM condition evaluation.
//!
//! Beside them: the shared semantics of every operation (`alu`, `ops`, `vfp`, `neon`), call
//! dispatch (`exec`) and the state the native layer and the platform share (`system`). Threads,
//! files and the rest of the system live in `divax-native` and `divax-boot`; nothing here
//! schedules guest code by itself.

pub mod alu;
pub mod cpu;
pub mod exec;
pub mod fast;
pub mod memory;
pub mod neon;
pub mod ops;
pub mod system;
pub mod vfp;
pub mod watch;

pub use cpu::{Cpu, Reg};
pub use memory::GuestMemory;
