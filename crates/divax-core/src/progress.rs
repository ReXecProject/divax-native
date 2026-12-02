//! The recompilation stages the launcher shows, in order.
//!
//! The list is the contract between the pipeline and the UI: the pipeline reports a stage as it
//! starts and finishes, the UI ticks it. Adding a stage here is the only change needed for it to
//! appear in the recompile window.

use std::fmt;

/// One step of a recompilation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Package integrity and licence check.
    Verify,
    /// PKG/PFS decryption.
    Decrypt,
    /// SELF → ELF extraction.
    Extract,
    /// Function discovery over the loaded program.
    Analyze,
    /// ARM/Thumb-2 → Rust translation.
    Translate,
    /// rustc build of the generated guest crate.
    Build,
    /// USSE → SPIR-V shader compilation and caching.
    Shaders,
    /// First-run check that the built program starts and presents a frame.
    SmokeTest,
}

/// Every stage, in execution order.
pub const ALL_STAGES: [Stage; 8] = [
    Stage::Verify,
    Stage::Decrypt,
    Stage::Extract,
    Stage::Analyze,
    Stage::Translate,
    Stage::Build,
    Stage::Shaders,
    Stage::SmokeTest,
];

impl Stage {
    /// Order of this stage, starting at zero.
    pub fn index(self) -> usize {
        ALL_STAGES
            .iter()
            .position(|stage| *stage == self)
            .unwrap_or_default()
    }

    /// Title shown in the recompile window.
    pub fn title(self) -> &'static str {
        match self {
            Stage::Verify => "Paket ve lisans doğrulanıyor",
            Stage::Decrypt => "Paket çözülüyor (PFS)",
            Stage::Extract => "ELF çıkarılıyor (SELF)",
            Stage::Analyze => "Fonksiyonlar analiz ediliyor",
            Stage::Translate => "ARM/Thumb-2 → Rust çevriliyor",
            Stage::Build => "Yerel program derleniyor",
            Stage::Shaders => "Gölgelendiriciler derleniyor",
            Stage::SmokeTest => "Duman testi çalıştırılıyor",
        }
    }

    /// Stable identifier for logs and the CLI.
    pub fn key(self) -> &'static str {
        match self {
            Stage::Verify => "verify",
            Stage::Decrypt => "decrypt",
            Stage::Extract => "extract",
            Stage::Analyze => "analyze",
            Stage::Translate => "translate",
            Stage::Build => "build",
            Stage::Shaders => "shaders",
            Stage::SmokeTest => "smoke-test",
        }
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.title())
    }
}

/// Fraction of the run that is complete once `done` stages have finished.
pub fn fraction(done: usize) -> f32 {
    (done.min(ALL_STAGES.len()) as f32) / (ALL_STAGES.len() as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indices_match_the_execution_order() {
        for (position, stage) in ALL_STAGES.iter().enumerate() {
            assert_eq!(stage.index(), position);
        }
    }

    #[test]
    fn keys_are_unique() {
        let mut keys: Vec<_> = ALL_STAGES.iter().map(|stage| stage.key()).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), ALL_STAGES.len());
    }

    #[test]
    fn fraction_stays_in_range() {
        assert_eq!(fraction(0), 0.0);
        assert_eq!(fraction(ALL_STAGES.len()), 1.0);
        assert_eq!(fraction(99), 1.0);
    }
}
