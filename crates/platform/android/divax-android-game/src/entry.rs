//! Android: the game as a NativeActivity (no Java). The activity loads the game's library and
//! calls [`main_with`] on its own thread (`android-activity`).
//!
//! - **Files:** the installed game lives in the app's external files folder
//!   (`/sdcard/Android/data/<package>/files`), which is also the data folder: `Game/<id>/exec`,
//!   `Game/<id>/app0`, saves and the shader cache. A normal APK carries the game in its
//!   `assets/game/` and extracts it there on first run ([`extract_embedded_game`]); a folder
//!   pushed over adb (the developer path) is used as-is.
//!   `env.txt` there holds `DIVAX_…=value` lines, read at start (switches for testing).
//! - **Log:** stdout and stderr go to logcat under the tag `DivaX`.
//! - **Window:** the activity's native window gets the GPU renderer's layer; when the app goes to
//!   the background Android takes the window back, the renderer lets it go
//!   ([`window::Target::Lost`]) and the game keeps running, silent, until it returns.
//! - **Input:** gamepad keys and sticks go to `divax_input::android`; touches are the Vita's front
//!   touch screen.

use crate::touch_controls::{Action, Controls};
use divax_cli::window::{self, Target, WindowOptions};
use android_activity::input::{InputEvent, KeyAction, MotionAction};
use android_activity::ndk::native_window::NativeWindow;
use android_activity::{InputStatus, MainEvent, PollEvent};
pub use android_activity::AndroidApp;
use raw_window_handle::{
    AndroidDisplayHandle, AndroidNdkWindowHandle, DisplayHandle, HandleError, HasDisplayHandle,
    HasWindowHandle, RawDisplayHandle, RawWindowHandle, WindowHandle,
};
use std::ffi::{CString, c_char, c_int};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

static APP: OnceLock<AndroidApp> = OnceLock::new();
/// The on-screen controls' picture, drawn over the game.
static OVERLAY: std::sync::Mutex<Option<std::sync::Arc<divax_gpu::Overlay>>> =
    std::sync::Mutex::new(None);

/// What the renderer draws over the game now.
pub(crate) fn overlay() -> Option<std::sync::Arc<divax_gpu::Overlay>> {
    OVERLAY.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_overlay(overlay: Option<divax_gpu::Overlay>) {
    *OVERLAY.lock().unwrap_or_else(|e| e.into_inner()) = overlay.map(std::sync::Arc::new);
}

// Input sources (`android/input.h`).
const SOURCE_DPAD: u32 = 0x0000_0201;
const SOURCE_GAMEPAD: u32 = 0x0000_0401;
const SOURCE_JOYSTICK: u32 = 0x0100_0010;
const SOURCE_TOUCHSCREEN: u32 = 0x0000_1002;

#[link(name = "log")]
unsafe extern "C" {
    fn __android_log_write(priority: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

/// stdout and stderr into logcat, a line at a time.
fn log_to_logcat() {
    let mut fds = [0; 2];
    // SAFETY: a new pipe; its write end replaces fds 1 and 2, its read end is read below.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return;
        }
        libc::dup2(fds[1], 1);
        libc::dup2(fds[1], 2);
        libc::close(fds[1]);
    }
    let read_end = fds[0];
    let _ = std::thread::Builder::new()
        .name("divax-logcat".into())
        .spawn(move || {
            use std::io::BufRead;
            use std::os::fd::FromRawFd;
            // SAFETY: the pipe's read end, owned by this thread from now on.
            let file = unsafe { std::fs::File::from_raw_fd(read_end) };
            for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
                let text = CString::new(line.replace('\0', " ")).unwrap_or_default();
                // SAFETY: NUL-terminated strings; 4 is ANDROID_LOG_INFO.
                unsafe { __android_log_write(4, c"DivaX".as_ptr(), text.as_ptr()) };
            }
        });
}

