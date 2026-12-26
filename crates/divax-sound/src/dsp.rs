//! DSP shared by the DivaX mixer and the NGS HLE: HEVAG ADPCM decoding and the
//! f32 mixdown to interleaved i16 PCM.

use std::sync::atomic::{AtomicU64, Ordering};

/// Scale one mixed update so its peak stays under full scale, ramping the gain from
/// `prev_gain` with fast attack (plus a per-sample ceiling guard) and smooth ~150 ms release
/// so loud treble passages never pump or crackle. Returns the gain the update ends at.
pub fn limit_peak(samples: &mut [[f32; 2]], peak: f32, prev_gain: f32) -> f32 {
    let needed = if peak > 1.0 && peak.is_finite() {
        0.999 / peak
    } else {
        1.0
    };
    let target = if needed < prev_gain {
        needed
    } else {
        // Smooth release scaled by update duration (~150 ms time constant at 48 kHz).
        let dt = samples.len().max(1) as f32 / 48_000.0;
        let coeff = 1.0 - (-dt / 0.150).exp();
        let next = prev_gain + (1.0 - prev_gain) * coeff;
        let next = next.min(needed);
        if 1.0 - next < 1e-4 { 1.0 } else { next }
    };
    if prev_gain == 1.0 && target == 1.0 {
        return 1.0;
    }
    let attack = target < prev_gain;
    let n = samples.len().max(1) as f32;
    for (i, s) in samples.iter_mut().enumerate() {
        let t = if attack {
            ((i + 1) as f32 / 32.0).min(1.0)
        } else {
            (i + 1) as f32 / n
        };
        let mut g = prev_gain + (target - prev_gain) * t;
        // Guard against hard-clipping spikes that land inside the attack ramp.
        let sample_peak = s[0].abs().max(s[1].abs());
        if sample_peak.is_finite() && sample_peak * g > 0.999 {
            g = 0.999 / sample_peak;
        }
        s[0] *= g;
        s[1] *= g;
    }
    target
}

