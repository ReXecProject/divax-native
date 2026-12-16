//! Native UIKit + Metal runtime host on iOS (iOS 15 – iOS 27, iPhone 7 – iPhone 18 Pro).

use divax_cli::window::{self, Target, WindowOptions};
use divax_input_core::touch_controls::{Action, Controls};
use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
use objc2::{ClassType, msg_send, sel};
use objc2_core_foundation::{CGPoint, CGRect};
use objc2_foundation::NSString;
use objc2_quartz_core::CAMetalLayer;
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, UiKitDisplayHandle, UiKitWindowHandle, WindowHandle,
};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[link(name = "UIKit", kind = "framework")]
unsafe extern "C" {
    fn UIApplicationMain(
        argc: c_int,
        argv: *const *const c_char,
        principal_class_name: *const c_void,
        delegate_class_name: *const c_void,
    ) -> c_int;
}

unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

static OVERLAY: Mutex<Option<std::sync::Arc<divax_gpu::Overlay>>> = Mutex::new(None);
static LAUNCH: Mutex<Option<LaunchArgs>> = Mutex::new(None);
static RUNTIME: OnceLock<Mutex<TouchRuntime>> = OnceLock::new();
static SHADER_SEED_DIRS: OnceLock<(Option<PathBuf>, PathBuf)> = OnceLock::new();

fn boot_log(msg: &str) {
    let log_path = documents_dir().join("ios-boot.log");
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        let _ = writeln!(file, "{msg}");
        let _ = file.flush();
    }
}

/// Send fd 1 and fd 2 into `ios-boot.log`: on iOS launched from the home
/// screen there is no console, so a boot error printed to stderr was lost.
fn start_log_capture(log_path: PathBuf) {
    static ONCE: OnceLock<()> = OnceLock::new();
    if ONCE.set(()).is_err() {
        return;
    }
    let mut fds = [0i32; 2];
    // SAFETY: plain pipe + dup2 on this process's standard descriptors.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return;
        }
        libc::dup2(fds[1], 1);
        libc::dup2(fds[1], 2);
        libc::close(fds[1]);
    }
    let _ = std::thread::Builder::new()
        .name("ios-log".into())
        .spawn(move || {
            use std::io::{BufRead, BufReader};
            use std::os::fd::FromRawFd;
            // SAFETY: fds[0] is the read end of the pipe just created; owned here.
            let file = unsafe { std::fs::File::from_raw_fd(fds[0]) };
            let mut reader = BufReader::new(file);
            let mut out = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let text = String::from_utf8_lossy(&line);
                let text = text.trim_end_matches(['\r', '\n']);
                if text.is_empty() {
                    continue;
                }
                if let Ok(file) = out.as_mut() {
                    let _ = writeln!(file, "{text}");
                    let _ = file.flush();
                }
            }
        });
}

/// Diagnostic for the guest memory map: available address-space gaps and the
/// largest anonymous mapping iOS allows at this point (written to ios-boot.log).
#[cfg(target_os = "ios")]
fn probe_vm() {
    #[repr(C)]
    struct VmBasicInfo64 {
        protection: i32,
        max_protection: i32,
        inheritance: i32,
        shared: i32,
        reserved: i32,
        offset: u64,
        behavior: i32,
        user_wired_count: u16,
        _pad: u16,
    }
    unsafe extern "C" {
        fn mach_vm_region(
            task: u32,
            address: *mut u64,
            size: *mut u64,
            flavor: i32,
            info: *mut VmBasicInfo64,
            info_count: *mut u32,
            object_name: *mut u32,
        ) -> i32;
    }
    let mut gaps: Vec<(u64, u64)> = Vec::new();
    let mut prev_end = 0x1_0000_0000u64;
    let mut addr = prev_end;
    let task = unsafe { libc::mach_task_self_ };
    loop {
        let mut a = addr;
        let mut size = 0u64;
        let mut info: VmBasicInfo64 = unsafe { std::mem::zeroed() };
        let mut count = (std::mem::size_of::<VmBasicInfo64>() / 4) as u32;
        let mut object = 0u32;
        let kr = unsafe {
            mach_vm_region(task, &mut a, &mut size, 9, &mut info, &mut count, &mut object)
        };
        if kr != 0 {
            break;
        }
        if size == 0 {
            break;
        }
        // A gap before this region: only report gaps >= 64 MiB.
        if a > prev_end && a - prev_end >= (64 << 20) {
            gaps.push((prev_end, a - prev_end));
        }
        boot_log(&format!(
            "[vm] region 0x{a:09x}..0x{:09x} ({} MiB) prot {:#x}",
            a + size,
            size >> 20,
            info.protection
        ));
        prev_end = a + size;
        addr = prev_end;
        if addr >= 0x3_0000_0000 {
            break;
        }
    }
    gaps.sort_by_key(|g| std::cmp::Reverse(g.1));
    for (start, len) in gaps.iter().take(6) {
        boot_log(&format!(
            "[vm] gap 0x{start:09x}..0x{:09x} ({} MiB)",
            start + len,
            len >> 20
        ));
    }
    for mb in [1280u64, 1024, 768, 640, 512, 384, 256, 128, 64, 32, 16, 8, 4] {
        let len = (mb << 20) as usize;
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            boot_log(&format!(
                "[vm] mmap {mb} MiB: failed errno {}",
                std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
            ));
        } else {
            boot_log(&format!("[vm] mmap {mb} MiB: ok at 0x{:x}", p as usize));
            unsafe { libc::munmap(p, len) };
        }
    }
}