/// `KEY=value` lines of `env.txt` into the environment (`#` starts a comment).
fn read_env(file: &Path) {
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if let Some((k, v)) = line.split_once('=') {
            // SAFETY: called before any thread but the logger exists.
            unsafe { std::env::set_var(k.trim(), v.trim()) };
            eprintln!("[android] {}={}", k.trim(), v.trim());
        }
    }
}

/// The installed game's folder: `Game/<TITLE_ID>` for `game`, or the first `Game/<id>` with an
/// `exec/eboot.elf`.
fn game_folder(data: &Path, game: divax_core::GameId) -> Option<PathBuf> {
    let exact = data.join("Game").join(game.spec().title_id);
    if exact.join("exec/eboot.elf").is_file() {
        return Some(exact);
    }
    let mut found: Vec<PathBuf> = std::fs::read_dir(data.join("Game"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("exec/eboot.elf").is_file())
        .collect();
    found.sort();
    found.into_iter().next()
}

/// Extract the game embedded in the APK (`assets/game/app0/…`, `assets/game/exec/…`) into
/// `Game/<TitleId>/`, where [`game_folder`] expects it. Extraction goes to a staging folder
/// and is renamed into place, so an interrupted first run leaves no half-game behind and the
/// next launch simply extracts again. Returns whether the game is in place afterwards.
fn extract_embedded_game(app: &AndroidApp, data: &Path, game: divax_core::GameId) -> bool {
    let manager = app.asset_manager();
    let root = CString::new("game").unwrap();
    if manager.open_dir(&root).is_none() {
        eprintln!("[android] no embedded game in the APK (assets/game is absent)");
        return false;
    }
    let games = data.join("Game");
    let target = games.join(game.spec().title_id);
    let staging = games.join(format!(".part-{}", game.spec().title_id));
    let _ = std::fs::remove_dir_all(&staging);
    if let Err(e) = std::fs::create_dir_all(&staging) {
        eprintln!("[android] cannot create {}: {e}", staging.display());
        return false;
    }
    let started = Instant::now();
    let mut state = (0u64, 0u64, 0u64); // bytes, files, last progress report in bytes
    let result = extract_assets(&manager, "game", &staging, &mut state);
    let (bytes, files, _) = state;
    if let Err(e) = result {
        eprintln!("[android] extracting the embedded game failed: {e}");
        let _ = std::fs::remove_dir_all(&staging);
        return false;
    }
    if !staging.join("exec/eboot.elf").is_file() {
        eprintln!("[android] the embedded game has no exec/eboot.elf");
        let _ = std::fs::remove_dir_all(&staging);
        return false;
    }
    let _ = std::fs::remove_dir_all(&target);
    if let Err(e) = std::fs::rename(&staging, &target) {
        eprintln!("[android] cannot move the extracted game into place: {e}");
        let _ = std::fs::remove_dir_all(&staging);
        return false;
    }
    eprintln!(
        "[android] extracted the embedded game: {files} files, {:.2} GiB in {:.1} s",
        bytes as f64 / (1u64 << 30) as f64,
        started.elapsed().as_secs_f32()
    );
    true
}

/// Copy the asset subtree at `prefix` into `out`, recursively. `state` is (bytes, files,
/// bytes at last report) for the progress log.
fn extract_assets(
    manager: &android_activity::ndk::asset::AssetManager,
    prefix: &str,
    out: &Path,
    state: &mut (u64, u64, u64),
) -> Result<(), String> {
    use std::io::Read;
    let prefix_c = CString::new(prefix).map_err(|e| e.to_string())?;
    let dir = manager
        .open_dir(&prefix_c)
        .ok_or_else(|| format!("cannot open asset directory {prefix}"))?;
    let names: Vec<String> = dir
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    for name in names {
        // `AAssetDir` yields either bare names or full asset paths, depending on the platform
        // version; accept both.
        let child = if name.contains('/') {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let relative = child.strip_prefix("game/").unwrap_or(&child);
        let destination = out.join(relative);
        let child_c = CString::new(child.clone()).map_err(|e| e.to_string())?;
        if manager.open_dir(&child_c).is_some() {
            std::fs::create_dir_all(&destination).map_err(|e| e.to_string())?;
            extract_assets(manager, &child, &destination, state)?;
            continue;
        }
        let mut asset = manager
            .open(&child_c)
            .ok_or_else(|| format!("cannot open asset {child}"))?;
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut file = std::io::BufWriter::with_capacity(
            1 << 20,
            std::fs::File::create(&destination).map_err(|e| e.to_string())?,
        );
        let copied = std::io::copy(&mut asset, &mut file).map_err(|e| e.to_string())?;
        use std::io::Write;
        file.flush().map_err(|e| e.to_string())?;
        state.0 += copied;
        state.1 += 1;
        if state.0 - state.2 >= 256 << 20 {
            state.2 = state.0;
            eprintln!("[android] extracting the game: {} MiB…", state.0 >> 20);
        }
    }
    Ok(())
}

/// The game's entry on Android, from the generated `android_main` (defaults to DivaX).
pub fn main_with(app: AndroidApp, functions: &'static [(u32, divax_rt::exec::GuestFn)]) {
    main_with_game(app, divax_core::GameId::DivaX, functions);
}

/// The game's entry on Android for a specific game, from the generated `android_main`.
pub fn main_with_game(
    app: AndroidApp,
    game: divax_core::GameId,
    functions: &'static [(u32, divax_rt::exec::GuestFn)],
) {
    divax_cli::set_active_game(game);
    divax_cli::window::set_overlay_hook(overlay);
    divax_cli::window::set_loading_hook(loading_picture);
    divax_cli::window::set_window_runner(run_runner);
    log_to_logcat();
    let _ = APP.set(app.clone());
    let Some(data) = app.external_data_path().or_else(|| app.internal_data_path()) else {
        eprintln!("[android] no data folder");
        return;
    };
    read_env(&data.join("env.txt"));
    return_freed_memory();
    // SAFETY: as in `read_env`.
    unsafe { std::env::set_var("DIVAX_DATA_DIR", &data) };
    // One-APK installs carry the game in `assets/game/`; a folder pushed over adb (the
    // developer path) is found as-is and nothing is extracted.
    let exact = data.join("Game").join(game.spec().title_id);
    if !exact.join("exec/eboot.elf").is_file() {
        extract_embedded_game(&app, &data, game);
    }
    let Some(game) = game_folder(&data, game) else {
        eprintln!(
            "[android] no game in {}: install it from the PC with `divaxctl install --android`",
            data.join("Game").display()
        );
        // Keep the activity alive so the message can be read, until it is closed.
        wait_for_destroy(&app);
        return;
    };
    eprintln!("[android] game folder {}", game.display());
    let _ = std::env::set_current_dir(&game);
    let s = |p: &str| game.join(p).display().to_string();
    let args = vec![
        "run".into(),
        "--file".into(),
        s("exec/eboot.elf"),
        "--app".into(),
        s("app0"),
        "--modules".into(),
        s("exec/modules"),
        "--window".into(),
    ];
    let code = divax_cli::command(functions, args);
    eprintln!("[android] ended ({code:?})");
}

fn wait_for_destroy(app: &AndroidApp) {
    let mut done = false;
    while !done {
        app.poll_events(Some(Duration::from_millis(500)), |event| {
            if let PollEvent::Main(MainEvent::Destroy) = event {
                done = true;
            }
        });
    }
}

/// The activity's native window, as the GPU backends take a window.
struct Surface(NativeWindow);

impl HasWindowHandle for Surface {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let raw = RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(self.0.ptr().cast()));
        // SAFETY: the window is held (and its reference counted) for as long as `self` lives.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

impl HasDisplayHandle for Surface {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        let raw = RawDisplayHandle::Android(AndroidDisplayHandle::new());
        // SAFETY: Android's display handle carries nothing.
        Ok(unsafe { DisplayHandle::borrow_raw(raw) })
    }
}

/// Memory the allocator holds after it was freed goes back to the system. The GPU driver's
/// shader compiler allocates gigabytes while the shader cache is built and frees them, and
/// Android's allocator keeps those pages (3 GB on a Mali-G72): the phone then runs short of
/// memory and spends its CPU swapping. Decay makes the allocator return free pages on its own,
/// and a purge every few seconds returns what is left.
fn return_freed_memory() {
    unsafe extern "C" {
        fn mallopt(param: i32, value: i32) -> i32;
    }
    /// bionic's `M_DECAY_TIME` and `M_PURGE` (`malloc.h`, API 27 and later).
    const M_DECAY_TIME: i32 = -100;
    const M_PURGE: i32 = -101;
    // SAFETY: mallopt takes plain integers and is safe to call from any thread.
    unsafe { mallopt(M_DECAY_TIME, 1) };
    let _ = std::thread::Builder::new()
        .name("divax-purge".into())
        .spawn(|| {
            loop {
                std::thread::sleep(Duration::from_secs(5));
                // SAFETY: as above.
                unsafe { mallopt(M_PURGE, 0) };
            }
        });
}

/// Keep the calling thread (and the threads it starts) off the slowest cores: phones put
/// threads that wait now and then on their power-saving cores, where the renderer or the
/// game's main loop takes twice as long. The fast cores are those of every cluster but the
/// slowest (`cpuinfo_max_freq`), whatever the chip (Exynos, Snapdragon, MediaTek, Tensor);
/// a phone whose cores are all alike is left as it is. `DIVAX_FAST_CORES=0` turns it off.
pub(crate) fn pin_to_fast_cores() {
    static FAST: OnceLock<Vec<usize>> = OnceLock::new();
    let fast = FAST.get_or_init(|| {
        if std::env::var_os("DIVAX_FAST_CORES").is_some_and(|v| v == "0") {
            return Vec::new();
        }
        // SAFETY: sysconf has no preconditions.
        let count = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) }.max(1) as usize;
        let speeds: Vec<(usize, u64)> = (0..count)
            .filter_map(|cpu| {
                let path = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/cpuinfo_max_freq");
                let khz = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
                Some((cpu, khz))
            })
            .collect();
        let slowest = speeds.iter().map(|s| s.1).min().unwrap_or(0);
        let fast: Vec<usize> = speeds.iter().filter(|s| s.1 > slowest).map(|s| s.0).collect();
        eprintln!(
            "[android] cores (MHz): {}; fast: {fast:?}",
            speeds.iter().map(|s| format!("{}", s.1 / 1000)).collect::<Vec<_>>().join(" ")
        );
        fast
    });
    if fast.is_empty() {
        return;
    }
    // SAFETY: a zeroed cpu_set_t is the empty set; the set outlives the call; pid 0 is the
    // calling thread.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        for &cpu in fast {
            libc::CPU_SET(cpu, &mut set);
        }
        if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) != 0 {
            eprintln!("[android] cannot keep to the fast cores: {}", std::io::Error::last_os_error());
        }
    }
}

