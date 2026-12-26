//! Pure-Rust Ogg Vorbis decoder backed by Symphonia (`symphonia-format-ogg` +
//! `symphonia-codec-vorbis`), shared across all titles in `divax-sound`.
//!
//! Replaces the recompiled ARMv7 `SndOggDecoder` path whose fixed-point/VFP translation can
//! emit full-scale left-only 4.3 kHz ringing on 4-channel 48 kHz `.ogg` song streams.

use std::fs::File;
use std::io::Cursor;
use symphonia_codec_vorbis::VorbisDecoder;
use symphonia_core::audio::GenericAudioBufferRef;
use symphonia_core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia_core::codecs::CodecParameters;
use symphonia_core::errors::Error;
use symphonia_core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia_core::io::{MediaSource, MediaSourceStream};
use symphonia_core::units::Timestamp;
use symphonia_format_ogg::OggReader;

/// Decoded stream metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VorbisInfo {
    pub sample_rate: u32,
    pub channels: usize,
    pub total_frames: Option<u64>,
}

/// Stateful streaming Ogg Vorbis decoder producing interleaved `f32` samples in `[-1.0, 1.0]`
/// or stereo interleaved `i16` PCM (mixing 4-channel song streams down cleanly: `(ch0+ch2, ch1+ch3)`).
pub struct VorbisStream {
    reader: OggReader<'static>,
    decoder: VorbisDecoder,
    track_id: u32,
    info: VorbisInfo,
    /// Interleaved decoded `f32` samples in the stream's native channel count.
    pending: Vec<f32>,
    pending_pos: usize,
    comments: Vec<String>,
    eof: bool,
}

impl VorbisStream {
    /// Open an Ogg Vorbis stream from an owned byte buffer (e.g. read from `app0:` or guest memory).
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, String> {
        Self::from_source(Box::new(Cursor::new(bytes)))
    }

    /// Open an Ogg Vorbis stream directly from a host file path.
    pub fn from_file(path: &std::path::Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        Self::from_source(Box::new(file))
    }

    /// Open an Ogg Vorbis stream from any Symphonia `MediaSource`.
    pub fn from_source(source: Box<dyn MediaSource>) -> Result<Self, String> {
        let mss = MediaSourceStream::new(source, Default::default());
        let mut reader = OggReader::try_new(mss, FormatOptions::default())
            .map_err(|e| format!("ogg reader: {e}"))?;
        let mut comments = Vec::new();
        if let Some(rev) = reader.metadata().current() {
            for tag in &rev.media.tags {
                comments.push(format!("{}={}", tag.raw.key, tag.raw.value));
            }
            for per in &rev.per_track {
                for tag in &per.metadata.tags {
                    comments.push(format!("{}={}", tag.raw.key, tag.raw.value));
                }
            }
        }
        let track = reader
            .default_track(TrackType::Audio)
            .ok_or_else(|| "ogg: no audio track".to_string())?;
        let track_id = track.id;
        let audio_params: &AudioCodecParameters = match &track.codec_params {
            Some(CodecParameters::Audio(p)) => p,
            _ => return Err("ogg: missing audio codec parameters".into()),
        };
        let sample_rate = audio_params.sample_rate.unwrap_or(48_000);
        let channels = audio_params
            .channels
            .as_ref()
            .map_or(2, |c| c.count())
            .max(1);
        let total_frames = track.num_frames;
        let decoder = VorbisDecoder::try_new(audio_params, &AudioDecoderOptions::default())
            .map_err(|e| format!("vorbis decoder: {e}"))?;
        Ok(Self {
            reader,
            decoder,
            track_id,
            info: VorbisInfo {
                sample_rate,
                channels,
                total_frames,
            },
            pending: Vec::new(),
            pending_pos: 0,
            comments,
            eof: false,
        })
    }

    pub fn info(&self) -> VorbisInfo {
        self.info
    }

    /// Raw Vorbis comment entries formatted as `"KEY=VALUE"`.
    pub fn comments(&self) -> &[String] {
        &self.comments
    }

    /// Seek to `frame` (in source sample frames) and discard buffered samples.
    pub fn seek_frame(&mut self, frame: u64) -> Result<(), String> {
        self.reader
            .seek(
                SeekMode::Accurate,
                SeekTo::Timestamp {
                    ts: Timestamp::from(frame as i64),
                    track_id: self.track_id,
                },
            )
            .map_err(|e| format!("ogg seek: {e}"))?;
        self.decoder.reset();
        self.pending.clear();
        self.pending_pos = 0;
        self.eof = false;
        Ok(())
    }