/// Every 5 s, log each host thread's name and PC (relative to the main image) so
/// a stalled guest shows where its threads are. Symbols stay in the built binary.
#[cfg(target_os = "ios")]
fn spawn_pc_sampler() {
    static ONCE: OnceLock<()> = OnceLock::new();
    if ONCE.set(()).is_err() {
        return;
    }
    #[repr(C)]
    struct ArmThreadState64 {
        x: [u64; 29],
        fp: u64,
        lr: u64,
        sp: u64,
        pc: u64,
        cpsr: u32,
        pad: u32,
    }
    unsafe extern "C" {
        fn thread_get_state(thread: u32, flavor: i32, state: *mut u32, count: *mut u32) -> i32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
    }
    let _ = std::thread::Builder::new()
        .name("ios-sampler".into())
        .spawn(|| {
            let task = unsafe { libc::mach_task_self() };
            let slide = unsafe { libc::_dyld_get_image_vmaddr_slide(0) } as u64;
            boot_log(&format!("[threads] main image slide 0x{slide:x}"));
            std::thread::sleep(Duration::from_secs(4));
            loop {
                let mut threads: *mut u32 = std::ptr::null_mut();
                let mut count: u32 = 0;
                // SAFETY: task_threads hands back an array of port rights that are released below.
                let kr = unsafe { libc::task_threads(task, &mut threads, &mut count) };
                if kr == 0 && !threads.is_null() {
                    let mut line = String::new();
                    for i in 0..count as usize {
                        let port = unsafe { *threads.add(i) };
                        let mut namebuf = [0 as c_char; 64];
                        let pt = unsafe { libc::pthread_from_mach_thread_np(port) };
                        let name = if pt != 0
                            && unsafe {
                                libc::pthread_getname_np(pt, namebuf.as_mut_ptr(), namebuf.len())
                            } == 0
                        {
                            unsafe { CStr::from_ptr(namebuf.as_ptr()) }
                                .to_string_lossy()
                                .into_owned()
                        } else {
                            format!("#{port}")
                        };
                        let short: String = name.chars().take(18).collect();
                        let mut st = ArmThreadState64 {
                            x: [0; 29],
                            fp: 0,
                            lr: 0,
                            sp: 0,
                            pc: 0,
                            cpsr: 0,
                            pad: 0,
                        };
                        let mut scount =
                            (std::mem::size_of::<ArmThreadState64>() / 4) as u32;
                        let ok = unsafe {
                            thread_get_state(
                                port,
                                6,
                                (&raw mut st).cast::<u32>(),
                                &mut scount,
                            )
                        } == 0;
                        if ok {
                            // Static address in the main image: runtime PC minus slide.
                            let off = st.pc.wrapping_sub(slide);
                            line.push_str(&format!("{short}=0x{off:x} "));
                        }
                        unsafe { mach_port_deallocate(task, port) };
                    }
                    // SAFETY: the array task_threads allocated for this call.
                    unsafe {
                        libc::vm_deallocate(
                            task,
                            threads as usize,
                            count as usize * std::mem::size_of::<u32>(),
                        );
                    }
                    boot_log(&format!("[threads] {line}"));
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        });
}

/// The last `limit` bytes' worth of lines from the log, for the error banner.
fn log_tail(limit: usize) -> String {
    let text = std::fs::read_to_string(documents_dir().join("ios-boot.log")).unwrap_or_default();
    let mut out = String::new();
    for line in text
        .lines()
        .filter(|l| !l.starts_with("UI error banner:"))
        .rev()
    {
        if out.len() + line.len() + 1 > limit {
            break;
        }
        if !out.is_empty() {
            out.insert(0, '\n');
        }
        out.insert_str(0, line);
    }
    out
}

extern "C" fn show_error_on_main(ctx: *mut c_void) {
    // SAFETY: `ctx` was allocated via `Box::into_raw(Box::new(String))`.
    let msg = unsafe { *Box::from_raw(ctx.cast::<String>()) };
    unsafe {
        let win: *mut AnyObject = RUNTIME
            .get()
            .and_then(|rt| rt.lock().ok().map(|g| g.window))
            .filter(|w| !w.is_null())
            .unwrap_or_else(|| {
                let Some(app_cls) = AnyClass::get(c"UIApplication") else {
                    return std::ptr::null_mut();
                };
                let app: *mut AnyObject = msg_send![app_cls, sharedApplication];
                if app.is_null() {
                    return std::ptr::null_mut();
                }
                msg_send![app, keyWindow]
            });
        if win.is_null() {
            return;
        }
        let vc: *mut AnyObject = msg_send![win, rootViewController];
        if vc.is_null() {
            return;
        }
        let root_view: *mut AnyObject = msg_send![vc, view];
        if root_view.is_null() {
            return;
        }
        let bounds: CGRect = msg_send![root_view, bounds];
        let Some(label_cls) = AnyClass::get(c"UILabel") else {
            return;
        };
        let Some(color_cls) = AnyClass::get(c"UIColor") else {
            return;
        };
        let label: *mut AnyObject = msg_send![label_cls, alloc];
        let inset = CGRect::new(
            objc2_core_foundation::CGPoint::new(bounds.origin.x + 24.0, bounds.origin.y + 24.0),
            objc2_core_foundation::CGSize::new(
                (bounds.size.width - 48.0).max(120.0),
                (bounds.size.height - 48.0).max(80.0),
            ),
        );
        let label: *mut AnyObject = msg_send![label, initWithFrame: inset];
        let bg: *mut AnyObject = msg_send![
            color_cls,
            colorWithRed: 0.45f64,
            green: 0.06f64,
            blue: 0.06f64,
            alpha: 0.92f64
        ];
        let white: *mut AnyObject = msg_send![color_cls, whiteColor];
        let text = NSString::from_str(&format!("{msg}\n\nLog: Files > On My iPhone > DivaX > ios-boot.log"));
        let _: () = msg_send![label, setBackgroundColor: bg];
        let _: () = msg_send![label, setTextColor: white];
        let _: () = msg_send![label, setNumberOfLines: 0isize];
        let _: () = msg_send![label, setTextAlignment: 1isize];
        let _: () = msg_send![label, setLineBreakMode: 0isize];
        let _: () = msg_send![label, setText: &*text];
        let _: () = msg_send![root_view, addSubview: label];
        let _: () = msg_send![root_view, bringSubviewToFront: label];
        let _: () = msg_send![label, release];
    }
}

fn show_error_on_screen(msg: String) {
    boot_log(&format!("UI error banner: {msg}"));
    let boxed = Box::into_raw(Box::new(msg));
    // SAFETY: GCD main queue copies work on main thread; `show_error_on_main` frees `boxed`.
    unsafe {
        dispatch_async_f(&_dispatch_main_q as *const c_void, boxed.cast(), show_error_on_main);
    }
}

struct LaunchArgs {
    options: WindowOptions,
    deadzone: f32,
    gamepad_layout: divax_core::GamepadLayout,
    mapping: divax_cli::gamepad::Mapping,
    rumble: Option<f32>,
    guest: Box<dyn FnOnce() -> u8 + Send>,
}

struct TouchRuntime {
    tell: Sender<Target>,
    screen: (u32, u32),
    controls: Option<Controls>,
    show_controls: bool,
    pad_active: bool,
    held: Vec<Action>,
    panel_anchor: Option<(f32, f32)>,
    panel_pulse: Option<Instant>,
    skipping: bool,
    window: *mut AnyObject,
}

// SAFETY: accessed only behind `RUNTIME` mutex; UIKit `window` pointer is retained for app life.
unsafe impl Send for TouchRuntime {}

impl TouchRuntime {
    fn draw_controls(controls: &Controls) {
        let (width, height, pixels) = controls.picture();
        set_overlay(Some(divax_gpu::Overlay {
            width,
            height,
            pixels,
        }));
    }

    fn layout_controls(&mut self) {
        let (w, h) = self.screen;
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

    fn fingers(&mut self, points: &[(f32, f32)]) {
        use divax_boot::devices;
        if self.pad_active && !points.is_empty() {
            self.pad_active = false;
            if let Some(c) = &self.controls {
                Self::draw_controls(c);
            }
            return;
        }
        let (actions, free) = match self.controls.as_mut() {
            Some(c) => c.touch(points),
            None => (Vec::new(), points.to_vec()),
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
        if let Some(&(x, y)) = free.first() {
            let now = Instant::now();
            match self.panel_anchor {
                None => {
                    buzz.push(divax_cli::gamepad::Touched::Panel);
                    self.panel_anchor = Some((x, y));
                    self.panel_pulse = Some(now);
                }
                Some((ax, ay)) => {
                    let step = (self.screen.0.min(self.screen.1) as f32 * 0.08).max(40.0);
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
                let (vx, vy) =
                    window::pointer_to_vita((f64::from(x), f64::from(y)), self.screen);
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
}

pub(crate) fn overlay() -> Option<std::sync::Arc<divax_gpu::Overlay>> {
    OVERLAY.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_overlay(overlay: Option<divax_gpu::Overlay>) {
    *OVERLAY.lock().unwrap_or_else(|e| e.into_inner()) = overlay.map(std::sync::Arc::new);
}

fn loading_picture(width: u32, height: u32, done: usize, all: usize) -> Vec<u8> {
    let (detail, note, progress) = if all == 0 {
        (
            "Loading Metal pipelines",
            "On-device cache makes subsequent starts instant",
            None,
        )
    } else {
        (
            "Warming Metal shaders for this GPU",
            "Cached cleanly on-device for instant cold boots",
            Some((done, all)),
        )
    };
    crate::loading::picture(
        width,
        height,
        &crate::loading::Loading {
            title: "Preparing graphics",
            detail,
            note,
            progress,
        },
    )
}

struct UiViewSurface(NonNull<c_void>);

impl HasWindowHandle for UiViewSurface {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let raw = RawWindowHandle::UiKit(UiKitWindowHandle::new(self.0));
        // SAFETY: `self.0` points to the live `DivaMetalView` kept by `UIWindow`.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

impl HasDisplayHandle for UiViewSurface {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        let raw = RawDisplayHandle::UiKit(UiKitDisplayHandle::new());
        // SAFETY: `UiKitDisplayHandle` is empty.
        Ok(unsafe { DisplayHandle::borrow_raw(raw) })
    }
}

fn bundle_dir() -> Option<PathBuf> {
    let cls = AnyClass::get(c"NSBundle")?;
    // SAFETY: reads `[[NSBundle mainBundle] resourcePath]`.
    unsafe {
        let bundle: *mut AnyObject = msg_send![cls, mainBundle];
        if bundle.is_null() {
            return None;
        }
        let path_obj: *mut AnyObject = msg_send![bundle, resourcePath];
        if path_obj.is_null() {
            return None;
        }
        let cstr: *const c_char = msg_send![path_obj, UTF8String];
        (!cstr.is_null()).then(|| PathBuf::from(CStr::from_ptr(cstr).to_string_lossy().into_owned()))
    }
}

fn caches_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join("Library/Caches/DivaX");
    }
    PathBuf::from("divax-caches")
}

fn documents_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join("Documents/DivaX");
    }
    PathBuf::from("divax-data")
}

fn copy_dir_missing(src: &Path, dst: &Path) {
    let Ok(entries) = std::fs::read_dir(src) else {
        return;
    };
    let _ = std::fs::create_dir_all(dst);
    for entry in entries.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_missing(&from, &to);
        } else if from.is_file() && !to.exists() {
            let _ = std::fs::copy(&from, &to);
        }
    }
}

fn read_env(path: &Path) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=')
            && k.starts_with("DIVAX_")
        {
            // SAFETY: executed once at process launch before spawning worker threads.
            unsafe { std::env::set_var(k.trim(), v.trim()) };
        }
    }
}

fn run_uikit(
    options: WindowOptions,
    input: &divax_core::InputSettings,
    guest: Box<dyn FnOnce() -> u8 + Send>,
) -> ! {
    register_classes();
    {
        let mut slot = LAUNCH.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(LaunchArgs {
            options,
            deadzone: options.deadzone,
            gamepad_layout: options.gamepad_layout,
            mapping: divax_cli::gamepad::Mapping::new(&input.gamepad),
            rumble: divax_cli::gamepad::rumble(input),
            guest,
        });
    }
    boot_log("starting UIApplicationMain");
    let delegate_name = NSString::from_str("DivaAppDelegate");
    let argv = [c"DivaX".as_ptr(), std::ptr::null()];
    // SAFETY: invoked on the iOS main thread with valid C argv to start UIKit's run loop.
    let code = unsafe {
        UIApplicationMain(
            1,
            argv.as_ptr(),
            std::ptr::null(),
            (&*delegate_name as *const NSString).cast(),
        )
    };
    boot_log(&format!("UIApplicationMain returned {code}"));
    std::process::exit(code);
}

fn register_classes() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        // DivaMetalView : UIView
        let ui_view = AnyClass::get(c"UIView").expect("UIView missing");
        let mut view = ClassBuilder::new(c"DivaMetalView", ui_view).expect("DivaMetalView");
        unsafe {
            view.add_class_method(sel!(layerClass), metal_layer_class as unsafe extern "C" fn(_, _) -> _);
            view.add_method(sel!(layoutSubviews), view_layout_subviews as unsafe extern "C" fn(_, _));
            view.add_method(
                sel!(touchesBegan:withEvent:),
                view_touches as unsafe extern "C" fn(_, _, _, _),
            );
            view.add_method(
                sel!(touchesMoved:withEvent:),
                view_touches as unsafe extern "C" fn(_, _, _, _),
            );
            view.add_method(
                sel!(touchesEnded:withEvent:),
                view_touches as unsafe extern "C" fn(_, _, _, _),
            );
            view.add_method(
                sel!(touchesCancelled:withEvent:),
                view_touches as unsafe extern "C" fn(_, _, _, _),
            );
        }
        view.register();

        // DivaViewController : UIViewController
        let ui_vc = AnyClass::get(c"UIViewController").expect("UIViewController missing");
        let mut vc = ClassBuilder::new(c"DivaViewController", ui_vc).expect("DivaViewController");
        unsafe {
            vc.add_method(sel!(prefersStatusBarHidden), vc_yes as unsafe extern "C" fn(_, _) -> _);
            vc.add_method(
                sel!(prefersHomeIndicatorAutoHidden),
                vc_yes as unsafe extern "C" fn(_, _) -> _,
            );
            vc.add_method(
                sel!(supportedInterfaceOrientations),
                vc_landscape_mask as unsafe extern "C" fn(_, _) -> _,
            );
            vc.add_method(
                sel!(preferredScreenEdgesDeferringSystemGestures),
                vc_all_edges as unsafe extern "C" fn(_, _) -> _,
            );
        }
        vc.register();

        // DivaAppDelegate : UIResponder
        let ui_resp = AnyClass::get(c"UIResponder").expect("UIResponder missing");
        let mut app = ClassBuilder::new(c"DivaAppDelegate", ui_resp).expect("DivaAppDelegate");
        app.add_ivar::<*mut AnyObject>(c"_window");
        unsafe {
            app.add_method(sel!(window), app_window as unsafe extern "C" fn(_, _) -> _);
            app.add_method(sel!(setWindow:), app_set_window as unsafe extern "C" fn(_, _, _));
            app.add_method(
                sel!(application:didFinishLaunchingWithOptions:),
                app_did_finish_launching as unsafe extern "C" fn(_, _, _, _) -> _,
            );
            app.add_method(
                sel!(applicationWillResignActive:),
                app_will_resign_active as unsafe extern "C" fn(_, _, _),
            );
            app.add_method(
                sel!(applicationDidBecomeActive:),
                app_did_become_active as unsafe extern "C" fn(_, _, _),
            );
        }
        app.register();
    });
}

