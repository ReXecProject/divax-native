//! Xbox One UWP (`xbone`) runtime host: runs the recompiled game inside a UWP `CoreApplication`
//! / `CoreWindow` with pure Direct3D 12 (no D3D11), WASAPI (`ActivateAudioInterfaceAsync`),
//! WinRT `Windows.Gaming.Input.Gamepad`, and 1080p @ 60 FPS TV output.

use divax_cli::window::{self, Target, WindowOptions};
use divax_core::GameId;
use divax_xbone::core_app::{self, CoreWindowSurface, WindowEvent};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Read optional `KEY=value` overrides from `LocalFolder\env.txt` (`#` comments ignored).
fn read_env(file: &Path) {
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if let Some((k, v)) = line.split_once('=') {
            // SAFETY: called at process startup before worker threads spawn.
            unsafe { std::env::set_var(k.trim(), v.trim()) };
            divax_xbone::log::line(&format!("[xbone] env {}={}", k.trim(), v.trim()));
        }
    }
}

/// Set `key=value` only if `key` is not already set (so `env.txt` overrides defaults).
fn set_default_env(key: &str, value: &str) {
    if std::env::var_os(key).is_none() {
        // SAFETY: called at startup before worker threads spawn.
        unsafe { std::env::set_var(key, value) };
    }
}

/// Locate the game folder (`exec/eboot.elf`), checking writable `LocalFolder\Game\<TITLE_ID>`
/// first (for lightweight `--no-data` MSIX dev builds) and then read-only
/// `InstalledLocation\Game\<TITLE_ID>` (for self-contained MSIX builds).
fn locate_game(local: &Path, installed: Option<&Path>, game: GameId) -> Option<PathBuf> {
    let title_id = game.spec().title_id;
    let mut candidates = vec![local.join("Game").join(title_id)];
    if let Some(inst) = installed {
        candidates.push(inst.join("Game").join(title_id));
    }
    if let Some(found) = candidates.into_iter().find(|p| p.join("exec/eboot.elf").is_file()) {
        return Some(found);
    }
    // Fallback: scan any `Game/<id>` folder containing `exec/eboot.elf`.
    for root in std::iter::once(local).chain(installed) {
        if let Ok(entries) = std::fs::read_dir(root.join("Game")) {
            let mut found: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.join("exec/eboot.elf").is_file())
                .collect();
            found.sort();
            if let Some(first) = found.into_iter().next() {
                return Some(first);
            }
        }
    }
    None
}

/// Copy precompiled DXBC shaders / `.gxp` programs / `variants.jsonl` from the read-only MSIX
/// package into writable `LocalFolder\Game\<TITLE_ID>\shaders` once, skipping existing files.
fn seed_shader_cache(from: &Path, to: &Path) {
    if !from.is_dir() || from == to {
        return;
    }
    fn copy_missing(src: &Path, dst: &Path, copied: &mut usize) {
        let Ok(entries) = std::fs::read_dir(src) else {
            return;
        };
        let _ = std::fs::create_dir_all(dst);
        for entry in entries.flatten() {
            let sp = entry.path();
            let dp = dst.join(entry.file_name());
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                copy_missing(&sp, &dp, copied);
            } else if !dp.is_file() && std::fs::copy(&sp, &dp).is_ok() {
                *copied += 1;
            }
        }
    }
    let mut copied = 0usize;
    copy_missing(from, to, &mut copied);
    if copied > 0 {
        divax_xbone::log::line(&format!(
            "[xbone] seeded {copied} precompiled shader cache files into {}",
            to.display()
        ));
    }
}

