//! Pure-Rust `libvorbisfile` override for Project DIVA X (`PCSB01007`).
//!
//! Routes `ov_read_float` (`0x8139_0bee`), `ov_pcm_seek` (`0x8139_1102`), and `ov_clear`
//! (`0x8138_e86c`) to [`divax_sound::vorbis::VorbisStream`] (Symphonia), while leaving the
//! game's `ov_open_callbacks`, `ov_info`, `ov_comment` (`loop_begin`/`loop_end`), and `SceNgs`
//! bookkeeping untouched.
//!
//! Eliminates the ARMv7→Rust `SndOggDecoder` bug where 4-channel 48 kHz `.ogg` song streams
//! (such as *Love Trial*) emitted full-scale left-only 4.3 kHz ringing.

use crate::guest::{call, r32, w32};
use crate::memory;
use divax_rt::{Cpu, GuestMemory, exec::GuestFn};
use divax_sound::vorbis::VorbisStream;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

// `OggVorbis_File` offsets verified against PCSB01007 `g36`:
const VF_DATASOURCE: u32 = 0x00;
const VF_PCM_OFFSET: u32 = 0x50;
const VF_READY_STATE: u32 = 0x58;
const VF_CURRENT_LINK: u32 = 0x60;
const VF_CB_READ: u32 = 0x2c0;
const VF_CB_SEEK: u32 = 0x2c4;
const VF_CB_CLOSE: u32 = 0x2c8;
const VF_CB_TELL: u32 = 0x2cc;

const OV_EINVAL: u32 = (-130i32) as u32;
const MAX_CHANNELS: usize = 8;
const MAX_FRAMES: usize = 4096;
const SCRATCH_BYTES: u32 = 65536;

/// Guest-side planar buffer backing `float **pcm_channels` returned by `ov_read_float`.
#[derive(Clone, Copy)]
struct GuestPlanar {
    /// Guest address of `float *ptrs[MAX_CHANNELS]`.
    ptrs_addr: u32,
    /// Guest address of `float data[MAX_CHANNELS][MAX_FRAMES]`.
    data_addr: u32,
}

struct ActiveStream {
    stream: VorbisStream,
    planar: GuestPlanar,
    interleaved: Vec<f32>,
    pcm_offset: u64,
}

#[derive(Default)]
struct State {
    streams: HashMap<u32, ActiveStream>,
    free_planar: Vec<GuestPlanar>,
    scratch_guest: u32,
}

fn state() -> std::sync::MutexGuard<'static, State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn trace_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_SOUND").is_some())
}

fn alloc_guest_bytes(c: &mut Cpu, m: &mut GuestMemory, size: u32) -> u32 {
    let aligned = size.next_multiple_of(4096);
    crate::guest::with_frame(c, 16, |_c, name_addr| {
        let _ = m.write_bytes(name_addr, b"vorbis\0");
        let uid = memory::alloc(m, name_addr, 0, aligned, 0);
        memory::base(uid).unwrap_or(0)
    })
}

fn acquire_planar(c: &mut Cpu, m: &mut GuestMemory) -> Option<GuestPlanar> {
    if let Some(p) = state().free_planar.pop() {
        return Some(p);
    }
    let ptrs_size = (MAX_CHANNELS * 4) as u32;
    let data_size = (MAX_CHANNELS * MAX_FRAMES * 4) as u32;
    let base = alloc_guest_bytes(c, m, ptrs_size + data_size);
    if base == 0 {
        eprintln!("[vorbis] failed to allocate planar buffer");
        return None;
    }
    let ptrs_addr = base;
    let data_addr = base + ptrs_size;
    for ch in 0..MAX_CHANNELS {
        let ch_ptr = data_addr + (ch * MAX_FRAMES * 4) as u32;
        w32(m, ptrs_addr + (ch * 4) as u32, ch_ptr);
    }
    Some(GuestPlanar {
        ptrs_addr,
        data_addr,
    })
}

