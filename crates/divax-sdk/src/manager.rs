//! Mod discovery, priority ordering, dynamic Rust `cdylib` loading, and unified runtime host.

use crate::audio::{AudioFormat, AudioPlayer};
use crate::custom_songs::CustomSongsScene;
use crate::gameplay::{GameplayEvent, GameplaySnapshot};
use crate::manifest::{ModEntryInfo, ModManifest};
use crate::plugin::{
    DivaXMod, ModContext, ABI_VERSION_SYMBOL, CREATE_MOD_SYMBOL, DIVAX_SDK_ABI_VERSION,
};
use crate::scene::{SceneInput, SceneManager};
use crate::song::{load_song_dir, LoadedSong};
use crate::vfs::{VfsOverlay, VfsOverride};
use divax_engine::Overlay;
use libloading::Library;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct LoadedPlugin {
    plugin: Box<dyn DivaXMod>,
    _library: Library,
}

/// Discovers, filters, orders, and runs all mods, custom songs, VFS patches, and scenes.
pub struct ModManager {
    pub mods_dir: PathBuf,
    entries: Vec<ModEntryInfo>,
    songs: Vec<LoadedSong>,
    vfs: VfsOverlay,
    audio: AudioPlayer,
    scenes: SceneManager,
    plugins: Vec<LoadedPlugin>,
    gameplay: GameplaySnapshot,
}

impl ModManager {
    pub fn discover_entries(
        mods_dir: &Path,
        disabled: &[String],
        order: &[String],
    ) -> Vec<ModEntryInfo> {
        let disabled_set: HashSet<&str> = disabled.iter().map(String::as_str).collect();
        let Ok(read_dir) = std::fs::read_dir(mods_dir) else {
            return Vec::new();
        };

        let mut raw_entries: Vec<ModEntryInfo> = Vec::new();
        for dir_entry in read_dir.flatten() {
            let path = dir_entry.path();
            if !path.is_dir() {
                continue;
            }
            let Ok(manifest) = ModManifest::from_dir(&path) else {
                continue;
            };
            let songs = collect_songs_in_mod(&path, &manifest);
            let formats: Vec<AudioFormat> = {
                let mut seen = HashSet::new();
                songs
                    .iter()
                    .filter(|s| seen.insert(s.audio_format))
                    .map(|s| s.audio_format)
                    .collect()
            };
            let enabled = !disabled_set.contains(manifest.id.as_str());
            let has_library = manifest
                .library
                .as_ref()
                .is_some_and(|rel| path.join(rel).is_file());
            let has_vfs = manifest
                .vfs_root
                .as_ref()
                .is_some_and(|rel| path.join(rel).is_dir());

            raw_entries.push(ModEntryInfo {
                id: manifest.id,
                name: manifest.name,
                version: manifest.version,
                author: manifest.author,
                description: manifest.description,
                kind: manifest.kind,
                dir: path,
                enabled,
                priority: usize::MAX,
                audio_formats: formats,
                song_count: songs.len(),
                has_library,
                has_vfs,
            });
        }

        let rank: HashMap<&str, usize> = order
            .iter()
            .enumerate()
            .map(|(idx, id)| (id.as_str(), idx))
            .collect();
        raw_entries.sort_by(|a, b| {
            let ra = rank.get(a.id.as_str()).copied().unwrap_or(usize::MAX);
            let rb = rank.get(b.id.as_str()).copied().unwrap_or(usize::MAX);
            ra.cmp(&rb).then_with(|| a.name.cmp(&b.name))
        });
        for (idx, item) in raw_entries.iter_mut().enumerate() {
            item.priority = idx;
        }
        raw_entries
    }

