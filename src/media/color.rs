//! Colours of picture formats that are not already sRGB: embedded ICC
//! profiles, and linear light.

use std::sync::OnceLock;

use moxcms::{ColorProfile, DataColorSpace, Layout, TransformOptions};

/// Packed 8-bit `data` in the space of the ICC `profile`, of three
/// channels (RGB) or four (CMYK, 255 for full ink), as sRGB.  `None` if the
/// profile is damaged or of another kind.
pub fn to_srgb(profile: &[u8], channels: usize, data: &[u8]) -> Option<Vec<u8>> {
    let from = ColorProfile::new_from_slice(profile).ok()?;
    let layout = match (channels, from.color_space) {
        (3, DataColorSpace::Rgb) => Layout::Rgb,
        (4, DataColorSpace::Cmyk) => Layout::Rgba,
        _ => return None,
    };
    let t = from.create_transform_8bit(layout, &ColorProfile::new_srgb(), Layout::Rgb, TransformOptions::default()).ok()?;
    let mut out = vec![0; data.len() / channels * 3];
    t.transform(data, &mut out).ok()?;
    Some(out)
}

/// Packed 8-bit CIE Lab (D50, `a` and `b` offset by 128) as sRGB.
pub fn lab_to_srgb(data: &[u8]) -> Vec<u8> {
    let cube = |t: f32| if t > 6.0 / 29.0 { t.powi(3) } else { (t - 4.0 / 29.0) * 108.0 / 841.0 };
    let pixel = |&[l, a, b]: &[u8; 3]| {
        let y = (f32::from(l) / 2.55 + 16.0) / 116.0;
        // Relative to the white of D50, which sRGB's white becomes.
        let x = 0.9642 * cube(y + (f32::from(a) - 128.0) / 500.0);
        let z = 0.8249 * cube(y - (f32::from(b) - 128.0) / 200.0);
        let y = cube(y);
        [
            encode(3.13386 * x - 1.61687 * y - 0.49061 * z),
            encode(-0.97877 * x + 1.91614 * y + 0.03345 * z),
            encode(0.07195 * x - 0.22899 * y + 1.40524 * z),
        ]
    };
    data.as_chunks::<3>().0.iter().flat_map(pixel).collect()
}

/// A sample in linear light, where 1.0 is white, as an sRGB byte.  Brighter
/// than white is what these formats are for: the top of the range is
/// squeezed together, so that a bright sky or lamp keeps some of its shades.
pub fn from_linear(v: f32) -> u8 {
    /// Shades up to here stay as they are.
    const KNEE: f32 = 0.8;
    encode(if v > KNEE { KNEE + (1.0 - KNEE) * (1.0 - ((KNEE - v) / (1.0 - KNEE)).exp()) } else { v })
}

/// Linear light, 0 to 1 (what is outside is cut off), as an sRGB byte.
fn encode(v: f32) -> u8 {
    const STEPS: usize = 4096;
    static TABLE: OnceLock<Vec<u8>> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let curve = |v: f32| if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
        // Finer steps near black, where the curve is steep.
        (0..=STEPS).map(|i| (curve((i as f32 / STEPS as f32).powi(2)) * 255.0).round() as u8).collect()
    });
    // Not a number is black.
    table[(v.clamp(0.0, 1.0).sqrt() * STEPS as f32).round() as usize]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_light() {
        assert_eq!([0.0, -1.0, f32::NAN, f32::INFINITY].map(from_linear), [0, 0, 0, 255]);
        // Middle grey: 18% of the light, 46% of the signal.
        assert_eq!(from_linear(0.18), 118);
        // Shades brighter than white stay apart, for a while.
        let bright = [0.8, 1.0, 1.3, 2.0].map(from_linear);
        assert!(bright.is_sorted_by(|a, b| a < b), "{bright:?}");
    }

    #[test]
    fn lab() {
        let rgb = lab_to_srgb(&[255, 128, 128, 0, 128, 128, 138, 128 + 81, 128 + 70]);
        // White, black, and about the reddest sRGB has.
        for (got, want) in rgb.iter().zip([255u8, 255, 255, 0, 0, 0, 255, 0, 0]) {
            assert!(got.abs_diff(want) <= 6, "{rgb:?}");
        }
    }

    #[test]
    fn profiles_of_another_kind_are_left_alone() {
        let p3 = ColorProfile::new_display_p3().encode().unwrap();
        let red = to_srgb(&p3, 3, &[200, 30, 30]).unwrap();
        assert!(red[0] > 205 && red[1] < 30, "{red:?}: Display P3 is wider");
        assert!(to_srgb(&p3, 4, &[0; 4]).is_none());
        assert!(to_srgb(b"no profile", 3, &[0; 3]).is_none());
    }
}