/// Run `guest` behind the activity's window (as `window::run` does behind a desktop window).
fn run_runner(
    options: WindowOptions,
    input: &divax_core::InputSettings,
    guest: Box<dyn FnOnce() -> u8 + Send>,
) -> ! {
    run(options, input, guest)
}

pub fn run(
    options: WindowOptions,
    input: &divax_core::InputSettings,
    guest: impl FnOnce() -> u8 + Send + 'static,
) -> ! {
    let Some(app) = APP.get().cloned() else {
        eprintln!("[android] no activity");
        std::process::exit(1)
    };
    use android_activity::WindowManagerFlags as F;
    app.set_window_flags(F::KEEP_SCREEN_ON | F::FULLSCREEN, F::empty());
    divax_native::sound::set_audible(true);
    divax_cli::gamepad::spawn(
        options.gamepad_layout,
        options.deadzone,
        divax_cli::gamepad::Mapping::new(&input.gamepad),
        divax_cli::gamepad::rumble(input),
    );
    let frames = divax_boot::capture::enable_live();
    let (tell, target) = std::sync::mpsc::channel::<Target>();
    let (shown_tx, shown) = std::sync::mpsc::channel::<window::Shown>();
    let render = std::thread::Builder::new().name("divax-render".into()).spawn(move || {
        pin_to_fast_cores();
        let send = move |s| {
            let _ = shown_tx.send(s);
        };
        if let Err(e) = window::render_gpu(&frames, &target, send, None, options) {
            eprintln!("[window] cannot render with the GPU: {e}");
        }
        window::shaders_ready();
    });
    if let Err(e) = render {
        eprintln!("[window] no render thread: {e}");
        std::process::exit(1);
    }
    std::thread::spawn(move || {
        // The game starts once the loading screen has built the shader cache: the compiler
        // has the cores to itself, and the game never stops for a shader.
        window::wait_for_shaders();
        // The game's main loop and the threads it starts stay on the fast cores.
        pin_to_fast_cores();
        let code = guest();
        eprintln!("[android] the game ended ({code})");
        std::process::exit(i32::from(code));
    });
    let mut state = Loop {
        app: app.clone(),
        tell,
        shown,
        surface: None,
        screen: (0, 0),
        touches: Vec::new(),
        controls: None,
        show_controls: std::env::var_os("DIVAX_TOUCH_CONTROLS").is_none_or(|v| v != "0"),
        pad_active: false,
        held: Vec::new(),
        panel_anchor: None,
        panel_pulse: None,
        skipping: false,
        log_fps: std::env::var_os("DIVAX_LOG_FPS").is_some_and(|v| v != "0"),
        last: None,
        pace: 1.0 / 60.0,
        last_log: Instant::now(),
    };
    loop {
        let mut events = Vec::new();
        app.poll_events(Some(Duration::from_millis(16)), |event| {
            if let PollEvent::Main(main) = event {
                events.push(match main {
                    MainEvent::InitWindow { .. } => Main::Window,
                    MainEvent::TerminateWindow { .. } => Main::NoWindow,
                    MainEvent::WindowResized { .. } | MainEvent::ConfigChanged { .. } => {
                        Main::Resized
                    }
                    MainEvent::Pause => Main::Pause,
                    MainEvent::Resume { .. } => Main::Resume,
                    MainEvent::Destroy => Main::Destroy,
                    _ => Main::Other,
                });
                // The window must be let go before Android takes it back, which it does as
                // soon as this returns.
                if let Some(Main::NoWindow) = events.last() {
                    state.lose_window();
                }
            }
        });
        for event in events {
            state.main(event);
        }
        state.input();
        state.shown();
    }
}

