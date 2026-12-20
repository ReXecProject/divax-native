//! `run --window`: the frames the game draws, shown while it runs. The guest runs on its own
//! thread, the renderer on another (it takes frames as it gets free; on the GPU the ones it cannot
//! show are still drawn, rather than the game held up), and the window on the main thread, where
//! macOS wants it. The keyboard is the console's controller.
//!
//! Frames are drawn by the GPU straight into the window: Metal on macOS, Vulkan on Linux
//! (`divax-gpu` picks). Without a GPU renderer, and with `--software`, the reference renderer
//! draws them, far slower.
// Android and Xbox One UWP have their own window loops (`android.rs`, `xbone.rs`) and use only the
// renderer thread from here.
#![cfg_attr(any(target_os = "android", target_os = "ios", target_vendor = "uwp"), allow(dead_code, unused_imports))]

use divax_boot::capture::LiveFrame;
use divax_boot::devices;
#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
use softbuffer::{Context, Surface};
use std::collections::{BTreeMap, BTreeSet, HashMap};
#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
use winit::application::ApplicationHandler;
#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
use winit::event::{ElementState, MouseButton, WindowEvent};
#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
use winit::event_loop::{ActiveEventLoop, EventLoop, OwnedDisplayHandle};
#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
use winit::keyboard::PhysicalKey;
#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
use winit::window::{Window, WindowId};

/// What the other threads tell the window.
enum Event {
    Shown(Shown),
    /// The guest ended, with this to exit with.
    Ended(u8),
}

/// The DivaX Native logo (`assets/logo.png`), shown for the window and the
/// taskbar instead of the game's own `icon0.png`.
static LOGO: &[u8] = include_bytes!("../../../assets/logo.png");

/// Kept for callers that name the game's folder: the window icon is the
/// embedded DivaX Native logo on every platform, not the game's `icon0.png`.
pub fn use_icon_of(_app0: &Path) {}

/// The window icon: the DivaX Native logo (macOS shows the app's icon instead).
#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
fn game_icon() -> Option<winit::window::Icon> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(LOGO));
    decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let mut data = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut data).ok()?;
    data.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => data,
        png::ColorType::GrayscaleAlpha => {
            data.chunks(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect()
        }
        _ => return None,
    };
    winit::window::Icon::from_rgba(rgba, info.width, info.height).ok()
}

/// Options controlling the live window and GPU renderer.
#[derive(Clone, Copy)]
pub struct WindowOptions {
    pub software: bool,
    pub vsync: bool,
    pub gamepad_layout: divax_core::GamepadLayout,
    pub deadzone: f32,
    /// Open full screen (borderless, on the current display).
    pub fullscreen: bool,
    /// The mouse acts as the touch screen (left: one finger, right: two).
    pub mouse_touch: bool,
    /// Render at this resolution, whatever the window's size (scaled to it when shown).
    pub render_size: Option<(u32, u32)>,
    /// Lower the internal resolution when frames cannot hold 60 FPS, and raise it back with
    /// headroom. Applies to every supported game.
    pub dynamic_resolution: bool,
}

pub struct Shown {
    pub(crate) frame: u64,
    /// Seconds it took to render, on the renderer's thread.
    pub(crate) seconds: f32,
    /// Active integer render scale (for legacy telemetry callers).
    #[cfg_attr(not(any(target_os = "android", target_vendor = "uwp")), allow(dead_code))]
    pub(crate) scale: u32,
    /// Active quarter-step internal render scale (`4..=32`).
    pub(crate) scale_q: u32,
    /// Whether the game was actively playing a song during this frame.
    pub(crate) in_song: bool,
    /// What to show, unless the renderer draws into the window itself.
    picture: Option<Picture>,
}

/// A rendered frame, as 0RGB words.
struct Picture {
    width: u32,
    height: u32,
    pixels: Vec<u32>,
}

/// What the window tells the renderer that draws into it.
pub enum Target {
    Layer(divax_gpu::WindowLayer),
    Size(u32, u32),
    ScaleFactor(f64),
    /// The window is gone (Android: the app went to the background). The renderer lets the
    /// layer go, says so on the channel, and passes frames back undrawn until the next
    /// [`Target::Layer`].
    #[cfg_attr(not(any(target_os = "android", target_vendor = "uwp")), allow(dead_code))]
    Lost(Sender<()>),
    /// Xbox suspend/resume: the console takes the GPU device away with the
    /// suspension. The renderer drops its device and makes a fresh one (the
    /// swapchain is remade on the same window), then acknowledges.
    #[cfg_attr(not(target_vendor = "uwp"), allow(dead_code))]
    ResetDevice(Sender<()>),
}

/// Scripted presses for unattended runs: `DIVAX_KEYS=25:cross,28:down:0.3` presses each
/// button at that many seconds from startup (held 0.15 s unless a third field says otherwise).
/// Lets a capture script drive the menus into a song with no one at the keyboard.
fn key_script() -> Vec<(Duration, String, bool)> {
    std::env::var_os("DIVAX_KEYS").and_then(|s| s.into_string().ok()).map_or_else(Vec::new, |spec| parse_key_script(&spec))
}

fn parse_key_script(spec: &str) -> Vec<(Duration, String, bool)> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let mut fields = part.trim().split(':');
        let (Some(at), Some(button)) = (fields.next(), fields.next()) else {
            continue;
        };
        let Ok(at) = at.trim().parse::<f32>() else {
            continue;
        };
        let button = button.trim().to_string();
        if button.is_empty() {
            continue;
        }
        let hold = fields
            .next()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .unwrap_or(0.15)
            .max(0.0);
        let start = Duration::from_secs_f32(at.max(0.0));
        out.push((start, button.clone(), true));
        out.push((start + Duration::from_secs_f32(hold), button, false));
    }
    out.sort_by_key(|(at, _, _)| *at);
    out
}

/// The player's keyboard bindings: key (winit's `KeyCode` name) → action id.
fn key_map(changed: &BTreeMap<String, String>) -> HashMap<String, &'static str> {
    divax_core::bindings::ACTIONS
        .iter()
        .map(|a| {
            (
                divax_core::bindings::keyboard_binding(changed, a).to_string(),
                a.id,
            )
        })
        .filter(|(key, _)| !key.is_empty())
        .collect()
}

/// Where a `width`×`height` picture goes in a window: it fills the whole surface.
fn fit(width: u32, height: u32, window: (u32, u32)) -> (u32, u32, u32, u32) {
    if width == 0 || height == 0 || window.0 == 0 || window.1 == 0 {
        return (0, 0, 0, 0);
    }
    (0, 0, window.0, window.1)
}

/// Scale `picture` into a window's `buffer`, black around it.
fn blit(picture: &Picture, buffer: &mut [u32], window: (u32, u32)) {
    buffer.fill(0);
    let (x0, y0, fw, fh) = fit(picture.width, picture.height, window);
    if fw == 0 || fh == 0 {
        return;
    }
    let columns: Vec<usize> = (0..fw)
        .map(|x| (u64::from(x) * u64::from(picture.width) / u64::from(fw)) as usize)
        .collect();
    for y in 0..fh {
        let row = (u64::from(y) * u64::from(picture.height) / u64::from(fh)) as usize;
        let source = &picture.pixels[row * picture.width as usize..][..picture.width as usize];
        let at = ((y0 + y) * window.0 + x0) as usize;
        for (pixel, &column) in buffer[at..at + fw as usize].iter_mut().zip(&columns) {
            *pixel = source[column];
        }
    }
}

#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
enum Screen {
    Software(Surface<OwnedDisplayHandle, Rc<Window>>),
    Gpu(Sender<Target>),
}

/// How [`App`] makes its [`Screen`].
#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
enum Backend {
    Software(Context<OwnedDisplayHandle>),
    Gpu(Sender<Target>),
}

