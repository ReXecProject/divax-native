//! WinRT `CoreApplication` / `CoreWindow` host for Xbox One UWP.
//!
//! Runs a pure UWP `IFrameworkView` with edge-to-edge 1080p TV bounds
//! (`ApplicationViewBoundsMode::UseCoreWindow`), keeps the display awake via `DisplayRequest`, and
//! exposes the `CoreWindow` as a `raw_window_handle` (`RawWindowHandle::WinRt`) for
//! `divax-d3d12` (`CreateSwapChainForCoreWindow`).

use crate::{TARGET_HEIGHT, TARGET_WIDTH};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, WinRtWindowHandle, WindowHandle, WindowsDisplayHandle,
};
use std::cell::RefCell;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};
use windows::ApplicationModel::Core::{
    CoreApplication, CoreApplicationView, IFrameworkView, IFrameworkView_Impl,
    IFrameworkViewSource, IFrameworkViewSource_Impl,
};
use windows::ApplicationModel::{Package, SuspendingEventArgs};
use windows::Foundation::{EventHandler, TypedEventHandler};
use windows::Storage::ApplicationData;
use windows::System::Display::DisplayRequest;
use windows::System::{MemoryManager, VirtualKey};
use windows::UI::Core::{
    BackRequestedEventArgs, CoreProcessEventsOption, CoreWindow, CoreWindowEventArgs,
    KeyEventArgs, SystemNavigationManager, WindowSizeChangedEventArgs,
};
use windows::UI::ViewManagement::{ApplicationView, ApplicationViewBoundsMode};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::{HSTRING, IInspectable, Interface, Ref, Result, implement};