enum Main {
    Window,
    NoWindow,
    Resized,
    Pause,
    Resume,
    Destroy,
    Other,
}

struct Loop {
    app: AndroidApp,
    tell: Sender<Target>,
    shown: Receiver<window::Shown>,
    surface: Option<Surface>,
    /// The window's size on the screen (its buffers may be smaller: `fit_buffers`).
    screen: (u32, u32),
    /// Fingers down: (pointer id, x, y) in window pixels.
    touches: Vec<(i32, f32, f32)>,
    /// The on-screen controls for the window's size, while shown.
    controls: Option<Controls>,
    show_controls: bool,
    /// A controller was used since the last touch: the controls are hidden, and fingers touch
    /// the front panel.
    pad_active: bool,
    /// What the fingers press on them now.
    held: Vec<Action>,
    /// Where a finger on the picture last started or triggered a Star swipe.
    panel_anchor: Option<(f32, f32)>,
    /// When the front panel last triggered a Star swipe pulse.
    panel_pulse: Option<Instant>,
    /// A finger off the controls is skipping a movie (Start and Cross held).
    skipping: bool,
    log_fps: bool,
    last: Option<Instant>,
    pace: f32,
    last_log: Instant,
}

impl Loop {
    /// The window's size on the screen, in pixels: what fingers and the controls are measured in.
    fn size(&self) -> (u32, u32) {
        if self.surface.is_some() { self.screen } else { (0, 0) }
    }