/// The monitor's refresh rate in Hz: winit's monitor metadata when it has one; on Linux also
/// `xrandr --current`, since some Wayland sessions report no refresh rate through winit. Frame
/// pacing uses this nominal period so dropped frames never teach it a false 30/20 Hz display.
#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
fn monitor_refresh_hz(window: &Window) -> Option<f32> {
    if let Some(mhz) = window
        .current_monitor()
        .and_then(|m| m.refresh_rate_millihertz())
        && mhz > 0
    {
        return Some(mhz as f32 / 1000.0);
    }
    #[cfg(target_os = "linux")]
    {
        let out = std::process::Command::new("xrandr")
            .arg("--current")
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            if !(line.starts_with(' ') || line.starts_with('\t')) {
                continue;
            }
            let mut tokens = line.split_whitespace();
            let Some(mode) = tokens.next() else {
                continue;
            };
            if !mode.contains('x') {
                continue;
            }
            for token in tokens {
                if token.contains('*')
                    && let Ok(hz) = token.trim_end_matches(['*', '+']).parse::<f32>()
                    && (24.0..=480.0).contains(&hz)
                {
                    return Some(hz);
                }
            }
        }
    }
    None
}

#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
impl Backend {
    fn screen(&self, window: &Rc<Window>) -> Result<Screen, String> {
        if let Some(hz) = monitor_refresh_hz(window) {
            divax_boot::devices::set_display_hz(hz);
        }
        match self {
            Backend::Software(context) => Surface::new(context, window.clone())
                .map(Screen::Software)
                .map_err(|e| e.to_string()),
            Backend::Gpu(send) => {
                // SAFETY: the window lives as long as the app (the process ends with it), and
                // winit calls this on the main thread.
                let layer = unsafe { divax_gpu::attach(&**window) }?;
                let size = window.inner_size();
                layer.resize(size.width, size.height);
                send.send(Target::Layer(layer))
                    .map_err(|_| "the render thread ended")?;
                let _ = send.send(Target::Size(size.width, size.height));
                Ok(Screen::Gpu(send.clone()))
            }
        }
    }
}

#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
struct App {
    backend: Backend,
    screen: Option<(Rc<Window>, Screen)>,
    picture: Option<Picture>,
    /// When the last frame was shown, when title/FPS last updated, and smoothed frame time.
    last: Option<Instant>,
    last_title: Option<Instant>,
    last_fps_log: Option<Instant>,
    log_fps: bool,
    pace: f32,
    exit: u8,
    cursor_pos: (f64, f64),
    mouse_left: bool,
    mouse_right: bool,
    key_stick_dirs: u8,
    keys: HashMap<String, &'static str>,
    /// Scripted presses ([`key_script`]) still to fire, and when the script started.
    script: Vec<(Duration, String, bool)>,
    script_at: Instant,
    fullscreen: bool,
    mouse_touch: bool,
    modifiers: winit::keyboard::ModifiersState,
}

pub fn pointer_to_vita(pos: (f64, f64), win: (u32, u32)) -> (u16, u16) {
    if win.0 == 0 || win.1 == 0 {
        return (960, 544);
    }
    // The picture always fills the window.
    let nx = (pos.0 / f64::from(win.0)).clamp(0.0, 1.0);
    let ny = (pos.1 / f64::from(win.1)).clamp(0.0, 1.0);
    ((nx * 1919.0).round() as u16, (ny * 1087.0).round() as u16)
}

#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
impl App {
    fn sync_mouse_touch(&self) {
        let fingers = if self.mouse_right {
            2
        } else if self.mouse_left {
            1
        } else {
            0
        };
        if fingers == 0 {
            devices::set_mouse_touch(0, 0, 0);
            return;
        }
        let win = self
            .screen
            .as_ref()
            .map(|(w, _)| {
                let s = w.inner_size();
                (s.width, s.height)
            })
            .unwrap_or((960, 544));
        let (x, y) = pointer_to_vita(self.cursor_pos, win);
        devices::set_mouse_touch(fingers, x, y);
    }

    fn update_key_stick(&mut self, bit: u8, down: bool) {
        if down {
            self.key_stick_dirs |= bit;
        } else {
            self.key_stick_dirs &= !bit;
        }
        let lx = match (self.key_stick_dirs & 4 != 0, self.key_stick_dirs & 8 != 0) {
            (true, false) => 0x00,
            (false, true) => 0xFF,
            _ => 0x80,
        };
        let ly = match (self.key_stick_dirs & 1 != 0, self.key_stick_dirs & 2 != 0) {
            (true, false) => 0x00,
            (false, true) => 0xFF,
            _ => 0x80,
        };
        devices::set_key_left_stick(lx, ly);
    }

    /// One button by its action id, from the keyboard or from [`key_script`].
    fn press(&mut self, button: &str, down: bool) {
        match button {
            "fullscreen" => {
                if down && let Some((window, _)) = &self.screen {
                    self.fullscreen = window.fullscreen().is_none();
                    window.set_fullscreen(
                        self.fullscreen.then_some(winit::window::Fullscreen::Borderless(None)),
                    );
                }
            }
            "star" => devices::set_star_input(false, down),
            "star-double" => devices::set_star_input(true, down),
            "stick-up" => self.update_key_stick(1, down),
            "stick-down" => self.update_key_stick(2, down),
            "stick-left" => self.update_key_stick(4, down),
            "stick-right" => self.update_key_stick(8, down),
            _ => devices::press_button(button, down),
        }
    }

    /// Fire every scripted press that is due.
    fn run_script(&mut self) {
        let now = self.script_at.elapsed();
        while self.script.first().is_some_and(|(at, _, _)| *at <= now) {
            let (_, button, down) = self.script.remove(0);
            self.press(&button, down);
        }
    }

    fn redraw(&mut self) -> Result<(), softbuffer::SoftBufferError> {
        let (Some((window, Screen::Software(screen))), Some(picture)) =
            (&mut self.screen, &self.picture)
        else {
            return Ok(());
        };
        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        screen.resize(w, h)?;
        let mut buffer = screen.buffer_mut()?;
        blit(picture, &mut buffer, (size.width, size.height));
        buffer.present()
    }
}