unsafe extern "C" fn app_window(this: &AnyObject, _cmd: Sel) -> *mut AnyObject {
    let Some(cls) = AnyClass::get(c"DivaAppDelegate") else {
        return std::ptr::null_mut();
    };
    let Some(ivar) = cls.instance_variable(c"_window") else {
        return std::ptr::null_mut();
    };
    // SAFETY: `_window` was declared as `*mut AnyObject` in `register_classes`.
    unsafe { *ivar.load::<*mut AnyObject>(this) }
}

unsafe extern "C" fn app_set_window(this: &AnyObject, _cmd: Sel, win: *mut AnyObject) {
    let Some(cls) = AnyClass::get(c"DivaAppDelegate") else {
        return;
    };
    let Some(ivar) = cls.instance_variable(c"_window") else {
        return;
    };
    // SAFETY: `_window` was declared as `*mut AnyObject`; UIKit calls this on the main thread.
    unsafe {
        let slot = ivar.load_ptr::<*mut AnyObject>(this);
        let old = *slot;
        if !win.is_null() {
            let _: *mut AnyObject = msg_send![win, retain];
        }
        *slot = win;
        if !old.is_null() {
            let _: () = msg_send![old, release];
        }
    }
}

unsafe extern "C" fn metal_layer_class(_cls: &AnyClass, _cmd: Sel) -> *const AnyClass {
    CAMetalLayer::class()
}

