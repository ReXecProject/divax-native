//! DivaX Native launcher.
//!
//! Installs the game from the user's own PKG (European release only) by running
//! `divaxctl install` and following its progress, then starts the recompiled program and manages
//! its saves. Settings are written to `settings.toml`, which the game reads when it starts.
//! When it opens it checks what compiling the game needs and runs `divaxctl setup` for anything
//! missing.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use divax_core::bindings::{self, ACTIONS, PadFamily};
use divax_core::game::{self, GAMES, GameId, Installed, Layout};
use divax_core::toolchain::{self, SETUP_STEPS};
use divax_core::{DisplayInfo, GamepadLayout, Paths, ResolutionMode, Settings, resolution};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
mod bundle;
/// Opening folders and web pages, and the file dialog: the system's own, per platform.
#[cfg_attr(target_os = "macos", path = "desktop/macos.rs")]
#[cfg_attr(target_os = "linux", path = "desktop/linux.rs")]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    path = "desktop/windows.rs"
)]
mod desktop;

slint::include_modules!();

/// State shared with the install and game threads.
#[derive(Default)]
struct Shared {
    install: Option<Child>,
    install_started: Option<Instant>,
    cancelled: bool,
}

struct Launcher {
    paths: Paths,
    settings: Mutex<Settings>,
    shared: Mutex<Shared>,
    /// The binding waiting for a press: action id, and 1 keyboard or 2 gamepad (0: none).
    capture: Mutex<(String, i32)>,
    /// The first connected controller: its name and family.
    pad: Mutex<Option<(String, PadFamily)>>,
    /// Supported display modes sorted from minimum to maximum.
    monitor_modes: Vec<(u32, u32)>,
}

impl Launcher {
    fn selected_game(&self) -> GameId {
        self.settings.lock().unwrap().library.selected_game
    }

    fn layout(&self, game: GameId) -> Layout {
        Layout::for_game(&self.paths, game)
    }
}

