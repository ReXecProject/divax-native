//! Audio decoding, silent for now (the game's own mixer is native: `divax_native::sound`).
//!
//! SceAudiodec: decoders are created with the stream parameters the real codec reports (for
//! ATRAC9 they come from the 4-byte config word, as libatrac9 reads it), and each decode call
//! consumes one frame of input and produces one frame of silence, so the game's buffer
//! bookkeeping runs as on the console.

use crate::guest::abi::{read_u32, write, write_u32};
use divax_rt::{Cpu, GuestMemory};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

const SCE_AUDIODEC_ERROR_INVALID_PTR: u32 = 0x807F_0002;
const SCE_AUDIODEC_ERROR_INVALID_SIZE: u32 = 0x807F_0003;
const SCE_AUDIODEC_ERROR_INVALID_HANDLE: u32 = 0x807F_0005;
const SCE_AUDIODEC_AT9_ERROR_INVALID_CONFIG: u32 = 0x807F_2001;
/// `sizeof(SceAudiodecCtrl)`: size, handle, es data, es used, es max, pcm data, pcm given,
/// pcm max, word length, info.
const CTRL_SIZE: u32 = 0x28;
const TYPE_AT9: u32 = 0x1003;
const TYPE_MP3: u32 = 0x1004;
const TYPE_AAC: u32 = 0x1005;

/// What one decoder consumes and produces per call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stream {
    /// Bytes of input per frame, and the padding after a superframe's last frame.
    frame_bytes: u32,
    superframe_padding: u32,
    frames_per_superframe: u32,
    /// Bytes of 16-bit PCM per frame.
    pcm_bytes: u32,
}

struct Decoder {
    stream: Stream,
    frame_in_superframe: u32,
}

fn decoders() -> std::sync::MutexGuard<'static, HashMap<u32, Decoder>> {
    static D: OnceLock<Mutex<HashMap<u32, Decoder>>> = OnceLock::new();
    D.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// ATRAC9 parameters from its config word (libatrac9 `ReadConfigData`): 0xFE, then MSB first
/// sample rate index (4 bits), channel config index (3), a validation bit, frame bytes - 1 (11),
/// superframe index (2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct At9Config {
    pub sample_rate: u32,
    pub channels: u32,
    pub frame_bytes: u32,
    pub frames_per_superframe: u32,
    pub frame_samples: u32,
}

pub fn at9_config(config: u32) -> Option<At9Config> {
    const SAMPLE_RATES: [u32; 16] = [
        11025, 12000, 8000, 22050, 24000, 16000, 44100, 48000, 44100, 48000, 96000, 192000, 0, 0,
        0, 0,
    ];
    const FRAME_SAMPLES_POWER: [u32; 16] = [6, 6, 5, 7, 7, 6, 8, 8, 8, 8, 9, 9, 0, 0, 0, 0];
    const CHANNELS: [u32; 8] = [1, 2, 2, 6, 8, 4, 0, 0];
    let bytes = config.to_le_bytes();
    if bytes[0] != 0xFE {
        return None;
    }
    let bits = (u32::from(bytes[1]) << 16) | (u32::from(bytes[2]) << 8) | u32::from(bytes[3]);
    let rate_index = (bits >> 20) & 0xF;
    let channel_index = (bits >> 17) & 0x7;
    let validation = (bits >> 16) & 1;
    let frame_bytes = ((bits >> 5) & 0x7FF) + 1;
    let superframe_index = (bits >> 3) & 0x3;
    let sample_rate = SAMPLE_RATES[rate_index as usize];
    let channels = CHANNELS[channel_index as usize];
    if validation != 0 || sample_rate == 0 || channels == 0 || superframe_index == 3 {
        return None;
    }
    Some(At9Config {
        sample_rate,
        channels,
        frame_bytes,
        frames_per_superframe: 1 << superframe_index,
        frame_samples: 1 << FRAME_SAMPLES_POWER[rate_index as usize],
    })
}