unsafe extern "C" fn vc_yes(_this: &AnyObject, _cmd: Sel) -> Bool {
    Bool::YES
}

unsafe extern "C" fn vc_landscape_mask(_this: &AnyObject, _cmd: Sel) -> usize {
    // UIInterfaceOrientationMaskLandscape = LandscapeLeft (1<<4) | LandscapeRight (1<<3)
    (1 << 3) | (1 << 4)
}

unsafe extern "C" fn vc_all_edges(_this: &AnyObject, _cmd: Sel) -> usize {
    15 // UIRectEdgeAll
}

unsafe extern "C" fn view_layout_subviews(this: &AnyObject, _cmd: Sel) {
    if let Some(ui_view) = AnyClass::get(c"UIView") {
        // SAFETY: `this` is a `DivaMetalView` subclass of `UIView`.
        let _: () = unsafe { msg_send![super(this, ui_view), layoutSubviews] };
    }
    let bounds: CGRect = unsafe { msg_send![this, bounds] };
    let scale: f64 = unsafe { msg_send![this, contentScaleFactor] };
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let w = (bounds.size.width * scale).round().max(1.0) as u32;
    let h = (bounds.size.height * scale).round().max(1.0) as u32;
    if let Some(rt_lock) = RUNTIME.get() {
        let mut rt = rt_lock.lock().unwrap_or_else(|e| e.into_inner());
        if rt.screen != (w, h) {
            rt.screen = (w, h);
            let _ = rt.tell.send(Target::Size(w, h));
            rt.layout_controls();
        }
    }
}