    pub fn load(mods_dir: &Path, disabled: &[String], order: &[String]) -> Self {
        let entries = Self::discover_entries(mods_dir, disabled, order);
        let mut songs = Vec::new();
        let mut vfs = VfsOverlay::new();
        vfs.enable_cross_save_menu_patch(true);
        let audio = AudioPlayer::new();
        let mut scenes = SceneManager::new();
        let mut plugins = Vec::new();

        for entry in &entries {
            if !entry.enabled {
                continue;
            }
            if let Ok(manifest) = ModManifest::from_dir(&entry.dir) {
                if let Some(vfs_rel) = &manifest.vfs_root {
                    vfs.push_root(entry.dir.join(vfs_rel));
                }
                songs.extend(collect_songs_in_mod(&entry.dir, &manifest));

                if let Some(lib_rel) = &manifest.library {
                    let lib_path = entry.dir.join(lib_rel);
                    if lib_path.is_file() {
                        match unsafe { load_cdylib_mod(&lib_path) } {
                            Ok(loaded) => plugins.push(loaded),
                            Err(err) => {
                                eprintln!(
                                    "[mods] failed to load plugin {} ({}): {err}",
                                    manifest.id,
                                    lib_path.display()
                                );
                            }
                        }
                    }
                }
            }
        }

        let gameplay = GameplaySnapshot::default();
        for idx in 0..plugins.len() {
            let mut ctx = ModContext {
                vfs: &mut vfs,
                audio: &audio,
                songs: &songs,
                scenes: &mut scenes,
                gameplay: &gameplay,
            };
            plugins[idx].plugin.on_init(&mut ctx);
        }

        Self {
            mods_dir: mods_dir.to_path_buf(),
            entries,
            songs,
            vfs,
            audio,
            scenes,
            plugins,
            gameplay,
        }
    }

    pub fn entries(&self) -> &[ModEntryInfo] {
        &self.entries
    }

    pub fn songs(&self) -> &[LoadedSong] {
        &self.songs
    }

    pub fn audio(&self) -> &AudioPlayer {
        &self.audio
    }

    pub fn vfs(&self) -> &VfsOverlay {
        &self.vfs
    }

    pub fn vfs_mut(&mut self) -> &mut VfsOverlay {
        &mut self.vfs
    }

    pub fn has_active_scene(&self) -> bool {
        !self.scenes.is_empty()
    }

    pub fn open_custom_songs(&mut self) {
        if self.scenes.active_id() == Some("custom-songs")
            || self.scenes.active_id() == Some("custom-gameplay")
        {
            return;
        }
        self.scenes
            .push(Box::new(CustomSongsScene::new(self.songs.clone())), &self.audio);
        self.emit_event(&GameplayEvent::SceneEntered("custom-songs".into()));
    }

    pub fn toggle_custom_songs(&mut self) {
        if self.scenes.is_empty() {
            self.open_custom_songs();
        } else {
            self.scenes.clear(&self.audio);
        }
    }

    pub fn tick(&mut self, input: &SceneInput) {
        let mut consumed = false;
        for idx in 0..self.plugins.len() {
            let mut ctx = ModContext {
                vfs: &mut self.vfs,
                audio: &self.audio,
                songs: &self.songs,
                scenes: &mut self.scenes,
                gameplay: &self.gameplay,
            };
            if plugins_call_input(&mut self.plugins[idx], input, &mut ctx) {
                consumed = true;
                break;
            }
        }

        if !consumed {
            self.scenes.update(input, &self.audio);
        }

        for idx in 0..self.plugins.len() {
            let mut ctx = ModContext {
                vfs: &mut self.vfs,
                audio: &self.audio,
                songs: &self.songs,
                scenes: &mut self.scenes,
                gameplay: &self.gameplay,
            };
            self.plugins[idx].plugin.on_frame(input.dt_secs, &mut ctx);
        }
    }

    pub fn resolve_vfs_open(&mut self, guest_path: &str) -> Option<VfsOverride> {
        for p in &mut self.plugins {
            if let Some(bytes) = p.plugin.on_vfs_open(guest_path) {
                return Some(VfsOverride::Bytes(bytes));
            }
        }
        self.vfs.resolve(guest_path)
    }

    pub fn patch_vfs_bytes(&self, guest_path: &str, data: &mut Vec<u8>) -> usize {
        self.vfs.patch_bytes(guest_path, data)
    }

