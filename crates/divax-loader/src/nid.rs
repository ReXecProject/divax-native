//! `(library, NID) → name`, from DivaX Native's minimal runtime NID map.
//!
//! The table is checked in (`data/nidmap.tsv`) and compiled into the binary so analysis and
//! import resolution work out of the box without any external SDK download.

use std::collections::HashMap;
use std::path::Path;

use crate::Result;

/// The checked-in table, one `library<TAB>NID<TAB>name` line per entry.
const BUNDLED: &str = include_str!("../data/nidmap.tsv");

/// NID → name lookups, keyed by library so two libraries can share a NID.
#[derive(Debug, Default)]
pub struct NidMap {
    names: HashMap<(String, u32), String>,
}

impl NidMap {
    /// The table compiled into the binary.
    pub fn bundled() -> Self {
        Self::parse(BUNDLED)
    }

    /// A table from disk, for a newer database than the bundled one.
    pub fn load(path: &Path) -> Result<Self> {
        Ok(Self::parse(&std::fs::read_to_string(path)?))
    }

    pub fn parse(text: &str) -> Self {
        let mut names = HashMap::with_capacity(text.lines().count());
        for line in text.lines() {
            let mut fields = line.split('\t');
            let (Some(library), Some(nid), Some(name)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let Ok(nid) = u32::from_str_radix(nid.trim(), 16) else {
                continue;
            };
            names.insert((library.to_owned(), nid), name.trim().to_owned());
        }
        Self { names }
    }

    /// The name of an imported function, when the database knows it.
    pub fn name(&self, library: &str, nid: u32) -> Option<&str> {
        self.names
            .get(&(library.to_owned(), nid))
            .map(String::as_str)
    }

    /// The same lookup by NID alone, for a library whose name did not decode.
    pub fn name_by_nid(&self, nid: u32) -> Option<&str> {
        self.names
            .iter()
            .find(|((_, candidate), _)| *candidate == nid)
            .map(|(_, name)| name.as_str())
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_library_nid_pairs() {
        let map = NidMap::parse(
            "SceAVConfig\t0235CA9E\tsceAVConfigHdmiCecCmdOneTouchPlay\n\
             SceKernelThreadMgr\t6E1E4D72\tsceKernelCreateThread\n\
             broken line\n",
        );
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.name("SceAVConfig", 0x0235_CA9E),
            Some("sceAVConfigHdmiCecCmdOneTouchPlay")
        );
        assert_eq!(map.name_by_nid(0x6E1E_4D72), Some("sceKernelCreateThread"));
        assert_eq!(map.name("SceAVConfig", 0x6E1E_4D72), None);
    }

    #[test]
    fn the_bundled_table_is_complete() {
        let map = NidMap::bundled();
        assert!(!map.is_empty());
        assert_eq!(map.name("SceGxm", 0xB0F1_E4EC), Some("sceGxmInitialize"));
        assert_eq!(map.name("SceLibKernel", 0x6C60_AC61), Some("sceIoOpen"));
    }
}
