//! `param.sfo` — the property list that names a title.
//!
//! A PSF ("PlayStation file", SFO in Sony's naming) is a flat key/value table: a 20-byte header, a
//! table of index entries, a key table of NUL-terminated names, and a data table of values each
//! tagged with its format. Types are UTF-8, NUL-terminated UTF-8, ASCII or a little-endian `u32`.
//!
//! One subtlety is load-bearing: an index entry stores only the *offset* of its key, so the key's
//! length is the distance to the next key's offset — which means the last entry's length is
//! measured against the start of the data table, not against another key.

use std::collections::BTreeMap;

/// Why a `param.sfo` could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for Error {}

/// Reading an SFO.
pub type Result<T> = std::result::Result<T, Error>;

/// Magic `\0PSF` read as a little-endian word.
const SFO_MAGIC: u32 = 0x4653_5000;

const FORMAT_UTF8: u16 = 0x0004;
const FORMAT_UTF8_NULL: u16 = 0x0204;
const FORMAT_ASCII: u16 = 0x0402;
const FORMAT_UINT32: u16 = 0x0404;

const HEADER_SIZE: usize = 20;
const INDEX_ENTRY_SIZE: usize = 16;

/// One SFO value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Text(String),
    Int(u32),
}

impl Value {
    /// Text for string formats, the number in decimal for integers.
    pub fn as_display(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Int(number) => number.to_string(),
        }
    }
}

/// An SFO, keyed in document order.
pub type Sfo = BTreeMap<String, Value>;

/// Parse a `param.sfo` buffer.
pub fn parse(data: &[u8]) -> Result<Sfo> {
    if data.len() < HEADER_SIZE {
        return Err(Error("the file is shorter than an SFO header".into()));
    }
    let word = |offset: usize| -> u32 {
        u32::from_le_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ])
    };
    let magic = word(0);
    if magic != SFO_MAGIC {
        return Err(Error(format!(
            "wrong byte order (0x{magic:08X}, expected 0x{SFO_MAGIC:08X})"
        )));
    }
    let key_table_start = word(8) as usize;
    let data_table_start = word(12) as usize;
    let count = word(16) as usize;

    let index_end = HEADER_SIZE
        .checked_add(count.saturating_mul(INDEX_ENTRY_SIZE))
        .ok_or_else(|| Error("entry count overflows".into()))?;
    if index_end > data.len() {
        return Err(Error("the entry table runs past the file".into()));
    }

    let entries: Vec<(usize, u16, usize, usize)> = (0..count)
        .map(|i| {
            let at = HEADER_SIZE + i * INDEX_ENTRY_SIZE;
            let key_offset = u16::from_le_bytes([data[at], data[at + 1]]) as usize;
            let format = u16::from_le_bytes([data[at + 2], data[at + 3]]);
            let length = word(at + 4) as usize;
            let data_offset = word(at + 12) as usize;
            (key_offset, format, length, data_offset)
        })
        .collect();

    // The sentinel that lets the last key's length be measured against the data table.
    let key_offsets: Vec<usize> = entries
        .iter()
        .map(|entry| entry.0)
        .chain(std::iter::once(
            data_table_start.saturating_sub(key_table_start),
        ))
        .collect();

    let mut sfo = Sfo::new();
    for (index, (key_offset, format, length, data_offset)) in entries.iter().enumerate() {
        let key_end = key_offsets[index + 1];
        if key_end <= *key_offset {
            return Err(Error(format!("key {index} has an invalid length")));
        }
        let key_start = key_table_start
            .checked_add(*key_offset)
            .ok_or_else(|| Error("key offset overflows".into()))?;
        let key_stop = key_table_start + key_end - 1; // drop the terminating NUL
        if key_stop > data.len() || key_start > key_stop {
            return Err(Error(format!("key {index} runs past the file")));
        }
        let key = String::from_utf8_lossy(&data[key_start..key_stop]).into_owned();

        let value_start = data_table_start
            .checked_add(*data_offset)
            .ok_or_else(|| Error("value offset overflows".into()))?;
        let value_end = value_start
            .checked_add(*length)
            .ok_or_else(|| Error("value length overflows".into()))?;
        if value_end > data.len() {
            return Err(Error(format!("{key}: the value runs past the file")));
        }
        let raw = &data[value_start..value_end];

        let value = match *format {
            FORMAT_UINT32 => {
                if raw.len() < 4 {
                    return Err(Error(format!("{key}: u32 value too short")));
                }
                Value::Int(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
            }
            FORMAT_ASCII | FORMAT_UTF8 => Value::Text(String::from_utf8_lossy(raw).into_owned()),
            FORMAT_UTF8_NULL => {
                let trimmed = raw.strip_suffix(&[0]).unwrap_or(raw);
                Value::Text(String::from_utf8_lossy(trimmed).into_owned())
            }
            other => {
                return Err(Error(format!(
                    "{key}: unknown data format 0x{other:04X}"
                )));
            }
        };
        sfo.insert(key, value);
    }
    Ok(sfo)
}