#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
impl ApplicationHandler<Event> for App {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.screen.is_some() {
            return;
        }
        // A fixed window whose pixels match the rendered picture: menus are native, not upscaled.
        let q = divax_core::resolution::window_scale_q(
            &divax_core::display::DisplayInfo::primary_or_fallback(),
            0.8,
        );
        let (width, height) = divax_core::resolution::render_size_q(q);
        let mut attributes = Window::default_attributes()
            .with_title(crate::active_game().spec().short_title)
            .with_inner_size(winit::dpi::PhysicalSize::new(width, height))
            .with_resizable(false)
            .with_window_icon(game_icon());
        if self.fullscreen {
            attributes =
                attributes.with_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
        }
        let window = match events.create_window(attributes) {
            Ok(w) => Rc::new(w),
            Err(e) => {
                eprintln!("cannot open the window: {e}");
                self.exit = 1;
                events.exit();
                return;
            }
        };
        match self.backend.screen(&window) {
            Ok(screen) => self.screen = Some((window, screen)),
            Err(e) => {
                eprintln!("cannot create the window surface: {e}");
                self.exit = 1;
                events.exit();
            }
        }
    }

    fn user_event(&mut self, events: &ActiveEventLoop, event: Event) {
        match event {
            Event::Shown(shown) => {
                let now = Instant::now();
                if let Some(last) = self.last.replace(now) {
                    let step = (now - last).as_secs_f32();
                    self.pace += (step - self.pace) * 0.1;
                    // With `DIVAX_LOG_FPS`: every frame that came more than 1.6 frames after the
                    // one before (a hitch you can see), with what drawing it cost.
                    if self.log_fps && step > 1.6 * self.pace.max(1.0 / 120.0) && step > 0.024 {
                        let waits = divax_gpu::last_waits().map_or(String::new(), |(gpu, image)| {
                            format!(", of which {gpu:.1} ms waiting for the GPU and {image:.1} ms for an image")
                        });
                        eprintln!(
                            "[window] hitch: frame {} came {:.1} ms after the one before (drawn in {:.1} ms{waits})",
                            shown.frame,
                            step * 1000.0,
                            shown.seconds * 1000.0
                        );
                    }
                }
                if let Some((window, _)) = &self.screen {
                    let fps = 1.0 / self.pace.max(0.001);
                    if self
                        .last_title
                        .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(250))
                    {
                        self.last_title = Some(now);
                        // Keep the window title clean across all platforms (no `2.5x` scale text);
                        // live FPS is rendered in the translucent top-right in-game overlay (`F10`).
                        window.set_title(crate::active_game().spec().short_title);
                        OVERLAY_FPS_BITS.store((fps as f32).to_bits(), std::sync::atomic::Ordering::Relaxed);
                        OVERLAY_MS_BITS.store((self.pace as f32 * 1000.0).to_bits(), std::sync::atomic::Ordering::Relaxed);
                    }
                    if self.log_fps
                        && self
                            .last_fps_log
                            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1))
                    {
                        self.last_fps_log = Some(now);
                        let (w, h) = divax_core::resolution::render_size_q(shown.scale_q);
                        let scale_str = divax_core::resolution::format_scale_q(shown.scale_q);
                        let state = if shown.in_song { "song" } else { "menu" };
                        let (wgpu, wimg) = divax_gpu::last_waits().unwrap_or((0.0, 0.0));
                        #[cfg(any(target_os = "linux", target_os = "android"))]
                        let (gpu_ms, passes, copied) = divax_gpu::frame_stats();
                        #[cfg(not(any(target_os = "linux", target_os = "android")))]
                        let (gpu_ms, passes, copied) = (None::<f32>, 0u32, 0u64);
                        eprintln!(
                            "[perf] frame {} · state={state} · scale={scale_str} ({w}x{h}) · {:.1} fps ({:.1} ms) · cpu={:.1} ms · gpu={} · waits(gpu={wgpu:.1} img={wimg:.1}) · passes={passes} · copies={:.2} Mpx",
                            shown.frame,
                            fps,
                            self.pace * 1000.0,
                            shown.seconds * 1000.0,
                            gpu_ms.map_or_else(|| "?".into(), |ms| format!("{ms:.1} ms")),
                            copied as f64 / 1e6
                        );
                    }
                    if shown.picture.is_some() {
                        window.request_redraw();
                    }
                }
                self.picture = shown.picture;
            }
            Event::Ended(code) => {
                self.exit = code;
                events.exit();
            }
        }
    }

    fn window_event(&mut self, events: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        self.run_script();
        match event {
            WindowEvent::CloseRequested => events.exit(),
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.redraw() {
                    eprintln!("cannot draw to the window: {e}");
                }
            }
            WindowEvent::Resized(size) => match &self.screen {
                Some((window, Screen::Software(_))) => window.request_redraw(),
                Some((_, Screen::Gpu(send))) => {
                    if size.width > 0 && size.height > 0 {
                        // Only fails once the renderer has ended.
                        let _ = send.send(Target::Size(size.width, size.height));
                    }
                }
                None => {}
            },
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some((_, Screen::Gpu(send))) = &self.screen {
                    let _ = send.send(Target::ScaleFactor(scale_factor));
                }
            }
            // A key released while another window has the keyboard is never reported.
            WindowEvent::Focused(false) => {
                self.mouse_left = false;
                self.mouse_right = false;
                self.key_stick_dirs = 0;
                devices::release_buttons();
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos = (position.x, position.y);
                if self.mouse_left || self.mouse_right {
                    self.sync_mouse_touch();
                }
            }
            WindowEvent::MouseInput { state, button, .. } if self.mouse_touch => {
                let down = state == ElementState::Pressed;
                match button {
                    MouseButton::Left => {
                        self.mouse_left = down;
                        self.sync_mouse_touch();
                    }
                    MouseButton::Right => {
                        self.mouse_right = down;
                        self.sync_mouse_touch();
                    }
                    _ => {}
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, .. } if !event.repeat => {
                if let PhysicalKey::Code(key) = event.physical_key {
                    let down = event.state == ElementState::Pressed;
                    let key_name = format!("{key:?}");
                    if down && key_name == "F6" {
                        crate::mods::toggle_custom_songs();
                        return;
                    }
                    if down && key_name == "F10" {
                        toggle_fps_overlay();
                        return;
                    }
                    if down && key_name == "F12" {
                        divax_boot::capture::dump_next_frame();
                        return;
                    }
                    if crate::mods::has_active_scene() {
                        crate::mods::handle_key(&key_name, down);
                        return;
                    }
                    if let Some(button) = self.keys.get(&key_name).copied() {
                        self.press(button, down);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Dynamic resolution, the way consoles do it: keep every supported game at a 60 FPS target
/// whenever dynamic resolution is on. The native scale is the rule and a lower one the
/// exception; menus and gameplay both adapt, so a heavy scene does not drop below 60 FPS.
///
/// - Down as soon as the measured render work (GPU/CPU) or the actual interval between frames
///   stays over the 60 FPS budget, straight to the scale the pixel model gives.
/// - Up only after a higher scale has been predicted to fit with comfortable headroom for a
///   while, so scenes do not oscillate between sharpness and frame drops.
#[derive(Default)]
struct Pacer {
    /// Smoothed render work (GPU/CPU) per frame.
    average: f32,
    /// Smoothed interval between frames handed over by the game (real pacing/FPS).
    frame_average: f32,
    frames: u32,
    started: Option<Instant>,
    slow_since: Option<Instant>,
    fast_since: Option<Instant>,
    /// Measured work per quarter-step scale, and when.
    seen: BTreeMap<u32, (f32, Instant)>,
    /// Decaying count of frames that crossed a vsync deadline (micro-stutters).
    drops: u32,
}

impl Pacer {
    /// The frame's budget at 60 FPS, and the share of it the renderer should aim for.
    const BUDGET: f32 = 1.0 / 60.0;
    /// Render work over this share of the budget for a sustained moment: step down gently.
    const HIGH: f32 = 0.97;
    /// Actual frame interval over this share: sustained dropped frames.
    const GAP_HIGH: f32 = 1.18;
    /// Aim of a step down: keep the picture sharp (targeting 1080p @ 60 FPS on capable GPUs).
    const AIM: f32 = 0.90;
    /// The most a step up may be predicted to take: leave headroom while climbing back steadily.
    const UP: f32 = 0.85;
    /// What a measured scale stays good for: scenes change.
    const MEMORY: Duration = Duration::from_secs(60);
    /// Headroom required before stepping back up.
    const UP_HOLD: Duration = Duration::from_millis(1200);

    fn budget() -> f32 {
        static ENV_MS: std::sync::OnceLock<Option<f32>> = std::sync::OnceLock::new();
        let env = *ENV_MS.get_or_init(|| {
            std::env::var("DIVAX_DRS_BUDGET_MS")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|ms| (2.0..=100.0).contains(ms))
                .map(|ms| ms / 1000.0)
        });
        if let Some(ms) = env {
            return ms;
        }
        // Only target an 8.33 ms budget when the user explicitly selects 120 FPS (or higher).
        // For 60 FPS and unlimited mode (0), optimize around a balanced 1080p @ 60 FPS budget so
        // Intel UHD and mid-range GPUs do not collapse resolution trying to hit an unreachable 120.
        match divax_boot::devices::target_fps() {
            120 => 1.0 / 120.0,
            fps if fps > 60 => 1.0 / fps as f32,
            _ => Self::BUDGET,
        }
    }

    /// Settle again after a change: the time is judged afresh at the new scale.
    fn restart(&mut self) {
        self.average = 0.0;
        self.frame_average = 0.0;
        self.frames = 0;
        self.started = None;
        self.slow_since = None;
        self.fast_since = None;
        self.drops = 0;
    }

    /// Predicted render work at `to` from `seconds` at `from`: the measured time at `to` when
    /// fresh (never less than the pixel model), else the pixel model.
    fn predict(&self, seconds: f32, from: u32, to: u32, now: Instant) -> f32 {
        let pixels = seconds * (to as f32 / from as f32).powi(2);
        match self.seen.get(&to) {
            Some(&(t, at)) if now - at < Self::MEMORY => t.max(pixels),
            _ => pixels,
        }
    }

    /// The quarter-step render scale to change to, if any (`MIN_SCALE_Q..=ceiling_q`).
    /// `seconds`: measured render work; `frame_seconds`: interval between frames (0 if unknown).
    fn step_q(
        &mut self,
        seconds: f32,
        frame_seconds: f32,
        scale_q: u32,
        ceiling_q: u32,
    ) -> Option<u32> {
        let min = divax_core::resolution::MIN_SCALE_Q;
        let budget = Self::budget();
        let now = Instant::now();
        let started = *self.started.get_or_insert(now);
        self.frames += 1;
        let alpha = if self.frames < 4 {
            0.5
        } else if self.frames < 12 {
            0.25
        } else {
            0.12
        };
        // One wild frame (a scene load, a stall) must not move the average by more
        // than a sustained overload would: cap its say at 2.5× the budget.
        let seconds = seconds.min(budget * 2.5);
        self.average += (seconds - self.average) * alpha;
        if frame_seconds > 0.0 {
            let gap = frame_seconds.min(budget * 3.0);
            self.frame_average += (gap - self.frame_average) * alpha;
        }
        // Shader compilation, scene loads and the change itself spike: judge once settled.
        if self.frames < 10 || now - started < Duration::from_millis(450) {
            return None;
        }
        // A frame that took over 1.5 budgets missed a vsync. Sporadic spikes decay away; only a
        // sustained stream of GPU-bound misses asks to lower resolution.
        if frame_seconds > budget * 1.5 {
            self.drops = self.drops.saturating_add(2);
        } else if frame_seconds > 0.0 {
            self.drops = self.drops.saturating_sub(1);
        }
        let average = self.average;
        let frame_average = self.frame_average;
        self.seen.insert(scale_q, (average, now));
        let work_slow = average > budget * Self::HIGH;
        // If GPU/render work is comfortably below 75% of budget, the slowdown is CPU-bound;
        // lowering resolution will not fix it and only blurs the image.
        let gpu_busy = average > budget * 0.75;
        let frame_slow = gpu_busy && frame_average > budget * Self::GAP_HIGH;
        let drop_slow = gpu_busy && self.drops >= 6;
        let slow = work_slow || frame_slow || drop_slow;
        self.slow_since = if slow { self.slow_since.or(Some(now)) } else { None };
        let severe = average > budget * 1.35 || (gpu_busy && frame_average > budget * 1.45);
        let patience = if severe { 0.25 } else { 0.50 };
        if scale_q > min
            && self.slow_since.is_some_and(|t| (now - t).as_secs_f32() >= patience)
        {
            // Step down gently (at most 1 quarter-step, or 2 when severely overloaded) instead of
            // plunging straight to the floor on a transient heavy scene.
            let max_step = if severe { 2 } else { 1 };
            let floor = scale_q.saturating_sub(max_step).max(min);
            let basis = average.max(if frame_slow || drop_slow {
                budget * Self::HIGH
            } else {
                0.0
            });
            let factor = (budget * Self::AIM / basis).sqrt();
            let next = ((scale_q as f32 * factor) as u32).clamp(floor, scale_q - 1);
            self.restart();
            return Some(next);
        }
        // Up: one quarter-step at a time, once the higher scale is predicted to stay
        // comfortably inside the budget for a sustained moment.
        let up = (scale_q + 1..=ceiling_q)
            .find(|&q| self.predict(average, scale_q, q, now) <= budget * Self::UP);
        self.fast_since = if up.is_some() { self.fast_since.or(Some(now)) } else { None };
        if let Some(next) = up
            && self.fast_since.is_some_and(|t| now - t >= Self::UP_HOLD)
        {
            self.restart();
            return Some(next);
        }
        None
    }
}

/// Problems the renderer met, each reported once.
#[derive(Default)]
struct Notes(BTreeSet<String>);

impl Notes {
    fn add(&mut self, frame: u64, what: &str) {
        if self.0.insert(what.to_string()) {
            let msg = format!("[window] frame {frame}: {what}");
            eprintln!("{msg}");
            #[cfg(target_vendor = "uwp")]
            divax_xbone::log::line(&msg);
        }
    }
}

/// With `DIVAX_WINDOW_DIR`, shown frames are also written there.
fn dump(dir: &Path, frame: u64, (width, height, rgb): (u32, u32, &[u8])) {
    let file = dir.join(format!("window_{frame:06}.png"));
    let written = divax_engine::png::encode(width, height, rgb)
        .and_then(|b| std::fs::create_dir_all(dir).and_then(|()| std::fs::write(file, b)));
    if let Err(e) = written {
        eprintln!("[window] {e}");
    }
}

/// Render the frames the game draws, for ever.
fn render(frames: &Receiver<LiveFrame>, send: impl Fn(Shown), dir: Option<&Path>) {
    let mut renderer = divax_engine::raster::Renderer::default();
    let mut notes = Notes::default();
    divax_boot::capture::request_live_min(2);
    loop {
        let Ok(mut live) = frames.recv() else { return };
        while let Ok(newer) = frames.try_recv() {
            live = newer;
        }
        divax_boot::capture::request_live_min(2);
        let started = Instant::now();
        let outcome = renderer.render(&live.frame, &live);
        for what in outcome.notes.keys() {
            notes.add(live.frame.index, what);
        }
        let Some(surface) = renderer.surfaces.get(&live.frame.displayed) else {
            continue;
        };
        let (width, height, rgb) = surface.rgb8();
        if let Some(dir) = dir {
            dump(dir, live.frame.index, (width, height, &rgb));
        }
        let pixels = rgb
            .as_chunks::<3>()
            .0
            .iter()
            .map(|c| u32::from_be_bytes([0, c[0], c[1], c[2]]))
            .collect();
        send(Shown {
            frame: live.frame.index,
            seconds: started.elapsed().as_secs_f32(),
            scale: 1,
            scale_q: 4,
            in_song: false,
            picture: Some(Picture {
                width,
                height,
                pixels,
            }),
        });
    }
}

/// The most frames drawn without being shown before the newest: capped at 1 to prevent
/// multi-frame input/display latency backlogs.
const MAX_BEHIND: usize = 3;

/// How many frames behind the newest are drawn so bounded-channel frames never lose offscreen
/// updates. `DIVAX_MAX_BEHIND=<n>` overrides it.
fn max_behind(_gpu: Option<f32>) -> usize {
    static SET: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    if let Some(n) = *SET.get_or_init(|| {
        std::env::var("DIVAX_MAX_BEHIND")
            .ok()
            .and_then(|v| v.parse().ok())
    }) {
        return n;
    }
    MAX_BEHIND
}

/// [`render`] on the GPU, into the window's layer.
/// The app is in the background (iOS/Android lifecycle): the renderer hands frames straight
/// back instead of asking the layer for drawables and presenting, which can block while the
/// app is not visible and stall the guest's frame queue.
static BACKGROUNDED: AtomicBool = AtomicBool::new(false);

/// Tell the renderer whether the app is in the background.
pub fn set_backgrounded(on: bool) {
    BACKGROUNDED.store(on, Ordering::Release);
}

fn backgrounded() -> bool {
    BACKGROUNDED.load(Ordering::Acquire)
}

pub fn render_gpu(
    frames: &Receiver<LiveFrame>,
    target: &Receiver<Target>,
    send: impl Fn(Shown),
    dir: Option<&Path>,
    options: WindowOptions,
) -> Result<(), String> {
    divax_boot::devices::boost_realtime_thread();
    // The last physical core: the guest main thread owns the first, and the
    // render thread sharing either's core (or an SMT sibling of it) is what
    // used to slip guest frames by a whole refresh.
    divax_boot::pin_to(usize::MAX);
    let mut renderer = divax_gpu::Renderer::new()?;
    // Cached secondary-program results name programs by address: none from an earlier renderer.
    divax_engine::raster::forget_secondary();
    // The GPU reads the game's memory in place where the backend can (Metal; Vulkan with
    // `VK_EXT_external_memory_host`): no frame data is copied. `DIVAX_COPY_FRAMES=1` copies each
    // frame's data instead.
    let direct = renderer.can_read_guest()
        && std::env::var_os("DIVAX_COPY_FRAMES").is_none_or(|v| v == "0");
    if direct {
        divax_boot::capture::enable_direct();
        renderer.on_completed(divax_boot::capture::frame_done);
    }
    let display = divax_core::display::DisplayInfo::primary_or_fallback();
    // A chosen render resolution holds whatever the window's size.
    let chosen_q = options
        .render_size
        .map(|(w, h)| divax_core::resolution::native_scale_q(w, h));
    let initial_scale_q = if let Some(q) = chosen_q {
        q
    } else if cfg!(any(target_os = "android", target_os = "ios", target_vendor = "uwp")) {
        // Handheld and console windows are full screen from the start.
        divax_core::resolution::native_scale_q(display.width_px, display.height_px)
    } else {
        // The window is created at this scale on desktop (see `App::resumed`),
        // so the picture is pixel-matched rather than upscaled from a smaller
        // render. A later resize follows the window (`Target::Size` below).
        divax_core::resolution::window_scale_q(&display, 0.8)
    };
    renderer.set_scale_q(initial_scale_q);
    // The window, when it comes while the shaders are built (a phone shows a loading screen in
    // it), and the sizes it was given meanwhile.
    #[cfg_attr(not(any(target_os = "android", target_os = "ios")), allow(unused_mut))]
    let mut layer: Option<divax_gpu::WindowLayer> = None;
    #[cfg_attr(not(any(target_os = "android", target_os = "ios")), allow(unused_mut))]
    let mut early: Vec<Target> = Vec::new();
    // Every shader variant seen before (and the seed list) is compiled now, not mid-frame.
    if let Some(dir) = crate::shader_cache_dir() {
        let started = Instant::now();
        renderer.set_shader_cache(&dir);
        // Phones' shader compilers are slow: say how far it is, every few seconds.
        let mut last = Instant::now();
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let mut drawn: Option<Instant> = None;
        let ready = renderer.warm_with(crate::shader_seed(), |_renderer, done, all| {
            if last.elapsed() > Duration::from_secs(3) {
                last = Instant::now();
                eprintln!(
                    "[window] shader cache: {done} of {all} ({:.0} s)",
                    started.elapsed().as_secs_f32()
                );
            }
            #[cfg(any(target_os = "android", target_os = "ios"))]
            loading_screen(_renderer, target, (&mut layer, &mut early), &mut drawn, (done, all));
        });
        let msg = format!(
            "[window] shader cache: {ready} variants ready ({:.2} s)",
            started.elapsed().as_secs_f32()
        );
        eprintln!("{msg}");
        #[cfg(target_vendor = "uwp")]
        divax_xbone::log::line(&msg);
    }
    shaders_ready();
    let gpu_msg = format!(
        "[window] GPU: {} ({}) · scale {} · vsync {}",
        renderer.device_name(),
        divax_gpu::api_name(),
        divax_core::resolution::format_scale_q(renderer.scale_q()),
        if options.vsync { "on" } else { "off" }
    );
    eprintln!("{gpu_msg}");
    #[cfg(target_vendor = "uwp")]
    divax_xbone::log::line(&gpu_msg);
    let mut notes = Notes::default();
    let mut layer = match layer {
        Some(layer) => Some(layer),
        None => loop {
            match target.recv() {
                Ok(Target::Layer(layer)) => break Some(layer),
                Ok(Target::Size(..) | Target::ScaleFactor(..)) => {}
                Ok(Target::Lost(done)) => {
                    let _ = done.send(());
                }
                Ok(Target::ResetDevice(done)) => {
                    let _ = done.send(());
                }
                Err(_) => return Ok(()),
            }
        },
    };
    if let Some(layer) = &layer {
        layer.set_vsync(options.vsync);
    }
    // With VSync, the game's frames start in step with the display's vertical blanks.
    divax_boot::devices::set_vsync(options.vsync);
    divax_gpu::on_presented(divax_boot::devices::note_presented);
    let every = std::env::var("DIVAX_WINDOW_EVERY")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1);
    let mut ceiling_q = initial_scale_q;
    // A present failed with a removed device (Xbox suspend took it): reset at
    // the top of the next frame, as a ResetDevice message would.
    let mut reset_pending = false;
    macro_rules! reset_device {
        ($renderer:ident, $layer:ident, $ceiling:expr, $direct:expr) => {{
            $renderer.finish();
            if let Some(l) = &mut $layer {
                l.reset_swapchain();
            }
            drop($renderer);
            divax_gpu::reset_context();
            $renderer = divax_gpu::Renderer::new()?;
            divax_engine::raster::forget_secondary();
            $renderer.set_scale_q($ceiling);
            if let Some(dir) = crate::shader_cache_dir() {
                $renderer.set_shader_cache(&dir);
            }
            if $direct {
                $renderer.on_completed(divax_boot::capture::frame_done);
            }
            #[cfg(target_vendor = "uwp")]
            divax_xbone::log::line("[xbone] GPU device recreated");
        }};
    }
    let mut pacer = Pacer::default();
    let mut last_made: Option<Instant> = None;
    let mut last_frame_made: Option<Instant> = None;
    let mut suspended = false;
    // Low-frequency frame health line in the phone log: cadence, spikes, CPU/GPU waits.
    let log_stats = cfg!(target_os = "ios")
        || std::env::var_os("DIVAX_LOG_FPS").is_some_and(|v| v != "0");
    let mut stats_started = Instant::now();
    let mut stats_frames = 0u32;
    let mut stats_sum_ms = 0.0f64;
    let mut stats_max_ms = 0.0f64;
    let mut stats_late = 0u32;
    let mut stats_cpu_max_ms = 0.0f64;
    let mut stats_gpu_max_ms = 0.0f64;
    let mut stats_wait_max_ms = 0.0f64;
    // Keep 2 requested frames ahead so the guest records frame N+1 while frame N renders,
    // preventing alternating dropped frames (~30.1 fps) and swapchain flicker.
    divax_boot::capture::request_live_min(2);
    loop {
        let Ok(mut live) = frames.recv() else {
            return Ok(());
        };
        if backgrounded() {
            // The app is not visible: never block on a drawable or present. Wait for work
            // already committed, then hand the guest's frames straight back so it keeps running
            // (and can open its pause menu) until iOS suspends it; timing restarts cleanly when
            // it returns.
            if !suspended {
                renderer.finish();
            }
            suspended = true;
            divax_boot::capture::frame_done(live.frame.index);
            while let Ok(newer) = frames.try_recv() {
                divax_boot::capture::frame_done(newer.frame.index);
            }
            divax_boot::capture::request_live_min(2);
            let pending: Vec<Target> = early.drain(..).chain(target.try_iter()).collect();
            for told in pending {
                match told {
                    Target::Lost(done) => {
                        renderer.finish();
                        layer = None;
                        let _ = done.send(());
                    }
                    Target::ResetDevice(done) => {
                        let _ = done.send(());
                    }
                    Target::Layer(new) => {
                        new.set_vsync(options.vsync);
                        layer = Some(new);
                    }
                    other => early.push(other),
                }
            }
            continue;
        }
        if suspended {
            suspended = false;
            last_made = None;
            last_frame_made = None;
            pacer = Pacer::default();
        }
        if reset_pending {
            #[cfg(windows)]
            reset_device!(renderer, layer, ceiling_q, direct);
            reset_pending = false;
        }
        // Frames that came while the last was drawn and shown (the display holds presents to its
        // rate; a song may run at 120 or 240) are drawn too, not shown: the game draws some
        // layers only when they change, and a frame left out lost them (a flickering header, a
        // white background). Only the newest is presented. Far behind, the oldest go undrawn.
        let mut behind = Vec::new();
        while let Ok(newer) = frames.try_recv() {
            behind.push(std::mem::replace(&mut live, newer));
        }
        let frame_seconds = last_frame_made
            .map(|last| live.made.saturating_duration_since(last).as_secs_f32())
            .unwrap_or(0.0);
        last_frame_made = Some(live.made);
        let undrawn = behind
            .len()
            .saturating_sub(max_behind(renderer.gpu_seconds()));
        for old in behind.drain(..undrawn) {
            // The engine may reuse its memory.
            divax_boot::capture::frame_done(old.frame.index);
        }
        if direct
            && !renderer.has_guest()
            && let Some((base, size)) = divax_boot::capture::guest_region()
        {
            match renderer.set_guest(base, size, divax_boot::capture::texture_version) {
                // The driver may hold the pages it reads: freed guest memory keeps them.
                Ok(()) => {
                    divax_rt::memory::keep_released_pages();
                    eprintln!("[window] the GPU reads the game's memory in place (no frame copies)");
                }
                Err(e) => eprintln!("[window] {e}"),
            }
        }
        let drew = behind.len();
        for old in behind {
            let outcome = renderer.render(&old.frame, &old);
            for what in outcome.notes.keys() {
                notes.add(old.frame.index, what);
            }
        }
        divax_boot::capture::request_live_min(2);
        for told in early.drain(..).chain(target.try_iter()) {
            if let Target::ResetDevice(done) = told {
                #[cfg(windows)]
                reset_device!(renderer, layer, ceiling_q, direct);
                let _ = done.send(());
                continue;
            }
            if let Target::Lost(done) = told {
                // Nothing may still draw into the old window's images.
                renderer.finish();
                layer = None;
                let _ = done.send(());
                continue;
            }
            if let Target::Layer(new) = told {
                new.set_vsync(options.vsync);
                layer = Some(new);
                continue;
            }
            if let (Target::ScaleFactor(scale), Some(layer)) = (&told, &layer) {
                layer.set_scale_factor(*scale);
                continue;
            }
            if let (Target::Size(width, height), Some(layer)) = (told, &layer) {
                if width > 0 && height > 0 {
                    layer.resize(width, height);
                    let new_ceiling = chosen_q.unwrap_or_else(|| {
                        divax_core::resolution::native_scale_q(width, height)
                    });
                    if new_ceiling != ceiling_q {
                        ceiling_q = new_ceiling;
                        // Dynamic resolution keeps a lower scale it already uses and lets the
                        // pacer climb again; without it the window size is followed directly.
                        if renderer.scale_q() > ceiling_q || !options.dynamic_resolution {
                            renderer.set_scale_q(ceiling_q);
                        }
                        pacer = Pacer::default();
                    }
                }
            }
        }
        let Some(layer) = layer.as_mut() else {
            // No window to show it in: the game goes on, its frames are handed back.
            divax_boot::capture::frame_done(live.frame.index);
            continue;
        };
        {
            let mod_ov = OVERLAY_HOOK.get().and_then(|hook| hook());
            let fps_ov = fps_overlay_cached();
            let final_ov = match (mod_ov, fps_ov) {
                (Some(base), Some(top)) => {
                    Some(std::sync::Arc::new(divax_engine::screen::composite_overlay(&base, &top)))
                }
                (Some(base), None) => Some(base),
                (None, Some(top)) => Some(top),
                (None, None) => None,
            };
            renderer.set_overlay(final_ov);
        }
        let started = Instant::now();
        let (index, shown) = (live.frame.index, live.frame.displayed);
        let outcome = if let Some(dir) = dir {
            if every > 1 {
                let (outcome, presented) =
                    renderer.render_and_present(&live.frame, &live, shown, layer);
                for what in outcome.notes.keys() {
                    notes.add(index, what);
                }
                if index.is_multiple_of(every) {
                    match renderer.read(shown) {
                        Ok((w, h, rgb)) => dump(dir, index, (w, h, &rgb)),
                        Err(e) => notes.add(index, &e),
                    }
                }
                if let Err(e) = presented {
                    notes.add(index, &e);
                    continue;
                }
                outcome
            } else {
                let outcome = renderer.render(&live.frame, &live);
                for what in outcome.notes.keys() {
                    notes.add(index, what);
                }
                match renderer.read(shown) {
                    Ok((w, h, rgb)) => dump(dir, index, (w, h, &rgb)),
                    Err(e) => notes.add(index, &e),
                }
                if let Err(e) = renderer.present(shown, layer) {
                    notes.add(index, &e);
                    continue;
                }
                outcome
            }
        } else {
            let (outcome, presented) =
                renderer.render_and_present(&live.frame, &live, shown, layer);
            for what in outcome.notes.keys() {
                notes.add(index, what);
            }
            if let Err(e) = presented {
                notes.add(index, &e);
                // The device is gone (Xbox suspend): rebuild it next frame
                // instead of failing every present from here on.
                #[cfg(windows)]
                if e.contains("887A0005") || e.contains("887A0006") || e.contains("887A0007") {
                    reset_pending = true;
                }
                continue;
            }
            outcome
        };
        let seconds = started.elapsed().as_secs_f32();
        let (wgpu, wimg) = divax_gpu::last_waits().unwrap_or((0.0, 0.0));
        let cpu_work = (seconds - (wgpu + wimg) * 0.001).max(0.0);
        let gpu_seconds = renderer.gpu_seconds();
        let work_secs = gpu_seconds.unwrap_or(cpu_work).max(cpu_work);
        divax_boot::devices::note_render_time((work_secs * 1e9) as u64);
        if log_stats {
            stats_frames += 1;
            let gap_ms = frame_seconds as f64 * 1000.0;
            stats_sum_ms += gap_ms;
            stats_max_ms = stats_max_ms.max(gap_ms);
            if frame_seconds > 1.5 / 60.0 {
                stats_late += 1;
            }
            stats_cpu_max_ms = stats_cpu_max_ms.max(cpu_work as f64 * 1000.0);
            stats_gpu_max_ms =
                stats_gpu_max_ms.max(gpu_seconds.unwrap_or(0.0) as f64 * 1000.0);
            stats_wait_max_ms = stats_wait_max_ms.max(f64::from(wgpu.max(wimg)));
            if stats_started.elapsed() >= Duration::from_secs(5) && stats_frames > 0 {
                eprintln!(
                    "[perf] {} frames in {:.1} s · avg {:.1} ms · max {:.1} ms · late {} · cpu max {:.1} ms · gpu max {:.1} ms · wait max {:.1} ms · scale {}",
                    stats_frames,
                    stats_started.elapsed().as_secs_f32(),
                    stats_sum_ms / f64::from(stats_frames),
                    stats_max_ms,
                    stats_late,
                    stats_cpu_max_ms,
                    stats_gpu_max_ms,
                    stats_wait_max_ms,
                    divax_core::resolution::format_scale_q(renderer.scale_q()),
                );
                stats_started = Instant::now();
                stats_frames = 0;
                stats_sum_ms = 0.0;
                stats_max_ms = 0.0;
                stats_late = 0;
                stats_cpu_max_ms = 0.0;
                stats_gpu_max_ms = 0.0;
                stats_wait_max_ms = 0.0;
            }
        }
        // With `DIVAX_TRACE_FRAMES=1`, each frame's timeline: how long after the last one the game
        // handed it over, how long it waited for this thread, how long drawing and presenting it
        // took here, and the GPU's time for a frame. A frame missed on screen shows which of them
        // ran late.
        if trace_frames() {
            let made = live.made;
            eprintln!(
                "[frames] {index}: every {:.1} ms · waited {:.1} ms · drawn {:.1} ms · GPU {} · drew {drew} behind",
                last_made.map_or(0.0, |last| made.duration_since(last).as_secs_f64() * 1000.0),
                started.duration_since(made).as_secs_f64() * 1000.0,
                seconds * 1000.0,
                renderer.gpu_seconds().map_or("?".into(), |s| format!("{:.1} ms", s * 1000.0)),
            );
            last_made = Some(made);
        }
        // With `DIVAX_TRACE_AUDIO`: how long a frame takes from the game handing it over to
        // the screen, to set against the sound's "heard after".
        if index.is_multiple_of(120) && std::env::var_os("DIVAX_TRACE_AUDIO").is_some() {
            let shown = divax_gpu::present_latency().unwrap_or(0.0);
            eprintln!(
                "[video] frame {index}: drawn in {:.1} ms, on screen {:.1} ms later ({:.1} ms after the game made it)",
                seconds * 1000.0,
                shown * 1000.0,
                (started.duration_since(live.made).as_secs_f64() + f64::from(seconds) + shown)
                    * 1000.0
            );
        }
        // Shaders compiled in the middle of the game are what the shader cache is for: with
        // `DIVAX_LOG_FPS`, each frame that had to compile one is reported with its time.
        if outcome.compiled > 0 && std::env::var_os("DIVAX_LOG_FPS").is_some_and(|v| v != "0") {
            eprintln!(
                "[window] frame {index}: compiled {} shaders/pipelines ({:.1} ms)",
                outcome.compiled,
                seconds * 1000.0
            );
        }
        // Dynamic resolution, when on (always on Android, iOS and Xbox One, a setting elsewhere),
        // adapts in every scene of every supported game. It holds a 60 FPS target by lowering
        // the internal scale while the measured work or the actual interval between frames
        // stays over budget, and climbs back once the higher scale has headroom.
        let movie = divax_boot::video::playing();
        let in_song = divax_rt::system::song_playing() && !movie;
        if !options.dynamic_resolution {
            if renderer.scale_q() != ceiling_q {
                eprintln!(
                    "[window] native resolution restored: {} → {}",
                    divax_core::resolution::format_scale_q(renderer.scale_q()),
                    divax_core::resolution::format_scale_q(ceiling_q),
                );
                renderer.set_scale_q(ceiling_q);
            }
            pacer = Pacer::default();
        } else if outcome.compiled > 0 {
            // A pipeline compiled this frame spikes the measured time without saying
            // anything about the scene's sustained load: judge the scale on clean
            // frames only, both timers restarted from now.
            pacer.slow_since = None;
            pacer.fast_since = None;
        } else {
            let work = pacer.average;
            let gap = pacer.frame_average;
            if let Some(next_q) =
                pacer.step_q(work_secs, frame_seconds, renderer.scale_q(), ceiling_q)
            {
                eprintln!(
                    "[window] dynamic resolution: {} → {} (work {:.1} ms: cpu {:.1}, gpu {}; frame {:.1} ms)",
                    divax_core::resolution::format_scale_q(renderer.scale_q()),
                    divax_core::resolution::format_scale_q(next_q),
                    work * 1000.0,
                    cpu_work * 1000.0,
                    gpu_seconds.map_or("?".into(), |s| format!("{:.1} ms", s * 1000.0)),
                    gap * 1000.0,
                );
                renderer.set_scale_q(next_q);
            }
        }
        send(Shown {
            frame: index,
            seconds,
            scale: renderer.scale(),
            scale_q: renderer.scale_q(),
            in_song,
            picture: None,
        });
    }
}

/// The loading screen while the shader cache is built (`done` of `all` variants): takes the
/// window when it comes, and redraws at most ten times a second.
#[cfg(any(target_os = "android", target_os = "ios"))]
fn loading_screen(
    #[cfg(target_os = "android")] renderer: &mut divax_gpu::WarmRenderer<'_>,
    #[cfg(target_os = "ios")] renderer: &mut divax_gpu::Renderer,
    target: &Receiver<Target>,
    (layer, early): (&mut Option<divax_gpu::WindowLayer>, &mut Vec<Target>),
    drawn: &mut Option<Instant>,
    (done, all): (usize, usize),
) {
    for told in target.try_iter() {
        match told {
            Target::Layer(new) => *layer = Some(new),
            Target::Lost(gone) => {
                renderer.finish();
                *layer = None;
                let _ = gone.send(());
            }
            Target::ResetDevice(done) => {
                let _ = done.send(());
            }
            Target::Size(width, height) => {
                if width > 0 && height > 0 {
                    if let Some(layer) = layer.as_mut() {
                        layer.resize(width, height);
                    }
                    early.push(Target::Size(width, height));
                }
            }
            Target::ScaleFactor(scale) => {
                if let Some(layer) = layer.as_mut() {
                    layer.set_scale_factor(scale);
                }
            }
        }
    }
    let last = done == all;
    if drawn.is_some_and(|t| t.elapsed() < Duration::from_millis(100)) && !last {
        return;
    }
    let Some(layer) = layer.as_mut() else { return };
    *drawn = Some(Instant::now());
    // A stale swapchain is made again by the renderer; the next update draws into it.
    let _ = renderer.present_picture(layer, |width, height| {
        loading_hook(width, height, done, all)
            .unwrap_or_else(|| vec![22u8; width as usize * height as usize * 4])
    });
}

/// Set once the shader cache is built: a phone's game starts only then, so the shader compiler
/// has every core to itself and the game never waits on a shader.
static SHADERS_READY: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());

/// The platform/mod entry registers how to fetch the overlay picture (Android touch controls,
/// desktop/mod custom scenes); the window draws what it returns.
static OVERLAY_HOOK: std::sync::OnceLock<fn() -> Option<std::sync::Arc<divax_gpu::Overlay>>> =
    std::sync::OnceLock::new();
static SHOW_FPS_OVERLAY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
static OVERLAY_FPS_BITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static OVERLAY_MS_BITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Toggle the translucent top-right in-game FPS overlay (`F10`).
pub fn toggle_fps_overlay() -> bool {
    let next = !SHOW_FPS_OVERLAY.load(std::sync::atomic::Ordering::Relaxed);
    SHOW_FPS_OVERLAY.store(next, std::sync::atomic::Ordering::Relaxed);
    next
}

/// Cached top-right FPS overlay, rebuilt only when the rounded FPS or 0.1 ms value changes.
fn fps_overlay_cached() -> Option<std::sync::Arc<divax_gpu::Overlay>> {
    static INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        if std::env::var_os("DIVAX_SHOW_FPS").is_some_and(|v| v == "0") {
            SHOW_FPS_OVERLAY.store(false, std::sync::atomic::Ordering::Relaxed);
        }
    });
    if !SHOW_FPS_OVERLAY.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let fps = f32::from_bits(OVERLAY_FPS_BITS.load(std::sync::atomic::Ordering::Relaxed));
    let ms = f32::from_bits(OVERLAY_MS_BITS.load(std::sync::atomic::Ordering::Relaxed));
    if fps <= 0.0 || !fps.is_finite() {
        return None;
    }
    let key = (
        fps.round().clamp(0.0, 999.0) as u32,
        (ms * 10.0).round().clamp(0.0, 9999.0) as u32,
    );
    static CACHE: std::sync::Mutex<Option<((u32, u32), std::sync::Arc<divax_gpu::Overlay>)>> =
        std::sync::Mutex::new(None);
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((k, ov)) = guard.as_ref()
        && *k == key
    {
        return Some(ov.clone());
    }
    let ov = std::sync::Arc::new(divax_engine::screen::fps_overlay(fps, ms));
    *guard = Some((key, ov.clone()));
    Some(ov)
}

