//! Writes an Android package without the Android SDK: a binary `AndroidManifest.xml`, the
//! game's native library stored page-aligned and uncompressed (so it is mapped straight from
//! the package), and an APK Signature Scheme v2 block signed with ECDSA P-256.
//!
//! The package has no Java code: the activity is the platform's `android.app.NativeActivity`,
//! which loads `lib/arm64-v8a/lib<name>.so`. Its one resource table holds the launcher icon
//! ([`icon_resources`]).
//!
//! Formats: `frameworks/base/libs/androidfw/include/androidfw/ResourceTypes.h` (binary XML),
//! PKWARE APPNOTE (zip) and source.android.com "APK Signature Scheme v2".

use p256::ecdsa::{Signature, SigningKey, signature::Signer};
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// What the manifest says about the app.
pub struct Manifest<'a> {
    pub package: &'a str,
    pub label: &'a str,
    pub version_code: u32,
    pub version_name: &'a str,
    pub min_sdk: u32,
    pub target_sdk: u32,
    /// The native library NativeActivity loads: `lib<lib_name>.so`.
    pub lib_name: &'a str,
    /// The launcher icon's resource id ([`ICON`]), when the package has the icon resources.
    pub icon: Option<u32>,
}

// ---------------------------------------------------------------- binary XML

// `android.R.attr` ids.
const ATTR_THEME: u32 = 0x0101_0000;
const ATTR_LABEL: u32 = 0x0101_0001;
const ATTR_NAME: u32 = 0x0101_0003;
const ATTR_HAS_CODE: u32 = 0x0101_000c;
const ATTR_EXPORTED: u32 = 0x0101_0010;
const ATTR_LAUNCH_MODE: u32 = 0x0101_001d;
const ATTR_SCREEN_ORIENTATION: u32 = 0x0101_001e;
const ATTR_CONFIG_CHANGES: u32 = 0x0101_001f;
const ATTR_VALUE: u32 = 0x0101_0024;
const ATTR_MIN_SDK: u32 = 0x0101_020c;
const ATTR_VERSION_CODE: u32 = 0x0101_021b;
const ATTR_VERSION_NAME: u32 = 0x0101_021c;
const ATTR_TARGET_SDK: u32 = 0x0101_0270;
const ATTR_GL_ES_VERSION: u32 = 0x0101_0281;
const ATTR_REQUIRED: u32 = 0x0101_028e;
const ATTR_IS_GAME: u32 = 0x0101_03f4;
const ATTR_EXTRACT_NATIVE_LIBS: u32 = 0x0101_04ea;
const ATTR_SHELL: u32 = 0x0101_0594;
const ATTR_ICON: u32 = 0x0101_0002;
const ATTR_ROUND_ICON: u32 = 0x0101_052c;
const ATTR_DRAWABLE: u32 = 0x0101_0199;

/// `@android:style/Theme.NoTitleBar.Fullscreen`.
const THEME_FULLSCREEN: u32 = 0x0103_0007;
/// keyboard | keyboardHidden | navigation | orientation | screenLayout | uiMode | screenSize |
/// smallestScreenSize | density | touchscreen: a controller connecting or the phone turning
/// must not restart the activity (and with it the game).
const CONFIG_CHANGES: u32 = 0x1ff8;
const ORIENTATION_SENSOR_LANDSCAPE: u32 = 6;
const LAUNCH_SINGLE_TASK: u32 = 2;

const ANDROID_NS: &str = "http://schemas.android.com/apk/res/android";

enum Value<'a> {
    Str(&'a str),
    Int(u32),
    Hex(u32),
    Bool(bool),
    Reference(u32),
}

struct Attr<'a> {
    /// The `android:` attribute's id, or 0 for an attribute without a namespace.
    id: u32,
    name: &'a str,
    value: Value<'a>,
}

enum Node<'a> {
    Start(&'a str, Vec<Attr<'a>>),
    End(&'a str),
}

/// Builds the string pool: attribute names with ids first (the resource map covers them, in
/// that order), then every other string once.
struct Pool {
    strings: Vec<String>,
    ids: Vec<u32>,
}

impl Pool {
    fn index(&mut self, s: &str) -> u32 {
        match self.strings.iter().position(|x| x == s) {
            Some(i) => i as u32,
            None => {
                self.strings.push(s.to_string());
                (self.strings.len() - 1) as u32
            }
        }
    }
}

