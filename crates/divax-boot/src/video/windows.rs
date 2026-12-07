//! Windows: Media Foundation's H.264 decoder (`CLSID_MSH264DecoderMFT`, part of Windows 10 and
//! 11 except the N editions), driven directly as a transform: one access unit in (Annex B, as
//! the game hands it), every picture it has ready out, as NV12.
//!
//! The decoder puts pictures in display order itself and carries each access unit's timestamp
//! to its picture, so the game's `pts` is passed through as the sample time. Its pictures are
//! padded to whole macroblocks (1920x1088 for 1080 lines); the visible area comes from the
//! output type's minimum display aperture. Without the decoder, movies show black, as before.

use super::DecodedFrame;
use std::collections::VecDeque;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, IMF2DBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE,
    MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFSTARTUP_NOSOCKET, MFStartup, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoArea, MFVideoFormat_H264, MFVideoFormat_NV12,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::core::Interface;

/// The decoder's output: padded size, visible size, bytes per row.
#[derive(Clone, Copy, Default)]
struct Layout {
    coded: (u32, u32),
    visible: (u32, u32),
    stride: u32,
}

pub(crate) struct HostDecoder {
    mft: Option<IMFTransform>,
    layout: Layout,
    /// Bytes an output sample must hold, when the decoder wants them from us.
    out_size: u32,
    provides: bool,
    queue: VecDeque<DecodedFrame>,
    logged: bool,
    failed: bool,
}

// SAFETY: used only behind the `decoders()` mutex, by one thread at a time; the decoder is a
// free-threaded COM object.
unsafe impl Send for HostDecoder {}

/// Media Foundation, started once for the process.
fn started() -> bool {
    static STARTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *STARTED.get_or_init(|| {
        // SAFETY: plain start-up calls; COM may already be set up on this thread, either way.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok()
        }
    })
}

/// The pts pair as a sample time (its bits; Media Foundation passes them through untouched).
fn sample_time(pts: (u32, u32)) -> i64 {
    ((u64::from(pts.0) << 32) | u64::from(pts.1)) as i64
}

impl HostDecoder {
    /// Pictures come out in display order: the decoder reorders them itself.
    pub(crate) const DISPLAY_ORDER: bool = true;

    pub(crate) fn new() -> Self {
        Self {
            mft: None,
            layout: Layout::default(),
            out_size: 0,
            provides: false,
            queue: VecDeque::new(),
            logged: false,
            failed: false,
        }
    }

    fn complain(&mut self, what: &str) {
        if !self.logged {
            self.logged = true;
            eprintln!("[video] {what}; movies will be black");
        }
    }

    /// The decoder, made on first use.
    fn ready(&mut self) -> Option<IMFTransform> {
        if self.failed {
            return None;
        }
        if let Some(m) = &self.mft {
            return Some(m.clone());
        }
        match Self::open() {
            Ok(mft) => {
                self.mft = Some(mft.clone());
                if let Err(e) = self.pick_output(&mft) {
                    self.failed = true;
                    self.complain(&format!("H.264 decoder output: {e}"));
                    return None;
                }
                eprintln!("[video] Media Foundation H.264 decoder");
                Some(mft)
            }
            Err(e) => {
                self.failed = true;
                self.complain(&format!("no Media Foundation H.264 decoder ({e})"));
                None
            }
        }
    }