fn main() -> Result<(), slint::PlatformError> {
    // Times are shown in the Mac's own zone.
    if let Ok(out) = Command::new("date").arg("+%z").output() {
        let z = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if z.len() == 5 {
            let sign = if z.starts_with('-') { -1 } else { 1 };
            let h: i64 = z[1..3].parse().unwrap_or(0);
            let m: i64 = z[3..5].parse().unwrap_or(0);
            game::set_utc_offset(sign * (h * 3600 + m * 60));
        }
    }
    // An opaque window in the dark appearance. Slint opens its windows transparent, and the
    // macOS title bar, which Slint does not draw, then showed the desktop through it.
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .with_winit_window_attributes_hook(|attributes| {
            use slint::winit_030::winit::window::Theme;
            attributes
                .with_transparent(false)
                .with_theme(Some(Theme::Dark))
        })
        .select()?;
    let paths = Paths::resolve();
    let _ = paths.ensure();
    // Windows: the installer and the runtime this launcher carries, unpacked the first time.
    #[cfg(windows)]
    {
        let unpacked = bundle::unpacked(&paths.root);
        if let Some(dir) = &unpacked {
            // SAFETY: set once, before the launcher starts its own threads; the installer it
            // starts inherits it.
            unsafe { std::env::set_var("DIVAX_BUNDLE", dir) };
        }
        let _ = UNPACKED.set(unpacked);
    }
    let settings = Settings::load(&paths.config).unwrap_or_default();
    let monitor_modes = DisplayInfo::primary_or_fallback().supported_modes();
    let launcher = Arc::new(Launcher {
        paths,
        settings: Mutex::new(settings),
        shared: Mutex::new(Shared::default()),
        capture: Mutex::new((String::new(), 0)),
        pad: Mutex::new(None),
        monitor_modes,
    });
    let ui = MainWindow::new()?;

    load_settings_into(&ui, &launcher.settings.lock().unwrap(), &launcher.monitor_modes);
    refresh_display(&ui, &launcher.settings.lock().unwrap(), &launcher.monitor_modes);
    refresh_library(&ui, &launcher);
    refresh_files(&ui, &launcher);
    refresh_sources(&ui);
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    let (platform, api) = match std::env::consts::OS {
        "macos" => ("macOS", "Metal"),
        "linux" => ("Linux", "Vulkan"),
        _ => ("Windows", "Direct3D 12 / 11"),
    };
    ui.set_platform(platform.into());
    ui.set_graphics_api(api.into());
    ui.set_data_path(home_relative(&launcher.paths.root).into());
    ui.set_settings_path(home_relative(&launcher.paths.config).into());
    ui.set_backups_path(home_relative(&launcher.paths.backups).into());
    ui.set_logs_path(home_relative(&launcher.paths.logs).into());
    ui.set_stages(stage_model(None, None));
    let any_installed = GAMES
        .iter()
        .any(|g| Installed::load(&launcher.layout(g.id)).is_some());
    if !any_installed {
        ui.set_page(1);
    }
    // Components: checked off the UI thread, set up at once if anything is missing.
    ui.set_setup_steps(setup_rows(
        &vec![(false, "checking…".to_string()); SETUP_STEPS.len()],
        None,
        None,
    ));
    check_components(&ui, &launcher, true);
    ui.on_start_setup({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || start_setup(&weak.unwrap(), &launcher)
    });

    // ── Controls ─────────────────────────────────────────────────────────────────────────────────
    refresh_bindings(&ui, &launcher);
    ui.on_start_capture({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move |id, device| set_capture(&weak.unwrap(), &launcher, id.as_str(), device)
    });
    ui.on_cancel_capture({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || set_capture(&weak.unwrap(), &launcher, "", 0)
    });
    ui.on_reset_bindings({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            update_setting(&launcher, |s| {
                s.input.keyboard.clear();
                s.input.gamepad.clear();
            });
            let ui = weak.unwrap();
            set_capture(&ui, &launcher, "", 0);
            refresh_bindings(&ui, &launcher);
            toast(&ui, "Controls are back to the defaults.".into());
        }
    });
    capture_keys(&ui, &launcher);
    watch_controllers(ui.as_weak(), launcher.clone());

    ui.on_nav({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move |page| {
            let ui = weak.unwrap();
            ui.set_page(page);
            if page == 0 {
                refresh_library(&ui, &launcher);
            } else if page == 1 {
                refresh_files(&ui, &launcher);
            }
        }
    });
    ui.on_select_game({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move |index| {
            let Some(game) = GameId::from_index(index.max(0) as usize) else {
                return;
            };
            update_setting(&launcher, |s| s.library.selected_game = game);
            let ui = weak.unwrap();
            ui.set_backup_index(0);
            ui.set_confirm_uninstall(false);
            ui.set_play_status(SharedString::new());
            refresh_library(&ui, &launcher);
            refresh_files(&ui, &launcher);
        }
    });

    ui.on_settings_changed({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let ui = weak.unwrap();
            let mut settings = launcher.settings.lock().unwrap();
            store_settings_from(&ui, &mut settings);
            refresh_display(&ui, &settings, &launcher.monitor_modes);
            drop(settings);
            refresh_bindings(&ui, &launcher);
            let settings = launcher.settings.lock().unwrap();
            if let Err(e) = settings.save(&launcher.paths.config) {
                toast(&ui, format!("Could not save the settings: {e}"));
            }
        }
    });
    ui.on_monitor_mode_selected({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move |idx| {
            let Some(&(w, h)) = launcher.monitor_modes.get(idx.max(0) as usize) else {
                return;
            };
            let ui = weak.unwrap();
            let scale = resolution::scale_for_resolution(w, h);
            let mut settings = launcher.settings.lock().unwrap();
            settings.graphics.target_width = w;
            settings.graphics.target_height = h;
            settings.graphics.scale = scale;
            ui.set_scale(scale as i32);
            ui.set_monitor_mode_index(idx);
            refresh_display(&ui, &settings, &launcher.monitor_modes);
            if let Err(e) = settings.save(&launcher.paths.config) {
                toast(&ui, format!("Could not save the settings: {e}"));
            }
        }
    });

    // ── Files ────────────────────────────────────────────────────────────────────────────────────
    ui.on_pick_pkg({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let current_game = launcher.selected_game();
            let title = format!("Choose the {} (EU) package", current_game.spec().title);
            if let Some(path) = desktop::choose_file(&title, &["pkg"]) {
                // Auto-switch to the matching supported game if the user picked another title's PKG.
                let target_game = divax_container::pkg::identify(&path)
                    .ok()
                    .and_then(|info| GameId::from_title_id(&info.title_id))
                    .unwrap_or(current_game);
                update_setting(&launcher, |s| {
                    s.library.selected_game = target_game;
                    s.library
                        .set_pkg_for(target_game, path.display().to_string());
                });
                let ui = weak.unwrap();
                refresh_library(&ui, &launcher);
                refresh_files(&ui, &launcher);
            }
        }
    });
    ui.on_pick_license({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let current_game = launcher.selected_game();
            if let Some(path) =
                desktop::choose_file("Choose the licence (work.bin)", &["bin", "rif"])
            {
                let target_game = divax_container::rif::Licence::read(&path)
                    .ok()
                    .and_then(|l| GameId::from_title_id(&l.title_id))
                    .unwrap_or(current_game);
                update_setting(&launcher, |s| {
                    s.library.selected_game = target_game;
                    s.library
                        .set_license_for(target_game, path.display().to_string());
                });
                let ui = weak.unwrap();
                refresh_library(&ui, &launcher);
                refresh_files(&ui, &launcher);
            }
        }
    });
    ui.on_pick_keys({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            if let Some(path) = desktop::choose_file(
                "Choose your keys.txt",
                &["txt"],
            ) {
                // Kept in the data folder's keys.txt, readable by its owner only.
                let kept = launcher.paths.root.join(divax_container::keys::FILE_NAME);
                let file = match divax_container::keys::add_to_file(&path, &kept) {
                    Ok(_) => kept,
                    Err(_) => path,
                };
                update_setting(&launcher, |s| {
                    s.library.keys_file = file.display().to_string()
                });
                refresh_files(&weak.unwrap(), &launcher);
            }
        }
    });

    ui.on_pick_assets({
        let weak = ui.as_weak();
        move || {
            if let Some(folder) = desktop::choose_folder("Choose the decrypted game folder") {
                let ui = weak.unwrap();
                let (state, message) = check_assets(&folder.display().to_string());
                ui.set_assets_path(folder.display().to_string().into());
                ui.set_assets_state(state);
                ui.set_assets_message(message.into());
            }
        }
    });
    ui.on_pick_pkg2zip({
        let weak = ui.as_weak();
        move || {
            if let Some(path) = desktop::choose_file("Choose pkg2zip", &[]) {
                let ui = weak.unwrap();
                ui.set_pkg2zip_state(1);
                ui.set_pkg2zip_message("Ready".into());
                ui.set_pkg2zip_path(path.display().to_string().into());
            }
        }
    });
    ui.on_pick_psvpfsparser({
        let weak = ui.as_weak();
        move || {
            if let Some(path) = desktop::choose_file("Choose psvpfsparser", &[]) {
                let ui = weak.unwrap();
                ui.set_parser_state(1);
                ui.set_parser_message("Ready".into());
                ui.set_parser_path(path.display().to_string().into());
            }
        }
    });

    // ── Install ──────────────────────────────────────────────────────────────────────────────────
    ui.on_start_install({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || start_install(&weak.unwrap(), &launcher, Build::Install)
    });
    ui.on_rebuild({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let ui = weak.unwrap();
            ui.set_page(1);
            start_install(&ui, &launcher, Build::Rebuild);
        }
    });
    ui.on_build_android({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let ui = weak.unwrap();
            let build = Build::Android;
            start_install(&ui, &launcher, build);
        }
    });
    ui.on_build_xbone({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let ui = weak.unwrap();
            let build = Build::Xbone;
            start_install(&ui, &launcher, build);
        }
    });
    ui.on_cancel_install({
        let launcher = launcher.clone();
        move || {
            let mut shared = launcher.shared.lock().unwrap();
            shared.cancelled = true;
            if let Some(child) = &shared.install {
                // The installer and the cargo it started share a process group (Unix); on
                // Windows `taskkill /T` stops the whole tree.
                #[cfg(unix)]
                let _ = Command::new("kill")
                    .args(["-TERM", &format!("-{}", child.id())])
                    .status();
                #[cfg(windows)]
                let _ = {
                    use std::os::windows::process::CommandExt;
                    Command::new("taskkill")
                        .args(["/T", "/F", "/PID", &child.id().to_string()])
                        .creation_flags(CREATE_NO_WINDOW)
                        .status()
                };
            }
        }
    });
    let elapsed_timer = Timer::default();
    elapsed_timer.start(TimerMode::Repeated, Duration::from_secs(1), {
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_installing() {
                return;
            }
            if let Some(started) = launcher.shared.lock().unwrap().install_started {
                let s = started.elapsed().as_secs();
                ui.set_install_elapsed(format!("Elapsed {}:{:02}", s / 60, s % 60).into());
            }
        }
    });

    // ── Play and saves ───────────────────────────────────────────────────────────────────────────
    ui.on_play({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || play(&weak.unwrap(), &launcher)
    });
    ui.on_open_saves({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let dir = game::save_dir_for(&launcher.paths, launcher.selected_game());
            let _ = std::fs::create_dir_all(&dir);
            if let Err(e) = desktop::open(&dir) {
                toast(&weak.unwrap(), format!("Could not open the folder: {e}"));
            }
        }
    });
    ui.on_open_path({
        let weak = ui.as_weak();
        move |path| {
            let path = match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
                (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
                _ => PathBuf::from(path.as_str()),
            };
            // The settings file opens in its folder, selected.
            let status = if path.is_file() {
                desktop::reveal(&path)
            } else {
                let _ = std::fs::create_dir_all(&path);
                desktop::open(&path)
            };
            if let Err(e) = status {
                toast(&weak.unwrap(), format!("Could not open the folder: {e}"));
            }
        }
    });
    ui.on_open_website(|| {
        let _ = desktop::open(Path::new("https://github.com/ReXecProject/divax-native"));
    });
    ui.on_open_logs({
        let launcher = launcher.clone();
        move || {
            let _ = desktop::open(&launcher.paths.logs);
        }
    });
    ui.on_backup({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let ui = weak.unwrap();
            let game = launcher.selected_game();
            let keep = launcher.settings.lock().unwrap().saves.keep_recent;
            match game::backup_saves_for(&launcher.paths, game, keep) {
                Ok(b) => toast(&ui, format!("Backed up: {}", b.label())),
                Err(e) => toast(&ui, format!("Could not back up: {e}")),
            }
            ui.set_backup_index(0);
            refresh_library(&ui, &launcher);
        }
    });
    ui.on_restore({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let ui = weak.unwrap();
            let game = launcher.selected_game();
            let backups = game::list_backups_for(&launcher.paths, game);
            let Some(chosen) = backups.get(ui.get_backup_index().max(0) as usize) else {
                return;
            };
            let keep = launcher.settings.lock().unwrap().saves.keep_recent;
            match game::restore_saves_for(&launcher.paths, game, chosen, keep) {
                Ok(()) => toast(
                    &ui,
                    format!(
                        "Restored {}. The previous saves were backed up too.",
                        game::format_time(chosen.taken_at)
                    ),
                ),
                Err(e) => toast(&ui, format!("Could not restore: {e}")),
            }
            ui.set_backup_index(0);
            refresh_library(&ui, &launcher);
        }
    });
    ui.on_uninstall({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let ui = weak.unwrap();
            let game = launcher.selected_game();
            ui.set_confirm_uninstall(false);
            match game::uninstall_game(&launcher.paths, game, ui.get_remove_saves()) {
                Ok(()) => toast(&ui, format!("{} was uninstalled.", game.spec().title)),
                Err(e) => toast(&ui, format!("Could not uninstall: {e}")),
            }
            refresh_library(&ui, &launcher);
        }
    });

    ui.run()
}