pub static HEVAG_OVER: AtomicU64 = AtomicU64::new(0);
pub static HEVAG_IDX128: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
fn mix_sample(s: f32) -> i16 {
    // Round to the nearest step, ties to even (matching the SIMD `cvtps` path). Truncation adds
    // crossover distortion at low levels, heard as a gritty hiss on quiet passages.
    (s.clamp(-1.0, 1.0) * 32767.0).round_ties_even() as i16
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
/// # Safety
/// Caller must ensure `out.capacity() >= flat.len()` and `out.is_empty()`.
unsafe fn mix_f32_to_i16_avx2(flat: &[f32], out: &mut Vec<i16>) -> usize {
    use std::arch::x86_64::*;

    let neg_one = _mm256_set1_ps(-1.0);
    let pos_one = _mm256_set1_ps(1.0);
    let scale = _mm256_set1_ps(32767.0);
    let src = flat.as_ptr();
    let dst = out.as_mut_ptr();
    let mut i = 0;
    while i + 8 <= flat.len() {
        // SAFETY: `i + 8 <= flat.len()`, and `out` has capacity `>= flat.len()`.
        unsafe {
            let v = _mm256_loadu_ps(src.add(i));
            let ord = _mm256_cmp_ps::<_CMP_ORD_Q>(v, v);
            let clean = _mm256_and_ps(v, ord);
            let clamped = _mm256_min_ps(_mm256_max_ps(clean, neg_one), pos_one);
            let i32v = _mm256_cvtps_epi32(_mm256_mul_ps(clamped, scale));
            let lo = _mm256_castsi256_si128(i32v);
            let hi = _mm256_extracti128_si256::<1>(i32v);
            let packed = _mm_packs_epi32(lo, hi);
            _mm_storeu_si128(dst.add(i).cast::<__m128i>(), packed);
        }
        i += 8;
    }
    // SAFETY: `0..i` were just initialized via `_mm_storeu_si128` and `i <= out.capacity()`.
    unsafe { out.set_len(i) };
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
/// # Safety
/// Caller must ensure `out.capacity() >= flat.len()` and `out.is_empty()`.
unsafe fn mix_f32_to_i16_sse41(flat: &[f32], out: &mut Vec<i16>) -> usize {
    use std::arch::x86_64::*;

    let neg_one = _mm_set1_ps(-1.0);
    let pos_one = _mm_set1_ps(1.0);
    let scale = _mm_set1_ps(32767.0);
    let src = flat.as_ptr();
    let dst = out.as_mut_ptr();
    let mut i = 0;
    while i + 4 <= flat.len() {
        // SAFETY: `i + 4 <= flat.len()`, and `out` has capacity `>= flat.len()`.
        unsafe {
            let v = _mm_loadu_ps(src.add(i));
            let ord = _mm_cmpeq_ps(v, v);
            let clean = _mm_and_ps(v, ord);
            let clamped = _mm_min_ps(_mm_max_ps(clean, neg_one), pos_one);
            let i32v = _mm_cvtps_epi32(_mm_mul_ps(clamped, scale));
            let packed = _mm_packs_epi32(i32v, i32v);
            _mm_storel_epi64(dst.add(i).cast::<__m128i>(), packed);
        }
        i += 4;
    }
    // SAFETY: `0..i` were just initialized via `_mm_storel_epi64` and `i <= out.capacity()`.
    unsafe { out.set_len(i) };
    i
}

/// Convert stereo `f32` samples (`[-1.0, 1.0]`) into interleaved `i16` PCM in `out`.
pub fn mix_f32_to_i16(samples: &[[f32; 2]], out: &mut Vec<i16>) {
    let flat = samples.as_flattened();
    out.clear();
    out.reserve(flat.len());
    #[allow(unused_mut)]
    let mut i = 0;
    #[cfg(target_arch = "x86_64")]
    {
        if flat.len() >= 8 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: CPU supports AVX2 and `out` has capacity >= `flat.len()` and is empty.
            i = unsafe { mix_f32_to_i16_avx2(flat, out) };
        } else if flat.len() >= 4 && std::arch::is_x86_feature_detected!("sse4.1") {
            // SAFETY: CPU supports SSE4.1 and `out` has capacity >= `flat.len()` and is empty.
            i = unsafe { mix_f32_to_i16_sse41(flat, out) };
        }
    }
    for &s in &flat[i..] {
        out.push(mix_sample(s));
    }
}

/// One 16-byte HEVAG frame: 28 samples.
pub fn hevag(f: &[u8], history: &mut [i32; 4], out: &mut [i16; 28]) {
    let index = usize::from((f[1] & 0xF0) | (f[0] >> 4));
    if index > 127 {
        HEVAG_IDX128.fetch_add(1, Ordering::Relaxed);
    }
    let coefs = HEVAG.get(index).unwrap_or(&HEVAG[0]);
    let shift = 20 - i32::from(f[0] & 0xF);
    let silent = f[1] & 0xF >= 7;
    for (j, o) in out.iter_mut().enumerate() {
        let byte = f[2 + j / 2];
        let nibble = if j & 1 == 1 { byte >> 4 } else { byte & 0xF };
        let sample = if silent {
            0
        } else {
            let scaled = i64::from(i32::from(nibble) << 28 >> 28) << shift;
            let predicted = history.iter().zip(coefs).fold(0i64, |sum, (h, c)| {
                sum + i64::from(*h) * i64::from(*c)
            }) >> 5;
            (scaled + predicted) >> 8
        };
        if sample > 32767 || sample < -32768 {
            HEVAG_OVER.fetch_add(1, Ordering::Relaxed);
        }
        // Clamp before storing into IIR history so a loud transient cannot overflow
        // the predictor and trigger high-pitched wrap-around oscillation.
        let clamped = sample.clamp(-32768, 32767) as i32;
        *o = clamped as i16;
        *history = [clamped, history[0], history[1], history[2]];
    }
}

/// Standard PS Vita HEVAG 4-tap Q13 IIR ADPCM predictor coefficients over the last four samples.
const HEVAG: [[i16; 4]; 128] = [
    [0, 0, 0, 0],
    [7680, 0, 0, 0],
    [14720, -6656, 0, 0],
    [12544, -7040, 0, 0],
    [15616, -7680, 0, 0],
    [14731, -7059, 0, 0],
    [14507, -7366, 0, 0],
    [13920, -7522, 0, 0],
    [13133, -7680, 0, 0],
    [12028, -7680, 0, 0],
    [10764, -7680, 0, 0],
    [9359, -7680, 0, 0],
    [7832, -7680, 0, 0],
    [6201, -7680, 0, 0],
    [4488, -7680, 0, 0],
    [2717, -7680, 0, 0],
    [910, -7680, 0, 0],
    [-910, -7680, 0, 0],
    [-2717, -7680, 0, 0],
    [-4488, -7680, 0, 0],
    [-6201, -7680, 0, 0],
    [-7832, -7680, 0, 0],
    [-9359, -7680, 0, 0],
    [-10764, -7680, 0, 0],
    [-12028, -7680, 0, 0],
    [-13133, -7680, 0, 0],
    [-13920, -7522, 0, 0],
    [-14507, -7366, 0, 0],
    [-14731, -7059, 0, 0],
    [5376, -9216, 3328, -3072],
    [-6400, -7168, -3328, -2304],
    [-10496, -7424, -3584, -1024],
    [-167, -2722, -494, -541],
    [-7430, -2221, -2298, 424],
    [-8001, -3166, -2814, 289],
    [6018, -4750, 2649, -1298],
    [3798, -6946, 3875, -1216],
    [-8237, -2596, -2071, 227],
    [9199, 1982, -1382, -2316],
    [13021, -3044, -3792, 1267],
    [13112, -4487, -2250, 1665],
    [-1668, -3744, -6456, 840],
    [7819, -4328, 2111, -506],
    [9571, -1336, -757, 487],
    [10032, -2562, 300, 199],
    [-4745, -4122, -5486, -1493],
    [-5896, 2378, -4787, -6947],
    [-1193, -9117, -1237, -3114],
    [2783, -7108, -1575, -1447],
    [-7334, -2062, -2212, 446],
    [6127, -2577, -315, -18],
    [9457, -1858, 102, 258],
    [7876, -4483, 2126, -538],
    [-7172, -1795, -2069, 482],
    [-7358, -2102, -2233, 440],
    [-9170, -3509, -2674, -391],
    [-2638, -2647, -1929, -1637],
    [1873, 9183, 1860, -5746],
    [9214, 1859, -1124, -2427],
    [13204, -3012, -4139, 1370],
    [12437, -4792, -256, 622],
    [-2653, -1144, -3182, -6878],
    [9331, -1048, -828, 507],
    [1642, -620, -946, -4229],
    [4246, -7585, -533, -2259],
    [-8988, -3891, -2807, 44],
    [-2562, -2735, -1730, -1899],
    [3182, -483, -714, -1421],
    [7937, -3844, 2821, -1019],
    [10069, -2609, 314, 195],
    [8400, -3297, 1551, -155],
    [-8529, -2775, -2432, -336],
    [9477, -1882, 108, 256],
    [75, -2241, -298, -6937],
    [-9143, -4160, -2963, 5],
    [-7270, -1958, -2156, 460],
    [-2740, 3745, 5936, -1089],
    [8993, 1948, -683, -2704],
    [13101, -2835, -3854, 1055],
    [9543, -1961, 130, 250],
    [5272, -4270, 3124, -3157],
    [-7696, -3383, -2907, -456],
    [7309, 2523, 434, -2461],
    [10275, -2867, 391, 172],
    [10940, -3721, 665, 97],
    [24, -310, -1262, 320],
    [-8122, -2411, -2311, -271],
    [-8511, -3067, -2337, 163],
    [326, -3846, 419, -933],
    [8895, 2194, -541, -2880],
    [12073, -1876, -2017, -601],
    [8729, -3423, 1674, -169],
    [12950, -3847, -3007, 1946],
    [10038, -2570, 302, 198],
    [9385, -2757, 1008, 41],
    [-4720, -5006, -2852, -1161],
    [7869, -4326, 2135, -501],
    [2450, -8597, 1299, -2780],
    [10192, -2763, 360, 181],
    [11313, -4213, 833, 53],
    [10154, -2716, 345, 185],
    [9638, -1417, -737, 482],
    [3854, -4554, 2843, -3397],
    [6699, -5659, 2249, -1074],
    [11082, -3908, 728, 80],
    [-1026, -9810, -805, -3462],
    [10396, -3746, 1367, -96],
    [10287, 988, -1915, -1437],
    [7953, 3878, -764, -3263],
    [12689, -3375, -3354, 2079],
    [6641, 3166, 231, -2089],
    [-2348, -7354, -1944, -4122],
    [9290, -4039, 1885, -246],
    [4633, -6403, 1748, -1619],
    [11247, -4125, 802, 61],
    [9807, -2284, 219, 222],
    [9736, -1536, -706, 473],
    [8440, -3436, 1562, -176],
    [9307, -1021, -835, 509],
    [1698, -9025, 688, -3037],
    [10214, -2791, 368, 179],
    [8390, 3248, -758, -2989],
    [7201, 3316, 46, -2614],
    [-88, -7809, -538, -4571],
    [6193, -5189, 2760, -1245],
    [12325, -1290, -3284, 253],
    [13064, -4075, -2824, 1877],
    [5333, 2999, 775, -1132],
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_peak_scales_a_burst_and_recovers() {
        let mut samples = vec![[0.0f32; 2]; 128];
        samples[100] = [2.0, -2.0];
        let mut g = limit_peak(&mut samples, 2.0, 1.0);
        assert!(g < 0.5, "gain {g}");
        assert!(samples[100][0].abs() <= 1.0, "peak {}", samples[100][0]);
        let mut quiet = vec![[0.5f32; 2]; 128];
        let g1 = limit_peak(&mut quiet, 0.5, g);
        assert!(g1 > g && g1 < 0.6, "smooth release first step {g} -> {g1}");
        assert!(quiet[0][0] > 0.2 && quiet[0][0] < 0.5, "first frame {}", quiet[0][0]);
        g = g1;
        for _ in 0..600 {
            quiet.fill([0.5, 0.5]);
            g = limit_peak(&mut quiet, 0.5, g);
        }
        assert_eq!(g, 1.0);
    }
    #[test]
    fn mix_f32_to_i16_matches_scalar_edge_cases() {
        let samples = vec![
            [-2.0, -1.0],
            [-0.5, -0.0],
            [0.0, 0.5],
            [1.0, 2.0],
            [f32::INFINITY, f32::NEG_INFINITY],
            [f32::NAN, 0.25],
            [-0.75, 0.9999],
            [0.1234, -0.4321],
            [1.5, -1.5], // odd tail beyond 16 floats
        ];
        let expected: Vec<i16> = samples
            .as_flattened()
            .iter()
            .map(|&s| mix_sample(s))
            .collect();

        let mut actual = Vec::new();
        mix_f32_to_i16(&samples, &mut actual);
        assert_eq!(actual, expected);

        #[cfg(target_arch = "x86_64")]
        {
            let flat = samples.as_flattened();
            if std::arch::is_x86_feature_detected!("avx2") {
                let mut avx = Vec::with_capacity(flat.len());
                // SAFETY: AVX2 checked above; `avx` is empty and has capacity >= `flat.len()`.
                let n = unsafe { mix_f32_to_i16_avx2(flat, &mut avx) };
                for &s in &flat[n..] {
                    avx.push(mix_sample(s));
                }
                assert_eq!(avx, expected);
            }
            if std::arch::is_x86_feature_detected!("sse4.1") {
                let mut sse = Vec::with_capacity(flat.len());
                // SAFETY: SSE4.1 checked above; `sse` is empty and has capacity >= `flat.len()`.
                let n = unsafe { mix_f32_to_i16_sse41(flat, &mut sse) };
                for &s in &flat[n..] {
                    sse.push(mix_sample(s));
                }
                assert_eq!(sse, expected);
            }
        }
    }
}
