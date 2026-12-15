//! H.264 display order. VideoToolbox, fed one access unit at a time with no timestamps (the game
//! passes -1), hands pictures back in decode order; streams with B-frames (the opening movie is
//! `I P B P B …`) then jump back and forth. The Vita's decoder returns them in display order, so
//! this reads each picture's order count (POC, H.264 8.2.1) from its slice header and holds a few
//! pictures back to give them out sorted.

/// Pictures held back. The game's streams reorder by one; two is safe for any B-pyramid of depth 2.
const DEPTH: usize = 2;

/// Bit reader over an RBSP (emulation-prevention bytes removed).
struct Bits {
    data: Vec<u8>,
    pos: usize,
}

impl Bits {
    fn new(nal_payload: &[u8]) -> Self {
        let mut data = Vec::with_capacity(nal_payload.len());
        let mut zeros = 0;
        for &b in nal_payload {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            data.push(b);
        }
        Self { data, pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let v = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(u32::from(v))
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        (0..n).try_fold(0u32, |acc, _| Some((acc << 1) | self.bit()?))
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }

    fn se(&mut self) -> Option<i32> {
        let v = self.ue()?;
        Some(if v & 1 == 1 {
            v.div_ceil(2) as i32
        } else {
            -((v / 2) as i32)
        })
    }
}

/// The SPS fields slice headers and sizing need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sps {
    log2_max_frame_num: u32,
    poc_type: u32,
    log2_max_poc_lsb: u32,
    frame_mbs_only: bool,
    coded_width: u32,
    coded_height: u32,
}

fn parse_sps(payload: &[u8]) -> Option<Sps> {
    let mut r = Bits::new(payload);
    let profile = r.bits(8)?;
    r.bits(16)?; // constraint flags, level
    r.ue()?; // sps id
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma = r.ue()?;
        if chroma == 3 {
            r.bit()?;
        }
        r.ue()?;
        r.ue()?;
        r.bit()?;
        if r.bit()? == 1 {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if r.bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i32, 8i32);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + r.se()? + 256) % 256;
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    let log2_max_frame_num = r.ue()? + 4;
    let poc_type = r.ue()?;
    let log2_max_poc_lsb = if poc_type == 0 { r.ue()? + 4 } else { 0 };
    if poc_type == 1 {
        return None; // Not used by the game's streams; output stays in decode order.
    }
    r.ue()?; // max_num_ref_frames
    r.bit()?;
    let pic_width_in_mbs_minus1 = r.ue()?;
    let pic_height_in_map_units_minus1 = r.ue()?;
    let frame_mbs_only = r.bit()? == 1;
    let coded_width = (pic_width_in_mbs_minus1 + 1).saturating_mul(16);
    let coded_height = (2 - u32::from(frame_mbs_only))
        .saturating_mul(pic_height_in_map_units_minus1 + 1)
        .saturating_mul(16);
    Some(Sps {
        log2_max_frame_num,
        poc_type,
        log2_max_poc_lsb,
        frame_mbs_only,
        coded_width,
        coded_height,
    })
}

/// Returns the coded `(width, height)` of the first SPS NAL unit in `nals`, if present.
pub(crate) fn sps_coded_size(nals: &[&[u8]]) -> Option<(u32, u32)> {
    for nal in nals {
        let (&head, payload) = nal.split_first()?;
        if head & 0x1F == 7
            && let Some(sps) = parse_sps(payload)
        {
            return Some((sps.coded_width, sps.coded_height));
        }
    }
    None
}

/// Puts decoded pictures back in display order.
pub(crate) struct DisplayOrder<T> {
    sps: Option<Sps>,
    prev_msb: i64,
    prev_lsb: i64,
    /// Bumped at every IDR picture, where POC restarts: pictures before it go out first.
    epoch: i64,
    decoded: i64,
    pending: Vec<(i64, T)>,
}

impl<T> Default for DisplayOrder<T> {
    fn default() -> Self {
        Self {
            sps: None,
            prev_msb: 0,
            prev_lsb: 0,
            epoch: 0,
            decoded: 0,
            pending: Vec::new(),
        }
    }
}

impl<T> DisplayOrder<T> {
    /// The display key of the access unit `nals` (raw NAL units), noting any SPS it carries.
    /// `None` when it holds no picture.
    pub(crate) fn key(&mut self, nals: &[&[u8]]) -> Option<i64> {
        let mut key = None;
        for nal in nals {
            let (&head, payload) = nal.split_first()?;
            let kind = head & 0x1F;
            match kind {
                7 => {
                    if let Some(sps) = parse_sps(payload) {
                        self.sps = Some(sps);
                    }
                }
                1 | 5 if key.is_none() => {
                    key = Some(self.slice_key(head, payload));
                }
                _ => {}
            }
        }
        key
    }