/// `int sceAudiodecCreateDecoder(SceAudiodecCtrl *ctrl, int codec)`: fills handle, es max and
/// pcm max, and for ATRAC9 the info block (config, channels, bit rate, sample rate, superframe
/// size, frames per superframe).
pub fn create_decoder(cpu: &mut Cpu, mem: &mut GuestMemory) {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x0070_0001);
    let (ctrl, codec) = (cpu.r[0], cpu.r[1]);
    if ctrl == 0 {
        cpu.r[0] = SCE_AUDIODEC_ERROR_INVALID_PTR;
        return;
    }
    if read_u32(cpu, mem, ctrl) != CTRL_SIZE {
        cpu.r[0] = SCE_AUDIODEC_ERROR_INVALID_SIZE;
        return;
    }
    let info = read_u32(cpu, mem, ctrl + 0x24);
    let (stream, es_max, pcm_max) = match codec {
        TYPE_AT9 => {
            let config = read_u32(cpu, mem, info);
            let Some(c) = at9_config(config) else {
                cpu.r[0] = SCE_AUDIODEC_AT9_ERROR_INVALID_CONFIG;
                return;
            };
            let superframe = c.frame_bytes * c.frames_per_superframe;
            write_u32(cpu, mem, info + 4, c.channels);
            write_u32(
                cpu,
                mem,
                info + 8,
                c.frame_bytes * 8 * c.sample_rate / c.frame_samples,
            );
            write_u32(cpu, mem, info + 12, c.sample_rate);
            write_u32(cpu, mem, info + 16, superframe);
            write_u32(cpu, mem, info + 20, c.frames_per_superframe);
            let pcm = c.frame_samples * c.channels * 2;
            (
                Stream {
                    frame_bytes: c.frame_bytes,
                    superframe_padding: 0,
                    frames_per_superframe: c.frames_per_superframe,
                    pcm_bytes: pcm,
                },
                superframe.min(1024),
                pcm,
            )
        }
        TYPE_MP3 | TYPE_AAC => {
            // Info: MP3 is channels, version; AAC is is_adts, channels, sample rate, is_sbr.
            let channels = if codec == TYPE_MP3 {
                read_u32(cpu, mem, info)
            } else {
                read_u32(cpu, mem, info + 4)
            }
            .clamp(1, 2);
            let (es, samples) = if codec == TYPE_MP3 {
                (1441, 1152)
            } else {
                (1536, 1024)
            };
            (
                Stream {
                    frame_bytes: es,
                    superframe_padding: 0,
                    frames_per_superframe: 1,
                    pcm_bytes: samples * channels * 2,
                },
                es,
                samples * channels * 2,
            )
        }
        _ => {
            cpu.r[0] = 0x807F_0001; // SCE_AUDIODEC_ERROR_API_FAIL
            return;
        }
    };
    let handle = NEXT.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
    decoders().insert(
        handle,
        Decoder {
            stream,
            frame_in_superframe: 0,
        },
    );
    write_u32(cpu, mem, ctrl + 4, handle);
    write_u32(cpu, mem, ctrl + 0x10, es_max);
    write_u32(cpu, mem, ctrl + 0x1C, pcm_max);
    cpu.r[0] = 0;
}

/// `int sceAudiodecDecode(SceAudiodecCtrl *ctrl)`: one frame of input used, one frame of
/// silence out.
pub fn decode(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let ctrl = cpu.r[0];
    if ctrl == 0 {
        cpu.r[0] = SCE_AUDIODEC_ERROR_INVALID_PTR;
        return;
    }
    let handle = read_u32(cpu, mem, ctrl + 4);
    let step = {
        let mut d = decoders();
        d.get_mut(&handle).map(|dec| {
            let s = dec.stream;
            dec.frame_in_superframe += 1;
            let mut used = s.frame_bytes;
            if dec.frame_in_superframe == s.frames_per_superframe {
                dec.frame_in_superframe = 0;
                used += s.superframe_padding;
            }
            (used, s.pcm_bytes)
        })
    };
    let Some((used, pcm)) = step else {
        cpu.r[0] = SCE_AUDIODEC_ERROR_INVALID_HANDLE;
        return;
    };
    let es_max = read_u32(cpu, mem, ctrl + 0x10);
    let out = read_u32(cpu, mem, ctrl + 0x14);
    if out != 0 {
        write(cpu, mem, out, &vec![0u8; pcm as usize]);
    }
    write_u32(cpu, mem, ctrl + 0x0C, used.min(es_max));
    write_u32(cpu, mem, ctrl + 0x18, pcm);
    cpu.r[0] = 0;
}

pub fn delete_decoder(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let ctrl = cpu.r[0];
    if ctrl == 0 {
        cpu.r[0] = SCE_AUDIODEC_ERROR_INVALID_PTR;
        return;
    }
    let handle = read_u32(cpu, mem, ctrl + 4);
    decoders().remove(&handle);
    cpu.r[0] = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at9_config_of_a_48k_stereo_stream() {
        // FE 18 40 18 → wait: build one from the fields. 48 kHz (index 7), stereo (config 2),
        // frame bytes 0x170 (368), four frames per superframe (index 2).
        let bits = (7u32 << 20) | (2 << 17) | ((368 - 1) << 5) | (2 << 3);
        let config = u32::from_le_bytes([0xFE, (bits >> 16) as u8, (bits >> 8) as u8, bits as u8]);
        assert_eq!(
            at9_config(config),
            Some(At9Config {
                sample_rate: 48000,
                channels: 2,
                frame_bytes: 368,
                frames_per_superframe: 4,
                frame_samples: 256,
            })
        );
        assert_eq!(at9_config(0x0000_00FF), None);
    }
}