    /// Pull the next Vorbis packet into `self.pending`. Returns `false` at EOF.
    fn refill(&mut self) -> bool {
        if self.eof {
            return false;
        }
        loop {
            let packet = match self.reader.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) | Err(Error::IoError(_)) => {
                    self.eof = true;
                    return false;
                }
                Err(Error::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(_) => {
                    self.eof = true;
                    return false;
                }
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let decoded: GenericAudioBufferRef<'_> = match self.decoder.decode(&packet) {
                Ok(buf) => buf,
                Err(Error::DecodeError(_)) => continue,
                Err(_) => {
                    self.eof = true;
                    return false;
                }
            };
            let frames = decoded.frames();
            if frames == 0 {
                continue;
            }
            decoded.copy_to_vec_interleaved(&mut self.pending);
            self.pending_pos = 0;
            return true;
        }
    }

    /// Decode up to `out.len()` frames as interleaved stereo `i16` PCM.
    ///
    /// - 1-channel: duplicated to L and R.
    /// - 2-channel: copied directly.
    /// - 4-channel (Diva F / F 2nd / X songs): summed cleanly per side (`L = ch0 + ch2`, `R = ch1 + ch3`)
    ///   with soft clamping to `[-1.0, 1.0]`.
    pub fn read_stereo_i16(&mut self, out: &mut [[i16; 2]]) -> usize {
        let ch = self.info.channels;
        let mut written = 0;
        while written < out.len() {
            if self.pending_pos + ch > self.pending.len() && !self.refill() {
                break;
            }
            while written < out.len() && self.pending_pos + ch <= self.pending.len() {
                let s = &self.pending[self.pending_pos..self.pending_pos + ch];
                self.pending_pos += ch;
                let (l, r) = match ch {
                    1 => (s[0], s[0]),
                    2 => (s[0], s[1]),
                    4 => (s[0] + s[2], s[1] + s[3]),
                    _ => (s[0], s[1.min(ch - 1)]),
                };
                out[written] = [f32_to_i16(l), f32_to_i16(r)];
                written += 1;
            }
        }
        written
    }

    /// Decode up to `out.len()` frames into raw interleaved `f32` samples matching `self.info.channels`.
    pub fn read_interleaved_f32(&mut self, out: &mut [f32]) -> usize {
        let ch = self.info.channels;
        let mut written = 0;
        while written + ch <= out.len() {
            if self.pending_pos + ch > self.pending.len() && !self.refill() {
                break;
            }
            let avail = (self.pending.len() - self.pending_pos) / ch;
            let room = (out.len() - written) / ch;
            let take = avail.min(room) * ch;
            out[written..written + take]
                .copy_from_slice(&self.pending[self.pending_pos..self.pending_pos + take]);
            self.pending_pos += take;
            written += take;
        }
        written
    }
}

#[inline(always)]
fn f32_to_i16(s: f32) -> i16 {
    if !s.is_finite() {
        return 0;
    }
    (s.clamp(-1.0, 1.0) * 32767.0).round_ties_even() as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_diva_x_four_channel_ogg_without_spikes() {
        let home = std::env::var_os("HOME").unwrap_or_default();
        let path = std::path::PathBuf::from(home)
            .join("Library/Application Support/DivaX/Game/PCSB01007/app0/rom/sound/song/pv_709.ogg");
        if !path.is_file() {
            return;
        }
        let mut stream = VorbisStream::from_file(&path).expect("open pv_709.ogg");
        let info = stream.info();
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.channels, 4);
        let mut buf = vec![[0i16; 2]; 48_000 * 10];
        let got = stream.read_stereo_i16(&mut buf);
        assert!(got > 48_000 * 5, "decoded {got} frames");
        let (mut peak_l, mut peak_r) = (0u16, 0u16);
        let (mut sum_l, mut sum_r) = (0f64, 0f64);
        for &[l, r] in &buf[..got] {
            peak_l = peak_l.max(l.unsigned_abs());
            peak_r = peak_r.max(r.unsigned_abs());
            sum_l += f64::from(l) * f64::from(l);
            sum_r += f64::from(r) * f64::from(r);
        }
        let rms_l = (sum_l / got as f64).sqrt();
        let rms_r = (sum_r / got as f64).sqrt();
        assert!(rms_l > 100.0 && rms_r > 100.0, "rms {rms_l:.1}/{rms_r:.1}");
        let ratio = (rms_l / rms_r).max(rms_r / rms_l);
        assert!(ratio < 2.0, "unexpected L/R imbalance: {rms_l:.1} vs {rms_r:.1}");
        eprintln!(
            "pv_709.ogg: {got} frames, peak {peak_l}/{peak_r}, rms {rms_l:.0}/{rms_r:.0}"
        );
    }
}