    fn slice_key(&mut self, head: u8, payload: &[u8]) -> i64 {
        self.decoded += 1;
        let idr = head & 0x1F == 5;
        let reference = head & 0x60 != 0;
        if idr {
            self.epoch += 1;
            self.prev_msb = 0;
            self.prev_lsb = 0;
        }
        let base = self.epoch << 40;
        let Some(sps) = self.sps else {
            return base + self.decoded;
        };
        if sps.poc_type != 0 {
            // POC type 2: display order is decode order.
            return base + self.decoded;
        }
        let poc = (|| {
            let mut r = Bits::new(payload);
            r.ue()?; // first_mb_in_slice
            r.ue()?; // slice_type
            r.ue()?; // pps id
            r.bits(sps.log2_max_frame_num)?;
            if !sps.frame_mbs_only && r.bit()? == 1 {
                r.bit()?;
            }
            if idr {
                r.ue()?;
            }
            r.bits(sps.log2_max_poc_lsb)
        })();
        let Some(lsb) = poc.map(i64::from) else {
            return base + self.decoded;
        };
        let max = 1i64 << sps.log2_max_poc_lsb;
        let msb = if lsb < self.prev_lsb && self.prev_lsb - lsb >= max / 2 {
            self.prev_msb + max
        } else if lsb > self.prev_lsb && lsb - self.prev_lsb > max / 2 {
            self.prev_msb - max
        } else {
            self.prev_msb
        };
        if reference {
            self.prev_msb = msb;
            self.prev_lsb = lsb;
        }
        base + (1 << 32) + msb + lsb
    }

    /// Hold `picture`; give back the earliest held one once more than [`DEPTH`] wait.
    pub(crate) fn push(&mut self, key: i64, picture: T) -> Option<T> {
        self.pending.push((key, picture));
        if self.pending.len() > DEPTH {
            self.pop()
        } else {
            None
        }
    }

    /// The earliest held picture, at the end of a stream.
    pub(crate) fn pop(&mut self) -> Option<T> {
        let i = (0..self.pending.len()).min_by_key(|&i| self.pending[i].0)?;
        Some(self.pending.remove(i).1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb_reads_codes_and_skips_emulation_bytes() {
        // 1 | 010 | 011 | 00100 → 0, 1, 2, 3
        let mut r = Bits::new(&[0b1010_0110, 0b0100_0000]);
        assert_eq!(
            (r.ue(), r.ue(), r.ue(), r.ue()),
            (Some(0), Some(1), Some(2), Some(3))
        );
        assert_eq!(Bits::new(&[0, 0, 3, 1]).data, vec![0, 0, 1]);
    }

    #[test]
    fn sps_coded_size_reads_macroblock_dimensions() {
        // Baseline SPS for 640x352 (40x22 macroblocks, frame_mbs_only=1).
        let sps = [0x67u8, 0x42, 0x00, 0x1E, 0xF6, 0x05, 0x01, 0x68];
        assert_eq!(sps_coded_size(&[&sps]), Some((640, 352)));
    }

    #[test]
    fn pictures_come_out_sorted_by_key() {
        let mut order = DisplayOrder::default();
        // Decode order I0 P2 B1 P4 B3, end of stream.
        let mut out = Vec::new();
        for (key, name) in [(0, "I0"), (4, "P2"), (2, "B1"), (8, "P4"), (6, "B3")] {
            out.extend(order.push(key, name));
        }
        while let Some(p) = order.pop() {
            out.push(p);
        }
        assert_eq!(out, ["I0", "B1", "P2", "B3", "P4"]);
    }

    /// `DIVAX_AVC=/path/opening.avc cargo test -p divax-boot opening -- --ignored`
    #[test]
    #[ignore]
    fn opening_movie_reorders() {
        let path = std::env::var("DIVAX_AVC").expect("DIVAX_AVC");
        let data = std::fs::read(path).unwrap();
        let nals = crate::video::parse_annex_b(&data);
        let mut order = DisplayOrder::<i64>::default();
        let (mut au, mut keys) = (Vec::new(), Vec::new());
        for nal in nals {
            if nal[0] & 0x1F == 9 && !au.is_empty() {
                keys.extend(order.key(&au));
                au.clear();
            }
            au.push(nal);
            if keys.len() > 200 {
                break;
            }
        }
        let mut shown = Vec::new();
        for (i, k) in keys.iter().enumerate() {
            shown.extend(order.push(*k, i as i64));
        }
        eprintln!("{shown:?}");
        assert!(
            shown.windows(2).any(|w| w[1] < w[0]),
            "B-frames must be moved"
        );
        let mut sorted_keys: Vec<i64> = shown.iter().map(|&i| keys[i as usize]).collect();
        let original = sorted_keys.clone();
        sorted_keys.sort();
        assert_eq!(sorted_keys, original, "out in display order");
    }
}