unsafe extern "C" fn view_touches(
    this: &AnyObject,
    _cmd: Sel,
    _touches: *mut AnyObject,
    event: *mut AnyObject,
) {
    if event.is_null() {
        return;
    }
    let scale: f64 = unsafe { msg_send![this, contentScaleFactor] };
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let all: *mut AnyObject = unsafe { msg_send![event, allTouches] };
    if all.is_null() {
        return;
    }
    let arr: *mut AnyObject = unsafe { msg_send![all, allObjects] };
    let count: usize = if arr.is_null() {
        0
    } else {
        unsafe { msg_send![arr, count] }
    };
    let mut points = Vec::with_capacity(count);
    for i in 0..count {
        let t: *mut AnyObject = unsafe { msg_send![arr, objectAtIndex: i] };
        if t.is_null() {
            continue;
        }
        // UITouchPhase: 0 Began, 1 Moved, 2 Stationary, 3 Ended, 4 Cancelled
        let phase: isize = unsafe { msg_send![t, phase] };
        if matches!(phase, 0..=2) {
            let pt: CGPoint = unsafe { msg_send![t, locationInView: this] };
            points.push(((pt.x * scale) as f32, (pt.y * scale) as f32));
        }
    }
    if let Some(rt_lock) = RUNTIME.get() {
        let mut rt = rt_lock.lock().unwrap_or_else(|e| e.into_inner());
        rt.fingers(&points);
    }
}