// ── Settings ─────────────────────────────────────────────────────────────────────────────────────

// ── Controls ─────────────────────────────────────────────────────────────────────────────────────

/// The family whose button names to show: the connected controller's, else the layout setting's.
fn pad_family(launcher: &Launcher) -> PadFamily {
    if let Some((_, family)) = &*launcher.pad.lock().unwrap() {
        return *family;
    }
    match launcher.settings.lock().unwrap().input.gamepad_layout {
        GamepadLayout::Xbox => PadFamily::Xbox,
        GamepadLayout::Switch => PadFamily::Switch,
        GamepadLayout::Auto | GamepadLayout::PlayStation => PadFamily::PlayStation,
    }
}

/// The Controls page's rows, from the settings.
/// `name` in `PATH` (`.exe` on Windows), for the player's unpacking tools.
fn find_in_path(name: &str) -> Option<std::path::PathBuf> {
    let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(&exe))
        .find(|path| path.is_file())
}

/// Whether `path` holds a game the importer can read: `sce_sys` and `eboot.elf`, or
/// `eboot.bin` (decrypted then with the licence and keys), under it or under `app0/`.
fn check_assets(path: &str) -> (i32, String) {
    if path.is_empty() {
        return (0, "Choose the folder that holds sce_sys and eboot.elf (or eboot.bin).".into());
    }
    let root = std::path::Path::new(path);
    if !root.is_dir() {
        return (2, "This folder does not exist.".into());
    }
    let roots = [root.to_path_buf(), root.join("app0")];
    let Some(app) = roots.iter().find(|dir| dir.join("sce_sys").is_dir()) else {
        return (2, "No sce_sys folder: this is not a game's application folder.".into());
    };
    let has_elf = app.join("eboot.elf").is_file() || root.join("exec/eboot.elf").is_file();
    let has_self = app.join("eboot.bin").is_file();
    if has_elf {
        (1, "Decrypted game found.".into())
    } else if has_self {
        (1, "Encrypted eboot.bin found; the work.bin licence and keys decrypt it.".into())
    } else {
        (2, "No eboot.bin or eboot.elf in this folder.".into())
    }
}

/// Find the external tools in `PATH` once, and say so in their rows.
fn refresh_sources(ui: &MainWindow) {
    for (name, set_path, set_state, set_message) in [
        (
            "pkg2zip",
            MainWindow::set_pkg2zip_path as fn(&MainWindow, SharedString),
            MainWindow::set_pkg2zip_state as fn(&MainWindow, i32),
            MainWindow::set_pkg2zip_message as fn(&MainWindow, SharedString),
        ),
        (
            "psvpfsparser",
            MainWindow::set_parser_path as fn(&MainWindow, SharedString),
            MainWindow::set_parser_state as fn(&MainWindow, i32),
            MainWindow::set_parser_message as fn(&MainWindow, SharedString),
        ),
    ] {
        if let Some(found) = find_in_path(name) {
            set_path(ui, found.display().to_string().into());
            set_state(ui, 1);
            set_message(ui, "Found in PATH".into());
        } else {
            set_state(ui, 0);
            set_message(
                ui,
                format!("{name} was not found: install it and put it in PATH, or choose it").into(),
            );
        }
    }
    let assets = ui.get_assets_path().to_string();
    let (state, message) = check_assets(&assets);
    ui.set_assets_state(state);
    ui.set_assets_message(message.into());
}