static LOADING_HOOK: std::sync::OnceLock<fn(u32, u32, usize, usize) -> Vec<u8>> =
    std::sync::OnceLock::new();

/// Register the loading-screen renderer (once at startup on platforms that prewarm shaders).
pub fn set_loading_hook(f: fn(u32, u32, usize, usize) -> Vec<u8>) {
    let _ = LOADING_HOOK.set(f);
}

#[cfg(any(target_os = "android", target_os = "ios"))]
fn loading_hook(width: u32, height: u32, done: usize, all: usize) -> Option<Vec<u8>> {
    LOADING_HOOK
        .get()
        .map(|f| f(width, height, done, all))
}

/// Register the overlay provider (once at startup).
pub fn set_overlay_hook(f: fn() -> Option<std::sync::Arc<divax_gpu::Overlay>>) {
    let _ = OVERLAY_HOOK.set(f);
}

#[allow(dead_code)]
fn overlay_hook() -> Option<std::sync::Arc<divax_gpu::Overlay>> {
    OVERLAY_HOOK.get().and_then(|f| f())
}

/// Custom platform window-loop runner (used by native iOS UIKit host).
pub type WindowRunner = fn(
    WindowOptions,
    &divax_core::InputSettings,
    Box<dyn FnOnce() -> u8 + Send>,
) -> !;

