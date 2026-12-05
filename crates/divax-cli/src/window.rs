//! `run --window`: the frames the game draws, shown while it runs. The guest runs on its own
//! thread, the renderer on another (it takes frames as it gets free, so frames are dropped rather
//! than the game held up), and the window on the main thread, where macOS wants it. The keyboard
//! is the console's controller.
//!
//! Frames are drawn by the GPU straight into the window: Metal on macOS, Vulkan on Linux
//! (`divax-gpu` picks). Without a GPU renderer, and with `--software`, the reference renderer
//! draws them, far slower.

use divax_boot::capture::LiveFrame;
use divax_boot::devices;
use softbuffer::{Context, Surface};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, OwnedDisplayHandle};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

/// What the other threads tell the window.
enum Event {
    Shown(Shown),
    /// The guest ended, with this to exit with.
    Ended(u8),
}

/// Options controlling the live window and GPU renderer.
#[derive(Clone, Copy)]
pub struct WindowOptions {
    pub software: bool,
    pub scale: u32,
    pub auto_scale: bool,
    pub max_scale: u32,
    pub vsync: bool,
    pub low_end: bool,
    pub gamepad_layout: divax_core::GamepadLayout,
    pub deadzone: f32,
    /// Open full screen (borderless, on the current display).
    pub fullscreen: bool,
    /// The mouse acts as the touch screen (left: one finger, right: two).
    pub mouse_touch: bool,
}

struct Shown {
    frame: u64,
    /// Seconds it took to render, on the renderer's thread.
    seconds: f32,
    /// Active internal render scale.
    scale: u32,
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
enum Target {
    Layer(divax_gpu::WindowLayer),
    Size(u32, u32),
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

enum Screen {
    Software(Surface<OwnedDisplayHandle, Rc<Window>>),
    Gpu(Sender<Target>),
}

/// How [`App`] makes its [`Screen`].
enum Backend {
    Software(Context<OwnedDisplayHandle>),
    Gpu(Sender<Target>),
}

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
    mouse_touch: bool,
    modifiers: winit::keyboard::ModifiersState,
}

fn pointer_to_vita(pos: (f64, f64), win: (u32, u32)) -> (u16, u16) {
    let (x0, y0, fw, fh) = fit(960, 544, win);
    if fw == 0 || fh == 0 {
        return (960, 544);
    }
    let nx = ((pos.0 - f64::from(x0)) / f64::from(fw)).clamp(0.0, 1.0);
    let ny = ((pos.1 - f64::from(y0)) / f64::from(fh)).clamp(0.0, 1.0);
    ((nx * 1919.0).round() as u16, (ny * 1087.0).round() as u16)
}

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

impl ApplicationHandler<Event> for App {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.screen.is_some() {
            return;
        }
        // Sized from the screen, not a fixed 960 × 544: most of the display with the Vita's aspect.
        let (width, height) = events
            .primary_monitor()
            .map(|m| {
                let logical = m.size().to_logical::<f64>(m.scale_factor());
                divax_core::resolution::window_size((logical.width, logical.height), 0.8)
            })
            .unwrap_or((960.0, 544.0));
        let mut attributes = Window::default_attributes()
            .with_title("DivaX")
            .with_inner_size(winit::dpi::LogicalSize::new(width, height))
            .with_min_inner_size(winit::dpi::LogicalSize::new(480, 272));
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
                            "DivaX · {fps:.0} FPS · {:.1} ms",
                            self.pace * 1000.0
                        ));
                    }
                    if self.log_fps
                        && self
                            .last_fps_log
                            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1))
                    {
                        self.last_fps_log = Some(now);
                        eprintln!(
                            "[window] frame {} · {:.1} fps · {}x · render {:.1} ms",
                            shown.frame,
                            fps,
                            shown.scale,
                            shown.seconds * 1000.0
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
    slow: u32,
    fast: u32,
}

impl Pacer {
    fn step(&mut self, seconds: f32, scale: u32, ceiling: u32) -> Option<u32> {
        let fps = match divax_boot::devices::target_fps() {
            0 => 120,
            f => f,
        };
        let budget = 1.0 / fps as f32;
        self.frames += 1;
        self.average += (seconds - self.average) * if self.frames < 10 { 0.5 } else { 0.05 };
        // Shader compilation and scene loads spike; judge only after things settle.
        if self.frames < 60 {
            return None;
        }
        if self.average > budget * 1.25 {
            self.slow += 1;
        } else {
            self.slow = 0;
        }
        if self.average < budget * 0.45 {
            self.fast += 1;
        } else {
            self.fast = 0;
        }
        if self.slow >= 45 && scale > divax_core::resolution::MIN_SCALE {
            Some(scale - 1)
        } else if self.fast >= 600 && scale < ceiling {
            Some(scale + 1)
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
            eprintln!("[window] frame {frame}: {what}");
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
            picture: Some(Picture {
                width,
                height,
                pixels,
            }),
        });
    }
}