    fn open() -> windows::core::Result<IMFTransform> {
        if !started() {
            return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL));
        }
        // SAFETY: COM calls on objects made here, with valid attribute keys.
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            mft.SetInputType(0, &input, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(mft)
        }
    }

    /// Choose NV12 output, and learn its layout. Again whenever the stream changes size.
    fn pick_output(&mut self, mft: &IMFTransform) -> windows::core::Result<()> {
        // SAFETY: COM calls on the live decoder and the types it hands out.
        unsafe {
            let mut chosen: Option<IMFMediaType> = None;
            for i in 0.. {
                let Ok(t) = mft.GetOutputAvailableType(0, i) else {
                    break;
                };
                if t.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    chosen = Some(t);
                    break;
                }
            }
            let t = chosen.ok_or_else(|| windows::core::Error::from_hresult(MF_E_NOTACCEPTING))?;
            mft.SetOutputType(0, &t, 0)?;
            let t = mft.GetOutputCurrentType(0)?;
            let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let coded = ((size >> 32) as u32, size as u32);
            let mut area = MFVideoArea::default();
            let visible = match t.GetBlob(
                &MF_MT_MINIMUM_DISPLAY_APERTURE,
                std::slice::from_raw_parts_mut((&raw mut area).cast::<u8>(), size_of::<MFVideoArea>()),
                None,
            ) {
                Ok(()) if area.Area.cx > 0 && area.Area.cy > 0 => {
                    (area.Area.cx as u32, area.Area.cy as u32)
                }
                _ => coded,
            };
            let stride = t
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|s| (s as i32).unsigned_abs())
                .unwrap_or(coded.0)
                .max(coded.0);
            self.layout = Layout {
                coded,
                visible: (visible.0.min(coded.0), visible.1.min(coded.1)),
                stride,
            };
            let info = mft.GetOutputStreamInfo(0)?;
            let flags = info.dwFlags as i32;
            self.provides = flags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                != 0;
            self.out_size = info.cbSize.max(stride * coded.1 * 3 / 2);
        }
        Ok(())
    }

    pub(crate) fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<DecodedFrame> {
        let mft = self.ready()?;
        if !es.is_empty() {
            match Self::sample(es, pts) {
                Ok(sample) => {
                    // SAFETY: a live decoder and a sample made for it.
                    let mut taken = unsafe { mft.ProcessInput(0, &sample, 0) };
                    if taken.as_ref().is_err_and(|e| e.code() == MF_E_NOTACCEPTING) {
                        // Full: take its pictures out first, then it takes this one.
                        self.receive(&mft);
                        // SAFETY: as above.
                        taken = unsafe { mft.ProcessInput(0, &sample, 0) };
                    }
                    if let Err(e) = taken
                        && !self.logged
                    {
                        self.logged = true;
                        eprintln!("[video] H.264 decode error {e} (es={} B)", es.len());
                    }
                }
                Err(e) => self.complain(&format!("cannot hand the decoder a sample ({e})")),
            }
            self.receive(&mft);
        }
        self.queue.pop_front()
    }

    /// An access unit as a Media Foundation sample stamped with `pts`.
    fn sample(es: &[u8], pts: (u32, u32)) -> windows::core::Result<IMFSample> {
        // SAFETY: the buffer is locked for `es.len()` writable bytes while copied into.
        unsafe {
            let buffer = MFCreateMemoryBuffer(es.len() as u32)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(es.as_ptr(), data, es.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(es.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(sample_time(pts))?;
            Ok(sample)
        }
    }

    /// Take every picture the decoder has ready.
    fn receive(&mut self, mft: &IMFTransform) {
        for _ in 0..64 {
            let given = if self.provides {
                None
            } else {
                // SAFETY: a new sample with one buffer big enough for a picture.
                let made = unsafe {
                    MFCreateSample().and_then(|s| {
                        s.AddBuffer(&MFCreateMemoryBuffer(self.out_size)?)?;
                        Ok(s)
                    })
                };
                match made {
                    Ok(s) => Some(s),
                    Err(e) => {
                        self.complain(&format!("cannot make an output sample ({e})"));
                        return;
                    }
                }
            };
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(given),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0;
            // SAFETY: one output buffer for stream 0; what the decoder puts in it is released
            // below.
            let result = unsafe { mft.ProcessOutput(0, &mut out, &mut status) };
            // SAFETY: taken out once each; the array is not used after.
            let (sample, events) = unsafe {
                (
                    std::mem::ManuallyDrop::take(&mut out[0].pSample),
                    std::mem::ManuallyDrop::take(&mut out[0].pEvents),
                )
            };
            drop(events);
            match result {
                Ok(()) => {
                    if let Some(s) = sample
                        && let Some(f) = self.picture(&s)
                    {
                        self.queue.push_back(f);
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if let Err(e) = self.pick_output(mft) {
                        self.failed = true;
                        self.complain(&format!("H.264 decoder output: {e}"));
                        return;
                    }
                }
                Err(e) => {
                    if !self.logged {
                        self.logged = true;
                        eprintln!("[video] H.264 decoder output error {e}");
                    }
                    return;
                }
            }
        }
    }

    /// A decoded NV12 sample as a picture of its visible area.
    fn picture(&mut self, sample: &IMFSample) -> Option<DecodedFrame> {
        let Layout {
            coded,
            visible: (width, height),
            stride,
        } = self.layout;
        if width == 0 || height == 0 {
            return None;
        }
        // SAFETY: the buffer is locked while read; reads stay inside the planes' rows, checked
        // against the locked length.
        unsafe {
            let pts = sample.GetSampleTime().ok().map_or((u32::MAX, u32::MAX), |t| {
                ((t as u64 >> 32) as u32, t as u32)
            });
            let buffer = sample.ConvertToContiguousBuffer().ok()?;
            let (mut base, mut pitch, mut len) = (std::ptr::null_mut(), stride as i32, 0u32);
            let two_d = buffer.cast::<IMF2DBuffer>().ok();
            let locked_2d = two_d
                .as_ref()
                .is_some_and(|b| b.Lock2D(&mut base, &mut pitch).is_ok());
            if locked_2d {
                len = (pitch.unsigned_abs() * coded.1 * 3 / 2).max(1);
            } else {
                buffer.Lock(&mut base, None, Some(&mut len)).ok()?;
            }
            let pitch = pitch.unsigned_abs() as usize;
            let (w, h) = (width as usize, height as usize);
            let uv_at = pitch * coded.1 as usize;
            let needed = uv_at + pitch * h.div_ceil(2);
            let frame = (pitch >= w && base as usize != 0 && len as usize >= needed).then(|| {
                let bytes = std::slice::from_raw_parts(base, len as usize);
                let mut y_plane = Vec::with_capacity(w * h);
                for row in 0..h {
                    y_plane.extend_from_slice(&bytes[row * pitch..row * pitch + w]);
                }
                let chroma_row = w.div_ceil(2) * 2;
                let mut uv_plane = Vec::with_capacity(chroma_row * h.div_ceil(2));
                for row in 0..h.div_ceil(2) {
                    let at = uv_at + row * pitch;
                    uv_plane.extend_from_slice(&bytes[at..at + chroma_row]);
                }
                DecodedFrame {
                    width,
                    height,
                    y_plane,
                    uv_plane,
                    pts,
                }
            });
            if locked_2d {
                if let Some(b) = &two_d {
                    let _ = b.Unlock2D();
                }
            } else {
                let _ = buffer.Unlock();
            }
            if frame.is_none() {
                self.complain(&format!("unexpected picture layout (pitch {pitch}, {len} bytes)"));
            }
            frame
        }
    }

    pub(crate) fn finish(&mut self) -> Option<DecodedFrame> {
        if let Some(mft) = self.mft.clone() {
            // Drain what is held back, then start fresh for the next movie.
            // SAFETY: messages to a live decoder.
            unsafe {
                if mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0).is_ok() {
                    self.receive(&mft);
                }
                let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
        }
        self.queue.pop_front()
    }
}