unsafe extern "C" fn app_will_resign_active(_this: &AnyObject, _cmd: Sel, _app: *mut AnyObject) {
    divax_native::sound::set_audible(false);
    divax_boot::devices::release_buttons();
}

unsafe extern "C" fn app_did_become_active(_this: &AnyObject, _cmd: Sel, _app: *mut AnyObject) {
    divax_native::sound::set_audible(true);
}

unsafe extern "C" fn app_did_finish_launching(
    this: &AnyObject,
    _cmd: Sel,
    _app: *mut AnyObject,
    _opts: *mut AnyObject,
) -> Bool {
    boot_log("didFinishLaunchingWithOptions");
    if let Some((_w, _h, hz)) = divax_platform::display::primary() {
        divax_boot::devices::set_display_hz(hz);
    }
    divax_gpu::stay_awake();
    divax_native::sound::set_audible(true);
    let Some(launch) = LAUNCH.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        boot_log("no LaunchArgs available");
        return Bool::YES;
    };
    divax_cli::gamepad::spawn(
        launch.gamepad_layout,
        launch.deadzone,
        launch.mapping,
        launch.rumble,
    );

    let frames = divax_boot::capture::enable_live();
    let (tell, target) = std::sync::mpsc::channel::<Target>();
    let (shown_tx, _shown) = std::sync::mpsc::channel::<window::Shown>();

    // Build full-screen UIWindow + DivaViewController + DivaMetalView.
    let (view_ptr, window_ptr, width_px, height_px) = unsafe {
        let screen_cls = AnyClass::get(c"UIScreen").expect("UIScreen");
        let screen: *mut AnyObject = msg_send![screen_cls, mainScreen];
        let bounds: CGRect = msg_send![screen, bounds];
        let scale: f64 = msg_send![screen, nativeScale];
        let scale = if scale > 0.0 { scale } else { 1.0 };

        let win_cls = AnyClass::get(c"UIWindow").expect("UIWindow");
        let win: *mut AnyObject = msg_send![win_cls, alloc];
        let win: *mut AnyObject = msg_send![win, initWithFrame: bounds];
        let _: () = msg_send![this, setWindow: win];

        let view_cls = AnyClass::get(c"DivaMetalView").expect("DivaMetalView");
        let view: *mut AnyObject = msg_send![view_cls, alloc];
        let view: *mut AnyObject = msg_send![view, initWithFrame: bounds];
        let _: () = msg_send![view, setMultipleTouchEnabled: Bool::YES];
        let _: () = msg_send![view, setContentScaleFactor: scale];
        let color_cls = AnyClass::get(c"UIColor").expect("UIColor");
        let black: *mut AnyObject = msg_send![color_cls, blackColor];
        let _: () = msg_send![view, setBackgroundColor: black];

        let vc_cls = AnyClass::get(c"DivaViewController").expect("DivaViewController");
        let vc: *mut AnyObject = msg_send![vc_cls, alloc];
        let vc: *mut AnyObject = msg_send![vc, init];
        let _: () = msg_send![vc, setView: view];
        let _: () = msg_send![win, setRootViewController: vc];
        let _: () = msg_send![win, makeKeyAndVisible];
        let _: () = msg_send![vc, release];
        let _: () = msg_send![view, release];
        let _: () = msg_send![win, release];

        let w = (bounds.size.width * scale).round().max(1.0) as u32;
        let h = (bounds.size.height * scale).round().max(1.0) as u32;
        (view, win, w, h)
    };
    boot_log(&format!("UIWindow visible ({width_px}x{height_px} px)"));

    if let Some(nn) = NonNull::new(view_ptr.cast::<c_void>()) {
        let surface = UiViewSurface(nn);
        match unsafe { divax_gpu::attach(&surface) } {
            Ok(layer) => {
                boot_log("divax_gpu::attach ok (CAMetalLayer)");
                layer.resize(width_px, height_px);
                let _ = tell.send(Target::Size(width_px, height_px));
                let _ = tell.send(Target::Layer(layer));
            }
            Err(e) => {
                boot_log(&format!("divax_gpu::attach failed: {e}"));
                show_error_on_screen(format!("Metal GPU attach failed: {e}"));
            }
        }
    }

    let _ = RUNTIME.set(Mutex::new(TouchRuntime {
        tell,
        screen: (width_px, height_px),
        controls: None,
        show_controls: std::env::var_os("DIVAX_TOUCH_CONTROLS").is_none_or(|v| v != "0"),
        pad_active: false,
        held: Vec::new(),
        panel_anchor: None,
        panel_pulse: None,
        skipping: false,
        window: window_ptr,
    }));
    if let Some(rt) = RUNTIME.get() {
        rt.lock().unwrap_or_else(|e| e.into_inner()).layout_controls();
    }

    let render_options = launch.options;
    let _ = std::thread::Builder::new()
        .name("divax-render".into())
        .spawn(move || {
            if let Some((Some(bundled_shaders), shader_cache)) = SHADER_SEED_DIRS.get()
                && bundled_shaders.is_dir()
            {
                boot_log("seeding bundled shaders into Caches");
                copy_dir_missing(bundled_shaders, shader_cache);
                boot_log("bundled shaders seeded");
            }
            boot_log("starting window::render_gpu");
            let send = move |s| {
                let _ = shown_tx.send(s);
            };
            if let Err(e) = window::render_gpu(&frames, &target, send, None, render_options) {
                show_error_on_screen(format!("Cannot render with Metal: {e}"));
            }
            window::shaders_ready();
        });

    let guest_fn = launch.guest;
    let _ = std::thread::Builder::new()
        .name("divax-guest-boot".into())
        .spawn(move || {
            boot_log("waiting for Metal shaders");
            window::wait_for_shaders();
            boot_log("starting guest boot");
            probe_vm();
            spawn_pc_sampler();
            let code = guest_fn();
            if code == 0 {
                boot_log("the game exited normally (0)");
                std::process::exit(0);
            } else {
                // Let the log reader thread drain the last error lines into the file.
                std::thread::sleep(Duration::from_millis(150));
                let tail = log_tail(1400);
                let detail = if tail.is_empty() {
                    "No output was captured.".to_string()
                } else {
                    format!("Last output:\n{tail}")
                };
                show_error_on_screen(format!(
                    "The game stopped during startup (exit code {code}).\n\n{detail}"
                ));
            }
        });

    Bool::YES
}

