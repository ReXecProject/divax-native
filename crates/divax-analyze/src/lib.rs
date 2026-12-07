//! Function discovery for a decrypted Vita executable.
//!
//! [`discover::analyze`] takes the loader's view of a module and returns every function it could
//! establish, every call it saw, and — the part that matters for a recompiler — the calls it could
//! not resolve. [`decode`] is the small ARMv7/Thumb-2 decoder that walk is built on.

pub mod decode;
pub mod discover;

pub use decode::{Decoded, Flow};
pub use discover::{Analysis, Call, Function, ImportedFunction, Source, Unresolved, analyze};