fn refresh_bindings(ui: &MainWindow, launcher: &Launcher) {
    let family = pad_family(launcher);
    let input = launcher.settings.lock().unwrap().input.clone();
    let rows: Vec<BindingRow> = ACTIONS
        .iter()
        .map(|a| BindingRow {
            id: a.id.into(),
            label: a.label.into(),
            key: bindings::key_label(bindings::keyboard_binding(&input.keyboard, a)).into(),
            pad: if a.gamepad_default.is_none() {
                "Left stick".into()
            } else {
                bindings::gamepad_label(bindings::gamepad_binding(&input.gamepad, a), family).into()
            },
            pad_fixed: a.gamepad_default.is_none(),
        })
        .collect();
    ui.set_bindings(ModelRc::new(VecModel::from(rows)));
    match &*launcher.pad.lock().unwrap() {
        Some((name, family)) => {
            ui.set_pad_name(name.as_str().into());
            ui.set_pad_family(family.name().into());
        }
        None => {
            ui.set_pad_name(SharedString::new());
            ui.set_pad_family(SharedString::new());
        }
    }
}

/// Wait for a press for `id` (`device` 1 keyboard, 2 gamepad), or stop waiting (`device` 0).
fn set_capture(ui: &MainWindow, launcher: &Launcher, id: &str, device: i32) {
    *launcher.capture.lock().unwrap() = (id.to_string(), device);
    ui.set_capture_id(id.into());
    ui.set_capture_device(device);
}

/// Bind `input` to the action waiting for a press, save, and stop waiting.
fn bind(ui: &MainWindow, launcher: &Launcher, gamepad: bool, input: &str) {
    let (id, device) = launcher.capture.lock().unwrap().clone();
    if device != if gamepad { 2 } else { 1 } {
        return;
    }
    {
        let mut settings = launcher.settings.lock().unwrap();
        let map = if gamepad {
            &mut settings.input.gamepad
        } else {
            &mut settings.input.keyboard
        };
        bindings::rebind(map, gamepad, &id, input);
        if let Err(e) = settings.save(&launcher.paths.config) {
            toast(ui, format!("Could not save the settings: {e}"));
        }
    }
    set_capture(ui, launcher, "", 0);
    refresh_bindings(ui, launcher);
}

/// Keys pressed while a keyboard binding waits are taken by their physical key (winit's
/// `KeyCode`), the same name the game matches, so any keyboard layout binds the right key.
fn capture_keys(ui: &MainWindow, launcher: &Arc<Launcher>) {
    use slint::winit_030::winit::event::WindowEvent;
    use slint::winit_030::winit::keyboard::{KeyCode, PhysicalKey};
    use slint::winit_030::{EventResult, WinitWindowAccessor};
    let weak = ui.as_weak();
    let launcher = launcher.clone();
    ui.window().on_winit_window_event(move |_, event| {
        let WindowEvent::KeyboardInput { event, .. } = event else {
            return EventResult::Propagate;
        };
        let device = launcher.capture.lock().unwrap().1;
        if device == 0 {
            return EventResult::Propagate;
        }
        if !event.state.is_pressed() || event.repeat {
            return EventResult::PreventDefault;
        }
        let PhysicalKey::Code(code) = event.physical_key else {
            return EventResult::PreventDefault;
        };
        let name = format!("{code:?}");
        let weak = weak.clone();
        let launcher = launcher.clone();
        // Change the window after this event is handled, not inside it.
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            if code == KeyCode::Escape {
                set_capture(&ui, &launcher, "", 0);
            } else if device == 1 {
                if bindings::key_reserved(&name) {
                    toast(
                        &ui,
                        format!("{} is kept for the game.", bindings::key_label(&name)),
                    );
                } else {
                    bind(&ui, &launcher, false, &name);
                }
            }
        });
        EventResult::PreventDefault
    });
}

/// Follow connected controllers: show the first one on the Controls page, and take a newly
/// pressed button while a gamepad binding waits.
fn watch_controllers(weak: Weak<MainWindow>, launcher: Arc<Launcher>) {
    let _ = std::thread::Builder::new()
        .name("controllers".into())
        .spawn(move || {
            divax_input::monitor_background();
            let mut shown: Option<(String, PadFamily)> = None;
            let mut before: Vec<&'static str> = Vec::new();
            loop {
                let layout = launcher.settings.lock().unwrap().input.gamepad_layout;
                let pads = divax_input::controllers(layout);
                let now = pads.first().map(|p| (p.name.clone(), p.kind.family()));
                if now != shown {
                    shown = now.clone();
                    *launcher.pad.lock().unwrap() = now;
                    let launcher = launcher.clone();
                    let weak = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            refresh_bindings(&ui, &launcher);
                        }
                    });
                }
                let held: Vec<&'static str> = pads
                    .iter()
                    .flat_map(|p| divax_input::pressed_inputs(&p.raw, p.kind))
                    .collect();
                if launcher.capture.lock().unwrap().1 == 2
                    && let Some(&input) = held.iter().find(|i| !before.contains(i))
                {
                    let launcher = launcher.clone();
                    let weak = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            bind(&ui, &launcher, true, input);
                        }
                    });
                }
                before = held;
                let wait = if pads.is_empty() { 250 } else { 16 };
                std::thread::sleep(Duration::from_millis(wait));
            }
        });
}

fn update_setting(launcher: &Launcher, change: impl FnOnce(&mut Settings)) {
    let mut settings = launcher.settings.lock().unwrap();
    change(&mut settings);
    let _ = settings.save(&launcher.paths.config);
}

fn load_settings_into(ui: &MainWindow, s: &Settings, modes: &[(u32, u32)]) {
    let g = &s.graphics;
    ui.set_auto_resolution(g.resolution == ResolutionMode::Auto);
    ui.set_scale(g.scale.clamp(resolution::MIN_SCALE, resolution::MAX_SCALE) as i32);
    ui.set_max_scale(
        g.max_scale
            .clamp(resolution::MIN_SCALE, resolution::MAX_SCALE) as i32,
    );
    let mode_labels: Vec<SharedString> = modes.iter().map(|&(w, h)| format!("{w} × {h}").into()).collect();
    ui.set_monitor_modes(ModelRc::new(VecModel::from(mode_labels)));
    ui.set_monitor_mode_index(
        modes
            .iter()
            .position(|&(mw, mh)| mw == g.target_width && mh == g.target_height)
            .map(|i| i as i32)
            .unwrap_or(-1),
    );
    ui.set_fps_choice(match g.target_fps {
        0 => 2,
        f if f > 60 => 1,
        _ => 0,
    });
    ui.set_vsync(g.vsync);
    ui.set_screen_fit(match s.graphics.screen_fit {
        divax_core::config::ScreenFit::Ambient => 0,
        divax_core::config::ScreenFit::Original => 1,
        divax_core::config::ScreenFit::Zoom => 2,
        divax_core::config::ScreenFit::Stretch => 3,
    });
    ui.set_deadzone(s.input.deadzone);
    ui.set_rumble(s.input.rumble);
    ui.set_rumble_strength(s.input.rumble_strength);
}

