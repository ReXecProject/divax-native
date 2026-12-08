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
#![cfg_attr(any(target_os = "android", target_vendor = "uwp"), allow(dead_code, unused_imports))]

use divax_boot::capture::LiveFrame;
use divax_boot::devices;
#[cfg(not(target_vendor = "uwp"))]
use softbuffer::{Context, Surface};
use std::collections::{BTreeMap, BTreeSet, HashMap};
#[cfg(not(target_vendor = "uwp"))]
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
#[cfg(not(target_vendor = "uwp"))]
use std::rc::Rc;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
#[cfg(not(target_vendor = "uwp"))]
use winit::application::ApplicationHandler;
#[cfg(not(target_vendor = "uwp"))]
use winit::event::{ElementState, MouseButton, WindowEvent};
#[cfg(not(target_vendor = "uwp"))]
use winit::event_loop::{ActiveEventLoop, EventLoop, OwnedDisplayHandle};
#[cfg(not(target_vendor = "uwp"))]
use winit::keyboard::{KeyCode, PhysicalKey};
#[cfg(not(target_vendor = "uwp"))]
use winit::window::{Window, WindowId};

/// What the other threads tell the window.
enum Event {
    Shown(Shown),
    /// The guest ended, with this to exit with.
    Ended(u8),
}

/// The game's own icon (`sce_sys/icon0.png`), for the window and the taskbar.
static ICON: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Name the game's folder (`app0`), whose icon the window then shows.
pub fn use_icon_of(app0: &Path) {
    let _ = ICON.set(app0.join("sce_sys").join("icon0.png"));
}

/// The window icon, if the game has one that can be read (macOS shows the app's icon instead).
#[cfg(not(target_vendor = "uwp"))]
fn game_icon() -> Option<winit::window::Icon> {
    let file = std::fs::File::open(ICON.get()?).ok()?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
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
    pub scale: u32,
    pub auto_scale: bool,
    pub max_scale: u32,
    pub target_width: u32,
    pub target_height: u32,
    pub vsync: bool,
    pub gamepad_layout: divax_core::GamepadLayout,
    pub deadzone: f32,
    /// Open full screen (borderless, on the current display).
    pub fullscreen: bool,
    /// The mouse acts as the touch screen (left: one finger, right: two).
    pub mouse_touch: bool,
}

