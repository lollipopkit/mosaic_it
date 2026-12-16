//! Input scale and graph shapes of a [`crate::Resolution::Pt2`] model:
//! phone screenshots are scaled to about 2 px per point, high-megapixel camera
//! photos are capped at [`PHOTO_MAX_LONG`] so physical documents fit in one
//! tile, other screenshots run at their own pixels, and each image runs on the
//! input shape that processes the fewest pixels (`tests/scale_cases.json` pins
//! the cases).

/// Long over short side from which a screenshot is a phone's.
const PHONE_ASPECT: f64 = 1.9;
/// Widest phone screen, in pixels (iPhone Pro Max): larger short sides are
/// tablets, desktops or ultrawide monitors, at 2 px per point or less.
const PHONE_MAX_SHORT: u32 = 1320;
/// Short side of a phone screenshot at 2 px per point (393 pt).
const PHONE_SHORT: u32 = 786;
/// Maximum long side for camera photographs in [`crate::Resolution::Pt2`]:
/// keeps every 4:3, 3:2, and 16:9 photo within a single inference tile so
/// physical documents and faces stay at training scale with zero tile seams.
pub const PHOTO_MAX_LONG: u32 = 1280;
/// High-megapixel 4:3 / 3:2 / 1:1 images without EXIF (e.g. 12MP 3024x4032,
/// 24MP 4284x5712, 24MP 6000x4000, 48MP 6048x8064 after EXIF stripping)
/// are camera photographs rather than tablet or desktop screenshots (MacBook
/// 16" Retina 3456x2234 / 4112x2658, 4K 16:10 3840x2400, 5K 5120x2880 all
/// fall below `HIGH_MP_PHOTO_MIN_SHORT` or above `HIGH_MP_PHOTO_MAX_ASPECT`).
const HIGH_MP_PHOTO_MIN_SHORT: u32 = 2800;
const HIGH_MP_PHOTO_MAX_ASPECT: f64 = 1.52;
/// Aspect ratio above which a camera photograph is treated as a panorama:
/// cap its short side so the detector tiles along the long axis instead of
/// squashing subjects into a narrow strip.
const PHOTO_PANO_ASPECT: f64 = 2.5;
const PHOTO_PANO_MAX_SHORT: u32 = 896;

/// Default input shapes, `[width, height]`.
pub const SHAPES: [[u32; 2]; 3] = [[896, 1280], [1280, 896], [1280, 1280]];

/// Factor (at most 1) a `w`x`h` image is scaled by before detection.
pub fn scale_for(w: u32, h: u32) -> f64 {
    let (short, long) = (w.min(h), w.max(h));
    if short > PHONE_SHORT && short <= PHONE_MAX_SHORT && long as f64 >= PHONE_ASPECT * short as f64 {
        PHONE_SHORT as f64 / short as f64
    } else if short >= HIGH_MP_PHOTO_MIN_SHORT && (long as f64) <= HIGH_MP_PHOTO_MAX_ASPECT * (short as f64) {
        PHOTO_MAX_LONG as f64 / long as f64
    } else {
        1.0
    }
}

/// Factor (at most 1) a camera photograph (`is_camera_photo == true`) is scaled
/// by before detection across any aspect ratio (including 16:9 phone photos
/// and wide panoramas).
pub fn scale_for_photo(w: u32, h: u32) -> f64 {
    let (short, long) = (w.min(h), w.max(h));
    if long as f64 > PHOTO_PANO_ASPECT * short as f64 {
        if short > PHOTO_PANO_MAX_SHORT {
            PHOTO_PANO_MAX_SHORT as f64 / short as f64
        } else {
            1.0
        }
    } else if long > PHOTO_MAX_LONG {
        PHOTO_MAX_LONG as f64 / long as f64
    } else {
        1.0
    }
}

/// `w`x`h` scaled by `s`, rounding half up.
pub fn scaled_size(w: u32, h: u32, s: f64) -> (u32, u32) {
    let r = |n: u32| ((n as f64 * s + 0.5).floor() as u32).max(1);
    (r(w), r(h))
}