fn store_settings_from(ui: &MainWindow, s: &mut Settings) {
    let g = &mut s.graphics;
    g.resolution = if ui.get_auto_resolution() {
        ResolutionMode::Auto
    } else {
        ResolutionMode::Fixed
    };
    g.scale = ui
        .get_scale()
        .clamp(resolution::MIN_SCALE as i32, resolution::MAX_SCALE as i32) as u32;
    g.max_scale = ui
        .get_max_scale()
        .clamp(resolution::MIN_SCALE as i32, resolution::MAX_SCALE as i32) as u32;
    g.target_fps = match ui.get_fps_choice() {
        2 => 0,
        1 => 120,
        _ => 60,
    };
    g.vsync = ui.get_vsync();
    g.screen_fit = match ui.get_screen_fit() {
        1 => divax_core::config::ScreenFit::Original,
        2 => divax_core::config::ScreenFit::Zoom,
        3 => divax_core::config::ScreenFit::Stretch,
        _ => divax_core::config::ScreenFit::Ambient,
    };
    s.input.deadzone = ui.get_deadzone().clamp(0.0, 0.5);
    s.input.rumble = ui.get_rumble();
    s.input.rumble_strength = ui.get_rumble_strength().clamp(0.1, 1.0);
    // The pointer is always a touch screen: left click taps, right click two fingers.
    s.input.touch_enabled = true;
}

fn refresh_display(ui: &MainWindow, s: &Settings, modes: &[(u32, u32)]) {
    let display = DisplayInfo::primary_or_fallback();
    let ((min_w, min_h), (max_w, max_h)) = divax_core::display::min_max_modes(modes);
    ui.set_display_description(
        format!(
            "Display {} × {} (range {min_w} × {min_h} – {max_w} × {max_h}). Drawn at whole multiples of 960 × 544.",
            display.width_px, display.height_px
        )
        .into(),
    );
    let eff = s.effective_scale(&display);
    let (ew, eh) = resolution::render_size(eff);
    let text = if s.graphics.resolution == ResolutionMode::Auto {
        format!(
            "Menus/transitions: native window ({ew} × {eh}, {eff}× on display) · Song gameplay: dynamic 1×–{eff}× for 60 FPS."
        )
    } else if s.graphics.target_width > 0 && s.graphics.target_height > 0 {
        format!(
            "Target {} × {} → internal {ew} × {eh} ({eff}×).",
            s.graphics.target_width, s.graphics.target_height
        )
    } else {
        format!("Always {}.", resolution::describe(eff))
    };
    ui.set_scale_description(text.into());
}

// ── Library ──────────────────────────────────────────────────────────────────────────────────────

fn refresh_library(ui: &MainWindow, launcher: &Launcher) {
    let selected = launcher.selected_game();
    let spec = selected.spec();
    let entries: Vec<GameEntry> = GAMES
        .iter()
        .map(|g| {
            let layout = launcher.layout(g.id);
            let installed = Installed::load(&layout);
            let details = match &installed {
                Some(i) => format!(
                    "{} · {} · v{} · installed {}",
                    if i.title.is_empty() { g.title } else { &i.title },
                    i.title_id,
                    i.version,
                    game::format_time(i.installed_at)
                ),
                None => format!("European release: {}, v{}", g.title_id, g.required_version),
            };
            GameEntry {
                slug: g.slug.into(),
                title: g.title.into(),
                short_title: g.short_title.into(),
                title_id: g.title_id.into(),
                installed: installed.is_some(),
                details: details.into(),
            }
        })
        .collect();
    let options: Vec<SharedString> = GAMES
        .iter()
        .map(|g| format!("{} ({})", g.title, g.title_id).into())
        .collect();
    ui.set_games(ModelRc::new(VecModel::from(entries)));
    ui.set_game_options(ModelRc::new(VecModel::from(options)));
    ui.set_selected_game(selected.index() as i32);
    ui.set_selected_game_title(spec.title.into());
    ui.set_selected_game_subtitle(
        format!(
            "European release: {}, version {}.",
            spec.title_id, spec.required_version
        )
        .into(),
    );

    let layout = launcher.layout(selected);
    let installed = Installed::load(&layout);
    ui.set_installed(installed.is_some());
    ui.set_android_apk_path(SharedString::new());
    ui.set_xbone_msix_path(SharedString::new());
    if let Some(i) = installed {
        ui.set_game_title(spec.short_title.into());
        ui.set_game_details(
            format!(
                "{} · {} · v{} · installed {}",
                if i.title.is_empty() {
                    spec.title
                } else {
                    &i.title
                },
                i.title_id,
                i.version,
                game::format_time(i.installed_at)
            )
            .into(),
        );
        let apk = layout
            .workspace
            .join("android")
            .join(format!("divax.game.{}.apk", i.title_id.to_lowercase()));
        if apk.is_file() {
            ui.set_android_apk_path(home_relative(&apk).into());
        }
        let msix = layout
            .workspace
            .join("xbone")
            .join(format!("DivaX-{}-XboxOne-UWP.msix", i.title_id));
        if msix.is_file() {
            ui.set_xbone_msix_path(home_relative(&msix).into());
        }
    }
    ui.set_save_path(home_relative(&game::save_dir_for(&launcher.paths, selected)).into());
    let backups: Vec<SharedString> = game::list_backups_for(&launcher.paths, selected)
        .iter()
        .map(|b| b.label().into())
        .collect();
    ui.set_backups(ModelRc::new(VecModel::from(backups)));
}

/// `path` with the home folder written as `~`, for display.
fn home_relative(path: &Path) -> String {
    match std::env::var_os("HOME").and_then(|h| path.strip_prefix(h).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

fn toast(ui: &MainWindow, text: String) {
    ui.set_toast(text.into());
    let weak = ui.as_weak();
    Timer::single_shot(Duration::from_secs(5), move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_toast(SharedString::new());
        }
    });
}

// ── Files ────────────────────────────────────────────────────────────────────────────────────────