/// Entry point called by the generated `divax-xbone` UWP binary.
pub fn main_with_game(
    game: GameId,
    functions: &'static [(u32, divax_rt::exec::GuestFn)],
) -> std::process::ExitCode {
    divax_cli::set_active_game(game);
    let local = core_app::local_folder().unwrap_or_else(|| PathBuf::from("."));
    let installed = core_app::installed_location();
    divax_xbone::log::init(&local);
    divax_xbone::log::line(&format!(
        "[xbone] starting {} ({}) · local={} · installed={}",
        game.spec().title,
        game.spec().title_id,
        local.display(),
        installed
            .as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<none>".into())
    ));
    if let Some(avail) = core_app::available_memory_bytes() {
        divax_xbone::log::line(&format!(
            "[xbone] available UWP app memory: {} MiB",
            avail >> 20
        ));
    }

    read_env(&local.join("env.txt"));

    // SAFETY: set once at startup before any game/render threads exist.
    unsafe { std::env::set_var("DIVAX_DATA_DIR", &local) };
    // Pure Xbox One 1080p @ 60 FPS defaults (overridable via LocalFolder\env.txt).
    set_default_env("DIVAX_FPS", &divax_xbone::TARGET_FPS.to_string());
    set_default_env("DIVAX_VSYNC", "1");
    set_default_env("DIVAX_GAMEPAD_LAYOUT", "xbox");
    set_default_env("DIVAX_LOG_FPS", "1");

    let Some(game_dir) = locate_game(&local, installed.as_deref(), game) else {
        divax_xbone::log::line(&format!(
            "[xbone] ERROR: no game files found (checked LocalFolder and InstalledLocation for Game/{}/exec/eboot.elf)",
            game.spec().title_id
        ));
        return std::process::ExitCode::FAILURE;
    };
    divax_xbone::log::line(&format!("[xbone] game folder: {}", game_dir.display()));

    // Seed precompiled DXBC shaders from read-only package into writable LocalFolder shader cache.
    let writable_shaders = local.join("Game").join(game.spec().title_id).join("shaders");
    seed_shader_cache(&game_dir.join("shaders"), &writable_shaders);

    let _ = std::env::set_current_dir(&game_dir);
    let path_str = |rel: &str| game_dir.join(rel).display().to_string();
    let args = vec![
        "run".into(),
        "--file".into(),
        path_str("exec/eboot.elf"),
        "--app".into(),
        path_str("app0"),
        "--modules".into(),
        path_str("exec/modules"),
        "--window".into(),
    ];
    let code = divax_cli::command(functions, args);
    divax_xbone::log::line(&format!("[xbone] exited ({code:?})"));
    code
}

/// Ask the render thread to drop the GPU device and make a fresh one (the
/// console takes the old device away with a suspension), waiting briefly for
/// the swap so the deferral completes only once nothing draws into it.
fn reset_device(tell: &std::sync::mpsc::Sender<Target>) {
    let (done, wait) = std::sync::mpsc::channel();
    if tell.send(Target::ResetDevice(done)).is_ok() {
        let _ = wait.recv_timeout(Duration::from_secs(5));
    }
    divax_xbone::log::line("[xbone] GPU device reset requested");
}