pub(crate) struct Shown {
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
pub(crate) enum Target {
    Layer(divax_gpu::WindowLayer),
    Size(u32, u32),
    /// The window is gone (Android: the app went to the background). The renderer lets the
    /// layer go, says so on the channel, and passes frames back undrawn until the next
    /// [`Target::Layer`].
    #[cfg_attr(not(any(target_os = "android", target_vendor = "uwp")), allow(dead_code))]
    Lost(Sender<()>),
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

/// Where a `width`×`height` picture goes in a window, keeping its shape: x, y, width, height.
fn fit(width: u32, height: u32, window: (u32, u32)) -> (u32, u32, u32, u32) {
    let (w, h) = (u64::from(width), u64::from(height));
    let (ww, wh) = (u64::from(window.0), u64::from(window.1));
    let (fw, fh) = if ww * h <= wh * w {
        (ww, ww * h / w)
    } else {
        (wh * w / h, wh)
    };
    let part = |v: u64| v as u32;
    (part((ww - fw) / 2), part((wh - fh) / 2), part(fw), part(fh))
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

#[cfg(not(target_vendor = "uwp"))]
enum Screen {
    Software(Surface<OwnedDisplayHandle, Rc<Window>>),
    Gpu(Sender<Target>),
}

/// How [`App`] makes its [`Screen`].
#[cfg(not(target_vendor = "uwp"))]
enum Backend {
    Software(Context<OwnedDisplayHandle>),
    Gpu(Sender<Target>),
}

#[cfg(not(target_vendor = "uwp"))]
impl Backend {
    fn screen(&self, window: &Rc<Window>) -> Result<Screen, String> {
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

#[cfg(not(target_vendor = "uwp"))]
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
    fullscreen: bool,
    target_width: u32,
    target_height: u32,
    mouse_touch: bool,
    modifiers: winit::keyboard::ModifiersState,
}

pub(crate) fn pointer_to_vita(pos: (f64, f64), win: (u32, u32)) -> (u16, u16) {
    // Through the rectangle the picture is drawn in, whatever the screen fit.
    let [x0, y0, fw, fh] = divax_gfx::screen::place(
        divax_gfx::screen::fit(),
        (960.0, 544.0),
        (f64::from(win.0), f64::from(win.1)),
    );
    if fw < 1.0 || fh < 1.0 {
        return (960, 544);
    }
    let nx = ((pos.0 - x0) / fw).clamp(0.0, 1.0);
    let ny = ((pos.1 - y0) / fh).clamp(0.0, 1.0);
    ((nx * 1919.0).round() as u16, (ny * 1087.0).round() as u16)
}

#[cfg(not(target_vendor = "uwp"))]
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

#[cfg(not(target_vendor = "uwp"))]
impl ApplicationHandler<Event> for App {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.screen.is_some() {
            return;
        }
        // Sized from explicit resolution when fixed, else from the screen with the Vita's aspect.
        let (width, height) = if !self.fullscreen && self.target_width > 0 && self.target_height > 0 {
            if let Some(m) = events.primary_monitor() {
                let sf = m.scale_factor();
                let mon = m.size().to_logical::<f64>(sf);
                let mut lw = f64::from(self.target_width) / sf;
                let mut lh = f64::from(self.target_height) / sf;
                let max_w = mon.width * 0.95;
                let max_h = mon.height * 0.95;
                if lw > max_w || lh > max_h {
                    let k = (max_w / lw).min(max_h / lh);
                    lw = (lw * k).round();
                    lh = (lh * k).round();
                }
                (lw.max(480.0), lh.max(272.0))
            } else {
                (f64::from(self.target_width), f64::from(self.target_height))
            }
        } else {
            events
                .primary_monitor()
                .map(|m| {
                    let logical = m.size().to_logical::<f64>(m.scale_factor());
                    divax_core::resolution::window_size((logical.width, logical.height), 0.8)
                })
                .unwrap_or((960.0, 544.0))
        };
        let mut attributes = Window::default_attributes()
            .with_title(crate::active_game().spec().short_title)
            .with_inner_size(winit::dpi::LogicalSize::new(width, height))
            .with_min_inner_size(winit::dpi::LogicalSize::new(480, 272))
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
                        window.set_title(&format!(
                            "DivaX · {fps:.0} FPS · {:.1} ms · {}",
                            self.pace * 1000.0,
                            divax_core::resolution::format_scale_q(shown.scale_q),
                        ));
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
        match event {
            WindowEvent::CloseRequested => events.exit(),
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.redraw() {
                    eprintln!("cannot draw to the window: {e}");
                }
            }
            WindowEvent::Resized(_size) => match &self.screen {
                Some((window, Screen::Software(_))) => window.request_redraw(),
                Some((_, Screen::Gpu(send))) => {
                    // Only fails once the renderer has ended.
                    let _ = send.send(Target::Size(_size.width, _size.height));
                }
                None => {}
            },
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
                    // F11 everywhere; ⌃⌘F on macOS, Alt+Enter elsewhere.
                    let toggle = key == KeyCode::F11
                        || (cfg!(target_os = "macos")
                            && key == KeyCode::KeyF
                            && self.modifiers.super_key()
                            && self.modifiers.control_key())
                        || (!cfg!(target_os = "macos")
                            && matches!(key, KeyCode::Enter | KeyCode::NumpadEnter)
                            && self.modifiers.alt_key());
                    if toggle {
                        if down && let Some((window, _)) = &self.screen {
                            self.fullscreen = window.fullscreen().is_none();
                            window.set_fullscreen(
                                self.fullscreen
                                    .then_some(winit::window::Fullscreen::Borderless(None)),
                            );
                        }
                        return;
                    }
                    match self.keys.get(&format!("{key:?}")).copied() {
                        Some("star") => devices::set_star_input(false, down),
                        Some("star-double") => devices::set_star_input(true, down),
                        Some("stick-up") => self.update_key_stick(1, down),
                        Some("stick-down") => self.update_key_stick(2, down),
                        Some("stick-left") => self.update_key_stick(4, down),
                        Some("stick-right") => self.update_key_stick(8, down),
                        Some(button) => devices::press_button(button, down),
                        None => {}
                    }
                }
            }
            _ => {}
        }
    }
}