pub fn main_with_game(
    game: divax_core::GameId,
    functions: &'static [(u32, divax_rt::exec::GuestFn)],
) {
    let data = documents_dir();
    let _ = std::fs::create_dir_all(&data);
    let _ = std::fs::remove_file(data.join("ios-boot.log"));
    start_log_capture(data.join("ios-boot.log"));
    boot_log(&format!("main_with_game({})", game.spec().slug));

    std::panic::set_hook(Box::new(|info| {
        if info
            .payload()
            .downcast_ref::<divax_rt::exec::Stop>()
            .is_none()
        {
            show_error_on_screen(format!("Fatal panic: {info}"));
        }
    }));

    divax_cli::set_active_game(game);
    divax_cli::window::set_overlay_hook(overlay);
    divax_cli::window::set_loading_hook(loading_picture);
    divax_cli::window::set_window_runner(run_uikit);

    read_env(&data.join("env.txt"));
    // SAFETY: called once on main thread before background threads spawn.
    unsafe { std::env::set_var("DIVAX_DATA_DIR", &data) };

    let caches = caches_dir();
    let title_id = game.spec().title_id;
    let shader_cache = caches.join("shaders").join(title_id);
    let _ = std::fs::create_dir_all(&shader_cache);
    // SAFETY: as above.
    unsafe { std::env::set_var("DIVAX_SHADER_CACHE_DIR", &shader_cache) };

    // Prefer game assets bundled inside `<App>.app/game/`, falling back to `Documents/DivaX/Game/<ID>`.
    let bundled = bundle_dir().map(|b| b.join("game"));
    let docs_game = data.join("Game").join(title_id);
    let game_dir = bundled
        .as_ref()
        .filter(|g| g.join("exec/eboot.elf").is_file())
        .cloned()
        .unwrap_or(docs_game);

    let _ = SHADER_SEED_DIRS.set((bundled.map(|b| b.join("shaders")), shader_cache));

    if !game_dir.join("exec/eboot.elf").is_file() {
        boot_log(&format!(
            "missing game files in {} (re-package IPA without --no-data)",
            game_dir.display()
        ));
    }
    boot_log(&format!("game_dir = {}", game_dir.display()));
    let _ = std::env::set_current_dir(&game_dir);
    let s = |p: &str| game_dir.join(p).display().to_string();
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
    boot_log(&format!("divax_cli::command returned {code:?}"));
}
