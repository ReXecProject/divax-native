//! Native WAV, FLAC, and Opus decoding, 48 kHz stereo resampling, and real-time mixing for
//! custom songs and mod audio in `divax-sdk`.

use crate::{Result, SdkError};
use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, Mutex};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::common::Tier;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia_opus::OpusDecoder;

/// Target playback sample rate matching `divax-native`'s host audio output.
pub const TARGET_SAMPLE_RATE: u32 = 48_000;

/// Supported custom audio formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioFormat {
    Wav,
    Flac,
    Opus,
}

impl AudioFormat {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        Self::from_extension(ext)
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "wav" | "wave" => Some(Self::Wav),
            "flac" => Some(Self::Flac),
            "opus" | "ogg" => Some(Self::Opus),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Wav => "WAV",
            Self::Flac => "FLAC",
            Self::Opus => "Opus",
        }
    }
}

/// Decoded audio normalized to interleaved stereo `f32` at [`TARGET_SAMPLE_RATE`] (48 kHz).
#[derive(Debug, Clone)]
pub struct AudioClip {
    pub source_rate: u32,
    pub source_channels: usize,
    pub sample_rate: u32,
    pub format: AudioFormat,
    pub frames: Vec<[f32; 2]>,
}

impl AudioClip {
    pub fn duration_secs(&self) -> f64 {
        self.frames.len() as f64 / f64::from(self.sample_rate.max(1))
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

/// Decode a WAV, FLAC, or Opus file from disk to 48 kHz stereo `f32`.
pub fn decode_file(path: &Path) -> Result<AudioClip> {
    let format_hint = AudioFormat::from_path(path);
    let ext = path.extension().and_then(|s| s.to_str());
    let file = std::fs::File::open(path)?;
    decode_source(Box::new(file), ext, format_hint)
}

/// Decode WAV, FLAC, or Opus bytes in memory to 48 kHz stereo `f32`.
pub fn decode_bytes(bytes: Vec<u8>, extension: Option<&str>) -> Result<AudioClip> {
    let format_hint = extension.and_then(AudioFormat::from_extension);
    decode_source(Box::new(Cursor::new(bytes)), extension, format_hint)
}

fn decode_source(
    source: Box<dyn MediaSource>,
    extension: Option<&str>,
    format_hint: Option<AudioFormat>,
) -> Result<AudioClip> {
    let mut codecs = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut codecs);
    codecs.register_audio_decoder_at_tier::<OpusDecoder>(Tier::Fallback);

    let mut hint = Hint::new();
    if let Some(ext) = extension {
        hint.with_extension(ext);
    }

    let mss = MediaSourceStream::new(source, Default::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| SdkError::Audio(format!("probe failed: {e}")))?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| SdkError::Audio("no audio track found".into()))?;
    let track_id = track.id;
    let codec_params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| SdkError::Audio("track missing audio codec parameters".into()))?
        .clone();

    let codec_is_opus = codec_params.codec
        == symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
    let codec_is_flac = codec_params.codec
        == symphonia::core::codecs::audio::well_known::CODEC_ID_FLAC;
    let detected_format = if codec_is_opus {
        AudioFormat::Opus
    } else if codec_is_flac {
        AudioFormat::Flac
    } else {
        format_hint.unwrap_or(AudioFormat::Wav)
    };

    let mut decoder = codecs
        .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())
        .map_err(|e| SdkError::Audio(format!("unsupported codec: {e}")))?;

    let mut source_rate = codec_params.sample_rate.unwrap_or(TARGET_SAMPLE_RATE);
    let mut source_channels = codec_params
        .channels
        .as_ref()
        .map(|c| c.count())
        .unwrap_or(2)
        .max(1);

    let mut stereo_frames: Vec<[f32; 2]> = Vec::new();
    let mut scratch: Vec<f32> = Vec::new();

    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(e) => return Err(SdkError::Audio(format!("demux error: {e}"))),
        };
        if packet.track_id != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(e) => return Err(SdkError::Audio(format!("decode error: {e}"))),
        };

        let spec = decoded.spec();
        source_rate = spec.rate();
        source_channels = spec.channels().count().max(1);

        scratch.clear();
        decoded.copy_to_vec_interleaved(&mut scratch);

        for chunk in scratch.chunks_exact(source_channels) {
            let (l, r) = match source_channels {
                1 => (chunk[0], chunk[0]),
                _ => (chunk[0], chunk[1]),
            };
            stereo_frames.push([l, r]);
        }
    }

    let frames = if source_rate == TARGET_SAMPLE_RATE {
        stereo_frames
    } else {
        resample_stereo_linear(&stereo_frames, source_rate, TARGET_SAMPLE_RATE)
    };

    Ok(AudioClip {
        source_rate,
        source_channels,
        sample_rate: TARGET_SAMPLE_RATE,
        format: detected_format,
        frames,
    })
}