fn refresh_files(ui: &MainWindow, launcher: &Launcher) {
    // Keys are found, not asked for: the file picked before, `keys.txt` in the data folder, or a
    // `keys.txt` beside the package or the licence (copied into the data folder once).
    let kept = launcher.paths.root.join(divax_container::keys::FILE_NAME);
    let current = launcher.settings.lock().unwrap().library.clone();
    let selected = current.selected_game;
    let cur_pkg = current.pkg_for(selected).to_string();
    let cur_lic = current.license_for(selected).to_string();
    if !Path::new(&current.keys_file).is_file() {
        let beside = |file: &str| {
            Path::new(file)
                .parent()
                .map(|d| d.join(divax_container::keys::FILE_NAME))
                .filter(|k| !file.is_empty() && k.is_file())
        };
        let found = Some(kept.clone()).filter(|k| k.is_file()).or_else(|| {
            let from = beside(&cur_pkg).or_else(|| beside(&cur_lic))?;
            Some(
                if divax_container::keys::add_to_file(&from, &kept).is_ok() {
                    kept.clone()
                } else {
                    from
                },
            )
        });
        update_setting(launcher, |s| {
            s.library.keys_file = found.map(|k| k.display().to_string()).unwrap_or_default();
        });
    }
    let s = launcher.settings.lock().unwrap().clone();
    let pkg_path = s.library.pkg_for(selected).to_string();
    let license_path = s.library.license_for(selected).to_string();
    ui.set_pkg_path(pkg_path.clone().into());
    ui.set_license_path(license_path.clone().into());
    ui.set_keys_path(s.library.keys_file.clone().into());

    // Package: identity from the plaintext header; no keys needed.
    let mut key_revision = None;
    let mut content_id = None;
    let (state, message) = if pkg_path.is_empty() {
        (0, String::new())
    } else {
        match divax_container::pkg::identify(Path::new(&pkg_path)) {
            Ok(info) => {
                key_revision = Some(info.key_type);
                content_id = Some(info.content_id.clone());
                match game::check_identity_for(
                    selected,
                    &info.title_id,
                    &info.content_id,
                    &info.app_version,
                    info.kind == divax_container::pkg::Kind::Patch,
                ) {
                    Ok(()) => (
                        1,
                        format!(
                            "{} · {} · v{} · Europe · {:.2} GiB",
                            info.title,
                            info.content_id,
                            info.app_version,
                            info.total_size as f64 / (1u64 << 30) as f64
                        ),
                    ),
                    Err(e) => (2, e),
                }
            }
            Err(e) => (2, format!("Not a valid Vita package: {e}")),
        }
    };
    ui.set_pkg_state(state);
    ui.set_pkg_message(message.into());

    let (state, message) = if license_path.is_empty() {
        (0, String::new())
    } else {
        match divax_container::rif::Licence::read(Path::new(&license_path)) {
            Ok(l) => match &content_id {
                Some(c) if *c != l.content_id => (
                    2,
                    format!("This licence is for other content: {}", l.content_id),
                ),
                _ => (1, format!("Licence {}", l.content_id)),
            },
            Err(e) => (2, format!("Could not read the licence: {e}")),
        }
    };
    ui.set_license_state(state);
    ui.set_license_message(message.into());

    let (state, message) = if s.library.keys_file.is_empty() {
        (
            2,
            "Decryption keys not found. Put your keys.txt next to the package, or choose it."
                .to_string(),
        )
    } else {
        match divax_container::keys::KeySet::from_path(Path::new(&s.library.keys_file)) {
            Ok(keys) => match key_revision {
                Some(r) if !keys.package_revisions().contains(&r) => (
                    2,
                    format!(
                        "No package key for revision {r}, which this package needs. Add it to your keys.txt."
                    ),
                ),
                _ if !keys.decrypts_programs() => (
                    2,
                    "The package can be opened, but the game's programs need SELF and NPDRM keys too. Add them to your keys.txt."
                        .to_string(),
                ),
                _ => (
                    1,
                    format!(
                        "Decryption keys found · {} SELF keys",
                        keys.self_key_count()
                    ),
                ),
            },
            Err(e) => (2, format!("Could not read the key file: {e}")),
        }
    };
    ui.set_keys_state(state);
    ui.set_keys_message(message.into());
}

/// Windows: where the launcher's own payload was unpacked ([`bundle::unpacked`]).
#[cfg(windows)]
static UNPACKED: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

/// The installer: carried in the launcher (Windows), next to this program, or in the workspace
/// it was built from.
fn divaxctl() -> Option<PathBuf> {
    let name = toolchain::exe("divaxctl");
    let mut candidates = Vec::new();
    #[cfg(windows)]
    if let Some(Some(dir)) = UNPACKED.get() {
        candidates.push(dir.join(&name));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(&name));
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    candidates.push(root.join("target/release").join(&name));
    candidates.push(root.join("target/debug").join(&name));
    candidates.into_iter().find(|p| p.is_file())
}

// ── Components ───────────────────────────────────────────────────────────────────────────────────

fn setup_rows(
    steps: &[(bool, String)],
    active: Option<usize>,
    failed: Option<usize>,
) -> ModelRc<StageRow> {
    let rows: Vec<StageRow> = SETUP_STEPS
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let (done, detail) = steps.get(i).cloned().unwrap_or_default();
            StageRow {
                name: (*name).into(),
                state: if failed == Some(i) {
                    3
                } else if active == Some(i) {
                    1
                } else if done {
                    2
                } else {
                    0
                },
                detail: detail.into(),
            }
        })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

/// Check the components in the background; with `then_set_up`, run setup if any is missing.
fn check_components(ui: &MainWindow, launcher: &Arc<Launcher>, then_set_up: bool) {
    let weak = ui.as_weak();
    let launcher = launcher.clone();
    std::thread::spawn(move || {
        let status = toolchain::Status::check(&launcher.paths);
        let steps = status.steps();
        let ready = status.ready() && divaxctl().is_some();
        let done = steps.iter().filter(|s| s.0).count() as f32 / steps.len() as f32;
        post(&weak, move |ui| {
            ui.set_setup_steps(setup_rows(&steps, None, None));
            ui.set_setup_progress(done);
            ui.set_cargo_state(if ready { 1 } else { 2 });
            if !ready && then_set_up && !ui.get_setting_up() {
                start_setup(ui, &launcher);
            }
        });
    });
}

