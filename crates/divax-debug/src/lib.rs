//! DivaX diagnostic and save tools, kept out of the shipped runtime: this
//! crate is never linked into the game, so its cost is zero in play.
//!
//! - [`save`]: one-file `.divaxsave` containers for saves and backups
//!   (export / inspect / import), generic over systems — the manifest names
//!   the system (`"psvita"` today) and future targets reuse the format.
//! - [`profile`]: stack sampling of a running game through gdb's machine
//!   interface (guest-thread hotspots vs. parked sleeps).
//! - [`trace`]: launches the game with its built-in trace diagnostics and
//!   reduces the log to guest gaps, host spikes, hitches and slow reads.
//!
//! The launcher's save buttons and the `divax-debug` CLI both drive these:
//! one debug tool for every system DivaX learns to translate. See
//! `docs/native-layer.md`.

pub mod profile;
pub mod save;
pub mod trace;