    /// The window buffers use the screen's own pixels, so menus render natively.
    fn fit_buffers(&mut self) -> (u32, u32) {
        let Some(surface) = &self.surface else {
            return (0, 0);
        };
        let _ = surface.0.set_buffers_geometry(0, 0, None);
        let (w, h) = (surface.0.width().max(0) as u32, surface.0.height().max(0) as u32);
        self.screen = (w, h);
        (w, h)
    }

    fn main(&mut self, event: Main) {
        match event {
            Main::Window => {
                let Some(window) = self.app.native_window() else {
                    return;
                };
                self.surface = Some(Surface(window));
                let (bw, bh) = self.fit_buffers();
                let surface = self.surface.as_ref().expect("set above");
                // SAFETY: `surface` is kept in `self` until the renderer has let the layer go.
                match unsafe { divax_gpu::attach(surface) } {
                    Ok(layer) => {
                        layer.resize(bw, bh);
                        let _ = self.tell.send(Target::Layer(layer));
                        let _ = self.tell.send(Target::Size(bw, bh));
                        let (w, h) = self.size();
                        eprintln!("[android] window {w}x{h}, drawn at {bw}x{bh}");
                        self.layout_controls();
                    }
                    Err(e) => {
                        self.surface = None;
                        eprintln!("[android] cannot draw into the window: {e}");
                    }
                }
            }
            Main::NoWindow => {}
            Main::Resized => {
                let (bw, bh) = self.fit_buffers();
                if bw > 0 && bh > 0 {
                    let _ = self.tell.send(Target::Size(bw, bh));
                    self.layout_controls();
                }
            }
            Main::Pause => {
                divax_cli::window::set_backgrounded(true);
                divax_gpu::set_present_paused(true);
                divax_native::sound::set_audible(false);
                divax_audio::suspend();
                divax_boot::devices::release_buttons();
                divax_boot::devices::pause_song_for_background();
            }
            Main::Resume => {
                divax_boot::devices::release_buttons();
                divax_audio::resume();
                divax_native::sound::set_audible(true);
                divax_gpu::set_present_paused(false);
                divax_cli::window::set_backgrounded(false);
            }
            Main::Destroy => {
                eprintln!("[android] closed");
                std::process::exit(0);
            }
            Main::Other => {}
        }
    }