/// Number of `t`-long tiles covering a `len`-long axis with `overlap`
/// (`crate::detect::tile_plan`).
fn tiles(len: usize, t: usize, overlap: usize) -> usize {
    if len <= t {
        return 1;
    }
    assert!(t > overlap, "tile {t} must exceed overlap {overlap}");
    let step = t - overlap;
    (len - t).div_ceil(step) + 1
}

/// The shape of `shapes` a `w`x`h` (already scaled) image runs on: the one
/// whose tiles process the fewest pixels, ties going to the orientation
/// closer to the image's.
pub fn shape_for(w: u32, h: u32, shapes: &[[u32; 2]]) -> [u32; 2] {
    if w == 0 || h == 0 {
        return *shapes
            .iter()
            .min_by_key(|&&[sw, sh]| sw as u64 * sh as u64)
            .expect("at least one shape");
    }
    let (w, h) = (w as usize, h as usize);
    let cost = |&[sw, sh]: &[u32; 2]| {
        let (sw, sh) = (sw as usize, sh as usize);
        let px = tiles(w, sw, crate::detect::TILE_OVERLAP_X) * tiles(h, sh, crate::detect::TILE_OVERLAP_Y) * sw * sh;
        let skew = ((sw * h) as f64 / (sh * w) as f64).ln().abs();
        (px, skew)
    };
    *shapes
        .iter()
        .min_by(|a, b| cost(a).partial_cmp(&cost(b)).expect("finite"))
        .expect("at least one shape")
}

/// Scales `(w, h)` down (never up) so both dimensions fit inside `(tw, th)`.
pub fn fit_inside(w: u32, h: u32, tw: u32, th: u32) -> (u32, u32) {
    if w == 0 || h == 0 || tw == 0 || th == 0 {
        return (w.min(tw), h.min(th));
    }
    if w <= tw && h <= th {
        return (w, h);
    }
    let s = (tw as f64 / w as f64).min(th as f64 / h as f64);
    let (sw, sh) = scaled_size(w, h, s);
    (sw.min(tw).max(1), sh.min(th).max(1))
}