static WINDOW_RUNNER: std::sync::OnceLock<WindowRunner> = std::sync::OnceLock::new();

/// Register a custom platform window runner (once at startup before `divax_cli::command`).
pub fn set_window_runner(f: WindowRunner) {
    let _ = WINDOW_RUNNER.set(f);
}

/// Registered custom platform window runner, if any.
pub fn window_runner() -> Option<WindowRunner> {
    WINDOW_RUNNER.get().copied()
}

/// The shader cache is built (or there is none, or the renderer gave up).
pub fn shaders_ready() {
    let (ready, changed) = &SHADERS_READY;
    *ready.lock().unwrap_or_else(|e| e.into_inner()) = true;
    changed.notify_all();
}

/// Wait for [`shaders_ready`].
#[cfg_attr(
    not(any(target_os = "android", target_os = "ios", target_vendor = "uwp")),
    allow(dead_code)
)]
pub fn wait_for_shaders() {
    let (ready, changed) = &SHADERS_READY;
    let mut done = ready.lock().unwrap_or_else(|e| e.into_inner());
    while !*done {
        done = changed.wait(done).unwrap_or_else(|e| e.into_inner());
    }
}

/// Whether each frame's timeline is logged (`DIVAX_TRACE_FRAMES=1`).
fn trace_frames() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_FRAMES").is_some_and(|v| v != "0"))
}