    /// Android takes the window back: wait (briefly) until the renderer no longer draws into it.
    fn lose_window(&mut self) {
        if self.surface.is_none() {
            return;
        }
        let (done, wait) = std::sync::mpsc::channel();
        let _ = self.tell.send(Target::Lost(done));
        if wait.recv_timeout(Duration::from_millis(500)).is_err() {
            eprintln!("[android] the renderer did not let the window go in time");
        }
        self.surface = None;
        self.touches.clear();
        // Lets go of every button the fingers held.
        self.fingers((1, 1));
    }

    fn input(&mut self) {
        let Ok(mut events) = self.app.input_events_iter() else {
            return;
        };
        let mut touched = false;
        // A controller's button or stick hides the on-screen controls; a finger brings them back.
        let mut pad_used = false;
        let hidden = self.pad_active;
        let mut restored = false;
        let size = self.size();
        while events.next(|event| match event {
            InputEvent::KeyEvent(key) => {
                let source = u32::from(key.source());
                let pad = source & SOURCE_GAMEPAD == SOURCE_GAMEPAD
                    || source & SOURCE_JOYSTICK == SOURCE_JOYSTICK
                    || source & SOURCE_DPAD == SOURCE_DPAD;
                let down = match key.action() {
                    KeyAction::Down => true,
                    KeyAction::Up => false,
                    _ => return InputStatus::Unhandled,
                };
                let device = key.device_id();
                pad_used |= pad && down;
                if pad
                    && divax_input::android::key(
                        device,
                        &divax_input::android::device_name(device).unwrap_or_else(|| format!("Gamepad {device}")),
                        u32::from(key.key_code()) as i32,
                        down,
                    )
                {
                    InputStatus::Handled
                } else {
                    InputStatus::Unhandled
                }
            }
            InputEvent::MotionEvent(motion) => {
                let source = u32::from(motion.source());
                if source & SOURCE_JOYSTICK == SOURCE_JOYSTICK {
                    let p = motion.pointer_at_index(0);
                    let axes = divax_input::android::AXES
                        .map(|a| p.axis_value(android_activity::input::Axis::from(a as u32)));
                    let device = motion.device_id();
                    pad_used |= axes.iter().any(|a| a.abs() > 0.6);
                    divax_input::android::motion(device, &divax_input::android::device_name(device).unwrap_or_else(|| format!("Gamepad {device}")), axes);
                    return InputStatus::Handled;
                }
                if source & SOURCE_TOUCHSCREEN != SOURCE_TOUCHSCREEN {
                    return InputStatus::Unhandled;
                }
                let index = motion.pointer_index();
                match motion.action() {
                    // The finger that brings the hidden controls back presses nothing.
                    MotionAction::Down | MotionAction::PointerDown if hidden && !restored => {
                        restored = true;
                    }
                    MotionAction::Down | MotionAction::PointerDown => {
                        let p = motion.pointer_at_index(index);
                        self.touches.push((p.pointer_id(), p.x(), p.y()));
                    }
                    MotionAction::Up | MotionAction::PointerUp => {
                        let id = motion.pointer_at_index(index).pointer_id();
                        self.touches.retain(|t| t.0 != id);
                    }
                    MotionAction::Cancel => self.touches.clear(),
                    MotionAction::Move => {
                        for p in motion.pointers() {
                            if let Some(t) = self.touches.iter_mut().find(|t| t.0 == p.pointer_id())
                            {
                                (t.1, t.2) = (p.x(), p.y());
                            }
                        }
                    }
                    _ => {}
                }
                touched = true;
                InputStatus::Handled
            }
            _ => InputStatus::Unhandled,
        }) {}
        if restored {
            self.set_pad_active(false);
        } else if pad_used && !self.pad_active {
            self.set_pad_active(true);
            // Fingers resting on the controls let go of what they held.
            self.touches.clear();
            touched = true;
        }
        if touched {
            self.fingers(size);
        }
    }

