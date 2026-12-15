//! Runtime host connecting `divax-sdk` (mods, WAV/FLAC/Opus songs, VFS overlays & patches,
//! custom 2D scenes) with `divax-boot`, `divax-native`, and `divax-cli::window`.

use divax_core::config::ModsSettings;
use divax_core::paths::Paths;
use divax_sdk::{ModManager, SceneInput, VfsOverride};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

struct HostState {
    manager: ModManager,
    pending: SceneInput,
    last_tick: Instant,
}

static HOST: OnceLock<Mutex<HostState>> = OnceLock::new();

/// Initialize the runtime mod host, load enabled mods/songs/plugins, and register boot/native hooks.
pub fn init(paths: &Paths, settings: &ModsSettings) {
    let _ = std::fs::create_dir_all(&paths.mods);
    let _ = HOST.get_or_init(|| {
        let manager = ModManager::load(&paths.mods, &settings.disabled, &settings.order);
        if !manager.entries().is_empty() {
            eprintln!(
                "[mods] loaded {} mod(s), {} custom song(s) from {}",
                manager.entries().iter().filter(|m| m.enabled).count(),
                manager.songs().len(),
                paths.mods.display()
            );
        }
        Mutex::new(HostState {
            manager,
            pending: SceneInput::default(),
            last_tick: Instant::now(),
        })
    });
    let has_mods = HOST.get().is_some_and(|host| {
        let guard = host.lock().unwrap_or_else(|e| e.into_inner());
        !guard.manager.entries().is_empty() || !guard.manager.songs().is_empty()
    });

    divax_boot::set_vfs_hooks(resolve_vfs, patch_vfs);
    // Only touch the audio mixer hook when a mod can actually contribute audio. With no mods
    // the real-time sound thread does pure native mixing, without taking the host lock.
    if has_mods {
        divax_native::set_mod_audio_hook(mix_audio);
    }
    divax_native::set_cross_save_hook(open_custom_songs);
    crate::window::set_overlay_hook(render_overlay);
}

fn resolve_vfs(guest_path: &str) -> Option<divax_boot::VfsOverride> {
    let host = HOST.get()?;
    let mut guard = host.lock().unwrap_or_else(|e| e.into_inner());
    match guard.manager.resolve_vfs_open(guest_path)? {
        VfsOverride::Disk(path) => Some(divax_boot::VfsOverride::Disk(path)),
        VfsOverride::Bytes(bytes) => Some(divax_boot::VfsOverride::Bytes(bytes)),
    }
}

fn patch_vfs(guest_path: &str, data: &mut Vec<u8>) -> usize {
    let Some(host) = HOST.get() else {
        return 0;
    };
    let guard = host.lock().unwrap_or_else(|e| e.into_inner());
    guard.manager.patch_vfs_bytes(guest_path, data)
}

fn mix_audio(pcm: &mut [i16], channels: usize) {
    let Some(host) = HOST.get() else {
        return;
    };
    // Never block the real-time sound thread behind overlay/VFS work: if the host lock is busy,
    // skip this tiny slice of mod audio instead of stalling the game's sound.
    let Ok(mut guard) = host.try_lock() else {
        return;
    };
    guard.manager.mix_audio_i16(pcm, channels);
}

/// Invoked when the guest opens the Cross-Save menu flow (`DIALOG_NET_CHECK` / `sceNpTus*`).
pub fn open_custom_songs() -> bool {
    let Some(host) = HOST.get() else {
        return false;
    };
    let mut guard = host.lock().unwrap_or_else(|e| e.into_inner());
    guard.manager.open_custom_songs();
    true
}

/// Toggle Custom Songs overlay menu directly (bound to `F6`).
pub fn toggle_custom_songs() {
    let Some(host) = HOST.get() else {
        return;
    };
    let mut guard = host.lock().unwrap_or_else(|e| e.into_inner());
    guard.manager.toggle_custom_songs();
}

/// Returns `true` when an SDK scene (such as Custom Songs) is open over the game.
pub fn has_active_scene() -> bool {
    let Some(host) = HOST.get() else {
        return false;
    };
    let guard = host.lock().unwrap_or_else(|e| e.into_inner());
    guard.manager.has_active_scene()
}

/// Route keyboard events to the active custom scene.
pub fn handle_key(code_name: &str, down: bool) {
    if !down {
        return;
    }
    let Some(host) = HOST.get() else {
        return;
    };
    let mut guard = host.lock().unwrap_or_else(|e| e.into_inner());
    match code_name {
        "ArrowUp" => guard.pending.up = true,
        "ArrowDown" => guard.pending.down = true,
        "ArrowLeft" => guard.pending.left = true,
        "ArrowRight" => guard.pending.right = true,
        "Enter" | "NumpadEnter" => guard.pending.confirm = true,
        "Escape" | "Backspace" => guard.pending.cancel = true,
        "KeyS" | "KeyI" => guard.pending.triangle = true,
        "KeyX" | "KeyL" => guard.pending.circle = true,
        "KeyZ" | "KeyK" => guard.pending.cross = true,
        "KeyA" | "KeyJ" => guard.pending.square = true,
        "Space" | "KeyU" | "KeyO" => guard.pending.star = true,
        _ => {}
    }
}

/// Advance the active SDK scene/plugins for one frame and produce the overlay frame.
pub fn render_overlay() -> Option<Arc<divax_gpu::Overlay>> {
    let host = HOST.get()?;
    let mut guard = host.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let dt = now
        .saturating_duration_since(guard.last_tick)
        .as_secs_f32()
        .clamp(0.0, 0.1);
    guard.last_tick = now;
    let mut input = std::mem::take(&mut guard.pending);
    input.dt_secs = dt;
    guard.manager.tick(&input);
    guard.manager.overlay(960, 544)
}