/// Read-only package install directory (`InstalledLocation`, containing bundled game assets).
pub fn installed_location() -> Option<PathBuf> {
    let pkg = Package::Current().ok()?;
    let folder = pkg.InstalledLocation().ok()?;
    let path = folder.Path().ok()?.to_string_lossy();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// Writable per-app data directory (`LocalFolder`, used for saves, logs, and writable shader cache).
pub fn local_folder() -> Option<PathBuf> {
    let data = ApplicationData::Current().ok()?;
    let folder = data.LocalFolder().ok()?;
    let path = folder.Path().ok()?.to_string_lossy();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// Remaining UWP memory budget in bytes (`AppMemoryUsageLimit - AppMemoryUsage`), when available.
pub fn available_memory_bytes() -> Option<u64> {
    let limit = MemoryManager::AppMemoryUsageLimit().ok()?;
    let used = MemoryManager::AppMemoryUsage().ok()?;
    Some(limit.saturating_sub(used))
}

/// Holds a live `CoreWindow` and implements `HasWindowHandle` (`RawWindowHandle::WinRt`) so
/// `divax-gpu` / `divax-d3d12` can attach a `CreateSwapChainForCoreWindow` swapchain.
pub struct CoreWindowSurface {
    window: CoreWindow,
}

// SAFETY: `CoreWindow` is a WinRT agile/COM pointer held alive for the renderer's swapchain
// creation and lifetime.
unsafe impl Send for CoreWindowSurface {}
unsafe impl Sync for CoreWindowSurface {}

impl CoreWindowSurface {
    pub fn new(window: CoreWindow) -> Self {
        Self { window }
    }
}

impl HasWindowHandle for CoreWindowSurface {
    fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
        let ptr = self.window.as_raw();
        let Some(nn) = NonNull::new(ptr) else {
            return Err(HandleError::Unavailable);
        };
        let raw = RawWindowHandle::WinRt(WinRtWindowHandle::new(nn));
        // SAFETY: `self.window` stays alive for the lifetime of `&self`.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

impl HasDisplayHandle for CoreWindowSurface {
    fn display_handle(&self) -> std::result::Result<DisplayHandle<'_>, HandleError> {
        let raw = RawDisplayHandle::Windows(WindowsDisplayHandle::new());
        // SAFETY: Windows display handle carries no borrowed pointer.
        Ok(unsafe { DisplayHandle::borrow_raw(raw) })
    }
}

/// Events forwarded from the WinRT UI thread to the game/renderer host.
pub enum WindowEvent {
    Ready {
        surface: CoreWindowSurface,
        width: u32,
        height: u32,
    },
    Resized {
        width: u32,
        height: u32,
    },
    Suspending,
    Resuming,
    Closed,
}

type EventCallback = Arc<Mutex<Box<dyn FnMut(WindowEvent) + Send + 'static>>>;

/// Compute the target physical swapchain size for Xbox One: always 16:9, capped at 1080p
/// (`1920 × 1080`) so 4K TVs do not overload Xbox One's GCN 1.1 GPU.
fn xbox_swapchain_size(window: &CoreWindow) -> (u32, u32) {
    let bounds = window.Bounds().ok();
    match bounds {
        Some(r) if r.Width > 0.0 && r.Height > 0.0 => {
            // Xbox One UWP often presents 960x540 DIPs (200% TV scale) on a 1080p display, or
            // 1920x1080 DIPs. Snap up to 1080p when aspect is ~16:9, and cap at 1920x1080.
            let aspect = r.Width / r.Height;
            if (aspect - (16.0 / 9.0)).abs() < 0.08 {
                (TARGET_WIDTH, TARGET_HEIGHT)
            } else {
                let w = (r.Width.round() as u32).clamp(960, TARGET_WIDTH);
                let h = (r.Height.round() as u32).clamp(544, TARGET_HEIGHT);
                (w, h)
            }
        }
        _ => (TARGET_WIDTH, TARGET_HEIGHT),
    }
}

#[implement(IFrameworkViewSource)]
struct ViewSource {
    callback: EventCallback,
}

impl IFrameworkViewSource_Impl for ViewSource_Impl {
    fn CreateView(&self) -> Result<IFrameworkView> {
        let view = XboxView {
            callback: self.callback.clone(),
            window: RefCell::new(None),
            display_request: RefCell::new(None),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        Ok(view.into())
    }
}

#[implement(IFrameworkView)]
struct XboxView {
    callback: EventCallback,
    window: RefCell<Option<CoreWindow>>,
    display_request: RefCell<Option<DisplayRequest>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

impl XboxView {
    fn emit(&self, event: WindowEvent) {
        if let Ok(mut cb) = self.callback.lock() {
            cb(event);
        }
    }
}

impl IFrameworkView_Impl for XboxView_Impl {
    fn Initialize(&self, _applicationview: Ref<'_, CoreApplicationView>) -> Result<()> {
        crate::log::line("[xbone] IFrameworkView::Initialize");
        let cb_suspend = self.callback.clone();
        let _ = CoreApplication::Suspending(&EventHandler::<SuspendingEventArgs>::new(
            move |_, args| {
                crate::log::line("[xbone] CoreApplication::Suspending");
                let deferral = args
                    .as_ref()
                    .and_then(|a| a.SuspendingOperation().ok())
                    .and_then(|op| op.GetDeferral().ok());
                if let Ok(mut cb) = cb_suspend.lock() {
                    cb(WindowEvent::Suspending);
                }
                if let Some(d) = deferral {
                    let _ = d.Complete();
                }
                Ok(())
            },
        ));
        let cb_resume = self.callback.clone();
        let _ = CoreApplication::Resuming(&EventHandler::<IInspectable>::new(move |_, _| {
            crate::log::line("[xbone] CoreApplication::Resuming");
            if let Ok(mut cb) = cb_resume.lock() {
                cb(WindowEvent::Resuming);
            }
            Ok(())
        }));
        Ok(())
    }

    fn SetWindow(&self, window: Ref<'_, CoreWindow>) -> Result<()> {
        crate::log::line("[xbone] IFrameworkView::SetWindow");
        let Some(win) = window.as_ref().cloned() else {
            return Ok(());
        };
        // Remove Xbox TV safe-area overscan border so DivaX fills the entire 1920x1080 screen.
        if let Ok(view) = ApplicationView::GetForCurrentView() {
            let _ = view.SetDesiredBoundsMode(ApplicationViewBoundsMode::UseCoreWindow);
        }
        // Prevent Xbox One's B button / Back navigation from suspending the app back to Dev Home.
        if let Ok(nav) = SystemNavigationManager::GetForCurrentView()
            && nav
                .BackRequested(&EventHandler::<BackRequestedEventArgs>::new(
                    |_, args| {
                        if let Some(a) = args.as_ref() {
                            let _ = a.SetHandled(true);
                        }
                        Ok(())
                    },
                ))
                .is_ok()
        {
            crate::log::line("[xbone] SystemNavigationManager::BackRequested hooked (B stays in-game)");
        }
        let _ = win.KeyDown(&TypedEventHandler::<CoreWindow, KeyEventArgs>::new(
            |_, args| {
                if let Some(a) = args.as_ref()
                    && let Ok(vk) = a.VirtualKey()
                    && (vk == VirtualKey::GamepadB
                        || vk == VirtualKey::GoBack
                        || vk == VirtualKey::Escape
                        || (195..=218).contains(&vk.0))
                {
                    let _ = a.SetHandled(true);
                }
                Ok(())
            },
        ));
        // Keep the Xbox TV display awake while playing with a controller.
        if let Ok(req) = DisplayRequest::new() {
            if req.RequestActive().is_ok() {
                *self.display_request.borrow_mut() = Some(req);
            }
        }
        let cb_size = self.callback.clone();
        let _ = win.SizeChanged(&TypedEventHandler::<CoreWindow, WindowSizeChangedEventArgs>::new(
            move |sender, _| {
                let (w, h) = sender
                    .as_ref()
                    .map(xbox_swapchain_size)
                    .unwrap_or((TARGET_WIDTH, TARGET_HEIGHT));
                crate::log::line(&format!("[xbone] SizeChanged -> {w}x{h}"));
                if let Ok(mut cb) = cb_size.lock() {
                    cb(WindowEvent::Resized {
                        width: w,
                        height: h,
                    });
                }
                Ok(())
            },
        ));
        let cb_close = self.callback.clone();
        let closed_flag = self.closed.clone();
        let _ = win.Closed(&TypedEventHandler::<CoreWindow, CoreWindowEventArgs>::new(
            move |_, _| {
                crate::log::line("[xbone] CoreWindow::Closed");
                closed_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Ok(mut cb) = cb_close.lock() {
                    cb(WindowEvent::Closed);
                }
                Ok(())
            },
        ));
        *self.window.borrow_mut() = Some(win);
        Ok(())
    }

    fn Load(&self, _entrypoint: &HSTRING) -> Result<()> {
        crate::log::line("[xbone] IFrameworkView::Load");
        Ok(())
    }

    fn Run(&self) -> Result<()> {
        crate::log::line("[xbone] IFrameworkView::Run");
        let Some(win) = self.window.borrow().clone() else {
            return Ok(());
        };
        let _ = win.Activate();
        let (width, height) = xbox_swapchain_size(&win);
        crate::log::line(&format!(
            "[xbone] CoreWindow active, swapchain target {width}x{height}"
        ));
        self.emit(WindowEvent::Ready {
            surface: CoreWindowSurface::new(win.clone()),
            width,
            height,
        });
        if let Ok(dispatcher) = win.Dispatcher() {
            let _ = dispatcher.ProcessEvents(CoreProcessEventsOption::ProcessUntilQuit);
        }
        Ok(())
    }

    fn Uninitialize(&self) -> Result<()> {
        crate::log::line("[xbone] IFrameworkView::Uninitialize");
        if let Some(req) = self.display_request.borrow_mut().take() {
            let _ = req.RequestRelease();
        }
        Ok(())
    }
}

/// Initialize the WinRT apartment and run the UWP `CoreApplication` event loop.
///
/// `on_event` receives `WindowEvent::Ready` once the `CoreWindow` is active and ready for
/// Direct3D swapchain attachment, followed by resize/suspend/resume/close events.
pub fn run(on_event: impl FnMut(WindowEvent) + Send + 'static) -> std::result::Result<(), String> {
    // SAFETY: initializes WinRT on the main thread; S_FALSE if already initialized is fine.
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    let source: IFrameworkViewSource = ViewSource {
        callback: Arc::new(Mutex::new(Box::new(on_event))),
    }
    .into();
    CoreApplication::Run(&source).map_err(|e| format!("CoreApplication::Run failed: {e}"))
}