    /// A controller in use (`true`): the on-screen controls go; a finger brings them back.
    fn set_pad_active(&mut self, active: bool) {
        self.pad_active = active;
        if active {
            set_overlay(None);
        } else if let Some(c) = &self.controls {
            Self::draw_controls(c);
        }
    }

    /// The fingers on the screen: on the controls they press buttons, elsewhere they touch the
    /// Vita's front panel (and skip a movie that is playing).
    fn fingers(&mut self, size: (u32, u32)) {
        use divax_boot::devices;
        let points: Vec<(f32, f32)> = self.touches.iter().map(|t| (t.1, t.2)).collect();
        let (actions, free) = match self.controls.as_mut() {
            Some(c) => c.touch(&points),
            None => (Vec::new(), points),
        };
        for gone in self.held.iter().filter(|a| !actions.contains(a)) {
            match gone {
                Action::Button(name) => devices::press_button(name, false),
                Action::Star => devices::set_star_input(false, false),
            }
        }
        let mut buzz = Vec::new();
        for new in actions.iter().filter(|a| !self.held.contains(a)) {
            buzz.push(match new {
                Action::Button(name) => divax_cli::gamepad::Touched::Button(name),
                Action::Star => divax_cli::gamepad::Touched::Star,
            });
            match new {
                Action::Button(name) => devices::press_button(name, true),
                Action::Star => devices::set_star_input(false, true),
            }
        }
        self.held = actions;
        // A finger landing on or swiping across the picture: in a song, a Star on the front panel.
        if let Some(&(x, y)) = free.first() {
            let now = Instant::now();
            match self.panel_anchor {
                None => {
                    buzz.push(divax_cli::gamepad::Touched::Panel);
                    self.panel_anchor = Some((x, y));
                    self.panel_pulse = Some(now);
                }
                Some((ax, ay)) => {
                    let step = (size.0.min(size.1) as f32 * 0.08).max(40.0);
                    let moved = ((x - ax).powi(2) + (y - ay).powi(2)).sqrt();
                    let ready = self
                        .panel_pulse
                        .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(90));
                    if moved >= step && ready {
                        buzz.push(divax_cli::gamepad::Touched::Panel);
                        self.panel_anchor = Some((x, y));
                        self.panel_pulse = Some(now);
                    }
                }
            }
        } else {
            self.panel_anchor = None;
        }
        divax_cli::gamepad::touched_many(&buzz);
        let skip = !free.is_empty() && (self.skipping || divax_boot::video::playing());
        if skip != self.skipping {
            self.skipping = skip;
            devices::press_button("start", skip);
            devices::press_button("cross", skip);
        }
        match free.first() {
            Some(&(x, y)) => {
                let (vx, vy) = window::pointer_to_vita((f64::from(x), f64::from(y)), size);
                devices::set_mouse_touch(free.len().min(2) as u8, vx, vy);
            }
            None => devices::set_mouse_touch(0, 0, 0),
        }
        if let Some(c) = self.controls.as_mut()
            && c.set_pressed(&self.held)
            && !self.pad_active
        {
            Self::draw_controls(c);
        }
    }

    /// Lay the controls out for the window's size (or hide them).
    fn layout_controls(&mut self) {
        let (w, h) = self.size();
        if !self.show_controls || w == 0 || h == 0 {
            self.controls = None;
            set_overlay(None);
            return;
        }
        if self.controls.as_ref().is_some_and(|c| c.size() == (w, h)) {
            return;
        }
        let controls = Controls::new(w, h);
        if !self.pad_active {
            Self::draw_controls(&controls);
        }
        self.controls = Some(controls);
    }

    fn draw_controls(controls: &Controls) {
        let (width, height, pixels) = controls.picture();
        set_overlay(Some(divax_gpu::Overlay {
            width,
            height,
            pixels,
        }));
    }

    /// Frames shown: with `DIVAX_LOG_FPS`, the rate once a second.
    fn shown(&mut self) {
        for shown in self.shown.try_iter() {
            let now = Instant::now();
            if let Some(last) = self.last.replace(now) {
                self.pace += ((now - last).as_secs_f32() - self.pace) * 0.1;
            }
            if self.log_fps && now.duration_since(self.last_log) >= Duration::from_secs(1) {
                self.last_log = now;
                let (gpu, passes, copied) = divax_gpu::frame_stats();
                eprintln!(
                    "[window] frame {} · {:.1} fps · {}x · render {:.1} ms · GPU {} · {passes} passes · copies {:.1} Mpx",
                    shown.frame,
                    1.0 / self.pace.max(0.001),
                    shown.scale,
                    shown.seconds * 1000.0,
                    gpu.map_or("?".into(), |ms| format!("{ms:.1} ms")),
                    copied as f64 / 1e6
                );
            }
        }
    }
}

fn loading_picture(width: u32, height: u32, done: usize, all: usize) -> Vec<u8> {
    crate::loading::picture(
        width,
        height,
        &crate::loading::Loading {
            title: "Preparing graphics",
            detail: "Building shaders for this phone's GPU",
            note: "Only on the first start: later starts take seconds",
            progress: Some((done, all)),
        },
    )
}