fn scratch_buf(c: &mut Cpu, m: &mut GuestMemory) -> u32 {
    let cur = state().scratch_guest;
    if cur != 0 {
        return cur;
    }
    let addr = alloc_guest_bytes(c, m, SCRATCH_BYTES);
    if addr != 0 {
        state().scratch_guest = addr;
    } else {
        eprintln!("[vorbis] failed to allocate scratch buffer");
    }
    addr
}

fn read_u64(m: &GuestMemory, addr: u32) -> u64 {
    let lo = r32(m, addr);
    let hi = r32(m, addr + 4);
    u64::from(lo) | (u64::from(hi) << 32)
}

fn write_u64(m: &mut GuestMemory, addr: u32, val: u64) {
    w32(m, addr, val as u32);
    w32(m, addr + 4, (val >> 32) as u32);
}

fn read_ogg_via_callbacks(c: &mut Cpu, m: &mut GuestMemory, vf: u32) -> Option<Vec<u8>> {
    let ds = r32(m, vf + VF_DATASOURCE);
    let read_fn = r32(m, vf + VF_CB_READ);
    let seek_fn = r32(m, vf + VF_CB_SEEK);
    let tell_fn = r32(m, vf + VF_CB_TELL);
    if ds == 0 || read_fn == 0 || seek_fn == 0 {
        return None;
    }
    let scratch = scratch_buf(c, m);
    if scratch == 0 {
        return None;
    }
    let saved_pos = if tell_fn != 0 {
        call(c, m, tell_fn, &[ds]) as i32
    } else {
        -1
    };
    // ARMv7 AAPCS: seek_func(void *ds, [pad], i64 offset_lo, offset_hi, int whence)
    let _ = call(c, m, seek_fn, &[ds, 0, 0, 0, 0]);
    let mut data = Vec::with_capacity(4 << 20);
    loop {
        let got = call(c, m, read_fn, &[scratch, 1, SCRATCH_BYTES, ds]);
        if got == 0 || got > SCRATCH_BYTES {
            break;
        }
        let Some(slice) = m.slice(scratch, got) else {
            break;
        };
        data.extend_from_slice(slice);
        if data.len() > 128 << 20 {
            break;
        }
    }
    if saved_pos >= 0 {
        let _ = call(c, m, seek_fn, &[ds, 0, saved_pos as u32, 0, 0]);
    }
    (!data.is_empty()).then_some(data)
}

fn ensure_stream(c: &mut Cpu, m: &mut GuestMemory, vf: u32) -> bool {
    if state().streams.contains_key(&vf) {
        return true;
    }
    let Some(bytes) = read_ogg_via_callbacks(c, m, vf) else {
        return false;
    };
    let mut stream = match VorbisStream::from_bytes(bytes) {
        Ok(s) => s,
        Err(e) => {
            if trace_on() {
                eprintln!("[vorbis] vf={vf:#x} open failed: {e}");
            }
            return false;
        }
    };
    let target = read_u64(m, vf + VF_PCM_OFFSET);
    if target > 0 {
        let _ = stream.seek_frame(target);
    }
    let Some(planar) = acquire_planar(c, m) else {
        return false;
    };
    let info = stream.info();
    if trace_on() {
        eprintln!(
            "[vorbis] vf={vf:#x} opened via Symphonia: {} ch, {} Hz, total {:?}, start {}",
            info.channels, info.sample_rate, info.total_frames, target
        );
    }
    state().streams.insert(
        vf,
        ActiveStream {
            stream,
            planar,
            interleaved: Vec::with_capacity(MAX_FRAMES * info.channels.min(MAX_CHANNELS)),
            pcm_offset: target,
        },
    );
    true
}

