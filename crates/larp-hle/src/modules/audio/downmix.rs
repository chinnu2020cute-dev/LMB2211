//! Optional 7.1.4 fold-down for virtual surround endpoints with missing dialogue.
//! Keep the stream layout intact. Only the samples for the current update change.

use super::{Format, MAX_OBJECT_BYTES};

pub(super) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var("LARP_AUDIO_STEREO_DOWNMIX").is_ok_and(|v| v.trim() == "1"))
}

// AudioObjectType bits 1..=12, not a WAVEFORMATEXTENSIBLE speaker mask.
const BED: u32 = 0x1ffe;

pub(super) fn supported(f: &Format) -> bool {
    f.static_mask == BED
        && f.min_dynamic == 0
        && f.max_dynamic == 0
        && f.tag == 3 // WAVE_FORMAT_IEEE_FLOAT
        && f.bits == 32
        && f.block_align == 4
        && f.channels == 1
        && f.rate == 48_000
}

/// # Safety
/// Each entry must be a live, writable GetBuffer range from the same active
/// update. The application must have finished writing them before this call.
pub(super) unsafe fn fold(
    frames: u32,
    buffers: impl Iterator<Item = (u32, *mut u8, usize)>,
) -> bool {
    let n = frames as usize;
    if n == 0 || n > MAX_OBJECT_BYTES / size_of::<f32>() {
        return false;
    }
    let bytes = n * size_of::<f32>();
    let mut planes = [std::ptr::null_mut::<f32>(); 12];
    for (kind, data, len) in buffers {
        if !kind.is_power_of_two()
            || kind & BED == 0
            || len != bytes
            || data.is_null()
            || !data.cast::<f32>().is_aligned()
        {
            return false;
        }
        let i = kind.trailing_zeros() as usize - 1;
        if !planes[i].is_null()
            || planes
                .iter()
                .any(|p| !p.is_null() && p.addr().abs_diff(data.addr()) < bytes)
        {
            return false;
        }
        planes[i] = data.cast();
    }
    if planes.iter().any(|p| p.is_null()) {
        return false;
    }
    // SAFETY: all 12 ranges are aligned, disjoint, exactly n floats long and
    // live until EndUpdatingAudioObjects. No partial writes on layout errors.
    let mut channels = planes.map(|p| unsafe { std::slice::from_raw_parts_mut(p, n) });
    for i in 0..n {
        let sample = |k: usize| {
            let x = channels[k][i];
            if x.is_finite() {
                x.clamp(-8.0, 8.0)
            } else {
                0.0
            }
        };
        // FL FR C LFE SL SR BL BR TFL TFR TBL TBR. Keep front gain at unity.
        let center = std::f32::consts::FRAC_1_SQRT_2 * sample(2) + 0.25 * sample(3);
        let side = |j| {
            (sample(j)
                + center
                + 0.5 * (sample(4 + j) + sample(6 + j))
                + 0.354 * (sample(8 + j) + sample(10 + j)))
            .clamp(-0.98, 0.98)
        };
        let pair = [side(0), side(1)];
        channels[0][i] = pair[0];
        channels[1][i] = pair[1];
    }
    // Prevent a second mix of the original objects by the endpoint.
    for channel in &mut channels[2..] {
        channel.fill(0.0);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_the_exact_static_float_bed() {
        let mut f = Format {
            static_mask: BED,
            tag: 3,
            rate: 48_000,
            channels: 1,
            bits: 32,
            block_align: 4,
            ..Default::default()
        };
        assert!(supported(&f));
        for mask in [6, 0x7e, 0x19e, 0x1fe, BED ^ 0x2001] {
            f.static_mask = mask;
            assert!(!supported(&f));
        }
        f.static_mask = BED;
        f.max_dynamic = 1;
        assert!(!supported(&f));
        f.max_dynamic = 0;
        f.tag = 1;
        assert!(!supported(&f));
    }

    fn buffers(data: &mut [[f32; 2]; 12]) -> [(u32, *mut u8, usize); 12] {
        let mut iter = data.iter_mut().enumerate();
        std::array::from_fn(|_| {
            let (i, samples) = iter.next().unwrap();
            (2 << i, samples.as_mut_ptr().cast(), 8)
        })
    }

    #[test]
    fn route_each_object_by_type_in_any_order() {
        for k in 0..12 {
            let mut data = [[0.0; 2]; 12];
            data[k] = [0.5, -0.5];
            // SAFETY: distinct, live two-sample planes.
            assert!(unsafe { fold(2, buffers(&mut data).into_iter().rev()) });
            let weight = [
                1.0, 1.0, 0.70710677, 0.25, 0.5, 0.5, 0.5, 0.5, 0.354, 0.354, 0.354, 0.354,
            ][k];
            for (j, pair) in data.iter().enumerate() {
                let gain = if j < 2 && (k == 2 || k == 3 || k % 2 == j) {
                    weight
                } else {
                    0.0
                };
                assert_eq!(*pair, [gain * 0.5, -gain * 0.5]);
            }
        }
    }

    #[test]
    fn reject_incomplete_duplicate_short_or_aliased_planes_before_writing() {
        let mut data = [[0.5; 2]; 12];
        for case in 0..5 {
            let mut b = buffers(&mut data);
            match case {
                0 => b[11].0 = 2,
                1 => b[11].2 = 4,
                2 => b[11].1 = b[0].1,
                3 => b[11].0 = 3,
                _ => {}
            }
            // SAFETY: all ranges lie within data. Aliasing is checked by fold.
            assert!(!unsafe { fold(2, b.into_iter().take(if case == 4 { 11 } else { 12 })) });
            assert_eq!(data, [[0.5; 2]; 12]);
        }
    }

    #[test]
    fn limit_correlated_peaks_and_ignore_nonfinite_samples() {
        let mut data = [[1.0, -1.0]; 12];
        data[2] = [f32::NAN, f32::INFINITY];
        // SAFETY: distinct, live two-sample planes.
        assert!(unsafe { fold(2, buffers(&mut data).into_iter()) });
        assert_eq!(data[..2], [[0.98, -0.98]; 2]);
    }
}
