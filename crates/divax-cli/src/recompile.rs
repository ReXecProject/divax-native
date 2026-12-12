//! The recompilation pipeline lives in `divax-translate` (see
//! `docs/native-layer.md`); this shim keeps the existing call paths working.

pub use divax_translate::recompile;