/// `long ov_read_float(OggVorbis_File *vf, float ***pcm_channels, int length, int *bitstream)`
/// (`0x8139_0bee`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(export_name = "g_81390bee"))]
pub unsafe fn ov_read_float(c: &mut Cpu, m: &mut GuestMemory) {
    let (vf, pcm_channels_out, length, bitstream_out) = (c.r[0], c.r[1], c.r[2] as i32, c.r[3]);
    if vf == 0 || (r32(m, vf + VF_READY_STATE) as i32) < 2 {
        c.r[0] = OV_EINVAL;
        return;
    }
    if length <= 0 {
        c.r[0] = 0;
        return;
    }
    if !ensure_stream(c, m, vf) {
        c.r[0] = OV_EINVAL;
        return;
    }
    let max_frames = (length as usize).min(MAX_FRAMES);
    let (got_frames, planar, channels, pcm_offset) = {
        let mut st = state();
        let Some(active) = st.streams.get_mut(&vf) else {
            c.r[0] = OV_EINVAL;
            return;
        };
        let ch = active.stream.info().channels.clamp(1, MAX_CHANNELS);
        active.interleaved.resize(max_frames * ch, 0.0);
        let got_samples = active.stream.read_interleaved_f32(&mut active.interleaved);
        let got_frames = got_samples / ch;
        let planar = active.planar;
        for f in 0..got_frames {
            let base_idx = f * ch;
            for c_idx in 0..ch {
                let sample = active.interleaved[base_idx + c_idx];
                let clean = if sample.is_finite() { sample } else { 0.0 };
                let dst = planar.data_addr + ((c_idx * MAX_FRAMES + f) * 4) as u32;
                w32(m, dst, clean.to_bits());
            }
        }
        active.pcm_offset = active.pcm_offset.saturating_add(got_frames as u64);
        (got_frames, planar, ch, active.pcm_offset)
    };
    let _ = channels;
    write_u64(m, vf + VF_PCM_OFFSET, pcm_offset);
    if pcm_channels_out != 0 {
        w32(m, pcm_channels_out, planar.ptrs_addr);
    }
    if bitstream_out != 0 {
        w32(m, bitstream_out, r32(m, vf + VF_CURRENT_LINK));
    }
    c.r[0] = got_frames as u32;
}

/// `int ov_pcm_seek(OggVorbis_File *vf, ogg_int64_t pos)` (`0x8139_1102`).
/// ARMv7 AAPCS: `r0 = vf`, `r2 = pos_lo`, `r3 = pos_hi`.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(export_name = "g_81391102"))]
pub unsafe fn ov_pcm_seek(c: &mut Cpu, m: &mut GuestMemory) {
    let vf = c.r[0];
    let pos = u64::from(c.r[2]) | (u64::from(c.r[3]) << 32);
    if vf == 0 {
        c.r[0] = OV_EINVAL;
        return;
    }
    if let Some(active) = state().streams.get_mut(&vf) {
        match active.stream.seek_frame(pos) {
            Ok(()) => {
                active.pcm_offset = pos;
                write_u64(m, vf + VF_PCM_OFFSET, pos);
                c.r[0] = 0;
            }
            Err(e) => {
                if trace_on() {
                    eprintln!("[vorbis] vf={vf:#x} seek({pos}) failed: {e}");
                }
                c.r[0] = OV_EINVAL;
            }
        }
    } else {
        write_u64(m, vf + VF_PCM_OFFSET, pos);
        c.r[0] = 0;
    }
}

/// `int ov_clear(OggVorbis_File *vf)` (`0x8138_e86c`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(export_name = "g_8138e86c"))]
pub unsafe fn ov_clear(c: &mut Cpu, m: &mut GuestMemory) {
    let vf = c.r[0];
    if vf == 0 {
        c.r[0] = 0;
        return;
    }
    let removed = {
        let mut st = state();
        let entry = st.streams.remove(&vf);
        if let Some(active) = &entry {
            st.free_planar.push(active.planar);
        }
        entry.is_some()
    };
    let ds = r32(m, vf + VF_DATASOURCE);
    let close_fn = r32(m, vf + VF_CB_CLOSE);
    if ds != 0 && close_fn != 0 {
        let _ = call(c, m, close_fn, &[ds]);
    }
    w32(m, vf + VF_DATASOURCE, 0);
    w32(m, vf + VF_READY_STATE, 0);
    write_u64(m, vf + VF_PCM_OFFSET, 0);
    if trace_on() && removed {
        eprintln!("[vorbis] vf={vf:#x} closed");
    }
    c.r[0] = 0;
}

pub static ENGINE: &[(u32, GuestFn)] = &[
    (0x8138_e86c, ov_clear),
    (0x8139_0bee, ov_read_float),
    (0x8139_1102, ov_pcm_seek),
];
