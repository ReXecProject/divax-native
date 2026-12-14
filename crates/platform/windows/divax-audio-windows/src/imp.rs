//! Windows: WASAPI in shared mode, event-driven, on the default output device.
//!
//! The stream is 16-bit at the game's rate; Windows converts it to the mixer's format
//! (`AUTOCONVERTPCM`), so any device takes it. The device thread is ours, in the MMCSS "Pro
//! Audio" class: each time the engine signals that a period was played, it tops the device's
//! buffer up from the ring and wakes the producer — the same rhythm as the ALSA thread on Linux
//! and Core Audio's render callback on macOS.

use crate::{FillFn, QueuedFn};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
#[cfg(not(target_vendor = "uwp"))]
use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient, WAVE_FORMAT_PCM,
    WAVEFORMATEX,
};
#[cfg(not(target_vendor = "uwp"))]
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
#[cfg(not(target_vendor = "uwp"))]
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};
#[cfg(target_vendor = "uwp")]
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
#[cfg(not(target_vendor = "uwp"))]
use windows::core::w;

/// What the device's buffer should hold at most (100 ns units): short enough to follow the
/// game, long enough not to run dry when a wake-up is late. As on Linux.
const BUFFER_HNS: i64 = 300_000;

/// What the device thread and the game's thread share.
struct Shared {
    /// Frames per device period: what one wake-up takes (the "hardware cycle").
    cycle: AtomicUsize,
    /// Frames the device holds that have not been heard yet (its padding plus its latency).
    delay: AtomicUsize,
    stop: AtomicBool,
    /// Bumped after every write; the producer waits on it for room.
    writes: Mutex<u64>,
    wake: Condvar,
}