fn start_setup(ui: &MainWindow, launcher: &Arc<Launcher>) {
    let Some(ctl) = divaxctl() else {
        ui.set_setup_error("divaxctl was not found next to the launcher.".into());
        return;
    };
    let mut command = Command::new(ctl);
    command
        .arg("setup")
        .env("PATH", toolchain::search_path(None))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            ui.set_setup_error(format!("Could not start setup: {e}").into());
            return;
        }
    };
    ui.set_setting_up(true);
    ui.set_setup_error(SharedString::new());
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let log = Arc::new(Mutex::new(log_file(&launcher.paths, "setup")));
    let err_thread = {
        let log = log.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Some(f) = log.lock().unwrap().as_mut() {
                    let _ = writeln!(f, "{line}");
                }
            }
        })
    };
    let weak = ui.as_weak();
    let launcher = launcher.clone();
    std::thread::spawn(move || {
        let mut steps = vec![(false, String::new()); SETUP_STEPS.len()];
        let (mut step, mut error, mut done) = (0usize, None, false);
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(f) = log.lock().unwrap().as_mut() {
                let _ = writeln!(f, "{line}");
            }
            if let Some(rest) = line.strip_prefix("@progress ") {
                let mut parts = rest.splitn(3, ' ');
                step = parts
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(step)
                    .min(steps.len() - 1);
                let fraction: f32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
                steps[step] = (fraction >= 1.0, parts.next().unwrap_or("").to_string());
                let rows = steps.clone();
                let overall = (step as f32 + fraction) / steps.len() as f32;
                let active = (fraction < 1.0).then_some(step);
                post(&weak, move |ui| {
                    ui.set_setup_steps(setup_rows(&rows, active, None));
                    ui.set_setup_progress(overall);
                });
            } else if line == "@done" {
                done = true;
            } else if let Some(e) = line.strip_prefix("@error ") {
                error = Some(e.to_string());
            }
        }
        let _ = err_thread.join();
        let ok = child.wait().is_ok_and(|s| s.success()) && done;
        let rows = steps.clone();
        post(&weak, move |ui| {
            ui.set_setting_up(false);
            if ok {
                check_components(ui, &launcher, false);
            } else {
                ui.set_cargo_state(2);
                ui.set_setup_steps(setup_rows(&rows, None, Some(step)));
                ui.set_setup_error(
                    error
                        .unwrap_or_else(|| "Setup stopped. The log is in DivaX/Logs.".into())
                        .into(),
                );
            }
        });
    });
}

// ── Install ──────────────────────────────────────────────────────────────────────────────────────

fn stage_model(active: Option<usize>, failed: Option<usize>) -> ModelRc<StageRow> {
    stage_rows(active, failed, &[])
}

fn stage_rows(
    active: Option<usize>,
    failed: Option<usize>,
    details: &[String],
) -> ModelRc<StageRow> {
    let rows: Vec<StageRow> = game::INSTALL_STAGES
        .iter()
        .enumerate()
        .map(|(i, (name, _))| StageRow {
            name: (*name).into(),
            state: if failed == Some(i) {
                3
            } else if active == Some(i) {
                1
            } else if active.is_some_and(|a| i < a) || active == Some(usize::MAX) {
                2
            } else {
                0
            },
            detail: details.get(i).cloned().unwrap_or_default().into(),
        })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

/// `CREATE_NO_WINDOW`: child processes of the launcher open no console window.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn log_file(paths: &Paths, kind: &str) -> Option<std::fs::File> {
    let _ = std::fs::create_dir_all(&paths.logs);
    std::fs::File::create(paths.logs.join(format!("{kind}-{}.log", game::now()))).ok()
}

/// What `divaxctl install` is run for.
#[derive(Clone, Copy, PartialEq)]
enum Build {
    /// Unpack and build the game from its package.
    Install,
    /// Build the installed game again for this computer.
    Rebuild,
    /// Build the installed game as a signed arm64 Android APK.
    Android,
    /// Build a signed Xbox One UWP `.msix` package (game files and DXBC always inside).
    Xbone,
}

