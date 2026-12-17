//! The layer of a window's view that frames are presented to.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSColor, NSView};
use objc2_core_foundation::CGSize;
use objc2_metal::{MTLCreateSystemDefaultDevice, MTLPixelFormat};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub struct WindowLayer(Retained<CAMetalLayer>);

/// Told when a frame reaches the screen, with the time it did (`CACurrentMediaTime` seconds: a
/// vertical blank of the display).
static PRESENTED: std::sync::OnceLock<fn(f64)> = std::sync::OnceLock::new();

/// How long the last shown frame took from being handed to the GPU to reaching the screen (µs).
static SHOWN_AFTER: AtomicU64 = AtomicU64::new(0);

/// How long the last shown frame took from being handed to the GPU to reaching the screen.
pub fn present_latency() -> Option<f64> {
    match SHOWN_AFTER.load(Ordering::Relaxed) {
        0 => None,
        us => Some(us as f64 / 1e6),
    }
}

#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {
    fn CACurrentMediaTime() -> f64;
}

/// Call `f` with the time each presented frame reached the screen.
pub fn on_presented(f: fn(f64)) {
    let _ = PRESENTED.set(f);
}

/// Report when `drawable` reaches the screen to the [`on_presented`] hook. Call before presenting.
pub(crate) fn watch_presented(drawable: &ProtocolObject<dyn CAMetalDrawable>) {
    use objc2_metal::MTLDrawable;
    let hook = PRESENTED.get().copied();
    // SAFETY: a plain clock read.
    let encoded = unsafe { CACurrentMediaTime() };
    let block = block2::RcBlock::new(move |shown: NonNull<ProtocolObject<dyn MTLDrawable>>| {
        // SAFETY: Metal passes the drawable it presented.
        let time = unsafe { shown.as_ref() }.presentedTime();
        // 0: the frame was dropped, never shown.
        if time > 0.0 {
            SHOWN_AFTER.store(((time - encoded).max(0.0) * 1e6) as u64, Ordering::Relaxed);
            if let Some(hook) = hook {
                hook(time);
            }
        }
    });
    // SAFETY: the drawable keeps the block until it runs.
    unsafe { drawable.addPresentedHandler(block2::RcBlock::as_ptr(&block)) };
}

/// Pause asking the layer for drawables while the app is in the background: `nextDrawable`
/// can wait for a visible presentation that will not come, stalling the render thread (and the
/// guest's frame queue behind it) until the app returns.
static PRESENT_PAUSED: AtomicBool = AtomicBool::new(false);

pub fn set_present_paused(paused: bool) {
    PRESENT_PAUSED.store(paused, Ordering::Release);
}

// SAFETY: a CAMetalLayer may be asked for drawables and resized from any one thread; only the
// thread that owns this does so.
unsafe impl Send for WindowLayer {}