/// [`render`] on the GPU, into the window's layer.
fn render_gpu(
    frames: &Receiver<LiveFrame>,
    target: &Receiver<Target>,
    send: impl Fn(Shown),
    dir: Option<&Path>,
    options: WindowOptions,
) -> Result<(), String> {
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
    renderer.set_low_end(options.low_end);
    renderer.set_scale(options.scale);
    // Every shader variant seen before (and the seed list) is compiled now, not mid-frame.
    if let Some(dir) = crate::shader_cache_dir() {
        let started = Instant::now();
        renderer.set_shader_cache(&dir);
        let ready = renderer.warm(crate::SHADER_SEED, |_, _| {});
        eprintln!(
            "[window] shader cache: {ready} variants ready ({:.2} s)",
            started.elapsed().as_secs_f32()
        );
    }
    eprintln!(
        "[window] GPU: {} ({}) · scale {}x · vsync {}{}",
        renderer.device_name(),
        divax_gpu::API,
        renderer.scale(),
        if options.vsync { "on" } else { "off" },
        if options.low_end {
            " · low-end mode"
        } else {
            ""
        }
    );
    let mut notes = Notes::default();
    let mut layer = loop {
        match target.recv() {
            Ok(Target::Layer(layer)) => break layer,
            Ok(Target::Size(..)) => {}
            Err(_) => return Ok(()),
        }
    };
    layer.set_vsync(options.vsync);
    // With VSync, the game's frames start in step with the display's vertical blanks.
    divax_boot::devices::set_vsync(options.vsync);
    divax_gpu::on_presented(divax_boot::devices::note_presented);
    let every = std::env::var("DIVAX_WINDOW_EVERY")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1);
    let mut ceiling = options.scale;
    let mut pacer = Pacer::default();
    // Keep 2 requested frames ahead so the guest records frame N+1 while frame N renders,
    // preventing alternating dropped frames (~30.1 fps) and swapchain flicker.
    divax_boot::capture::request_live_min(2);
    loop {
        let Ok(mut live) = frames.recv() else {
            return Ok(());
        };
        while let Ok(newer) = frames.try_recv() {
            // Not drawn: the engine may reuse its memory.
            divax_boot::capture::frame_done(live.frame.index);
            live = newer;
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
        for size in target.try_iter() {
            if let Target::Size(width, height) = size {
                layer.resize(width, height);
                if options.auto_scale && width > 0 && height > 0 {
                    let info = divax_core::display::DisplayInfo {
                        width_px: width,
                        height_px: height,
                        scale_factor: 1.0,
                    };
                    ceiling = divax_core::resolution::auto_scale(&info, options.max_scale);
                    renderer.set_scale(ceiling);
                    pacer = Pacer::default();
                }
            }
        }
        let started = Instant::now();
        let (index, shown) = (live.frame.index, live.frame.displayed);
        let outcome = if let Some(dir) = dir {
            if every > 1 {
                let (outcome, presented) =
                    renderer.render_and_present(&live.frame, &live, shown, &mut layer);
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
                if let Err(e) = renderer.present(shown, &mut layer) {
                    notes.add(index, &e);
                    continue;
                }
                outcome
            }
        } else {
            let (outcome, presented) =
                renderer.render_and_present(&live.frame, &live, shown, &mut layer);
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
        // A movie's pictures are decoded and uploaded each frame whatever the scale: not a
        // reason to draw the game smaller.
        let movie = divax_boot::video::playing();
        if movie {
            pacer = Pacer::default();
        }
        if options.auto_scale
            && !movie
            && let Some(next) = pacer.step(
                // The scale is what the GPU pays for: judged on its time when there is one.
                renderer.gpu_seconds().unwrap_or(seconds),
                renderer.scale(),
                ceiling,
            )
        {
            eprintln!(
                "[window] dynamic resolution: {}x → {next}x (GPU {:.1} ms)",
                renderer.scale(),
                pacer.average * 1000.0
            );
            renderer.set_scale(next);
            pacer = Pacer::default();
        }
        send(Shown {
            frame: index,
            seconds,
            scale: renderer.scale(),
            picture: None,
        });
    }
}

/// Run `guest` on its own thread behind a window. Ends the process: guest threads cannot be
/// stopped from outside.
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