fn chunk(kind: u16, header: u16, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&header.to_le_bytes());
    out.extend_from_slice(&((8 + body.len()) as u32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn binary_xml(nodes: &[Node]) -> Vec<u8> {
    let mut pool = Pool {
        strings: Vec::new(),
        ids: Vec::new(),
    };
    // Attribute names with ids, in first-use order.
    for node in nodes {
        if let Node::Start(_, attrs) = node {
            for a in attrs.iter().filter(|a| a.id != 0) {
                if !pool.strings.iter().any(|s| s == a.name) {
                    pool.strings.push(a.name.to_string());
                    pool.ids.push(a.id);
                }
            }
        }
    }
    let ns_prefix = pool.index("android");
    let ns_uri = pool.index(ANDROID_NS);

    let line = |body: &mut Vec<u8>| {
        body.extend_from_slice(&1u32.to_le_bytes()); // line number
        body.extend_from_slice(&u32::MAX.to_le_bytes()); // no comment
    };
    let mut tree = Vec::new();
    let mut ns = Vec::new();
    line(&mut ns);
    ns.extend_from_slice(&ns_prefix.to_le_bytes());
    ns.extend_from_slice(&ns_uri.to_le_bytes());
    tree.extend(chunk(0x0100, 16, &ns)); // RES_XML_START_NAMESPACE_TYPE
    for node in nodes {
        let mut body = Vec::new();
        line(&mut body);
        match node {
            Node::Start(name, attrs) => {
                let mut attrs: Vec<&Attr> = attrs.iter().collect();
                // The platform looks attributes up by id; aapt keeps them sorted.
                attrs.sort_by_key(|a| if a.id == 0 { u32::MAX } else { a.id });
                body.extend_from_slice(&u32::MAX.to_le_bytes()); // element namespace: none
                body.extend_from_slice(&pool.index(name).to_le_bytes());
                body.extend_from_slice(&20u16.to_le_bytes()); // attributeStart
                body.extend_from_slice(&20u16.to_le_bytes()); // attributeSize
                body.extend_from_slice(&(attrs.len() as u16).to_le_bytes());
                body.extend_from_slice(&[0; 6]); // id, class and style indices
                for a in attrs {
                    let ns = if a.id == 0 { u32::MAX } else { ns_uri };
                    let name = pool.index(a.name);
                    let (raw, kind, data) = match a.value {
                        Value::Str(s) => {
                            let i = pool.index(s);
                            (i, 0x03, i)
                        }
                        Value::Int(v) => (u32::MAX, 0x10, v),
                        Value::Hex(v) => (u32::MAX, 0x11, v),
                        Value::Bool(v) => (u32::MAX, 0x12, if v { u32::MAX } else { 0 }),
                        Value::Reference(v) => (u32::MAX, 0x01, v),
                    };
                    body.extend_from_slice(&ns.to_le_bytes());
                    body.extend_from_slice(&name.to_le_bytes());
                    body.extend_from_slice(&raw.to_le_bytes());
                    body.extend_from_slice(&8u16.to_le_bytes());
                    body.push(0);
                    body.push(kind);
                    body.extend_from_slice(&data.to_le_bytes());
                }
                tree.extend(chunk(0x0102, 16, &body)); // RES_XML_START_ELEMENT_TYPE
            }
            Node::End(name) => {
                body.extend_from_slice(&u32::MAX.to_le_bytes());
                body.extend_from_slice(&pool.index(name).to_le_bytes());
                tree.extend(chunk(0x0103, 16, &body)); // RES_XML_END_ELEMENT_TYPE
            }
        }
    }
    let mut ns_end = Vec::new();
    line(&mut ns_end);
    ns_end.extend_from_slice(&ns_prefix.to_le_bytes());
    ns_end.extend_from_slice(&ns_uri.to_le_bytes());
    tree.extend(chunk(0x0101, 16, &ns_end)); // RES_XML_END_NAMESPACE_TYPE

    let mut map = Vec::new();
    for id in &pool.ids {
        map.extend_from_slice(&id.to_le_bytes());
    }

    let mut body = string_pool(&pool.strings);
    body.extend(chunk(0x0180, 8, &map)); // RES_XML_RESOURCE_MAP_TYPE
    body.extend(tree);
    chunk(0x0003, 8, &body) // RES_XML_TYPE
}

/// A string pool chunk, UTF-16.
fn string_pool(list: &[String]) -> Vec<u8> {
    let count = list.len() as u32;
    let mut data = Vec::new();
    let mut offsets = Vec::new();
    for s in list {
        offsets.push(data.len() as u32);
        let units: Vec<u16> = s.encode_utf16().collect();
        data.extend_from_slice(&(units.len() as u16).to_le_bytes());
        for u in units {
            data.extend_from_slice(&u.to_le_bytes());
        }
        data.extend_from_slice(&[0, 0]);
    }
    while data.len() % 4 != 0 {
        data.push(0);
    }
    let mut strings = Vec::new();
    strings.extend_from_slice(&count.to_le_bytes());
    strings.extend_from_slice(&0u32.to_le_bytes()); // styles
    strings.extend_from_slice(&0u32.to_le_bytes()); // flags: UTF-16, unsorted
    strings.extend_from_slice(&(28 + 4 * count).to_le_bytes()); // stringsStart
    strings.extend_from_slice(&0u32.to_le_bytes()); // stylesStart
    for o in offsets {
        strings.extend_from_slice(&o.to_le_bytes());
    }
    strings.extend(data);
    chunk(0x0001, 28, &strings) // RES_STRING_POOL_TYPE
}

/// The binary `AndroidManifest.xml` for a NativeActivity game.
pub fn manifest_xml(m: &Manifest) -> Vec<u8> {
    use Value::*;
    let a = |id, name, value| Attr { id, name, value };
    let version_code = m.version_code;
    let mut application = vec![
        a(ATTR_LABEL, "label", Str(m.label)),
        a(ATTR_HAS_CODE, "hasCode", Bool(false)),
        a(ATTR_IS_GAME, "isGame", Bool(true)),
        a(ATTR_EXTRACT_NATIVE_LIBS, "extractNativeLibs", Bool(false)),
    ];
    if let Some(icon) = m.icon {
        application.push(a(ATTR_ICON, "icon", Reference(icon)));
        application.push(a(ATTR_ROUND_ICON, "roundIcon", Reference(icon)));
    }
    let nodes = [
        Node::Start(
            "manifest",
            vec![
                a(ATTR_VERSION_CODE, "versionCode", Int(version_code)),
                a(ATTR_VERSION_NAME, "versionName", Str(m.version_name)),
                a(0, "package", Str(m.package)),
            ],
        ),
        Node::Start(
            "uses-sdk",
            vec![
                a(ATTR_MIN_SDK, "minSdkVersion", Int(m.min_sdk)),
                a(ATTR_TARGET_SDK, "targetSdkVersion", Int(m.target_sdk)),
            ],
        ),
        Node::End("uses-sdk"),
        // Controllers' and the phone's vibration (`divax-input`'s haptics).
        Node::Start(
            "uses-permission",
            vec![a(ATTR_NAME, "name", Str("android.permission.VIBRATE"))],
        ),
        Node::End("uses-permission"),
        Node::Start(
            "uses-feature",
            vec![
                a(ATTR_GL_ES_VERSION, "glEsVersion", Hex(0x0003_0000)),
                a(ATTR_REQUIRED, "required", Bool(true)),
            ],
        ),
        Node::End("uses-feature"),
        Node::Start("application", application),
        // `adb shell` may profile the game (simpleperf, Android 10 and later); nothing else.
        Node::Start("profileable", vec![a(ATTR_SHELL, "shell", Bool(true))]),
        Node::End("profileable"),
        Node::Start(
            "activity",
            vec![
                a(ATTR_NAME, "name", Str("android.app.NativeActivity")),
                a(ATTR_LABEL, "label", Str(m.label)),
                a(ATTR_THEME, "theme", Reference(if m.icon.is_some() { THEME } else { THEME_FULLSCREEN })),
                a(ATTR_EXPORTED, "exported", Bool(true)),
                a(ATTR_LAUNCH_MODE, "launchMode", Int(LAUNCH_SINGLE_TASK)),
                a(
                    ATTR_SCREEN_ORIENTATION,
                    "screenOrientation",
                    Int(ORIENTATION_SENSOR_LANDSCAPE),
                ),
                a(ATTR_CONFIG_CHANGES, "configChanges", Hex(CONFIG_CHANGES)),
            ],
        ),
        Node::Start(
            "meta-data",
            vec![
                a(ATTR_NAME, "name", Str("android.app.lib_name")),
                a(ATTR_VALUE, "value", Str(m.lib_name)),
            ],
        ),
        Node::End("meta-data"),
        Node::Start("intent-filter", vec![]),
        Node::Start(
            "action",
            vec![a(ATTR_NAME, "name", Str("android.intent.action.MAIN"))],
        ),
        Node::End("action"),
        Node::Start(
            "category",
            vec![a(ATTR_NAME, "name", Str("android.intent.category.LAUNCHER"))],
        ),
        Node::End("category"),
        Node::End("intent-filter"),
        Node::End("activity"),
        Node::End("application"),
        Node::End("manifest"),
    ];
    binary_xml(&nodes)
}

// ---------------------------------------------------------------- resources

/// `@mipmap/ic_launcher`: the launcher icon.
pub const ICON: u32 = 0x7f01_0000;
/// `@mipmap/ic_launcher_foreground`: the adaptive icon's foreground and monochrome layers.
const ICON_FOREGROUND: u32 = 0x7f01_0001;
/// `@color/ic_launcher_background`.
const ICON_BACKGROUND: u32 = 0x7f02_0000;
/// `@style/Theme.DivaX`: the platform's full-screen theme, drawing under the camera's cutout
/// too (`windowLayoutInDisplayCutoutMode="shortEdges"`): without it the system keeps a black
/// strip beside the notch in landscape.
pub const THEME: u32 = 0x7f03_0000;
/// `android:attr/windowLayoutInDisplayCutoutMode` (API 28), and its `shortEdges` value.
const ATTR_CUTOUT_MODE: u32 = 0x0101_0586;
const CUTOUT_SHORT_EDGES: u32 = 1;

/// `ResTable_config` densities (dpi).
const ANY_DENSITY: u16 = 0xfffe;

/// The launcher icon's files and the resource table naming them, for `package`:
/// `legacy` holds `(dpi, png)` of the whole icon (Android 7 and older), `foreground`
/// `(dpi, png)` of the adaptive icon's 108 dp foreground, and `background` its ARGB colour.
/// Returns `(path in the package, bytes)`, `resources.arsc` last.
pub fn icon_resources(
    package: &str,
    legacy: &[(u16, Vec<u8>)],
    foreground: &[(u16, Vec<u8>)],
    background: u32,
) -> Vec<(String, Vec<u8>)> {
    use Value::*;
    let bucket = |dpi: u16| match dpi {
        120 => "ldpi",
        160 => "mdpi",
        240 => "hdpi",
        320 => "xhdpi",
        480 => "xxhdpi",
        _ => "xxxhdpi",
    };
    let mut files = Vec::new();
    let mut values = Vec::new();
    // Per mipmap config: (density, sdk, [ic_launcher, ic_launcher_foreground] value strings).
    let mut configs: Vec<(u16, u16, [Option<u32>; 2])> = Vec::new();
    let mut dpis: Vec<u16> = legacy.iter().chain(foreground).map(|&(d, _)| d).collect();
    dpis.sort_unstable();
    dpis.dedup();
    for dpi in dpis {
        let mut entries = [None, None];
        for (slot, (list, name)) in [(legacy, "ic_launcher"), (foreground, "ic_launcher_foreground")]
            .into_iter()
            .enumerate()
        {
            if let Some((_, png)) = list.iter().find(|(d, _)| *d == dpi) {
                let path = format!("res/mipmap-{}-v4/{name}.png", bucket(dpi));
                entries[slot] = Some(values.len() as u32);
                values.push(path.clone());
                files.push((path, png.clone()));
            }
        }
        configs.push((dpi, 4, entries));
    }
    let a = |id, name, value| Attr { id, name, value };
    let adaptive = binary_xml(&[
        Node::Start("adaptive-icon", vec![]),
        Node::Start("background", vec![a(ATTR_DRAWABLE, "drawable", Reference(ICON_BACKGROUND))]),
        Node::End("background"),
        Node::Start("foreground", vec![a(ATTR_DRAWABLE, "drawable", Reference(ICON_FOREGROUND))]),
        Node::End("foreground"),
        // Android 13's themed icons draw this layer in the wallpaper's colours.
        Node::Start("monochrome", vec![a(ATTR_DRAWABLE, "drawable", Reference(ICON_FOREGROUND))]),
        Node::End("monochrome"),
        Node::End("adaptive-icon"),
    ]);
    let path = "res/mipmap-anydpi-v26/ic_launcher.xml".to_string();
    configs.push((ANY_DENSITY, 26, [Some(values.len() as u32), None]));
    values.push(path.clone());
    files.push((path, adaptive));

    // Entries: a string value (a file), or a colour.
    let entry = |key: u32, kind: u8, data: u32| {
        let mut e = Vec::with_capacity(16);
        e.extend_from_slice(&8u16.to_le_bytes()); // ResTable_entry size
        e.extend_from_slice(&0u16.to_le_bytes()); // flags
        e.extend_from_slice(&key.to_le_bytes());
        e.extend_from_slice(&8u16.to_le_bytes()); // Res_value size
        e.push(0);
        e.push(kind);
        e.extend_from_slice(&data.to_le_bytes());
        e
    };
    let type_chunk = |id: u8, density: u16, sdk: u16, entries: &[Option<Vec<u8>>]| {
        const CONFIG: usize = 64;
        let mut config = vec![0u8; CONFIG];
        config[0..4].copy_from_slice(&(CONFIG as u32).to_le_bytes());
        config[14..16].copy_from_slice(&density.to_le_bytes());
        config[24..26].copy_from_slice(&sdk.to_le_bytes());
        let header = 20 + CONFIG;
        let start = header + 4 * entries.len();
        let mut offsets = Vec::new();
        let mut data = Vec::new();
        for e in entries {
            match e {
                Some(e) => {
                    offsets.extend_from_slice(&(data.len() as u32).to_le_bytes());
                    data.extend_from_slice(e);
                }
                None => offsets.extend_from_slice(&u32::MAX.to_le_bytes()),
            }
        }
        let mut body = vec![id, 0, 0, 0];
        body.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        body.extend_from_slice(&(start as u32).to_le_bytes());
        body.extend(config);
        body.extend(offsets);
        body.extend(data);
        chunk(0x0201, header as u16, &body) // RES_TABLE_TYPE_TYPE
    };
    let spec = |id: u8, flags: &[u32]| {
        let mut body = vec![id, 0, 0, 0];
        body.extend_from_slice(&(flags.len() as u32).to_le_bytes());
        for f in flags {
            body.extend_from_slice(&f.to_le_bytes());
        }
        chunk(0x0202, 16, &body) // RES_TABLE_TYPE_SPEC_TYPE
    };
    const CONFIG_DENSITY: u32 = 0x0100;
    const CONFIG_VERSION: u32 = 0x0400;
    const STRING: u8 = 0x03;
    const COLOR_ARGB8: u8 = 0x1c;

    let mut types = spec(1, &[CONFIG_DENSITY | CONFIG_VERSION, CONFIG_DENSITY]);
    for (density, sdk, values) in &configs {
        let entries = [values[0].map(|v| entry(0, STRING, v)), values[1].map(|v| entry(1, STRING, v))];
        types.extend(type_chunk(1, *density, *sdk, &entries));
    }
    types.extend(spec(2, &[0]));
    types.extend(type_chunk(2, 0, 0, &[Some(entry(2, COLOR_ARGB8, background))]));
    // The theme: a complex entry (ResTable_map_entry) with its parent and one item.
    let mut theme = Vec::new();
    theme.extend_from_slice(&16u16.to_le_bytes()); // size
    theme.extend_from_slice(&1u16.to_le_bytes()); // FLAG_COMPLEX
    theme.extend_from_slice(&3u32.to_le_bytes()); // key: Theme.DivaX
    theme.extend_from_slice(&THEME_FULLSCREEN.to_le_bytes()); // parent
    theme.extend_from_slice(&1u32.to_le_bytes()); // items
    theme.extend_from_slice(&ATTR_CUTOUT_MODE.to_le_bytes());
    theme.extend_from_slice(&8u16.to_le_bytes());
    theme.push(0);
    theme.push(0x10); // TYPE_INT_DEC
    theme.extend_from_slice(&CUTOUT_SHORT_EDGES.to_le_bytes());
    types.extend(spec(3, &[0]));
    types.extend(type_chunk(3, 0, 0, &[Some(theme)]));

    let type_names = string_pool(&["mipmap".into(), "color".into(), "style".into()]);
    let key_names = string_pool(&[
        "ic_launcher".into(),
        "ic_launcher_foreground".into(),
        "ic_launcher_background".into(),
        "Theme.DivaX".into(),
    ]);
    const PACKAGE_HEADER: usize = 288;
    let mut package_body = Vec::new();
    package_body.extend_from_slice(&0x7fu32.to_le_bytes());
    let mut name = [0u16; 128];
    for (slot, unit) in name.iter_mut().zip(package.encode_utf16().take(127)) {
        *slot = unit;
    }
    for unit in name {
        package_body.extend_from_slice(&unit.to_le_bytes());
    }
    package_body.extend_from_slice(&(PACKAGE_HEADER as u32).to_le_bytes()); // typeStrings
    package_body.extend_from_slice(&3u32.to_le_bytes()); // lastPublicType
    package_body.extend_from_slice(&((PACKAGE_HEADER + type_names.len()) as u32).to_le_bytes());
    package_body.extend_from_slice(&4u32.to_le_bytes()); // lastPublicKey
    package_body.extend_from_slice(&0u32.to_le_bytes()); // typeIdOffset
    package_body.extend(type_names);
    package_body.extend(key_names);
    package_body.extend(types);
    let package_chunk = chunk(0x0200, PACKAGE_HEADER as u16, &package_body); // RES_TABLE_PACKAGE_TYPE

    let mut table_body = 1u32.to_le_bytes().to_vec(); // packageCount
    table_body.extend(string_pool(&values));
    table_body.extend(package_chunk);
    files.push(("resources.arsc".into(), chunk(0x0002, 12, &table_body))); // RES_TABLE_TYPE
    files
}

// ---------------------------------------------------------------- zip

fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        *slot = c;
    }
    table
}

