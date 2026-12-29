//! Full pure-Rust `libvorbisfile` replacement.
//!
//! Replaces the 10 `libvorbisfile` (`ov_*`) entry points used by the guest Ogg Vorbis streaming
//! decoder, routing every open, metadata query, seek, decode, and close straight to
//! [`divax_sound::vorbis::VorbisStream`] (Symphonia). Avoids guest-heap allocations during song
//! switches so repeated opens and closes keep guest memory strictly bounded.
//!
//! Eliminates multi-channel 48 kHz Ogg Vorbis decoding artifacts on the guest audio path.

use crate::guest::{call, r32, w32};
use crate::memory;
use divax_rt::{Cpu, GuestMemory, exec::GuestFn};
use divax_sound::vorbis::VorbisStream;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

// Guest `OggVorbis_File` struct layout offsets (32-bit ARMv7 ABI):
const VF_DATASOURCE: u32 = 0x00;
const VF_SEEKABLE: u32 = 0x04;
const VF_LINKS: u32 = 0x34;
const VF_VI: u32 = 0x48;
const VF_VC: u32 = 0x4c;
const VF_PCM_OFFSET: u32 = 0x50;
const VF_READY_STATE: u32 = 0x58;
const VF_CURRENT_LINK: u32 = 0x60;
const VF_CB_READ: u32 = 0x2c0;
const VF_CB_SEEK: u32 = 0x2c4;
const VF_CB_CLOSE: u32 = 0x2c8;
const VF_CB_TELL: u32 = 0x2cc;
const VF_SIZE: usize = 0x2d0;

const READY_OPENED: u32 = 3;
const OV_EINVAL: u32 = (-130i32) as u32;
const OV_ENOTVORBIS: u32 = (-132i32) as u32;
const MAX_CHANNELS: usize = 8;
const MAX_FRAMES: usize = 4096;
const SCRATCH_BYTES: u32 = 65536;
const VI_SIZE: u32 = 32;
const VC_SIZE: u32 = 16;
const META_ARENA_SIZE: u32 = 4096;

/// Reusable guest-side buffers for one open stream.
///
/// Pooled in [`State::free_slots`] on `ov_clear`, so total guest memory stays bounded
/// regardless of how many songs are opened and closed.
#[derive(Clone, Copy)]
struct GuestSlot {
    /// Guest address of `float *ptrs[MAX_CHANNELS]`.
    ptrs_addr: u32,
    /// Guest address of `float data[MAX_CHANNELS][MAX_FRAMES]`.
    data_addr: u32,
    /// Guest address of `vorbis_info` (32 bytes).
    vi_addr: u32,
    /// Guest address of `vorbis_comment` (16 bytes).
    vc_addr: u32,
    /// Guest arena holding `user_comments`, `comment_lengths`, `vendor`, and C strings.
    meta_addr: u32,
}

struct ActiveStream {
    stream: VorbisStream,
    slot: GuestSlot,
    interleaved: Vec<f32>,
    pcm_offset: u64,
}