/// Run the game behind Xbox One's UWP `CoreWindow` (`CoreApplication::Run`).
pub fn run(
    options: WindowOptions,
    input: &divax_core::InputSettings,
    guest: impl FnOnce() -> u8 + Send + 'static,
) -> ! {
    divax_native::sound::set_audible(true);
    let xb_bindings = divax_xbone::bindings::gamepad_map(&input.gamepad);
    divax_xbone::log::line(
        "[xbone] Xbox One controller bindings active (A=Cross, B=Circle, X=Square, Y=Triangle, LB/RB=L/R, LT=Star, RT=DoubleStar, Menu=Start, View=Select)",
    );
    divax_cli::gamepad::spawn(
        divax_core::GamepadLayout::Xbox,
        options.deadzone,
        divax_cli::gamepad::Mapping::new(&xb_bindings),
        divax_cli::gamepad::rumble(input),
    );
    let frames = divax_boot::capture::enable_live();
    let (tell, target) = std::sync::mpsc::channel::<Target>();
    let log_fps = std::env::var_os("DIVAX_LOG_FPS").is_some_and(|v| v != "0");

    // Render thread: warms precompiled DXBC shader cache, waits for CoreWindow layer, then draws.
    let render = std::thread::Builder::new()
        .name("divax-xbone-render".into())
        .spawn(move || {
            let last = std::cell::Cell::new(None::<Instant>);
            let last_log = std::cell::Cell::new(Instant::now());
            let pace = std::cell::Cell::new(1.0f32 / 60.0);
            let send = move |shown: window::Shown| {
                let now = Instant::now();
                let prev = last.replace(Some(now));
                if let Some(prev) = prev {
                    let p = pace.get();
                    pace.set(p + ((now - prev).as_secs_f32() - p) * 0.1);
                } else {
                    divax_xbone::log::line(&format!(
                        "[xbone] first frame {} presented · {}x · render {:.1} ms",
                        shown.frame,
                        shown.scale,
                        shown.seconds * 1000.0
                    ));
                }
                if log_fps && now.duration_since(last_log.get()) >= Duration::from_secs(5) {
                    last_log.set(now);
                    divax_xbone::log::line(&format!(
                        "[xbone] frame {} · {:.1} fps · {}x · render {:.1} ms",
                        shown.frame,
                        1.0 / pace.get().max(0.001),
                        shown.scale,
                        shown.seconds * 1000.0
                    ));
                }
            };
            if let Err(e) = window::render_gpu(&frames, &target, send, None, options) {
                divax_xbone::log::line(&format!("[xbone] GPU renderer error: {e}"));
            }
            window::shaders_ready();
        });
    if let Err(e) = render {
        divax_xbone::log::line(&format!("[xbone] failed to spawn render thread: {e}"));
        std::process::exit(1);
    }

    // Guest thread starts once shader warm-up completes so Jaguar cores are not contended.
    let _ = std::thread::Builder::new()
        .name("divax-xbone-guest".into())
        .spawn(move || {
            window::wait_for_shaders();
            divax_xbone::log::line("[xbone] shaders ready; starting game");
            let code = guest();
            divax_xbone::log::line(&format!("[xbone] guest ended with code {code}"));
            std::process::exit(i32::from(code));
        });

    // Keep the CoreWindowSurface alive for as long as the swapchain exists.
    let live_surface: Arc<Mutex<Option<CoreWindowSurface>>> = Arc::new(Mutex::new(None));
    let tell_events = tell;
    let res = core_app::run(move |event| match event {
        WindowEvent::Ready {
            surface,
            width,
            height,
        } => {
            divax_xbone::log::line(&format!("[xbone] attaching D3D swapchain ({width}x{height})"));
            let mut slot = live_surface.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(surface);
            if let Some(surf) = slot.as_ref() {
                // SAFETY: `surf` stays in `live_surface` until `Closed` / process exit.
                match unsafe { divax_gpu::attach(surf) } {
                    Ok(layer) => {
                        layer.resize(width, height);
                        let _ = tell_events.send(Target::Layer(layer));
                        let _ = tell_events.send(Target::Size(width, height));
                        divax_xbone::log::line(&format!(
                            "[xbone] GPU ready ({}, {width}x{height}, vsync {})",
                            divax_gpu::api_name(),
                            options.vsync
                        ));
                    }
                    Err(e) => {
                        divax_xbone::log::line(&format!("[xbone] divax_gpu::attach failed: {e}"));
                    }
                }
            }
        }
        WindowEvent::Resized { width, height } => {
            if width > 0 && height > 0 {
                let _ = tell_events.send(Target::Size(width, height));
            }
        }
        WindowEvent::Suspending => {
            divax_native::sound::set_audible(false);
            divax_boot::devices::release_buttons();
            // Pause a song in-game so its clock stops with the music while the
            // process is frozen; in menus Start would confirm items, so leave
            // those alone.
            if divax_rt::system::song_playing() {
                divax_boot::devices::press_button("start", true);
                std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_millis(300));
                    divax_boot::devices::press_button("start", false);
                });
            }
            reset_device(&tell_events);
        }
        WindowEvent::Resuming => {
            divax_native::sound::set_audible(true);
            reset_device(&tell_events);
        }
        WindowEvent::Closed => {
            let (done, wait) = std::sync::mpsc::channel();
            let _ = tell_events.send(Target::Lost(done));
            let _ = wait.recv_timeout(Duration::from_millis(500));
            *live_surface.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    });
    if let Err(e) = res {
        divax_xbone::log::line(&format!("[xbone] CoreApplication error: {e}"));
        std::process::exit(1);
    }
    std::process::exit(0)
}