fn start_install(ui: &MainWindow, launcher: &Arc<Launcher>, build: Build) {
    let rebuild = build != Build::Install;
    let android = build == Build::Android;
    let xbone = build == Build::Xbone;
    let Some(ctl) = divaxctl() else {
        toast(ui, "divaxctl was not found.".into());
        return;
    };
    let s = launcher.settings.lock().unwrap().clone();
    let game = s.library.selected_game;
    let mut command = Command::new(ctl);
    command.args(["install", "--game", game.spec().slug]);
    if android {
        command.arg("--android");
    } else if xbone {
        command.arg("--xbone");
    } else if rebuild {
        command.arg("--rebuild");
    } else if ui.get_source_mode() == 0 {
        command.args(["--assets", ui.get_assets_path().as_ref()]);
        let licence = s.library.license_for(game);
        if !licence.is_empty() {
            command.args(["--license", licence]);
        }
    } else {
        command.args([
            "--pkg",
            s.library.pkg_for(game),
            "--license",
            s.library.license_for(game),
        ]);
        let pkg2zip = ui.get_pkg2zip_path().to_string();
        let parser = ui.get_parser_path().to_string();
        if !pkg2zip.is_empty() {
            command.args(["--pkg2zip", &pkg2zip]);
        }
        if !parser.is_empty() {
            command.args(["--psvpfsparser", &parser]);
        }
        let f00d = ui.get_f00d_arg().to_string();
        if !f00d.is_empty() {
            command.args(["--f00d", &f00d]);
        }
    }
    if !s.library.keys_file.is_empty() && !android && !xbone {
        command.args(["--keys", &s.library.keys_file]);
    }
    // Finder starts apps with a bare PATH; cargo and its linker need the usual one.
    command.env("PATH", toolchain::search_path(None));
    // Its own process group, so cancelling stops cargo too (Unix); on Windows, no console window.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            toast(ui, format!("Could not start the installer: {e}"));
            return;
        }
    };
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    {
        let mut shared = launcher.shared.lock().unwrap();
        shared.install = Some(child);
        shared.install_started = Some(Instant::now());
        shared.cancelled = false;
    }
    ui.set_installing(true);
    ui.set_install_error(SharedString::new());
    ui.set_install_progress(if rebuild {
        game::overall_progress(5, 0.0)
    } else {
        0.0
    });
    ui.set_install_message(
        if android {
            "Building for Android…"
        } else if xbone {
            "Building Xbox One UWP MSIX…"
        } else {
            "Starting…"
        }
        .into(),
    );
    ui.set_stages(stage_model(Some(if rebuild { 5 } else { 0 }), None));

    let log = Arc::new(Mutex::new(log_file(&launcher.paths, "install")));
    // stderr: log lines, the last kept for an error report.
    let tail = Arc::new(Mutex::new(Vec::<String>::new()));
    let err_thread = {
        let log = log.clone();
        let tail = tail.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Some(f) = log.lock().unwrap().as_mut() {
                    let _ = writeln!(f, "{line}");
                }
                let mut t = tail.lock().unwrap();
                t.push(line);
                if t.len() > 12 {
                    t.remove(0);
                }
            }
        })
    };
    let weak = ui.as_weak();
    let launcher = launcher.clone();
    std::thread::spawn(move || {
        let mut stage = if rebuild { 5 } else { 0 };
        let mut details = vec![String::new(); game::INSTALL_STAGES.len()];
        let mut error = None;
        let mut apk_path: Option<String> = None;
        let mut msix_path: Option<String> = None;
        let mut done = false;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(f) = log.lock().unwrap().as_mut() {
                let _ = writeln!(f, "{line}");
            }
            if let Some(rest) = line.strip_prefix("@stage ") {
                stage = rest
                    .split(' ')
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(stage);
                let rows = details.clone();
                post(&weak, move |ui| {
                    ui.set_stages(stage_rows(Some(stage), None, &rows));
                    ui.set_install_progress(game::overall_progress(stage, 0.0));
                });
            } else if let Some(rest) = line.strip_prefix("@progress ") {
                let mut parts = rest.splitn(3, ' ');
                let i: usize = parts.next().and_then(|v| v.parse().ok()).unwrap_or(stage);
                let fraction: f32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
                let text = parts.next().unwrap_or("").to_string();
                if let Some(d) = details.get_mut(i) {
                    d.clone_from(&text);
                }
                let rows = details.clone();
                post(&weak, move |ui| {
                    ui.set_install_progress(game::overall_progress(i, fraction));
                    ui.set_install_message(
                        format!(
                            "{} — {text}",
                            game::INSTALL_STAGES[i.min(game::INSTALL_STAGES.len() - 1)].0
                        )
                        .into(),
                    );
                    ui.set_stages(stage_rows(Some(i), None, &rows));
                });
            } else if let Some(path) = line.strip_prefix("@apk ") {
                let shown = home_relative(Path::new(path.trim()));
                apk_path = Some(shown.clone());
                post(&weak, move |ui| {
                    ui.set_android_apk_path(shown.into());
                });
            } else if let Some(path) = line.strip_prefix("@msix ") {
                let shown = home_relative(Path::new(path.trim()));
                msix_path = Some(shown.clone());
                post(&weak, move |ui| {
                    ui.set_xbone_msix_path(shown.into());
                });
            } else if line == "@done" {
                done = true;
            } else if let Some(e) = line.strip_prefix("@error ") {
                error = Some(e.to_string());
            }
        }
        let _ = err_thread.join();
        let (status, cancelled) = {
            let mut shared = launcher.shared.lock().unwrap();
            let status = shared.install.take().and_then(|mut c| c.wait().ok());
            (status, shared.cancelled)
        };
        let ok = done && status.is_some_and(|s| s.success());
        let error = if ok {
            None
        } else if cancelled {
            Some("The installation was cancelled.".to_string())
        } else {
            Some(error.unwrap_or_else(|| {
                let t = tail.lock().unwrap();
                format!("The installation stopped.\n{}", t.join("\n"))
            }))
        };
        let launcher2 = launcher.clone();
        post(&weak, move |ui| {
            ui.set_installing(false);
            match &error {
                None => {
                    ui.set_install_progress(1.0);
                    ui.set_stages(stage_rows(Some(usize::MAX), None, &details));
                    let summary = if android {
                        match &apk_path {
                            Some(p) => format!("APK ready: {p}"),
                            None => "APK ready.".to_string(),
                        }
                    } else if xbone {
                        match &msix_path {
                            Some(p) => format!("Signed Xbox One MSIX ready: {p}"),
                            None => "Signed Xbox One MSIX ready.".to_string(),
                        }
                    } else {
                        "Installation complete.".to_string()
                    };
                    ui.set_install_message(summary.into());
                    refresh_library(ui, &launcher2);
                    toast(
                        ui,
                        if android {
                            "APK built. Click Open next to APK to view it.".to_string()
                        } else if xbone {
                            "Signed Xbox One UWP MSIX built. Click Open next to MSIX to deploy to Xbox Dev Mode.".to_string()
                        } else {
                            "Installation complete. Press Play to start.".to_string()
                        },
                    );
                    if !android && !xbone {
                        ui.set_page(0);
                    }
                }
                Some(e) => {
                    ui.set_stages(stage_rows(Some(stage), Some(stage), &details));
                    ui.set_install_error(e.clone().into());
                }
            }
        });
    });
}

/// Run `f` on the UI thread.
fn post(weak: &Weak<MainWindow>, f: impl FnOnce(&MainWindow) + Send + 'static) {
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            f(&ui);
        }
    });
}

// ── Play ─────────────────────────────────────────────────────────────────────────────────────────

fn play(ui: &MainWindow, launcher: &Arc<Launcher>) {
    let game = launcher.selected_game();
    let layout = launcher.layout(game);
    if Installed::load(&layout).is_none() {
        toast(ui, format!("{} is not installed.", game.spec().title));
        refresh_library(ui, launcher);
        return;
    }
    let mut command = Command::new(layout.program());
    command
        .arg("run")
        .arg("--file")
        .arg(layout.eboot())
        .arg("--app")
        .arg(&layout.app0)
        .arg("--modules")
        .arg(layout.modules())
        .arg("--window")
        .current_dir(&layout.root);
    // The game is a console program (it can be run from a terminal): from here, no console.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let log = log_file(&launcher.paths, "game");
    if let Some(f) = log {
        if let Ok(copy) = f.try_clone() {
            command.stdout(copy);
        }
        command.stderr(f);
    }
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            toast(ui, format!("Could not start the game: {e}"));
            return;
        }
    };
    ui.set_running(true);
    ui.set_play_status("Running. Changes apply at the next start.".into());
    let weak = ui.as_weak();
    let launcher = launcher.clone();
    let started = Instant::now();
    std::thread::spawn(move || {
        let status = child.wait();
        let settings = launcher.settings.lock().unwrap().clone();
        let backup = settings
            .saves
            .auto_backup
            .then(|| game::backup_saves_for(&launcher.paths, game, settings.saves.keep_recent).ok())
            .flatten();
        let minutes = started.elapsed().as_secs() / 60;
        let launcher2 = launcher.clone();
        post(&weak, move |ui| {
            ui.set_running(false);
            let mut text = match status {
                Ok(s) if s.success() => format!("Last session: {minutes} min."),
                Ok(s) => format!("The game closed unexpectedly ({s}); see the logs."),
                Err(e) => format!("Could not follow the game: {e}"),
            };
            if backup.is_some() {
                text.push_str(" Saves were backed up.");
            }
            ui.set_play_status(text.into());
            refresh_library(ui, &launcher2);
        });
    });
}
