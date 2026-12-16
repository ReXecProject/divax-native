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
use divax_core::library::{self, Install, LibraryScan};
use divax_core::toolchain::{self, SETUP_STEPS};
use divax_core::{GamepadLayout, Paths, Settings};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
mod bundle;
use divax_platform::{desktop, process};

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
    /// Installed games in configured folders and on connected disks.
    scan: Mutex<LibraryScan>,
    /// The binding waiting for a press: action id, and 1 keyboard or 2 gamepad (0: none).
    capture: Mutex<(String, i32)>,
    /// The first connected controller: its name and family.
    pad: Mutex<Option<(String, PadFamily)>>,
    /// The decrypted folder picked for each game, by `GameId::index`: one game's folder
    /// must never stand in for another's.
    assets: Mutex<[String; 3]>,
}

impl Launcher {
    fn selected_game(&self) -> GameId {
        self.settings.lock().unwrap().library.selected_game
    }

    fn install(&self, game: GameId) -> Option<Install> {
        self.scan.lock().unwrap().installed(game).cloned()
    }

    fn layout(&self, game: GameId) -> Layout {
        if let Some(install) = self.install(game) {
            return install.layout;
        }
        let settings = self.settings.lock().unwrap();
        Layout::for_game_in(
            &self.paths,
            game,
            &library::install_root(&self.paths, &settings.library),
        )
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
    let scan = library::scan(&paths, &settings.library);
    let launcher = Arc::new(Launcher {
        paths,
        settings: Mutex::new(settings),
        shared: Mutex::new(Shared::default()),
        scan: Mutex::new(scan),
        capture: Mutex::new((String::new(), 0)),
        pad: Mutex::new(None),
        assets: Mutex::new([String::new(), String::new(), String::new()]),
    });
    let ui = MainWindow::new()?;

    load_settings_into(&ui, &launcher.settings.lock().unwrap());
    refresh_library(&ui, &launcher);
    refresh_files(&ui, &launcher);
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
    ui.set_mods_path(home_relative(&launcher.paths.mods).into());
    refresh_mods(&ui, &launcher);
    ui.set_stages(stage_model(None, None));
    let any_installed = GAMES
        .iter()
        .any(|g| launcher.install(g.id).is_some());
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
    watch_disks(ui.as_weak(), launcher.clone());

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
            } else if page == 4 {
                refresh_mods(&ui, &launcher);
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
            drop(settings);
            refresh_bindings(&ui, &launcher);
            let settings = launcher.settings.lock().unwrap();
            if let Err(e) = settings.save(&launcher.paths.config) {
                toast(&ui, format!("Could not save the settings: {e}"));
            }
        }
    });
    // ── Install location ─────────────────────────────────────────────────────────────────────────
    ui.on_pick_install_dir({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let ui = weak.unwrap();
            let Some(folder) = desktop::choose_folder("Choose where games are installed") else {
                return;
            };
            let path = folder.display().to_string();
            update_setting(&launcher, |s| s.library.install_dir = path.clone());
            rescan_library(&launcher);
            refresh_library(&ui, &launcher);
            toast(&ui, format!("New installs go to {path}"));
        }
    });
    ui.on_reset_install_dir({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let ui = weak.unwrap();
            update_setting(&launcher, |s| s.library.install_dir.clear());
            rescan_library(&launcher);
            refresh_library(&ui, &launcher);
            toast(&ui, "New installs go to the default data folder.".into());
        }
    });
    ui.on_use_disk_install({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move |disk_path| {
            let ui = weak.unwrap();
            let base = PathBuf::from(disk_path.as_str());
            let dir = if base.file_name().is_some_and(|n| n == "DivaX") {
                base
            } else {
                base.join("DivaX")
            };
            let path = dir.display().to_string();
            update_setting(&launcher, |s| s.library.install_dir = path.clone());
            rescan_library(&launcher);
            refresh_library(&ui, &launcher);
            toast(&ui, format!("New installs go to {path}"));
        }
    });
    ui.on_play_external({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move |slug, root| {
            let Some(game) = GameId::parse(slug.as_str()) else {
                return;
            };
            let ui = weak.unwrap();
            let layout = Layout::for_root(&launcher.paths, game, PathBuf::from(root.as_str()));
            if Installed::load(&layout).is_none() {
                toast(&ui, "The game is no longer available on that disk.".into());
                rescan_library(&launcher);
                refresh_library(&ui, &launcher);
                return;
            }
            play_layout(&ui, &launcher, game, layout);
        }
    });
    // ── Files ────────────────────────────────────────────────────────────────────────────────────
    ui.on_pick_assets({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            if let Some(folder) = desktop::choose_folder("Choose the decrypted game folder") {
                let ui = weak.unwrap();
                let game = launcher.selected_game();
                let path = folder.display().to_string();
                launcher.assets.lock().unwrap()[game.index()] = path.clone();
                let (state, message) = check_assets(&path, game);
                ui.set_assets_path(path.into());
                ui.set_assets_state(state);
                ui.set_assets_message(message.into());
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
    ui.on_build_ios({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let ui = weak.unwrap();
            start_install(&ui, &launcher, Build::Ios);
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
    ui.on_build_windows({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let ui = weak.unwrap();
            let build = Build::Windows;
            start_install(&ui, &launcher, build);
        }
    });
    ui.on_cancel_install({
        let launcher = launcher.clone();
        move || {
            let mut shared = launcher.shared.lock().unwrap();
            shared.cancelled = true;
            if let Some(child) = &shared.install {
                process::stop_tree(child);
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
    ui.on_refresh_mods({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || refresh_mods(&weak.unwrap(), &launcher)
    });
    ui.on_open_mods_folder({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let _ = std::fs::create_dir_all(&launcher.paths.mods);
            if let Err(e) = desktop::open(&launcher.paths.mods) {
                toast(&weak.unwrap(), format!("Could not open the folder: {e}"));
            }
        }
    });
    ui.on_import_mod({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || import_mod(&weak.unwrap(), &launcher)
    });
    ui.on_toggle_mod({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move |id, enabled| {
            let id = id.to_string();
            update_setting(&launcher, |s| {
                s.mods.disabled.retain(|x| x != &id);
                if !enabled {
                    s.mods.disabled.push(id);
                }
            });
            refresh_mods(&weak.unwrap(), &launcher);
        }
    });
    ui.on_move_mod({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move |id, delta| {
            let id = id.to_string();
            let current = {
                let s = launcher.settings.lock().unwrap();
                divax_sdk::ModManager::discover_entries(
                    &launcher.paths.mods,
                    &s.mods.disabled,
                    &s.mods.order,
                )
            };
            let mut ids: Vec<String> = current.into_iter().map(|m| m.id).collect();
            if let Some(pos) = ids.iter().position(|x| x == &id) {
                let next = (pos as isize + delta as isize)
                    .clamp(0, ids.len().saturating_sub(1) as isize) as usize;
                ids.swap(pos, next);
                update_setting(&launcher, |s| s.mods.order = ids);
            }
            refresh_mods(&weak.unwrap(), &launcher);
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
    ui.on_export_save({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let ui = weak.unwrap();
            let game = launcher.selected_game();
            let file_name = format!("{}.divaxsave", game.spec().title_id);
            let Some(dest) = desktop::save_file_destination("Export save file", &file_name) else {
                return;
            };
            match divax_debug::save::export_saves(&launcher.paths, game, &dest) {
                Ok(m) => toast(&ui, format!("Exported {} to {}", m.label(), dest.display())),
                Err(e) => toast(&ui, format!("Could not export: {e}")),
            }
        }
    });
    ui.on_import_save({
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        move || {
            let ui = weak.unwrap();
            let Some(src) = desktop::choose_save_file("Import save file") else {
                return;
            };
            match divax_debug::save::import_into_saves(&launcher.paths, None, &src) {
                Ok(m) => toast(
                    &ui,
                    format!("Imported {}. The previous saves were backed up too.", m.label()),
                ),
                Err(e) => toast(&ui, format!("Could not import: {e}")),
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
            let layout = launcher.layout(game);
            ui.set_confirm_uninstall(false);
            match game::uninstall_layout(&launcher.paths, &layout, ui.get_remove_saves()) {
                Ok(()) => toast(&ui, format!("{} was uninstalled.", game.spec().title)),
                Err(e) => toast(&ui, format!("Could not uninstall: {e}")),
            }
            rescan_library(&launcher);
            refresh_library(&ui, &launcher);
        }
    });

    ui.run()
}

// ── Settings ─────────────────────────────────────────────────────────────────────────────────────

// ── Controls ─────────────────────────────────────────────────────────────────────────────────────

/// Sync the launcher's Mods page with `DivaX/Mods/`.
fn refresh_mods(ui: &MainWindow, launcher: &Launcher) {
    let _ = std::fs::create_dir_all(&launcher.paths.mods);
    let (disabled, order) = {
        let s = launcher.settings.lock().unwrap();
        (s.mods.disabled.clone(), s.mods.order.clone())
    };
    let entries = divax_sdk::ModManager::discover_entries(&launcher.paths.mods, &disabled, &order);
    let mut song_total = 0i32;
    let items: Vec<ModItem> = entries
        .into_iter()
        .map(|entry| {
            if entry.enabled {
                song_total += entry.song_count as i32;
            }
            let formats = entry
                .audio_formats
                .iter()
                .map(|f| f.label())
                .collect::<Vec<_>>()
                .join(" · ");
            ModItem {
                id: entry.id.into(),
                name: entry.name.into(),
                author: entry.author.into(),
                version: entry.version.into(),
                description: entry.description.into(),
                kind: entry.kind.label().into(),
                formats: formats.into(),
                songs: entry.song_count as i32,
                enabled: entry.enabled,
                has_plugin: entry.has_library,
                has_vfs: entry.has_vfs,
            }
        })
        .collect();
    ui.set_custom_song_count(song_total);
    ui.set_mods(ModelRc::new(VecModel::from(items)));
}

fn import_mod(ui: &MainWindow, launcher: &Launcher) {
    let Some(src) = desktop::choose_folder("Choose a mod or custom song folder (mod.toml or song.toml)") else {
        return;
    };
    if let Err(err) = divax_sdk::ModManifest::from_dir(&src) {
        toast(ui, format!("Not a valid mod/song folder: {err}"));
        return;
    }
    let Some(name) = src.file_name() else {
        return;
    };
    let dest = launcher.paths.mods.join(name);
    if let Err(err) = copy_dir_recursive(&src, &dest) {
        toast(ui, format!("Could not import mod: {err}"));
        return;
    }
    refresh_mods(ui, launcher);
    toast(ui, format!("Imported {}", name.to_string_lossy()));
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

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

/// Whether `path` holds a usable folder for `game`: `sce_sys` and `eboot.elf`, under it or
/// under `app0/` (with `exec/eboot.elf` accepted too), and — when the folder's `param.sfo`
/// names a title — that title is this game, not another one.
fn check_assets(path: &str, game: GameId) -> (i32, String) {
    if path.is_empty() {
        return (
            0,
            format!(
                "Choose the decrypted folder for {}.",
                game.spec().short_title
            ),
        );
    }
    let root = std::path::Path::new(path);
    if !root.is_dir() {
        return (2, "This folder does not exist.".into());
    }
    let roots = [root.to_path_buf(), root.join("app0")];
    let Some(app) = roots.iter().find(|dir| dir.join("sce_sys").is_dir()) else {
        return (2, "Invalid game files: sce_sys and eboot.elf are required.".into());
    };
    let detected = std::fs::read(app.join("sce_sys/param.sfo"))
        .ok()
        .and_then(|bytes| divax_core::sfo::parse(&bytes).ok())
        .map(|sfo| divax_core::sfo::AppInfo::from_sfo(&sfo))
        .and_then(|info| GameId::from_title_id(&info.title_id));
    if let Some(other) = detected
        && other != game
    {
        return (
            2,
            format!(
                "This folder is {} ({}), not {}.",
                other.spec().short_title,
                other.spec().title_id,
                game.spec().short_title
            ),
        );
    }
    let has_elf = app.join("eboot.elf").is_file() || root.join("exec/eboot.elf").is_file();
    if has_elf {
        (1, "Decrypted game found.".into())
    } else {
        (2, "Invalid game files: sce_sys and eboot.elf are required.".into())
    }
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
    ui.set_pad_connected(launcher.pad.lock().unwrap().is_some());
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

/// The render resolutions offered: the window's first, then those the monitor can show.
fn resolution_choices() -> Vec<(u32, u32)> {
    let display = divax_core::display::DisplayInfo::primary_or_fallback();
    divax_core::resolution::choices(display.width_px, display.height_px)
}

fn load_settings_into(ui: &MainWindow, s: &Settings) {
    let g = &s.graphics;
    let choices = resolution_choices();
    let mut names: Vec<slint::SharedString> = vec!["Window / monitor native".into()];
    names.extend(choices.iter().map(|(w, h)| format!("{w} × {h}").into()));
    ui.set_resolution_options(std::rc::Rc::new(slint::VecModel::from(names)).into());
    ui.set_resolution_choice(
        g.render_size()
            .and_then(|size| choices.iter().position(|&c| c == size))
            .map_or(0, |i| i as i32 + 1),
    );
    ui.set_dynamic_resolution(g.dynamic_resolution_on());
    ui.set_dynamic_resolution_shown(!divax_core::resolution::DYNAMIC_ALWAYS);
    ui.set_fps_choice(match g.target_fps {
        0 => 2,
        f if f > 60 => 1,
        _ => 0,
    });
    ui.set_vsync(g.vsync);
    ui.set_deadzone(s.input.deadzone);
    ui.set_rumble(s.input.rumble);
    ui.set_rumble_strength(s.input.rumble_strength);
}

fn store_settings_from(ui: &MainWindow, s: &mut Settings) {
    let g = &mut s.graphics;
    g.target_fps = match ui.get_fps_choice() {
        2 => 0,
        1 => 120,
        _ => 60,
    };
    g.vsync = ui.get_vsync();
    g.resolution = match ui.get_resolution_choice() {
        i if i > 0 => resolution_choices()
            .get(i as usize - 1)
            .map_or_else(String::new, |(w, h)| format!("{w}x{h}")),
        _ => String::new(),
    };
    g.dynamic_resolution = divax_core::resolution::DYNAMIC_ALWAYS || ui.get_dynamic_resolution();
    s.input.deadzone = ui.get_deadzone().clamp(0.0, 0.5);
    s.input.rumble = ui.get_rumble();
    s.input.rumble_strength = ui.get_rumble_strength().clamp(0.1, 1.0);
    // The pointer is always a touch screen: left click taps, right click two fingers.
    s.input.touch_enabled = true;
}

// ── Library ──────────────────────────────────────────────────────────────────────────────────────

fn refresh_library(ui: &MainWindow, launcher: &Launcher) {
    let selected = launcher.selected_game();
    let spec = selected.spec();
    let scan = launcher.scan.lock().unwrap().clone();
    let entries: Vec<GameEntry> = GAMES
        .iter()
        .map(|g| {
            let installed = scan.installed(g.id);
            let details = match installed {
                Some(i) => format!(
                    "{} · {} · v{} · installed {}{}",
                    if i.installed.title.is_empty() {
                        g.title
                    } else {
                        &i.installed.title
                    },
                    i.installed.title_id,
                    i.installed.version,
                    game::format_time(i.installed.installed_at),
                    if i.external {
                        format!(" · {}", i.location_label())
                    } else {
                        String::new()
                    }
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
    ui.set_games(ModelRc::new(VecModel::from(entries)));
    ui.set_selected_game(selected.index() as i32);
    ui.set_selected_game_title(spec.title.into());
    ui.set_selected_game_subtitle(
        format!(
            "European release: {}, version {}.",
            spec.title_id, spec.required_version
        )
        .into(),
    );

    let selected_install = scan.installed(selected).cloned();
    let layout = selected_install
        .as_ref()
        .map(|i| i.layout.clone())
        .unwrap_or_else(|| {
            let settings = launcher.settings.lock().unwrap();
            Layout::for_game_in(
                &launcher.paths,
                selected,
                &library::install_root(&launcher.paths, &settings.library),
            )
        });
    ui.set_installed(selected_install.is_some());
    ui.set_android_apk_path(SharedString::new());
    ui.set_ios_ipa_path(SharedString::new());
    ui.set_xbone_msix_path(SharedString::new());
    ui.set_windows_bundle_path(SharedString::new());
    if let Some(install) = selected_install {
        let i = &install.installed;
        ui.set_game_title(spec.short_title.into());
        ui.set_game_details(
            format!(
                "{} · {} · v{} · installed {}{} · {}",
                if i.title.is_empty() {
                    spec.title
                } else {
                    &i.title
                },
                i.title_id,
                i.version,
                game::format_time(i.installed_at),
                if install.external {
                    format!(" · {}", install.location_label())
                } else {
                    String::new()
                },
                home_relative(&install.layout.root),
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
        let ios_bundle = match selected {
            GameId::DivaX => "DivaX",
            GameId::DivaF2nd => "DivaF2nd",
            GameId::DivaF => "DivaF",
        };
        let ipa = layout
            .workspace
            .join("ios")
            .join(format!("{ios_bundle}.ipa"));
        if ipa.is_file() {
            ui.set_ios_ipa_path(home_relative(&ipa).into());
        }
        let msix = layout
            .workspace
            .join("xbone")
            .join(format!("DivaX-{}-XboxOne-UWP.msix", i.title_id));
        if msix.is_file() {
            ui.set_xbone_msix_path(home_relative(&msix).into());
        }
        let bundle = layout.workspace.join("windows");
        if bundle.is_dir() {
            ui.set_windows_bundle_path(home_relative(&bundle).into());
        }
    }
    ui.set_save_path(home_relative(&game::save_dir_for(&launcher.paths, selected)).into());
    let backups: Vec<SharedString> = game::list_backups_for(&launcher.paths, selected)
        .iter()
        .map(|b| b.label().into())
        .collect();
    ui.set_backups(ModelRc::new(VecModel::from(backups)));

    let disks: Vec<DiskEntry> = scan
        .volumes
        .iter()
        .map(|v| DiskEntry {
            name: v.name.clone().into(),
            path: v.root.display().to_string().into(),
            connected: true,
            games_count: v.games.len() as i32,
        })
        .collect();
    ui.set_disks(ModelRc::new(VecModel::from(disks)));

    let mut external: Vec<ExternalGame> = Vec::new();
    for volume in &scan.volumes {
        for install in &volume.games {
            let i = &install.installed;
            external.push(ExternalGame {
                game: install.game.spec().slug.into(),
                title: install.game.spec().title.into(),
                title_id: i.title_id.clone().into(),
                disk: volume.name.clone().into(),
                details: format!(
                    "{} · v{} · on {} · installed {}",
                    if i.title.is_empty() {
                        install.game.spec().title
                    } else {
                        &i.title
                    },
                    i.version,
                    volume.name,
                    game::format_time(i.installed_at),
                )
                .into(),
                location: install.layout.root.display().to_string().into(),
            });
        }
    }
    ui.set_external_games(ModelRc::new(VecModel::from(external)));

    refresh_install_dir(ui, launcher);
}

/// Re-scan configured folders and connected disks, updating the launcher's cache.
fn rescan_library(launcher: &Launcher) {
    let library_settings = launcher.settings.lock().unwrap().library.clone();
    let scan = library::scan(&launcher.paths, &library_settings);
    *launcher.scan.lock().unwrap() = scan;
}

/// Update the Install page's install-location widgets.
fn refresh_install_dir(ui: &MainWindow, launcher: &Launcher) {
    let (root, custom) = {
        let settings = launcher.settings.lock().unwrap();
        (
            library::install_root(&launcher.paths, &settings.library),
            !settings.library.install_dir.trim().is_empty(),
        )
    };
    ui.set_install_dir_path(home_relative(&root).into());
    ui.set_install_dir_custom(custom);
}

/// Watch for disks being connected or removed and refresh the library when that happens.
fn watch_disks(weak: Weak<MainWindow>, launcher: Arc<Launcher>) {
    let _ = std::thread::Builder::new()
        .name("disks".into())
        .spawn(move || {
            let mut before = library::mounted_volumes();
            loop {
                std::thread::sleep(Duration::from_millis(1500));
                let now = library::mounted_volumes();
                if now == before {
                    continue;
                }
                before = now;
                let library_settings = launcher.settings.lock().unwrap().library.clone();
                let scan = library::scan(&launcher.paths, &library_settings);
                let changed = {
                    let mut current = launcher.scan.lock().unwrap();
                    let changed = *current != scan;
                    *current = scan;
                    changed
                };
                if changed {
                    let launcher = launcher.clone();
                    post(&weak, move |ui| refresh_library(ui, &launcher));
                }
            }
        });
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
    let game = launcher.selected_game();
    let assets = launcher.assets.lock().unwrap()[game.index()].clone();
    let (state, message) = check_assets(&assets, game);
    ui.set_assets_path(assets.into());
    ui.set_assets_state(state);
    ui.set_assets_message(message.into());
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
    /// Build the installed game as a native arm64 iOS IPA (iOS 15–27, Metal + pre-shader cache).
    Ios,
    /// Build a signed Xbox One UWP `.msix` package (game files and DXBC always inside).
    Xbone,
    /// Build the installed game as a Windows `.exe` bundle folder.
    Windows,
}

fn start_install(ui: &MainWindow, launcher: &Arc<Launcher>, build: Build) {
    let rebuild = build != Build::Install;
    let android = build == Build::Android;
    let ios = build == Build::Ios;
    let xbone = build == Build::Xbone;
    let windows = build == Build::Windows;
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
    } else if ios {
        command.arg("--ios");
    } else if xbone {
        command.arg("--xbone");
    } else if windows {
        command.arg("--windows");
    } else if rebuild {
        command.arg("--rebuild");
    } else {
        let stored = launcher.assets.lock().unwrap()[game.index()].clone();
        let assets = if stored.is_empty() {
            ui.get_assets_path().to_string()
        } else {
            stored
        };
        command.args(["--assets", assets.as_str()]);
    }
    // Where the game lives (or goes): the configured install folder, or the detected external
    // location for an existing installation.
    if !android && !ios && !xbone && !windows {
        let install_root = if rebuild {
            launcher
                .install(game)
                .map(|i| {
                    i.layout
                        .root
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or(i.layout.root)
                })
                .unwrap_or_else(|| library::install_root(&launcher.paths, &s.library))
        } else {
            library::install_root(&launcher.paths, &s.library)
        };
        let dir = install_root.display().to_string();
        command.args(["--install-dir", dir.as_str()]);
    }
    // Finder starts apps with a bare PATH; cargo and its linker need the usual one.
    command.env("PATH", toolchain::search_path(None));
    // Its own process group, so cancelling stops cargo too (Unix); on Windows, no console window.
    process::new_process_group(&mut command);
    process::hide_console(&mut command);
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
        game::overall_progress(2, 0.0)
    } else {
        0.0
    });
    ui.set_install_message(
        if android {
            "Building for Android…"
        } else if ios {
            "Building for iOS…"
        } else if xbone {
            "Building Xbox One UWP MSIX…"
        } else if windows {
            "Building for Windows…"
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
        let mut ipa_path: Option<String> = None;
        let mut msix_path: Option<String> = None;
        let mut windows_path: Option<String> = None;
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
            } else if let Some(path) = line.strip_prefix("@ipa ") {
                let shown = home_relative(Path::new(path.trim()));
                ipa_path = Some(shown.clone());
                post(&weak, move |ui| {
                    ui.set_ios_ipa_path(shown.into());
                });
            } else if let Some(path) = line.strip_prefix("@msix ") {
                let shown = home_relative(Path::new(path.trim()));
                msix_path = Some(shown.clone());
                post(&weak, move |ui| {
                    ui.set_xbone_msix_path(shown.into());
                });
            } else if let Some(path) = line.strip_prefix("@windows ") {
                let shown = home_relative(Path::new(path.trim()));
                windows_path = Some(shown.clone());
                post(&weak, move |ui| {
                    ui.set_windows_bundle_path(shown.into());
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
        if error.is_none() {
            rescan_library(&launcher2);
        }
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
                    } else if ios {
                        match &ipa_path {
                            Some(p) => format!("iOS IPA ready: {p}"),
                            None => "iOS IPA ready.".to_string(),
                        }
                    } else if xbone {
                        match &msix_path {
                            Some(p) => format!("Signed Xbox One MSIX ready: {p}"),
                            None => "Signed Xbox One MSIX ready.".to_string(),
                        }
                    } else if windows {
                        match &windows_path {
                            Some(p) => format!("Windows bundle ready: {p}"),
                            None => "Windows bundle ready.".to_string(),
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
                        } else if ios {
                            "iOS IPA built. Click Open next to IPA to view or sideload it.".to_string()
                        } else if xbone {
                            "Signed Xbox One UWP MSIX built. Click Open next to MSIX to deploy to Xbox Dev Mode.".to_string()
                        } else if windows {
                            "Windows bundle built. Click Open next to Folder to run it (or under Proton/Wine).".to_string()
                        } else {
                            "Installation complete. Press Play to start.".to_string()
                        },
                    );
                    if !android && !ios && !xbone && !windows {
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
    let Some(install) = launcher.install(game) else {
        toast(ui, format!("{} is not installed.", game.spec().title));
        refresh_library(ui, launcher);
        return;
    };
    play_layout(ui, launcher, game, install.layout);
}

fn play_layout(ui: &MainWindow, launcher: &Arc<Launcher>, game: GameId, layout: Layout) {
    if Installed::load(&layout).is_none() {
        toast(ui, format!("{} is not installed.", game.spec().title));
        rescan_library(launcher);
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
        .env("DIVAX_SHADER_CACHE_DIR", &layout.shaders)
        .current_dir(&layout.root);
    // The game is a console program (it can be run from a terminal): from here, no console.
    process::hide_console(&mut command);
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