impl WindowLayer {
    /// Back the window's content view with a Metal layer.
    ///
    /// # Safety
    /// `view` must be a live `NSView` on macOS or `UIView` on iOS, and this the main thread.
    #[cfg(target_os = "macos")]
    pub unsafe fn attach(view: NonNull<c_void>) -> Option<Self> {
        let device = MTLCreateSystemDefaultDevice()?;
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&device));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        layer.setFramebufferOnly(true);
        layer.setOpaque(true);
        // Double-buffering caps queued presentable frames to 1 ahead instead of 2 (-16.7 ms at 60 Hz).
        layer.setMaximumDrawableCount(2);
        layer.setAllowsNextDrawableTimeout(true);
        // SAFETY: the caller gives a live NSView on the main thread.
        let view: &NSView = unsafe { view.cast().as_ref() };
        if let Some(window) = view.window() {
            window.setBackgroundColor(Some(&NSColor::blackColor()));
            let scale = window.backingScaleFactor();
            if scale > 0.0 {
                layer.setContentsScale(scale);
            }
        }
        // Layer-hosting order: assign the layer before enabling wantsLayer so AppKit leaves
        // the CAMetalLayer's geometry and contentsScale under our control.
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        Some(Self(layer))
    }

    /// Back a UIKit `UIView` with a `CAMetalLayer` (reusing the view's own layer when its
    /// `+layerClass` is already `CAMetalLayer`).
    ///
    /// # Safety
    /// `view` must be a live `UIView` on the main thread.
    #[cfg(target_os = "ios")]
    pub unsafe fn attach(view: NonNull<c_void>) -> Option<Self> {
        use objc2::msg_send;
        use objc2::runtime::{AnyClass, AnyObject, Bool};
        use objc2::ClassType;
        use objc2_core_foundation::CGRect;
        let device = MTLCreateSystemDefaultDevice()?;
        let ui_view = view.cast::<AnyObject>().as_ptr();
        // SAFETY: the caller provides a live `UIView` on the main thread.
        let view_layer: *mut AnyObject = unsafe { msg_send![ui_view, layer] };
        let is_metal_layer: Bool = if view_layer.is_null() {
            Bool::NO
        } else {
            unsafe { msg_send![view_layer, isKindOfClass: CAMetalLayer::class()] }
        };
        let layer = if is_metal_layer.as_bool() {
            // SAFETY: checked `isKindOfClass:` against `CAMetalLayer`.
            unsafe { Retained::retain(view_layer.cast::<CAMetalLayer>()) }?
        } else {
            let made = CAMetalLayer::new();
            let bounds: CGRect = unsafe { msg_send![ui_view, bounds] };
            made.setFrame(bounds);
            if !view_layer.is_null() {
                unsafe {
                    let _: () = msg_send![view_layer, addSublayer: &*made];
                }
            }
            made
        };
        layer.setDevice(Some(&device));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        layer.setFramebufferOnly(true);
        layer.setOpaque(true);
        layer.setMaximumDrawableCount(2);
        layer.setAllowsNextDrawableTimeout(true);
        if let Some(screen_cls) = AnyClass::get(c"UIScreen") {
            let screen: *mut AnyObject = unsafe { msg_send![screen_cls, mainScreen] };
            if !screen.is_null() {
                let scale: f64 = unsafe { msg_send![screen, nativeScale] };
                if scale > 0.0 {
                    layer.setContentsScale(scale);
                }
            }
        }
        Some(Self(layer))
    }

    /// Update the layer's Retina backing scale factor.
    pub fn set_scale_factor(&self, scale: f64) {
        if scale > 0.0 {
            self.0.setContentsScale(scale);
        }
    }

    /// The window's size in pixels.
    pub fn resize(&self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.0
            .setDrawableSize(CGSize::new(f64::from(width), f64::from(height)));
    }

    /// Enable or disable vertical sync on the Metal drawable layer.
    pub fn set_vsync(&self, on: bool) {
        #[cfg(target_os = "macos")]
        self.0.setDisplaySyncEnabled(on);
        #[cfg(not(target_os = "macos"))]
        let _ = on;
        // Triple-buffered drawables under vsync prevent phase-drift halving to 30 fps.
        self.0.setMaximumDrawableCount(if on { 3 } else { 2 });
    }

    pub(crate) fn next(&self) -> Option<Retained<ProtocolObject<dyn CAMetalDrawable>>> {
        if PRESENT_PAUSED.load(Ordering::Acquire) {
            return None;
        }
        self.0.nextDrawable()
    }

    pub(crate) fn size(&self) -> (f64, f64) {
        let s = self.0.drawableSize();
        (s.width, s.height)
    }
}

/// Ask macOS not to slow the process down while its window is in the background (the game keeps
/// its own time with timers, which App Nap would stretch), and not to put the display to sleep
/// while it runs. For the life of the process.
#[cfg(target_os = "macos")]
pub fn stay_awake() {
    use objc2_foundation::{NSActivityOptions, NSProcessInfo, ns_string};
    let activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
        // The display too: playing with a gamepad is not user activity to macOS, and the
        // screen would dim and sleep during a song.
        NSActivityOptions::UserInitiated
            | NSActivityOptions::LatencyCritical
            | NSActivityOptions::IdleDisplaySleepDisabled,
        ns_string!("game running"),
    );
    std::mem::forget(activity);
}

#[cfg(target_os = "ios")]
pub fn stay_awake() {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    if let Some(cls) = AnyClass::get(c"UIApplication") {
        // SAFETY: `sharedApplication` returns the singleton `UIApplication` or null.
        unsafe {
            let app: *mut AnyObject = msg_send![cls, sharedApplication];
            if !app.is_null() {
                let _: () = msg_send![app, setIdleTimerDisabled: Bool::YES];
            }
        }
    }
}