/// Run `guest` on its own thread behind a window. Ends the process: guest threads cannot be
/// stopped from outside.
#[cfg(not(any(target_vendor = "uwp", target_os = "ios")))]
pub fn run(
    options: WindowOptions,
    input: &divax_core::InputSettings,
    guest: impl FnOnce() -> u8 + Send + 'static,
) -> ! {
    let fail = |what: &dyn std::fmt::Display| -> ! {
        eprintln!("cannot open the window: {what}");
        std::process::exit(1)
    };
    let events = match EventLoop::<Event>::with_user_event().build() {
        Ok(e) => e,
        Err(e) => fail(&e),
    };
    divax_gpu::stay_awake();
    divax_native::sound::set_audible(true);
    crate::gamepad::spawn(
        options.gamepad_layout,
        options.deadzone,
        crate::gamepad::Mapping::new(&input.gamepad),
        crate::gamepad::rumble(input),
    );
    let frames = divax_boot::capture::enable_live();
    let shown = events.create_proxy();
    let ended = events.create_proxy();
    let dir = std::env::var_os("DIVAX_WINDOW_DIR").map(PathBuf::from);
    let send = move |picture| {
        // Only fails once the window is gone, and the process with it.
        let _ = shown.send_event(Event::Shown(picture));
    };
    let backend = if options.software || !divax_gpu::AVAILABLE {
        let context = match Context::new(events.owned_display_handle()) {
            Ok(c) => c,
            Err(e) => fail(&e),
        };
        std::thread::spawn(move || render(&frames, send, dir.as_deref()));
        Backend::Software(context)
    } else {
        let (tell, target) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Err(e) = render_gpu(&frames, &target, send, dir.as_deref(), options) {
                eprintln!("[window] cannot render with the GPU ({e}); try --software");
            }
        });
        Backend::Gpu(tell)
    };
    std::thread::spawn(move || {
        let _ = ended.send_event(Event::Ended(guest()));
    });
    let log_fps = std::env::var_os("DIVAX_LOG_FPS").is_some_and(|v| v != "0");
    let (fullscreen, mouse_touch) = (options.fullscreen, options.mouse_touch);
    let mut app = App {
        backend,
        screen: None,
        picture: None,
        last: None,
        last_title: None,
        last_fps_log: None,
        log_fps,
        pace: 0.05,
        exit: 0,
        cursor_pos: (0.0, 0.0),
        mouse_left: false,
        mouse_right: false,
        key_stick_dirs: 0,
        keys: key_map(&input.keyboard),
        script: key_script(),
        script_at: Instant::now(),
        fullscreen,
        mouse_touch,
        modifiers: Default::default(),
    };
    if let Err(e) = events.run_app(&mut app) {
        fail(&e);
    }
    std::process::exit(i32::from(app.exit))
}