/// Dynamic resolution: one scale down when frames keep missing the frame-rate budget, one up
/// (never past the window's ceiling) when they keep finishing in well under half of it.
#[derive(Default)]
struct Pacer {
    average: f32,
    frames: u32,
    started: Option<Instant>,
    slow_since: Option<Instant>,
    fast_since: Option<Instant>,
}

impl Pacer {
    /// Step quarter-step render scale (`4..=ceiling_q`) to hold target FPS during song gameplay.
    fn step_q(&mut self, seconds: f32, scale_q: u32, ceiling_q: u32) -> Option<u32> {
        let fps = match divax_boot::devices::target_fps() {
            // Menus and songs both pace against the game's own 60 Hz clock when unlimited.
            0 => 60,
            f => f,
        };
        let budget = 1.0 / fps as f32;
        let now = Instant::now();
        let started = *self.started.get_or_insert(now);
        self.frames += 1;
        self.average += (seconds - self.average) * if self.frames < 10 { 0.35 } else { 0.08 };
        // Shader compilation and scene loads spike; judge only after things settle briefly.
        if self.frames < 12 || now - started < Duration::from_millis(500) {
            return None;
        }
        let slow = self.average > budget * 0.96;
        let fast = self.average < budget * 0.72;
        self.slow_since = if slow { self.slow_since.or(Some(now)) } else { None };
        self.fast_since = if fast { self.fast_since.or(Some(now)) } else { None };
        let patience = if self.average > budget * 1.4 { 0.25 } else { 0.6 };
        if self.slow_since.is_some_and(|t| (now - t).as_secs_f32() >= patience)
            && scale_q > divax_core::resolution::MIN_SCALE_Q
        {
            Some(scale_q - 1)
        } else if self.fast_since.is_some_and(|t| now - t >= Duration::from_secs(4))
            && scale_q < ceiling_q
        {
            Some(scale_q + 1)
        } else {
            None
        }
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
    let written = divax_gfx::png::encode(width, height, rgb)
        .and_then(|b| std::fs::create_dir_all(dir).and_then(|()| std::fs::write(file, b)));
    if let Err(e) = written {
        eprintln!("[window] {e}");
    }
}

/// Render the frames the game draws, for ever.
fn render(frames: &Receiver<LiveFrame>, send: impl Fn(Shown), dir: Option<&Path>) {
    let mut renderer = divax_gfx::raster::Renderer::default();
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
const MAX_BEHIND: usize = 1;

/// How many frames behind the newest are drawn, from the GPU's time for a frame: as many as
/// fit in a 60 Hz display's frame with the newest, at most [`MAX_BEHIND`]. A GPU that needs
/// more than 8 ms a frame (a phone) draws none of them: each one drawn is a frame not shown.
/// `DIVAX_MAX_BEHIND=<n>` sets it.
fn max_behind(gpu: Option<f32>) -> usize {
    static SET: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    if let Some(n) = *SET.get_or_init(|| {
        std::env::var("DIVAX_MAX_BEHIND")
            .ok()
            .and_then(|v| v.parse().ok())
    }) {
        return n;
    }
    match gpu {
        Some(g) if g > 0.0 => ((1.0 / 60.0 / g) as usize).saturating_sub(1).min(MAX_BEHIND),
        _ => MAX_BEHIND,
    }
}

/// [`render`] on the GPU, into the window's layer.
pub(crate) fn render_gpu(
    frames: &Receiver<LiveFrame>,
    target: &Receiver<Target>,
    send: impl Fn(Shown),
    dir: Option<&Path>,
    options: WindowOptions,
) -> Result<(), String> {
    divax_boot::devices::boost_realtime_thread();
    let mut renderer = divax_gpu::Renderer::new()?;
    // The GPU reads the game's memory in place where the backend can (Metal; Vulkan with
    // `VK_EXT_external_memory_host`): no frame data is copied. `DIVAX_COPY_FRAMES=1` copies each
    // frame's data instead.
    let direct = renderer.can_read_guest()
        && std::env::var_os("DIVAX_COPY_FRAMES").is_none_or(|v| v == "0");
    if direct {
        divax_boot::capture::enable_direct();
        renderer.on_completed(divax_boot::capture::frame_done);
    }
    let initial_scale_q = if options.auto_scale {
        divax_core::resolution::auto_scale_q(
            &divax_core::display::DisplayInfo::primary_or_fallback(),
            options.max_scale,
        )
    } else {
        (options.scale * divax_core::resolution::SCALE_SUBSTEPS).clamp(
            divax_core::resolution::MIN_SCALE_Q,
            divax_core::resolution::MAX_SCALE_Q,
        )
    };
    renderer.set_scale_q(initial_scale_q);
    // The window, when it comes while the shaders are built (a phone shows a loading screen in
    // it), and the sizes it was given meanwhile.
    #[cfg_attr(not(target_os = "android"), allow(unused_mut))]
    let mut layer: Option<divax_gpu::WindowLayer> = None;
    #[cfg_attr(not(target_os = "android"), allow(unused_mut))]
    let mut early: Vec<Target> = Vec::new();
    // Every shader variant seen before (and the seed list) is compiled now, not mid-frame.
    if let Some(dir) = crate::shader_cache_dir() {
        let started = Instant::now();
        renderer.set_shader_cache(&dir);
        // Phones' shader compilers are slow: say how far it is, every few seconds.
        let mut last = Instant::now();
        #[cfg(target_os = "android")]
        let mut drawn: Option<Instant> = None;
        let ready = renderer.warm_with(crate::shader_seed(), |_renderer, done, all| {
            if last.elapsed() > Duration::from_secs(3) {
                last = Instant::now();
                eprintln!(
                    "[window] shader cache: {done} of {all} ({:.0} s)",
                    started.elapsed().as_secs_f32()
                );
            }
            #[cfg(target_os = "android")]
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
                Ok(Target::Size(..)) => {}
                Ok(Target::Lost(done)) => {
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
    let mut pacer = Pacer::default();
    let mut last_made: Option<Instant> = None;
    // Keep 2 requested frames ahead so the guest records frame N+1 while frame N renders,
    // preventing alternating dropped frames (~30.1 fps) and swapchain flicker.
    divax_boot::capture::request_live_min(2);
    loop {
        let Ok(mut live) = frames.recv() else {
            return Ok(());
        };
        // Frames that came while the last was drawn and shown (the display holds presents to its
        // rate; a song may run at 120 or 240) are drawn too, not shown: the game draws some
        // layers only when they change, and a frame left out lost them (a flickering header, a
        // white background). Only the newest is presented. Far behind, the oldest go undrawn.
        let mut behind = Vec::new();
        while let Ok(newer) = frames.try_recv() {
            behind.push(std::mem::replace(&mut live, newer));
        }
        let undrawn = behind
            .len()
            .saturating_sub(max_behind(renderer.gpu_seconds()));
        for old in behind.drain(..undrawn) {
            // The engine may reuse its memory.
            divax_boot::capture::frame_done(old.frame.index);
        }
        let drew = behind.len();
        for old in behind {
            let outcome = renderer.render(&old.frame, &old);
            for what in outcome.notes.keys() {
                notes.add(old.frame.index, what);
            }
        }
        divax_boot::capture::request_live_min(2);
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
        for told in early.drain(..).chain(target.try_iter()) {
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
            if let (Target::Size(width, height), Some(layer)) = (told, &layer) {
                layer.resize(width, height);
                if options.auto_scale && width > 0 && height > 0 {
                    let info = divax_core::display::DisplayInfo {
                        width_px: width,
                        height_px: height,
                        scale_factor: 1.0,
                    };
                    ceiling_q = divax_core::resolution::auto_scale_q(&info, options.max_scale);
                    let in_song_now =
                        divax_rt::system::song_playing() && !divax_boot::video::playing();
                    if !in_song_now || renderer.scale_q() > ceiling_q {
                        renderer.set_scale_q(ceiling_q);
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
        #[cfg(target_os = "android")]
        renderer.set_overlay(crate::android::overlay());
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
                continue;
            }
            outcome
        };
        let seconds = started.elapsed().as_secs_f32();
        let (wgpu, wimg) = divax_gpu::last_waits().unwrap_or((0.0, 0.0));
        let cpu_work = (seconds - (wgpu + wimg) * 0.001).max(0.0);
        let work_secs = renderer.gpu_seconds().unwrap_or(cpu_work).max(cpu_work);
        divax_boot::devices::note_render_time((work_secs * 1e9) as u64);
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
        // Menus, characters, transitions, and movies adapt the render scale too: on a slow GPU
        // (an Intel UHD 630 at 1080p renders a menu frame in ~28 ms) holding the frame-rate
        // target matters more than the last quarter-step of sharpness. The scale climbs back
        // to `ceiling_q` once frames are comfortably fast again. `DIVAX_FIXED_MENU_SCALE=1`
        // keeps menus at native resolution, as before.
        let movie = divax_boot::video::playing();
        let in_song = divax_rt::system::song_playing() && !movie;
        let fixed_menu = std::env::var_os("DIVAX_FIXED_MENU_SCALE").is_some_and(|v| v != "0");
        if options.auto_scale {
            if !in_song && fixed_menu {
                if renderer.scale_q() != ceiling_q {
                    eprintln!(
                        "[window] menu/transition resolution restored: {} → {}",
                        divax_core::resolution::format_scale_q(renderer.scale_q()),
                        divax_core::resolution::format_scale_q(ceiling_q),
                    );
                    renderer.set_scale_q(ceiling_q);
                }
                pacer = Pacer::default();
            } else if let Some(next_q) = pacer.step_q(
                // The scale is what the GPU pays for: judged on its time when there is one.
                renderer.gpu_seconds().unwrap_or(seconds),
                renderer.scale_q(),
                ceiling_q,
            ) {
                eprintln!(
                    "[window] {}dynamic resolution: {} → {} (GPU {:.1} ms)",
                    if in_song { "gameplay " } else { "" },
                    divax_core::resolution::format_scale_q(renderer.scale_q()),
                    divax_core::resolution::format_scale_q(next_q),
                    pacer.average * 1000.0,
                );
                renderer.set_scale_q(next_q);
                pacer = Pacer::default();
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
#[cfg(target_os = "android")]
fn loading_screen(
    renderer: &mut divax_gpu::WarmRenderer<'_>,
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
            Target::Size(width, height) => {
                if let Some(layer) = layer.as_mut() {
                    layer.resize(width, height);
                }
                early.push(Target::Size(width, height));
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
    });
}

/// Set once the shader cache is built: a phone's game starts only then, so the shader compiler
/// has every core to itself and the game never waits on a shader.
static SHADERS_READY: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());

/// The shader cache is built (or there is none, or the renderer gave up).
pub(crate) fn shaders_ready() {
    let (ready, changed) = &SHADERS_READY;
    *ready.lock().unwrap_or_else(|e| e.into_inner()) = true;
    changed.notify_all();
}

/// Wait for [`shaders_ready`].
#[cfg_attr(not(any(target_os = "android", target_vendor = "uwp")), allow(dead_code))]
pub(crate) fn wait_for_shaders() {
    let (ready, changed) = &SHADERS_READY;
    let mut done = ready.lock().unwrap_or_else(|e| e.into_inner());
    while !*done {
        done = changed.wait(done).unwrap_or_else(|e| e.into_inner());
    }
}

/// The size a window of `screen` pixels draws at, for a game of `game` pixels shown at 1x: the
/// screen's shape, shrunk until the game fills it on one side (its height on a wide phone,
/// its width on a squarer one such as an unfolded Fold, a tablet or a portrait window). The
/// display scales the buffers up to the screen. A screen no larger than the game keeps its
/// size.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn fitted_buffers(screen: (u32, u32), game: (u32, u32)) -> (u32, u32) {
    let ((w, h), (gw, gh)) = (screen, game);
    if w == 0 || h == 0 || gw == 0 || gh == 0 {
        return screen;
    }
    // The factor that fits the game on its limiting side: wide screens by height.
    let (num, den) = if u64::from(w) * u64::from(gh) >= u64::from(h) * u64::from(gw) {
        (gh, h)
    } else {
        (gw, w)
    };
    if num >= den {
        return screen;
    }
    let scaled = |v: u32| (u64::from(v) * u64::from(num)).div_ceil(u64::from(den)) as u32;
    // Even sizes: some displays' scalers want them.
    let even = |v: u32| (v + 1) & !1;
    (even(scaled(w)).max(gw.min(w)), even(scaled(h)).max(gh.min(h)))
}

/// Whether each frame's timeline is logged (`DIVAX_TRACE_FRAMES=1`).
fn trace_frames() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_FRAMES").is_some_and(|v| v != "0"))
}

/// Run `guest` on its own thread behind a window. Ends the process: guest threads cannot be
/// stopped from outside.
#[cfg(not(target_vendor = "uwp"))]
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
    let (target_width, target_height) = if options.auto_scale {
        (0, 0)
    } else {
        (options.target_width, options.target_height)
    };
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
        fullscreen,
        target_width,
        target_height,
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
    #[test]
    fn buffers_fit_the_game_on_any_screen_shape() {
        let game = (960, 544);
        // A wide phone (Galaxy A50, 19.5:9): by height, the sides left over.
        assert_eq!(fitted_buffers((2256, 1080), game), (1138, 544));
        // An unfolded Fold (nearly square): by width, room above and below.
        assert_eq!(fitted_buffers((2176, 1812), game), (960, 800));
        // A tablet at 16:10 and a portrait window.
        assert_eq!(fitted_buffers((2560, 1600), game), (960, 600));
        assert_eq!(fitted_buffers((1080, 2340), game), (960, 2080));
        // Exactly the game's shape, and a screen smaller than the game.
        assert_eq!(fitted_buffers((1920, 1088), game), (960, 544));
        assert_eq!(fitted_buffers((800, 480), game), (800, 480));
    }

    use super::*;

    #[test]
    fn a_picture_keeps_its_shape_in_any_window() {
        assert_eq!(fit(960, 544, (1920, 1088)), (0, 0, 1920, 1088));
        assert_eq!(fit(960, 544, (960, 1000)), (0, 228, 960, 544));
        assert_eq!(fit(960, 544, (2000, 544)), (520, 0, 960, 544));
        assert_eq!(fit(960, 544, (1, 1)), (0, 0, 1, 0));
    }

    #[test]
    fn blitting_doubles_pixels_and_leaves_bars_black() {
        let picture = Picture {
            width: 2,
            height: 1,
            pixels: vec![7, 9],
        };
        let mut buffer = vec![1; 4 * 4];
        blit(&picture, &mut buffer, (4, 4));
        let bar = [0; 4];
        let row = [7, 7, 9, 9];
        assert_eq!(buffer, [bar, row, row, bar].concat());
    }

    #[test]
    fn keys_follow_the_bindings() {
        let keys = key_map(&BTreeMap::new());
        assert_eq!(keys[&format!("{:?}", KeyCode::KeyZ)], "cross");
        assert_eq!(keys[&format!("{:?}", KeyCode::Enter)], "start");
        assert_eq!(keys[&format!("{:?}", KeyCode::Space)], "star");
        assert!(!keys.contains_key(&format!("{:?}", KeyCode::F1)));
        for action in keys.values() {
            let special = action.starts_with("st") && *action != "start";
            assert!(special || devices::button(action) != 0, "{action}");
        }
        let mut changed = BTreeMap::new();
        divax_core::bindings::rebind(&mut changed, false, "cross", "KeyM");
        assert_eq!(key_map(&changed)["KeyM"], "cross");
    }
}