pub struct Device {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Device {
    pub fn start(
        fill: FillFn,
        _queued: QueuedFn,
        rate: u32,
        channels: usize,
    ) -> Option<Self> {
        let shared = Arc::new(Shared {
            cycle: AtomicUsize::new(0),
            delay: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            writes: Mutex::new(0),
            wake: Condvar::new(),
        });
        // The stream is made on the device thread, which owns its COM objects; it reports back
        // whether that worked.
        let (ready, started) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("divax-audio".into())
            .spawn({
                let shared = shared.clone();
                move || {
                    // A device that goes away (default output switched, headset
                    // unplugged) ends the stream run; reopen the then-default
                    // device and carry on instead of staying silent for good.
                    // Only a failure before the first successful open is final:
                    // `start` reports it and this thread ends, as before.
                    let mut announced = false;
                    loop {
                        if shared.stop.load(Ordering::Relaxed) {
                            break;
                        }
                        // SAFETY: COM calls with valid arguments on this thread.
                        match unsafe { Stream::open(rate, channels) } {
                            Ok(stream) => {
                                shared.cycle.store(stream.period, Ordering::Relaxed);
                                shared.delay.store(stream.latency, Ordering::Relaxed);
                                if !announced {
                                    let _ = ready.send(true);
                                    announced = true;
                                }
                                // SAFETY: as above.
                                unsafe { stream.run(&fill, channels, &shared) };
                            }
                            Err(e) => {
                                eprintln!("[audio] no sound device: {e}");
                                if !announced {
                                    let _ = ready.send(false);
                                    break;
                                }
                                eprintln!("[audio] reopening the sound device");
                            }
                        }
                        if shared.stop.load(Ordering::Relaxed) {
                            break;
                        }
                        for _ in 0..10 {
                            if shared.stop.load(Ordering::Relaxed) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                    // Let a waiting producer go.
                    *shared.writes.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                    shared.wake.notify_all();
                }
            })
            .ok()?;
        if !started.recv().unwrap_or(false) {
            let _ = thread.join();
            return None;
        }
        Some(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub fn latency_frames(&self) -> usize {
        self.shared.delay.load(Ordering::Relaxed)
    }

    pub fn cycle(&self) -> usize {
        self.shared.cycle.load(Ordering::Relaxed)
    }

    /// Wait for the device's next write, at most `timeout`.
    pub fn wait(&self, timeout: Duration) {
        let writes = self.shared.writes.lock().unwrap_or_else(|e| e.into_inner());
        let seen = *writes;
        let _ = self
            .shared
            .wake
            .wait_timeout_while(writes, timeout, |w| *w == seen);
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// An open, started WASAPI stream, used by the device thread only.
struct Stream {
    client: IAudioClient,
    render: IAudioRenderClient,
    event: HANDLE,
    /// The device's buffer and period, in frames.
    buffer: usize,
    period: usize,
    /// The stream's own latency, in frames.
    latency: usize,
}

#[cfg(target_vendor = "uwp")]
unsafe fn activate_default_audio_client() -> Result<IAudioClient, String> {
    use windows::Media::Devices::{AudioDeviceRole, MediaDevice};
    use windows::Win32::Media::Audio::{
        ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
        IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    };
    use windows::Win32::System::Com::{IAgileObject, IAgileObject_Impl};
    use windows::Win32::System::Threading::SetEvent;
    use windows::core::{HRESULT, Interface, PCWSTR, Ref, implement};

    #[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
    struct Handler {
        event: HANDLE,
        result: Mutex<Option<Result<IAudioClient, String>>>,
    }

    // SAFETY: HANDLE is a kernel event handle signaled once from the WASAPI activation thread.
    unsafe impl Send for Handler {}
    unsafe impl Sync for Handler {}

    impl IAgileObject_Impl for Handler_Impl {}

    impl IActivateAudioInterfaceCompletionHandler_Impl for Handler_Impl {
        fn ActivateCompleted(
            &self,
            op: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let outcome = match op.as_ref() {
                Some(op) => {
                    let mut hr = HRESULT(0);
                    let mut unk = None;
                    // SAFETY: valid out-pointers for GetActivateResult.
                    match unsafe { op.GetActivateResult(&mut hr, &mut unk) } {
                        Ok(()) if hr.is_ok() => match unk {
                            Some(u) => u.cast::<IAudioClient>().map_err(|e| e.to_string()),
                            None => Err("audio activation returned null interface".into()),
                        },
                        Ok(()) => Err(format!("audio activation failed: {hr:?}")),
                        Err(e) => Err(e.to_string()),
                    }
                }
                None => Err("missing audio activation operation".into()),
            };
            *self.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
            // SAFETY: live event handle.
            let _ = unsafe { SetEvent(self.event) };
            Ok(())
        }
    }

    let device_id = MediaDevice::GetDefaultAudioRenderId(AudioDeviceRole::Default)
        .map_err(|e| format!("GetDefaultAudioRenderId: {e}"))?;
    let event = unsafe { CreateEventW(None, true, false, None) }.map_err(|e| e.to_string())?;
    let handler_obj = Handler {
        event,
        result: Mutex::new(None),
    };
    let handler: IActivateAudioInterfaceCompletionHandler = handler_obj.into();
    let op = unsafe {
        ActivateAudioInterfaceAsync(
            PCWSTR(device_id.as_ptr()),
            &IAudioClient::IID,
            None,
            &handler,
        )
    }
    .map_err(|e| {
        let _ = unsafe { CloseHandle(event) };
        format!("ActivateAudioInterfaceAsync: {e}")
    })?;
    let wait = unsafe { WaitForSingleObject(event, 5000) };
    let _ = unsafe { CloseHandle(event) };
    drop(op);
    if wait != WAIT_OBJECT_0 {
        return Err("timed out waiting for UWP audio interface".into());
    }
    // SAFETY: `handler` was constructed from `Handler` above.
    let impl_ref: &Handler = unsafe { windows_core::AsImpl::as_impl(&handler) };
    let outcome = impl_ref
        .result
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_else(|| Err("no UWP audio activation result".into()));
    outcome
}

impl Stream {
    unsafe fn open(rate: u32, channels: usize) -> Result<Self, String> {
        unsafe {
            // S_FALSE (already initialized) is fine; a different apartment is too.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            #[cfg(not(target_vendor = "uwp"))]
            let client: IAudioClient = {
                let devices: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .map_err(|e| e.to_string())?;
                let device = devices
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(|e| e.to_string())?;
                device.Activate(CLSCTX_ALL, None).map_err(|e| e.to_string())?
            };
            #[cfg(target_vendor = "uwp")]
            let client: IAudioClient = activate_default_audio_client()?;
            let block = (channels * 2) as u16;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: channels as u16,
                nSamplesPerSec: rate,
                nAvgBytesPerSec: rate * u32::from(block),
                nBlockAlign: block,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    BUFFER_HNS,
                    0,
                    &format,
                    None,
                )
                .map_err(|e| format!("the device refused {rate} Hz, {channels} channels: {e}"))?;
            let event = CreateEventW(None, false, false, None).map_err(|e| e.to_string())?;
            let stream = |e: windows::core::Error| {
                let _ = CloseHandle(event);
                e.to_string()
            };
            client.SetEventHandle(event).map_err(stream)?;
            let buffer = client.GetBufferSize().map_err(stream)? as usize;
            let mut period_hns = 0;
            client.GetDevicePeriod(Some(&mut period_hns), None).map_err(stream)?;
            let frames = |hns: i64| (hns.max(0) as u64 * u64::from(rate)).div_ceil(10_000_000) as usize;
            let period = frames(period_hns).clamp(64, buffer);
            let latency = frames(client.GetStreamLatency().unwrap_or(0));
            let render: IAudioRenderClient = client.GetService().map_err(stream)?;
            // Start on a buffer of silence, so the first wake-up does not find it empty.
            let data = render.GetBuffer(buffer as u32).map_err(stream)?;
            std::ptr::write_bytes(data, 0, buffer * channels * 2);
            render.ReleaseBuffer(buffer as u32, 0).map_err(stream)?;
            client.Start().map_err(stream)?;
            if std::env::var_os("DIVAX_TRACE_AUDIO").is_some() {
                eprintln!(
                    "[audio] WASAPI: {rate} Hz, {channels} channels, period {period}, buffer {buffer} frames, latency {latency} frames"
                );
            }
            Ok(Self {
                client,
                render,
                event,
                buffer,
                period,
                latency,
            })
        }
    }

    /// The device thread: top the buffer up from the ring at every period, until stopped.
    unsafe fn run(self, fill: &FillFn, channels: usize, shared: &Shared) {
        #[cfg(not(target_vendor = "uwp"))]
        let mmcss = {
            let mut task = 0;
            // SAFETY: sets the calling thread's own class; undone below.
            unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) }.ok()
        };
        #[cfg(target_vendor = "uwp")]
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        }
        let mut scratch = vec![0i16; self.buffer * channels];
        while !shared.stop.load(Ordering::Relaxed) {
            // SAFETY: a live event handle. A timeout (device gone quiet) just checks `stop`.
            if unsafe { WaitForSingleObject(self.event, 200) } != WAIT_OBJECT_0 {
                continue;
            }
            // SAFETY: a started client.
            let Ok(padding) = (unsafe { self.client.GetCurrentPadding() }) else {
                eprintln!("[audio] the sound device stopped");
                break;
            };
            let padding = padding as usize;
            let room = self.buffer.saturating_sub(padding);
            // One period per wake-up as Core Audio pulls; all the room if the device is about to
            // run dry, so a late wake-up is caught up.
            let frames = if padding < self.period { room } else { room.min(self.period) };
            if frames > 0 {
                let out = &mut scratch[..frames * channels];
                fill(out, channels);
                // SAFETY: `frames` fits the room the device reported; the buffer it returns holds
                // that many interleaved 16-bit frames until it is released.
                let wrote = unsafe {
                    self.render.GetBuffer(frames as u32).and_then(|data| {
                        std::ptr::copy_nonoverlapping(out.as_ptr(), data.cast::<i16>(), out.len());
                        self.render.ReleaseBuffer(frames as u32, 0)
                    })
                };
                if wrote.is_err() {
                    eprintln!("[audio] the sound device stopped");
                    break;
                }
            }
            shared
                .delay
                .store(padding + frames + self.latency, Ordering::Relaxed);
            *shared.writes.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            shared.wake.notify_all();
        }
        // SAFETY: the stream and event are not used after this.
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
            #[cfg(not(target_vendor = "uwp"))]
            if let Some(h) = mmcss {
                let _ = AvRevertMmThreadCharacteristics(h);
            }
        }
    }
}

/// The MMCSS "Pro Audio" class for the calling thread (the producer that mixes the game's
/// sound): its wake-ups are then on time whatever else the machine is doing. Windows has no
/// period/constraint hints like macOS, so those are not used. The class stays for the thread's
/// life.
pub fn realtime_thread(_period: Duration, _computation: Duration, _constraint: Duration) -> bool {
    #[cfg(target_vendor = "uwp")]
    {
        // SAFETY: raises the calling thread's priority without linking `avrt.dll`.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) }.is_ok()
    }
    #[cfg(not(target_vendor = "uwp"))]
    {
        let mut task = 0;
        // SAFETY: sets the calling thread's own class.
        unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) }.is_ok()
    }
}