    pub fn mix_audio_i16(&mut self, out: &mut [i16], channels: usize) {
        self.audio.mix_i16(out, channels);
        if !self.plugins.is_empty() && channels > 0 && !out.is_empty() {
            let frames = out.len() / channels;
            let mut buf = vec![[0.0f32; 2]; frames];
            for p in &mut self.plugins {
                p.plugin.on_audio_mix(&mut buf);
            }
            for (i, [l, r]) in buf.into_iter().enumerate() {
                if l == 0.0 && r == 0.0 {
                    continue;
                }
                let base = i * channels;
                let li = (l * 32767.0).round() as i32;
                let ri = (r * 32767.0).round() as i32;
                if channels >= 2 {
                    out[base] = (i32::from(out[base]) + li).clamp(-32768, 32767) as i16;
                    out[base + 1] = (i32::from(out[base + 1]) + ri).clamp(-32768, 32767) as i16;
                } else {
                    out[base] =
                        (i32::from(out[base]) + (li + ri) / 2).clamp(-32768, 32767) as i16;
                }
            }
        }
    }

    pub fn overlay(&mut self, width: u32, height: u32) -> Option<Arc<Overlay>> {
        self.scenes.overlay(width, height)
    }

    pub fn emit_event(&mut self, event: &GameplayEvent) {
        for idx in 0..self.plugins.len() {
            let mut ctx = ModContext {
                vfs: &mut self.vfs,
                audio: &self.audio,
                songs: &self.songs,
                scenes: &mut self.scenes,
                gameplay: &self.gameplay,
            };
            self.plugins[idx].plugin.on_gameplay_event(event, &mut ctx);
        }
    }
}

impl Drop for ModManager {
    fn drop(&mut self) {
        for p in &mut self.plugins {
            p.plugin.on_shutdown();
        }
    }
}

fn plugins_call_input(
    loaded: &mut LoadedPlugin,
    input: &SceneInput,
    ctx: &mut ModContext<'_>,
) -> bool {
    loaded.plugin.on_input(input, ctx)
}

fn collect_songs_in_mod(mod_dir: &Path, manifest: &ModManifest) -> Vec<LoadedSong> {
    let mut out = Vec::new();
    let root = match &manifest.songs_dir {
        Some(rel) if rel != "." => mod_dir.join(rel),
        _ => mod_dir.to_path_buf(),
    };
    if root.join("song.toml").is_file() {
        if let Ok(song) = load_song_dir(&root, &manifest.id) {
            out.push(song);
        }
        return out;
    }
    if let Ok(entries) = std::fs::read_dir(&root) {
        for item in entries.flatten() {
            let p = item.path();
            if p.is_dir() && p.join("song.toml").is_file() {
                if let Ok(song) = load_song_dir(&p, &manifest.id) {
                    out.push(song);
                }
            }
        }
    }
    out
}

unsafe fn load_cdylib_mod(path: &Path) -> crate::Result<LoadedPlugin> {
    let library = unsafe { Library::new(path) }
        .map_err(|e| crate::SdkError::Plugin(format!("cannot open {}: {e}", path.display())))?;
    let abi_fn: libloading::Symbol<'_, unsafe extern "C" fn() -> u32> =
        unsafe { library.get(ABI_VERSION_SYMBOL) }
            .map_err(|e| crate::SdkError::Plugin(format!("missing ABI symbol: {e}")))?;
    let abi = unsafe { abi_fn() };
    if abi != DIVAX_SDK_ABI_VERSION {
        return Err(crate::SdkError::Plugin(format!(
            "ABI mismatch: mod built for v{abi}, host expects v{DIVAX_SDK_ABI_VERSION}"
        )));
    }
    let create_fn: libloading::Symbol<'_, unsafe extern "C" fn() -> *mut dyn DivaXMod> =
        unsafe { library.get(CREATE_MOD_SYMBOL) }
            .map_err(|e| crate::SdkError::Plugin(format!("missing constructor symbol: {e}")))?;
    let raw = unsafe { create_fn() };
    if raw.is_null() {
        return Err(crate::SdkError::Plugin("mod constructor returned null".into()));
    }
    let plugin = unsafe { Box::from_raw(raw) };
    Ok(LoadedPlugin {
        plugin,
        _library: library,
    })
}