/// Linear resampler converting stereo frames from `from_rate` to `to_rate`.
pub fn resample_stereo_linear(
    input: &[[f32; 2]],
    from_rate: u32,
    to_rate: u32,
) -> Vec<[f32; 2]> {
    if input.is_empty() || from_rate == 0 || to_rate == 0 || from_rate == to_rate {
        return input.to_vec();
    }
    let ratio = f64::from(from_rate) / f64::from(to_rate);
    let out_len = ((input.len() as f64) / ratio).ceil().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = (i as f64) * ratio;
        let idx = (src_pos.floor() as usize).min(input.len() - 1);
        let frac = (src_pos - idx as f64) as f32;
        let next = (idx + 1).min(input.len() - 1);
        let l = input[idx][0] + (input[next][0] - input[idx][0]) * frac;
        let r = input[idx][1] + (input[next][1] - input[idx][1]) * frac;
        out.push([l, r]);
    }
    out
}

/// Encode stereo `f32` frames as standard 16-bit PCM WAV bytes (handy for tests & mod tools).
pub fn encode_wav_pcm16(frames: &[[f32; 2]], sample_rate: u32) -> Vec<u8> {
    let channels: u16 = 2;
    let bits: u16 = 16;
    let data_bytes = (frames.len() * usize::from(channels) * 2) as u32;
    let riff_size = 36 + data_bytes;
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits / 8);
    let block_align = channels * (bits / 8);

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for [l, r] in frames {
        let li = (l.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        let ri = (r.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&li.to_le_bytes());
        out.extend_from_slice(&ri.to_le_bytes());
    }
    out
}

#[derive(Default)]
struct PlayerInner {
    clip: Option<Arc<AudioClip>>,
    cursor: usize,
    playing: bool,
    paused: bool,
    looping: bool,
    volume: f32,
}

/// Real-time stereo mixer player driven from the host audio push hook.
#[derive(Clone)]
pub struct AudioPlayer {
    inner: Arc<Mutex<PlayerInner>>,
}

impl Default for AudioPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioPlayer {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(PlayerInner {
                volume: 1.0,
                ..PlayerInner::default()
            })),
        }
    }

    pub fn play(&self, clip: Arc<AudioClip>, looping: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.clip = Some(clip);
        g.cursor = 0;
        g.playing = true;
        g.paused = false;
        g.looping = looping;
    }

    pub fn stop(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.playing = false;
        g.cursor = 0;
    }

    pub fn set_paused(&self, paused: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.paused = paused;
    }

    pub fn set_volume(&self, volume: f32) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.volume = volume.clamp(0.0, 2.0);
    }

    pub fn seek_secs(&self, secs: f64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let len = g.clip.as_ref().map_or(0, |c| c.frames.len());
        let target = ((secs.max(0.0)) * f64::from(TARGET_SAMPLE_RATE)).round() as usize;
        g.cursor = target.min(len);
    }

    pub fn is_playing(&self) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.playing && !g.paused
    }

    pub fn position_secs(&self) -> f64 {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.cursor as f64 / f64::from(TARGET_SAMPLE_RATE)
    }

    pub fn duration_secs(&self) -> f64 {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.clip.as_ref().map_or(0.0, |c| c.duration_secs())
    }

    /// Mix currently playing stereo `f32` audio into `out` and advance the playhead.
    pub fn mix_f32(&self, out: &mut [[f32; 2]]) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g.playing || g.paused {
            return;
        }
        let Some(clip) = g.clip.clone() else {
            g.playing = false;
            return;
        };
        if clip.frames.is_empty() {
            g.playing = false;
            return;
        }
        let vol = g.volume;
        for dst in out.iter_mut() {
            if g.cursor >= clip.frames.len() {
                if g.looping {
                    g.cursor = 0;
                } else {
                    g.playing = false;
                    break;
                }
            }
            let src = clip.frames[g.cursor];
            dst[0] = (dst[0] + src[0] * vol).clamp(-1.0, 1.0);
            dst[1] = (dst[1] + src[1] * vol).clamp(-1.0, 1.0);
            g.cursor += 1;
        }
    }

    /// Mix currently playing 48 kHz audio directly into interleaved `i16` host PCM.
    pub fn mix_i16(&self, out: &mut [i16], channels: usize) {
        if channels == 0 || out.is_empty() {
            return;
        }
        let frames = out.len() / channels;
        let mut buf = vec![[0.0f32; 2]; frames];
        self.mix_f32(&mut buf);
        for (i, [l, r]) in buf.into_iter().enumerate() {
            let base = i * channels;
            let li = (l * 32767.0).round() as i32;
            let ri = (r * 32767.0).round() as i32;
            if channels >= 2 {
                out[base] = (i32::from(out[base]) + li).clamp(-32768, 32767) as i16;
                out[base + 1] = (i32::from(out[base + 1]) + ri).clamp(-32768, 32767) as i16;
            } else {
                let mono = (li + ri) / 2;
                out[base] = (i32::from(out[base]) + mono).clamp(-32768, 32767) as i16;
            }
        }
    }
}