#[cfg(test)]
mod tests {
    use winit::keyboard::KeyCode;

    #[test]
    fn a_picture_stretches_to_any_window() {
        assert_eq!(fit(960, 544, (1920, 1088)), (0, 0, 1920, 1088));
        assert_eq!(fit(960, 544, (960, 1000)), (0, 0, 960, 1000));
        assert_eq!(fit(960, 544, (2000, 544)), (0, 0, 2000, 544));
    }

    use super::*;

    #[test]
    fn blitting_stretches_to_fill() {
        let picture = Picture {
            width: 2,
            height: 1,
            pixels: vec![7, 9],
        };
        let mut buffer = vec![1; 4 * 4];
        blit(&picture, &mut buffer, (4, 4));
        let row = [7, 7, 9, 9];
        assert_eq!(buffer, [row, row, row, row].concat());
    }

    #[test]
    fn keys_follow_the_bindings() {
        let keys = key_map(&BTreeMap::new());
        assert_eq!(keys[&format!("{:?}", KeyCode::KeyZ)], "cross");
        assert_eq!(keys[&format!("{:?}", KeyCode::Enter)], "start");
        assert_eq!(keys[&format!("{:?}", KeyCode::Space)], "star");
        assert!(!keys.contains_key(&format!("{:?}", KeyCode::F1)));
        assert_eq!(keys[&format!("{:?}", KeyCode::F11)], "fullscreen");
        for action in keys.values() {
            let special = action.starts_with("st") && *action != "start";
            assert!(
                special || *action == "fullscreen" || devices::button(action) != 0,
                "{action}"
            );
        }
        let mut changed = BTreeMap::new();
        divax_core::bindings::rebind(&mut changed, false, "cross", "KeyM");
        assert_eq!(key_map(&changed)["KeyM"], "cross");
    }

    #[test]
    fn a_key_script_presses_and_releases_in_order() {
        let script = parse_key_script("28:down:0.3, 25:cross, junk, 30:");
        assert_eq!(
            script,
            vec![
                (Duration::from_secs_f32(25.0), "cross".into(), true),
                (Duration::from_secs_f32(25.0) + Duration::from_secs_f32(0.15), "cross".into(), false),
                (Duration::from_secs_f32(28.0), "down".into(), true),
                (Duration::from_secs_f32(28.0) + Duration::from_secs_f32(0.3), "down".into(), false),
            ]
        );
        assert!(parse_key_script("").is_empty());
    }
}