#[derive(Default)]
struct State {
    streams: HashMap<u32, ActiveStream>,
    free_slots: Vec<GuestSlot>,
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

fn acquire_slot(c: &mut Cpu, m: &mut GuestMemory) -> Option<GuestSlot> {
    if let Some(s) = state().free_slots.pop() {
        return Some(s);
    }
    let ptrs_size = (MAX_CHANNELS * 4) as u32;
    let data_size = (MAX_CHANNELS * MAX_FRAMES * 4) as u32;
    let total = ptrs_size + data_size + VI_SIZE + VC_SIZE + META_ARENA_SIZE;
    let base = alloc_guest_bytes(c, m, total);
    if base == 0 {
        eprintln!("[vorbis] failed to allocate guest slot");
        return None;
    }
    let ptrs_addr = base;
    let data_addr = ptrs_addr + ptrs_size;
    let vi_addr = data_addr + data_size;
    let vc_addr = vi_addr + VI_SIZE;
    let meta_addr = vc_addr + VC_SIZE;
    for ch in 0..MAX_CHANNELS {
        let ch_ptr = data_addr + (ch * MAX_FRAMES * 4) as u32;
        w32(m, ptrs_addr + (ch * 4) as u32, ch_ptr);
    }
    Some(GuestSlot {
        ptrs_addr,
        data_addr,
        vi_addr,
        vc_addr,
        meta_addr,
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

fn populate_info_and_comments(m: &mut GuestMemory, slot: GuestSlot, stream: &VorbisStream) {
    let info = stream.info();
    // vorbis_info (32 bytes)
    w32(m, slot.vi_addr, 0); // version
    w32(m, slot.vi_addr + 0x04, info.channels as u32);
    w32(m, slot.vi_addr + 0x08, info.sample_rate);
    w32(m, slot.vi_addr + 0x0c, u32::MAX); // bitrate_upper
    w32(m, slot.vi_addr + 0x10, u32::MAX); // bitrate_nominal
    w32(m, slot.vi_addr + 0x14, u32::MAX); // bitrate_lower
    w32(m, slot.vi_addr + 0x18, u32::MAX); // bitrate_window
    w32(m, slot.vi_addr + 0x1c, 0); // codec_setup

    // vorbis_comment (16 bytes) backed by slot.meta_addr
    let _ = m.write_bytes(slot.meta_addr, &[0u8; META_ARENA_SIZE as usize]);
    let comments = stream.comments();
    let max_entries = comments.len().min(64);
    let ptrs_array = slot.meta_addr;
    let lens_array = ptrs_array + ((max_entries + 1) * 4) as u32;
    let mut cursor = lens_array + (max_entries * 4) as u32;
    let arena_end = slot.meta_addr + META_ARENA_SIZE;

    let vendor = b"symphonia\0";
    let vendor_addr = if cursor + vendor.len() as u32 <= arena_end {
        let a = cursor;
        let _ = m.write_bytes(a, vendor);
        cursor += (vendor.len() as u32).next_multiple_of(4);
        a
    } else {
        0
    };

    let mut written = 0usize;
    for entry in comments.iter().take(max_entries) {
        let bytes = entry.as_bytes();
        let needed = bytes.len() as u32 + 1;
        if cursor + needed > arena_end {
            break;
        }
        let str_addr = cursor;
        let _ = m.write_bytes(str_addr, bytes);
        let _ = m.write_bytes(str_addr + bytes.len() as u32, &[0]);
        cursor += needed;
        w32(m, ptrs_array + (written * 4) as u32, str_addr);
        w32(m, lens_array + (written * 4) as u32, bytes.len() as u32);
        written += 1;
    }
    w32(m, ptrs_array + (written * 4) as u32, 0); // NULL terminator

    w32(m, slot.vc_addr, ptrs_array); // user_comments
    w32(m, slot.vc_addr + 0x04, lens_array); // comment_lengths
    w32(m, slot.vc_addr + 0x08, written as u32); // comments
    w32(m, slot.vc_addr + 0x0c, vendor_addr); // vendor
}

fn read_ogg_via_callbacks(
    c: &mut Cpu,
    m: &mut GuestMemory,
    ds: u32,
    read_fn: u32,
    seek_fn: u32,
    tell_fn: u32,
    initial: u32,
    ibytes: usize,
) -> Option<Vec<u8>> {
    if ds == 0 || read_fn == 0 {
        return None;
    }
    let scratch = scratch_buf(c, m);
    if scratch == 0 {
        return None;
    }
    let mut data = Vec::with_capacity(4 << 20);
    if seek_fn != 0 {
        let saved_pos = if tell_fn != 0 {
            call(c, m, tell_fn, &[ds]) as i32
        } else {
            -1
        };
        // 32-bit guest ABI: seek_func(void *ds, [pad], i64 offset_lo, offset_hi, int whence)
        let _ = call(c, m, seek_fn, &[ds, 0, 0, 0, 0]);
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
    } else {
        if initial != 0 && ibytes > 0 {
            if let Some(prefix) = m.slice(initial, ibytes as u32) {
                data.extend_from_slice(prefix);
            }
        }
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
    }
    (!data.is_empty()).then_some(data)
}

fn close_vf(c: &mut Cpu, m: &mut GuestMemory, vf: u32) {
    let removed = {
        let mut st = state();
        let entry = st.streams.remove(&vf);
        if let Some(active) = &entry {
            st.free_slots.push(active.slot);
        }
        entry.is_some()
    };
    let ds = r32(m, vf + VF_DATASOURCE);
    let close_fn = r32(m, vf + VF_CB_CLOSE);
    if ds != 0 && close_fn != 0 {
        let _ = call(c, m, close_fn, &[ds]);
    }
    let _ = m.write_bytes(vf, &[0u8; VF_SIZE]);
    if trace_on() && removed {
        eprintln!("[vorbis] vf={vf:#x} closed");
    }
}

fn ensure_stream(c: &mut Cpu, m: &mut GuestMemory, vf: u32) -> bool {
    if state().streams.contains_key(&vf) {
        return true;
    }
    let ds = r32(m, vf + VF_DATASOURCE);
    let read_fn = r32(m, vf + VF_CB_READ);
    let seek_fn = r32(m, vf + VF_CB_SEEK);
    let tell_fn = r32(m, vf + VF_CB_TELL);
    let Some(bytes) = read_ogg_via_callbacks(c, m, ds, read_fn, seek_fn, tell_fn, 0, 0) else {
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
    let Some(slot) = acquire_slot(c, m) else {
        return false;
    };
    populate_info_and_comments(m, slot, &stream);
    w32(m, vf + VF_VI, slot.vi_addr);
    w32(m, vf + VF_VC, slot.vc_addr);
    let info = stream.info();
    if trace_on() {
        eprintln!(
            "[vorbis] vf={vf:#x} opened stream lazily: {} ch, {} Hz, total {:?}, start {}",
            info.channels, info.sample_rate, info.total_frames, target
        );
    }
    state().streams.insert(
        vf,
        ActiveStream {
            stream,
            slot,
            interleaved: Vec::with_capacity(MAX_FRAMES * info.channels.min(MAX_CHANNELS)),
            pcm_offset: target,
        },
    );
    true
}

/// `int ov_open_callbacks(void *ds, OggVorbis_File *vf, const char *initial, long ibytes, ov_callbacks cb)`
/// (`0x8138_f6ac`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(export_name = "g_8138f6ac"))]
pub unsafe fn ov_open_callbacks(c: &mut Cpu, m: &mut GuestMemory) {
    let (ds, vf, initial, ibytes) = (c.r[0], c.r[1], c.r[2], c.r[3] as usize);
    let sp = c.r[13];
    let read_fn = r32(m, sp);
    let seek_fn = r32(m, sp + 4);
    let close_fn = r32(m, sp + 8);
    let tell_fn = r32(m, sp + 12);

    if vf == 0 {
        c.r[0] = OV_EINVAL;
        return;
    }
    // If a previous stream was left open on the same `vf`, recycle its slot first.
    {
        let mut st = state();
        if let Some(prev) = st.streams.remove(&vf) {
            st.free_slots.push(prev.slot);
        }
    }
    let _ = m.write_bytes(vf, &[0u8; VF_SIZE]);
    w32(m, vf + VF_DATASOURCE, ds);
    w32(m, vf + VF_CB_READ, read_fn);
    w32(m, vf + VF_CB_SEEK, seek_fn);
    w32(m, vf + VF_CB_CLOSE, close_fn);
    w32(m, vf + VF_CB_TELL, tell_fn);

    let Some(bytes) =
        read_ogg_via_callbacks(c, m, ds, read_fn, seek_fn, tell_fn, initial, ibytes)
    else {
        c.r[0] = OV_ENOTVORBIS;
        return;
    };
    let stream = match VorbisStream::from_bytes(bytes) {
        Ok(s) => s,
        Err(e) => {
            if trace_on() {
                eprintln!("[vorbis] vf={vf:#x} ov_open_callbacks failed: {e}");
            }
            let _ = m.write_bytes(vf, &[0u8; VF_SIZE]);
            c.r[0] = OV_ENOTVORBIS;
            return;
        }
    };
    let Some(slot) = acquire_slot(c, m) else {
        let _ = m.write_bytes(vf, &[0u8; VF_SIZE]);
        c.r[0] = OV_EINVAL;
        return;
    };
    populate_info_and_comments(m, slot, &stream);
    let info = stream.info();

    w32(m, vf + VF_SEEKABLE, u32::from(seek_fn != 0));
    w32(m, vf + VF_LINKS, 1);
    w32(m, vf + VF_VI, slot.vi_addr);
    w32(m, vf + VF_VC, slot.vc_addr);
    write_u64(m, vf + VF_PCM_OFFSET, 0);
    w32(m, vf + VF_READY_STATE, READY_OPENED);
    w32(m, vf + VF_CURRENT_LINK, 0);

    if trace_on() {
        eprintln!(
            "[vorbis] vf={vf:#x} opened stream: {} ch, {} Hz, total {:?}, {} comments",
            info.channels,
            info.sample_rate,
            info.total_frames,
            stream.comments().len()
        );
    }
    state().streams.insert(
        vf,
        ActiveStream {
            stream,
            slot,
            interleaved: Vec::with_capacity(MAX_FRAMES * info.channels.min(MAX_CHANNELS)),
            pcm_offset: 0,
        },
    );
    c.r[0] = 0;
}

/// `double ov_time_total(OggVorbis_File *vf, int i)` (`0x8139_0846`).
/// Returns `f64` in `d0`.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(export_name = "g_81390846"))]
pub unsafe fn ov_time_total(c: &mut Cpu, m: &mut GuestMemory) {
    let vf = c.r[0];
    if vf != 0
        && !state().streams.contains_key(&vf)
        && (r32(m, vf + VF_READY_STATE) as i32) >= 2
    {
        let _ = ensure_stream(c, m, vf);
    }
    let total = {
        let st = state();
        st.streams.get(&vf).and_then(|active| {
            let info = active.stream.info();
            let frames = info.total_frames?;
            (info.sample_rate > 0).then(|| frames as f64 / f64::from(info.sample_rate))
        })
    };
    c.d[0] = total.unwrap_or(-130.0).to_bits();
}

/// `int ov_time_seek(OggVorbis_File *vf, double s)` (`0x8139_0920`).
/// Guest hard-float ABI: `r0 = vf`, `d0 = s`.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(export_name = "g_81390920"))]
pub unsafe fn ov_time_seek(c: &mut Cpu, m: &mut GuestMemory) {
    let vf = c.r[0];
    let seconds = f64::from_bits(c.d[0]);
    if vf == 0 || !seconds.is_finite() || seconds < 0.0 {
        c.r[0] = OV_EINVAL;
        return;
    }
    if (r32(m, vf + VF_READY_STATE) as i32) >= 2 && !ensure_stream(c, m, vf) {
        c.r[0] = OV_EINVAL;
        return;
    }
    let res = {
        let mut st = state();
        let Some(active) = st.streams.get_mut(&vf) else {
            c.r[0] = OV_EINVAL;
            return;
        };
        let rate = f64::from(active.stream.info().sample_rate);
        let pos = (seconds * rate).round().max(0.0) as u64;
        active.stream.seek_frame(pos).map(|()| {
            active.pcm_offset = pos;
            pos
        })
    };
    match res {
        Ok(pos) => {
            write_u64(m, vf + VF_PCM_OFFSET, pos);
            c.r[0] = 0;
        }
        Err(e) => {
            if trace_on() {
                eprintln!("[vorbis] vf={vf:#x} time_seek({seconds}) failed: {e}");
            }
            c.r[0] = OV_EINVAL;
        }
    }
}

/// `ogg_int64_t ov_pcm_tell(OggVorbis_File *vf)` (`0x8139_0a72`).
/// Returns `i64` in `r0:r1`.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(export_name = "g_81390a72"))]
pub unsafe fn ov_pcm_tell(c: &mut Cpu, m: &mut GuestMemory) {
    let vf = c.r[0];
    if vf == 0 || (r32(m, vf + VF_READY_STATE) as i32) < 2 {
        c.r[0] = OV_EINVAL;
        c.r[1] = u32::MAX;
        return;
    }
    let pos = read_u64(m, vf + VF_PCM_OFFSET);
    c.r[0] = pos as u32;
    c.r[1] = (pos >> 32) as u32;
}

/// `double ov_time_tell(OggVorbis_File *vf)` (`0x8139_0a88`).
/// Returns `f64` in `d0`.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(export_name = "g_81390a88"))]
pub unsafe fn ov_time_tell(c: &mut Cpu, m: &mut GuestMemory) {
    let vf = c.r[0];
    let time = {
        let st = state();
        st.streams.get(&vf).map(|active| {
            let rate = f64::from(active.stream.info().sample_rate.max(1));
            active.pcm_offset as f64 / rate
        })
    };
    if let Some(t) = time {
        c.d[0] = t.to_bits();
    } else if vf != 0 && (r32(m, vf + VF_READY_STATE) as i32) >= 2 {
        let vi = r32(m, vf + VF_VI);
        let rate = if vi != 0 {
            let r = r32(m, vi + 0x08);
            if r > 0 { f64::from(r) } else { 48_000.0 }
        } else {
            48_000.0
        };
        c.d[0] = (read_u64(m, vf + VF_PCM_OFFSET) as f64 / rate).to_bits();
    } else {
        c.d[0] = (-130.0f64).to_bits();
    }
}

/// `vorbis_info *ov_info(OggVorbis_File *vf, int link)` (`0x8139_0b92`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(export_name = "g_81390b92"))]
pub unsafe fn ov_info(c: &mut Cpu, m: &mut GuestMemory) {
    let (vf, link) = (c.r[0], c.r[1] as i32);
    if vf == 0 {
        c.r[0] = 0;
        return;
    }
    if link > 0 {
        c.r[0] = 0;
        return;
    }
    let vi = state()
        .streams
        .get(&vf)
        .map(|a| a.slot.vi_addr)
        .unwrap_or_else(|| r32(m, vf + VF_VI));
    c.r[0] = vi;
}

/// `vorbis_comment *ov_comment(OggVorbis_File *vf, int link)` (`0x8139_0bc0`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(export_name = "g_81390bc0"))]
pub unsafe fn ov_comment(c: &mut Cpu, m: &mut GuestMemory) {
    let (vf, link) = (c.r[0], c.r[1] as i32);
    if vf == 0 {
        c.r[0] = 0;
        return;
    }
    if link > 0 {
        c.r[0] = 0;
        return;
    }
    let vc = state()
        .streams
        .get(&vf)
        .map(|a| a.slot.vc_addr)
        .unwrap_or_else(|| r32(m, vf + VF_VC));
    c.r[0] = vc;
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
    let (got_frames, slot, pcm_offset) = {
        let mut st = state();
        let Some(active) = st.streams.get_mut(&vf) else {
            c.r[0] = OV_EINVAL;
            return;
        };
        let ch = active.stream.info().channels.clamp(1, MAX_CHANNELS);
        active.interleaved.resize(max_frames * ch, 0.0);
        let got_samples = active.stream.read_interleaved_f32(&mut active.interleaved);
        let got_frames = got_samples / ch;
        let slot = active.slot;
        for f in 0..got_frames {
            let base_idx = f * ch;
            for c_idx in 0..ch {
                let sample = active.interleaved[base_idx + c_idx];
                let clean = if sample.is_finite() { sample } else { 0.0 };
                let dst = slot.data_addr + ((c_idx * MAX_FRAMES + f) * 4) as u32;
                w32(m, dst, clean.to_bits());
            }
        }
        active.pcm_offset = active.pcm_offset.saturating_add(got_frames as u64);
        (got_frames, slot, active.pcm_offset)
    };
    write_u64(m, vf + VF_PCM_OFFSET, pcm_offset);
    if pcm_channels_out != 0 {
        w32(m, pcm_channels_out, slot.ptrs_addr);
    }
    if bitstream_out != 0 {
        w32(m, bitstream_out, r32(m, vf + VF_CURRENT_LINK));
    }
    c.r[0] = got_frames as u32;
}

/// `int ov_pcm_seek(OggVorbis_File *vf, ogg_int64_t pos)` (`0x8139_1102`).
/// Guest 32-bit ABI: `r0 = vf`, `r2 = pos_lo`, `r3 = pos_hi`.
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
    if vf != 0 {
        close_vf(c, m, vf);
    }
    c.r[0] = 0;
}

pub static ENGINE: &[(u32, GuestFn)] = &[
    (0x8138_e86c, ov_clear),
    (0x8138_f6ac, ov_open_callbacks),
    (0x8139_0846, ov_time_total),
    (0x8139_0920, ov_time_seek),
    (0x8139_0a72, ov_pcm_tell),
    (0x8139_0a88, ov_time_tell),
    (0x8139_0b92, ov_info),
    (0x8139_0bc0, ov_comment),
    (0x8139_0bee, ov_read_float),
    (0x8139_1102, ov_pcm_seek),
];

/// Project DIVA F (`PCSB00419`) `libvorbisfile` overrides.
pub static ENGINE_DIVAF: &[(u32, GuestFn)] = &[
    (0x8142_1576, ov_clear),
    (0x8142_225c, ov_open_callbacks),
    (0x8142_359a, ov_time_total),
    (0x8142_3914, ov_time_seek),
    (0x8142_3bce, ov_pcm_tell),
    (0x8142_3be4, ov_time_tell),
    (0x8142_3cee, ov_info),
    (0x8142_3d1c, ov_comment),
    (0x8142_40ea, ov_read_float),
    (0x8142_4778, ov_pcm_seek),
];

/// Project DIVA F 2nd (`PCSB00554`) `libvorbisfile` overrides.
pub static ENGINE_DIVAF2: &[(u32, GuestFn)] = &[
    (0x814d_3b30, ov_clear),
    (0x814d_48d8, ov_open_callbacks),
    (0x814d_5a34, ov_time_total),
    (0x814d_5b0e, ov_time_seek),
    (0x814d_5c60, ov_pcm_tell),
    (0x814d_5c76, ov_time_tell),
    (0x814d_5d80, ov_info),
    (0x814d_5dae, ov_comment),
    (0x814d_5ddc, ov_read_float),
    (0x814d_62da, ov_pcm_seek),
];

/// Per-title `libvorbisfile` override table so all three games share the pure-Rust Symphonia
/// decoder.
pub fn engine_for(title_id: &str) -> &'static [(u32, GuestFn)] {
    match title_id {
        "PCSB01007" => ENGINE,
        "PCSB00419" => ENGINE_DIVAF,
        "PCSB00554" => ENGINE_DIVAF2,
        _ => &[],
    }
}

// Exported direct-call symbols for Diva F (`PCSB00419`).
#[unsafe(no_mangle)]
pub unsafe fn g_81421576(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_clear(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_8142225c(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_open_callbacks(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_8142359a(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_time_total(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_81423914(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_time_seek(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_81423bce(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_pcm_tell(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_81423be4(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_time_tell(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_81423cee(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_info(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_81423d1c(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_comment(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814240ea(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_read_float(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_81424778(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_pcm_seek(c, m) } }

// Exported direct-call symbols for Diva F 2nd (`PCSB00554`).
#[unsafe(no_mangle)]
pub unsafe fn g_814d3b30(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_clear(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814d48d8(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_open_callbacks(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814d5a34(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_time_total(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814d5b0e(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_time_seek(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814d5c60(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_pcm_tell(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814d5c76(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_time_tell(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814d5d80(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_info(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814d5dae(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_comment(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814d5ddc(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_read_float(c, m) } }
#[unsafe(no_mangle)]
pub unsafe fn g_814d62da(c: &mut Cpu, m: &mut GuestMemory) { unsafe { ov_pcm_seek(c, m) } }

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_title_has_unique_vorbis_overrides() {
        for (tid, expected) in [
            ("PCSB01007", 10),
            ("PCSB00419", 10),
            ("PCSB00554", 10),
        ] {
            let table = engine_for(tid);
            assert_eq!(table.len(), expected, "{tid} count");
            let uniq: HashSet<u32> = table.iter().map(|(a, _)| *a).collect();
            assert_eq!(uniq.len(), table.len(), "{tid} duplicate addresses");
        }
    }
}