/// The shape of `shapes` that preserves the most pixels of `(w, h)` in a
/// single uncropped pass (maximizing fitted area, ties going to the smaller
/// graph input budget and closer aspect ratio).
pub fn shape_for_single(w: u32, h: u32, shapes: &[[u32; 2]]) -> [u32; 2] {
    if w == 0 || h == 0 {
        return *shapes
            .iter()
            .min_by_key(|&&[tw, th]| tw as u64 * th as u64)
            .expect("at least one shape");
    }
    let key = |&[tw, th]: &[u32; 2]| {
        let (fw, fh) = fit_inside(w, h, tw, th);
        let area = fw as u64 * fh as u64;
        let budget = tw as u64 * th as u64;
        let skew = ((tw as f64 * h as f64) / (th as f64 * w as f64)).ln().abs();
        (std::cmp::Reverse(area), budget, skew.to_bits())
    };
    *shapes.iter().min_by_key(|s| key(s)).expect("at least one shape")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Case {
        size: [u32; 2],
        scale: f64,
        scaled: [u32; 2],
        shape: [u32; 2],
        tiles: usize,
    }

    #[test]
    fn shared_cases() {
        let cases: Vec<Case> = serde_json::from_str(include_str!("../tests/scale_cases.json")).unwrap();
        for c in cases {
            let [w, h] = c.size;
            let s = scale_for(w, h);
            assert!((s - c.scale).abs() < 1e-9, "{w}x{h}: scale {s}");
            let (sw, sh) = scaled_size(w, h, s);
            assert_eq!([sw, sh], c.scaled, "{w}x{h}");
            let shape = shape_for(sw, sh, &SHAPES);
            assert_eq!(shape, c.shape, "{w}x{h}");
            let n = tiles(sw as usize, shape[0] as usize, crate::detect::TILE_OVERLAP_X)
                * tiles(sh as usize, shape[1] as usize, crate::detect::TILE_OVERLAP_Y);
            assert_eq!(n, c.tiles, "{w}x{h}");
        }
    }

    #[test]
    fn tile_count_matches_the_plan() {
        for len in [1, 895, 896, 897, 1280, 1281, 1700, 5120, 8000] {
            for t in [896, 1280] {
                for overlap in [crate::detect::TILE_OVERLAP_X, crate::detect::TILE_OVERLAP_Y] {
                    assert_eq!(
                        tiles(len, t, overlap),
                        crate::detect::tile_plan(len, t, overlap).len(),
                        "{len} {t} {overlap}"
                    );
                }
            }
        }
    }

    #[test]
    fn photo_scaling_fits_single_tile_across_aspects() {
        for (w, h, exp_w, exp_h) in [
            (2268, 4032, 720, 1280),
            (4032, 2268, 1280, 720),
            (3024, 4032, 960, 1280),
            (4284, 5712, 960, 1280),
            (6048, 8064, 960, 1280),
            (1000, 1200, 1000, 1200),
        ] {
            let s = scale_for_photo(w, h);
            let (sw, sh) = scaled_size(w, h, s);
            assert_eq!((sw, sh), (exp_w, exp_h), "{w}x{h}");
            let shape = shape_for(sw, sh, &SHAPES);
            let n = tiles(sw as usize, shape[0] as usize, crate::detect::TILE_OVERLAP_X)
                * tiles(sh as usize, shape[1] as usize, crate::detect::TILE_OVERLAP_Y);
            assert_eq!(n, 1, "{w}x{h} should fit in a single tile");
        }
        // Panoramas cap their short side instead of squashing long side to 1280.
        let s_pano = scale_for_photo(10800, 2400);
        assert_eq!(scaled_size(10800, 2400, s_pano), (4032, 896));
        assert_eq!(scale_for_photo(2000, 600), 1.0);
    }

    #[test]
    fn fit_inside_and_shape_for_single_preserve_area_and_handle_zero_dims() {
        assert_eq!(fit_inside(600, 800, 896, 1280), (600, 800));
        assert_eq!(fit_inside(1206, 2622, 896, 1792), (824, 1792));
        assert_eq!(fit_inside(0, 5000, 1280, 1280), (0, 1280));
        assert_eq!(fit_inside(5000, 0, 1280, 1280), (1280, 0));
        assert_eq!(fit_inside(500, 500, 0, 1280), (0, 500));

        let gpu_shapes = [[896, 1792], [896, 1280], [1280, 896], [1280, 1280]];
        assert_eq!(shape_for_single(786, 1709, &gpu_shapes), [896, 1792]);
        assert_eq!(shape_for_single(2000, 1000, &gpu_shapes), [1280, 896]);
        assert_eq!(shape_for_single(1200, 1200, &gpu_shapes), [1280, 1280]);
        assert_eq!(shape_for_single(0, 0, &gpu_shapes), [896, 1280]);
        assert_eq!(shape_for(0, 0, &gpu_shapes), [896, 1280]);

        // Re-deriving shape_for_single on the fitted dimensions must always contain
        // the fitted image without cropping across both 3-shape and 4-shape sets.
        for shapes in [&SHAPES[..], &gpu_shapes[..]] {
            for (w, h) in [
                (1920, 1080),
                (1206, 2622),
                (1206, 6000),
                (3840, 2160),
                (10800, 2400),
                (900, 1280),
                (1280, 900),
                (4000, 3000),
                (3000, 4000),
            ] {
                let [tw, th] = shape_for_single(w, h, shapes);
                let (fw, fh) = fit_inside(w, h, tw, th);
                let [tw2, th2] = shape_for_single(fw, fh, shapes);
                assert!(fw <= tw2 && fh <= th2, "{w}x{h} -> {fw}x{fh} cropped by {tw2}x{th2}");
            }
        }
    }
}