fn crc32(table: &[u32; 256], mut crc: u32, bytes: &[u8]) -> u32 {
    crc = !crc;
    for &b in bytes {
        crc = table[((crc ^ b as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

/// An entry's contents: bytes in memory or a file to copy.
pub enum Source<'a> {
    Bytes(&'a [u8]),
    File(&'a Path),
}

impl Source<'_> {
    fn reader(&self) -> io::Result<(Box<dyn Read + '_>, u64)> {
        Ok(match self {
            Source::Bytes(b) => (Box::new(*b), b.len() as u64),
            Source::File(p) => {
                let f = File::open(p)?;
                let len = f.metadata()?.len();
                (Box::new(BufReader::with_capacity(1 << 20, f)), len)
            }
        })
    }
}

/// One stored (uncompressed) entry, its data starting on an `align`-byte boundary.
pub struct Entry<'a> {
    pub name: &'a str,
    pub source: Source<'a>,
    pub align: u64,
}

const CHUNK: usize = 1 << 20;

/// Writes the package to `out`, signed with `key`.
pub fn write(out: &Path, entries: &[Entry], key: &SigningKey) -> io::Result<()> {
    let table = crc_table();
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(out)?;
    let mut file = io::BufWriter::with_capacity(1 << 20, file);
    let mut offset = 0u64;
    let mut central = Vec::new();
    for e in entries {
        // First pass: the CRC, which the local header needs before the data.
        let (mut r, len) = e.source.reader()?;
        if len > u32::MAX as u64 {
            return Err(io::Error::other(format!("{} is over 4 GiB", e.name)));
        }
        let mut crc = 0;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            crc = crc32(&table, crc, &buf[..n]);
        }
        let header_end = offset + 30 + e.name.len() as u64;
        let pad = (e.align.max(1) - header_end % e.align.max(1)) % e.align.max(1);
        let head = |sig: u32, v: &mut Vec<u8>| {
            v.extend_from_slice(&sig.to_le_bytes());
            v.extend_from_slice(&10u16.to_le_bytes()); // version needed
            v.extend_from_slice(&0u16.to_le_bytes()); // flags
            v.extend_from_slice(&0u16.to_le_bytes()); // stored
            v.extend_from_slice(&0u16.to_le_bytes()); // time
            v.extend_from_slice(&0x21u16.to_le_bytes()); // date: 1980-01-01
            v.extend_from_slice(&crc.to_le_bytes());
            v.extend_from_slice(&(len as u32).to_le_bytes());
            v.extend_from_slice(&(len as u32).to_le_bytes());
            v.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
        };
        let mut local = Vec::new();
        head(0x0403_4b50, &mut local);
        local.extend_from_slice(&(pad as u16).to_le_bytes()); // extra: alignment padding
        local.extend_from_slice(e.name.as_bytes());
        local.resize(local.len() + pad as usize, 0);
        file.write_all(&local)?;
        let (mut r, _) = e.source.reader()?;
        let copied = io::copy(&mut r, &mut file)?;
        if copied != len {
            return Err(io::Error::other(format!("{} changed while packing", e.name)));
        }

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&10u16.to_le_bytes()); // version made by
        let mut rest = Vec::new();
        head(0, &mut rest);
        central.extend_from_slice(&rest[4..]);
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
        central.extend_from_slice(&0u32.to_le_bytes()); // external attributes
        central.extend_from_slice(&(offset as u32).to_le_bytes());
        central.extend_from_slice(e.name.as_bytes());
        offset += local.len() as u64 + len;
    }
    if offset > u32::MAX as u64 {
        return Err(io::Error::other("the package is over 4 GiB"));
    }
    let eocd = |cd_offset: u64| {
        let mut v = Vec::new();
        v.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        v.extend_from_slice(&[0; 4]); // disk numbers
        v.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        v.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        v.extend_from_slice(&(central.len() as u32).to_le_bytes());
        v.extend_from_slice(&(cd_offset as u32).to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes()); // comment
        v
    };
    file.flush()?;
    let mut file = file.into_inner().map_err(|e| e.into_error())?;

    // The v2 digest covers the entries, the central directory and the end record as it reads
    // without the signing block.
    file.seek(SeekFrom::Start(0))?;
    let mut digest = ChunkDigest::default();
    {
        let mut r = BufReader::with_capacity(CHUNK, (&mut file).take(offset));
        let mut buf = vec![0u8; CHUNK];
        loop {
            let mut n = 0;
            while n < CHUNK {
                let got = r.read(&mut buf[n..])?;
                if got == 0 {
                    break;
                }
                n += got;
            }
            if n == 0 {
                break;
            }
            digest.add(&buf[..n]);
        }
    }
    digest.section(&central);
    digest.section(&eocd(offset));
    let block = signing_block(&digest.finish(), key)?;

    file.seek(SeekFrom::Start(offset))?;
    file.write_all(&block)?;
    file.write_all(&central)?;
    file.write_all(&eocd(offset + block.len() as u64))?;
    file.set_len(offset + (block.len() + central.len()) as u64 + 22)?;
    file.sync_all()
}

/// The v2 scheme's chunked SHA-256: each 1 MiB chunk of each section hashed on its own.
#[derive(Default)]
struct ChunkDigest {
    chunks: Vec<[u8; 32]>,
}

impl ChunkDigest {
    fn add(&mut self, chunk: &[u8]) {
        let mut h = Sha256::new();
        h.update([0xa5]);
        h.update((chunk.len() as u32).to_le_bytes());
        h.update(chunk);
        self.chunks.push(h.finalize().into());
    }

    fn section(&mut self, bytes: &[u8]) {
        for c in bytes.chunks(CHUNK) {
            self.add(c);
        }
    }

    fn finish(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update([0x5a]);
        h.update((self.chunks.len() as u32).to_le_bytes());
        for c in &self.chunks {
            h.update(c);
        }
        h.finalize().into()
    }
}

// ---------------------------------------------------------------- v2 signature

const SIG_ECDSA_SHA256: u32 = 0x0201;
const V2_BLOCK_ID: u32 = 0x7109_871a;

fn prefixed(bytes: &[u8]) -> Vec<u8> {
    let mut v = (bytes.len() as u32).to_le_bytes().to_vec();
    v.extend_from_slice(bytes);
    v
}

fn signing_block(digest: &[u8; 32], key: &SigningKey) -> io::Result<Vec<u8>> {
    let public = key
        .verifying_key()
        .to_public_key_der()
        .map_err(io::Error::other)?;
    let cert = certificate(key, public.as_bytes());

    let mut algo_digest = SIG_ECDSA_SHA256.to_le_bytes().to_vec();
    algo_digest.extend(prefixed(digest));
    let mut signed = Vec::new();
    signed.extend(prefixed(&prefixed(&algo_digest))); // digests
    signed.extend(prefixed(&prefixed(&cert))); // certificates
    signed.extend(prefixed(&[])); // additional attributes

    let signature: Signature = key.sign(&signed);
    let mut algo_sig = SIG_ECDSA_SHA256.to_le_bytes().to_vec();
    algo_sig.extend(prefixed(signature.to_der().as_bytes()));

    let mut signer = Vec::new();
    signer.extend(prefixed(&signed));
    signer.extend(prefixed(&prefixed(&algo_sig))); // signatures
    signer.extend(prefixed(public.as_bytes()));
    let value = prefixed(&prefixed(&signer)); // signers

    // size, (id, value) pairs, size, magic. Both sizes count everything but the first.
    let pair_len = 4 + value.len() as u64;
    let size = 8 + pair_len + 8 + 16;
    let mut block = size.to_le_bytes().to_vec();
    block.extend_from_slice(&pair_len.to_le_bytes());
    block.extend_from_slice(&V2_BLOCK_ID.to_le_bytes());
    block.extend(value);
    block.extend_from_slice(&size.to_le_bytes());
    block.extend_from_slice(b"APK Sig Block 42");
    Ok(block)
}

// DER, just what a self-signed certificate needs.
fn der(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut v = vec![tag];
    let n = body.len();
    if n < 0x80 {
        v.push(n as u8);
    } else {
        let bytes = (n as u32).to_be_bytes();
        let skip = bytes.iter().take_while(|&&b| b == 0).count();
        v.push(0x80 | (4 - skip) as u8);
        v.extend_from_slice(&bytes[skip..]);
    }
    v.extend_from_slice(body);
    v
}

fn seq(parts: &[&[u8]]) -> Vec<u8> {
    der(0x30, &parts.concat())
}

/// A self-signed X.509 v3 certificate for `key`. Android only takes the public key and the
/// certificate's bytes (as the app's identity) from it.
fn certificate(key: &SigningKey, public_der: &[u8]) -> Vec<u8> {
    // ecdsa-with-SHA256, 1.2.840.10045.4.3.2.
    let algorithm = seq(&[&der(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])]);
    // CN=DivaX Native.
    let name = seq(&[&der(
        0x31,
        &seq(&[&der(0x06, &[0x55, 0x04, 0x03]), &der(0x0c, b"DivaX Native")]),
    )]);
    let validity = seq(&[&der(0x17, b"260101000000Z"), &der(0x17, b"491231235959Z")]);
    let tbs = seq(&[
        &der(0xa0, &der(0x02, &[2])), // v3
        &der(0x02, &[1]),             // serial
        &algorithm,
        &name,
        &validity,
        &name,
        public_der,
    ]);
    let signature: Signature = key.sign(&tbs);
    let mut bits = vec![0u8]; // no unused bits
    bits.extend_from_slice(signature.to_der().as_bytes());
    seq(&[&tbs, &algorithm, &der(0x03, &bits)])
}

/// The key every package from this machine is signed with, made on first use. Android only
/// installs an update over an app signed with the same key.
pub fn signing_key(path: &Path) -> Result<SigningKey, String> {
    if let Ok(bytes) = std::fs::read(path) {
        return SigningKey::from_pkcs8_der(&bytes)
            .map_err(|e| format!("{} is not a signing key: {e}", path.display()));
    }
    let key = SigningKey::random(&mut rand_core::OsRng);
    let der = key.to_pkcs8_der().map_err(|e| e.to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(path, der.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_the_check_value() {
        assert_eq!(crc32(&crc_table(), 0, b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn manifest_is_one_xml_chunk() {
        let xml = manifest_xml(&Manifest {
            package: "divax.game.test",
            label: "Test",
            icon: Some(ICON),
            version_code: 1,
            version_name: "1",
            min_sdk: 28,
            target_sdk: 37,
            lib_name: "divax",
        });
        assert_eq!(&xml[..4], &[3, 0, 8, 0]);
        assert_eq!(u32::from_le_bytes(xml[4..8].try_into().unwrap()) as usize, xml.len());
    }

    #[test]
    fn package_has_aligned_entries_and_a_signing_block() {
        let dir = std::env::temp_dir().join(format!("divax-apk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = signing_key(&dir.join("key.der")).unwrap();
        let lib = vec![7u8; 3 * CHUNK + 5];
        let out = dir.join("t.apk");
        write(
            &out,
            &[
                Entry {
                    name: "AndroidManifest.xml",
                    source: Source::Bytes(b"x"),
                    align: 4,
                },
                Entry {
                    name: "lib/arm64-v8a/libdivax.so",
                    source: Source::Bytes(&lib),
                    align: 16384,
                },
            ],
            &key,
        )
        .unwrap();
        let apk = std::fs::read(&out).unwrap();
        let at = apk.windows(lib.len().min(64)).position(|w| w == &lib[..64]).unwrap();
        assert_eq!(at % 16384, 0);
        let magic = apk.windows(16).position(|w| w == b"APK Sig Block 42").unwrap();
        let eocd = apk.len() - 22;
        let cd = u32::from_le_bytes(apk[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
        assert_eq!(cd, magic + 16);
        // Same key next time.
        let again = signing_key(&dir.join("key.der")).unwrap();
        assert_eq!(again.verifying_key(), key.verifying_key());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
