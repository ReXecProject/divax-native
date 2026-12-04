//! The layer of a window's view that frames are presented to.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::NSView;
use objc2_core_foundation::CGSize;
use objc2_metal::{MTLCreateSystemDefaultDevice, MTLPixelFormat};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use std::ffi::c_void;
use std::ptr::NonNull;

pub struct WindowLayer(Retained<CAMetalLayer>);

// SAFETY: a CAMetalLayer may be asked for drawables and resized from any one thread; only the
// thread that owns this does so.
unsafe impl Send for WindowLayer {}

impl WindowLayer {
    /// Back the window's content view with a Metal layer.
    ///
    /// # Safety
    /// `view` must be a live `NSView`, and this the main thread.
    pub unsafe fn attach(view: NonNull<c_void>) -> Option<Self> {
        let device = MTLCreateSystemDefaultDevice()?;
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&device));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        layer.setFramebufferOnly(true);
        // Double-buffering caps queued presentable frames to 1 ahead instead of 2 (-16.7 ms at 60 Hz).
        layer.setMaximumDrawableCount(2);
        // SAFETY: the caller gives a live NSView on the main thread.
        let view: &NSView = unsafe { view.cast().as_ref() };
        view.setWantsLayer(true);
        view.setLayer(Some(&layer));
        Some(Self(layer))
    }

    /// The window's size in pixels.
    pub fn resize(&self, width: u32, height: u32) {
        self.0
            .setDrawableSize(CGSize::new(f64::from(width), f64::from(height)));
    }

    /// Enable or disable vertical sync on the Metal drawable layer.
    pub fn set_vsync(&self, on: bool) {
        self.0.setDisplaySyncEnabled(on);
        // Triple-buffered drawables under vsync prevent phase-drift halving to 30 fps.
        self.0.setMaximumDrawableCount(if on { 3 } else { 2 });
    }

    pub(crate) fn next(&self) -> Option<Retained<ProtocolObject<dyn CAMetalDrawable>>> {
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
pub fn stay_awake() {
    use objc2_foundation::{NSActivityOptions, NSProcessInfo, ns_string};
    let activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
        // The display too: playing with a gamepad is not user activity to macOS, and the
        // screen would dim and sleep during a song.
        NSActivityOptions::UserInitiated
            | NSActivityOptions::LatencyCritical
            | NSActivityOptions::IdleDisplaySleepDisabled,
        ns_string!("oyun çalışıyor"),
    );
    std::mem::forget(activity);
}