/// The fields the launcher and the pipeline need from an SFO.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppInfo {
    pub title_id: String,
    pub title: String,
    pub app_version: String,
    pub category: String,
    pub content_id: String,
}

impl AppInfo {
    /// Read the recognisable fields, normalising the version the way Sony's own tools do.
    pub fn from_sfo(sfo: &Sfo) -> Self {
        let text = |key: &str| match sfo.get(key) {
            Some(Value::Text(value)) => value.clone(),
            Some(Value::Int(value)) => value.to_string(),
            None => String::new(),
        };
        let mut app_version = text("APP_VER");
        if let Some(stripped) = app_version.strip_prefix('0') {
            app_version = stripped.to_string();
        }
        Self {
            title_id: text("TITLE_ID"),
            title: text("TITLE").replace('\n', " ").trim().to_string(),
            app_version,
            category: text("CATEGORY"),
            content_id: text("CONTENT_ID"),
        }
    }
}

/// Build an SFO. Used by tests and by tools that need a synthetic package.
pub fn build(fields: &[(&str, Value)]) -> Vec<u8> {
    let mut keys = Vec::new();
    let mut key_offsets = Vec::new();
    for (key, _) in fields {
        key_offsets.push(keys.len() as u16);
        keys.extend_from_slice(key.as_bytes());
        keys.push(0);
    }

    let mut data = Vec::new();
    let mut entries = Vec::new();
    for ((_, value), key_offset) in fields.iter().zip(&key_offsets) {
        let data_offset = data.len() as u32;
        let (format, payload) = match value {
            Value::Text(text) => {
                let mut payload = text.as_bytes().to_vec();
                payload.push(0);
                (FORMAT_UTF8_NULL, payload)
            }
            Value::Int(number) => (FORMAT_UINT32, number.to_le_bytes().to_vec()),
        };
        data.extend_from_slice(&payload);
        entries.push((*key_offset, format, payload.len() as u32, data_offset));
    }

    let key_table_start = HEADER_SIZE + entries.len() * INDEX_ENTRY_SIZE;
    let data_table_start = key_table_start + keys.len();

    let mut out = Vec::with_capacity(data_table_start + data.len());
    out.extend_from_slice(&SFO_MAGIC.to_le_bytes());
    out.extend_from_slice(&0x0000_0101u32.to_le_bytes());
    out.extend_from_slice(&(key_table_start as u32).to_le_bytes());
    out.extend_from_slice(&(data_table_start as u32).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (key_offset, format, length, data_offset) in entries {
        out.extend_from_slice(&key_offset.to_le_bytes());
        out.extend_from_slice(&format.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes()); // max_len
        out.extend_from_slice(&data_offset.to_le_bytes());
    }
    out.extend_from_slice(&keys);
    out.extend_from_slice(&data);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_a_built_sfo() {
        let blob = build(&[
            ("APP_VER", Value::Text("01.00".into())),
            ("CATEGORY", Value::Text("gd".into())),
            ("TITLE_ID", Value::Text("PCSB01007".into())),
            ("TITLE", Value::Text("Hatsune Miku: Project DIVA X".into())),
            ("PARENTAL_LEVEL", Value::Int(1)),
        ]);
        let sfo = parse(&blob).expect("parse");
        assert_eq!(sfo.len(), 5);
        assert_eq!(
            sfo.get("TITLE"),
            Some(&Value::Text("Hatsune Miku: Project DIVA X".into()))
        );
        assert_eq!(sfo.get("PARENTAL_LEVEL"), Some(&Value::Int(1)));

        let info = AppInfo::from_sfo(&sfo);
        assert_eq!(info.title_id, "PCSB01007");
        assert_eq!(info.app_version, "1.00");
        assert_eq!(info.category, "gd");
    }

    #[test]
    fn rejects_a_foreign_magic() {
        let mut blob = build(&[("TITLE", Value::Text("x".into()))]);
        blob[0] = b'X';
        assert!(matches!(parse(&blob), Err(Error(_))));
    }

    #[test]
    fn rejects_a_truncated_table() {
        let blob = build(&[("TITLE", Value::Text("x".into()))]);
        assert!(matches!(parse(&blob[..HEADER_SIZE]), Err(Error(_))));
    }
}
