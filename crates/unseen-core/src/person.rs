//! Independent lightweight `person` detector decoupled from the main privacy
//! model, mirroring [`crate::FaceDetector`].
//!
//! Runs a fixed `640x640` letterboxed RGB `[0, 1]` graph concurrently with
//! `UnseenDet` and `FaceDetector` via `std::thread::scope`. Decodes both
//! standard anchor-free transposed heads (`[1, 4 + C, N]`, including
//! single-class `[1, 5, N]` and COCO `[1, 84, N]`) and end-to-end NMS outputs
//! (`[1, K, 6]` `(x0, y0, x1, y1, score, class_id)`).

use image::RgbImage;
use ndarray::{Array4, Ix3};

use crate::eval::iou;
use crate::model::resize;
use crate::{Backend, Error, Result};

/// Canonical class name matching `classes.json`.
pub const PERSON: &str = "person";

/// Default square letterbox input size.
pub const PERSON_INPUT_SIZE: u32 = 640;
const LETTERBOX_PAD: f32 = 114.0 / 255.0;
const NMS_IOU: f32 = 0.55;
const TOP_K: usize = 300;

/// Output tensor layout of the person detector graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonOutputFormat {
    /// Anchor-free `[1, 4 + C, N]` (cx, cy, w, h, class scores) in letterboxed
    /// input pixels, followed by class-wise NMS.
    TransposedBoxes,
    /// Post-NMS `[1, K, 6]` `(x0, y0, x1, y1, score, class_id)` in letterboxed
    /// input pixels.
    EndToEnd,
}

/// Independent lightweight `person` detector and its operating thresholds.
pub struct PersonDetector {
    backend: Box<dyn Backend>,
    /// Square letterbox input size (default [`PERSON_INPUT_SIZE`]).
    pub input_size: u32,
    /// Class index representing `person` inside the detector's output (0 for
    /// both dedicated single-class models and COCO-80).
    pub person_class: usize,
    /// Output tensor layout.
    pub format: PersonOutputFormat,
    /// Pre-selected at or above this score.
    pub select: f32,
    /// Shown for review in `[review, select)`.
    pub review: f32,
    /// When attached to [`crate::Detector`], suppress the main model's own
    /// `person` head predictions so this specialist owns `person`.
    pub replace_main_person: bool,
}

impl PersonDetector {
    pub fn new(backend: Box<dyn Backend>) -> Self {
        Self {
            backend,
            input_size: PERSON_INPUT_SIZE,
            person_class: 0,
            format: PersonOutputFormat::TransposedBoxes,
            select: 0.50,
            review: 0.25,
            replace_main_person: true,
        }
    }

    pub fn with_format(mut self, format: PersonOutputFormat) -> Self {
        self.format = format;
        self
    }

    pub fn backend_name(&self) -> String {
        self.backend.name()
    }

    /// Detects `person` boxes scoring at least `min_score` (capped below only by
    /// `self.review * 2/3` so [`crate::Threshold::Low`] review candidates are
    /// preserved), returning `(score, xyxy)` in original image pixels, sorted by
    /// descending score after NMS.
    pub fn detect(&mut self, img: &RgbImage, min_score: f32) -> Result<Vec<(f32, [f32; 4])>> {
        if self.input_size == 0 {
            return Err(Error::Meta("person detector: input_size must be > 0".into()));
        }
        let thr = min_score.max(self.review * (2.0 / 3.0));
        let (iw, ih) = (img.width(), img.height());
        if iw == 0 || ih == 0 {
            return Ok(Vec::new());
        }
        let s = self.input_size as usize;
        let scale = (s as f32 / iw as f32).min(s as f32 / ih as f32);
        let nw = ((iw as f32 * scale).round() as u32).clamp(1, self.input_size);
        let nh = ((ih as f32 * scale).round() as u32).clamp(1, self.input_size);
        let scale_x = nw as f32 / iw as f32;
        let scale_y = nh as f32 / ih as f32;
        let pad_x = (s - nw as usize) / 2;
        let pad_y = (s - nh as usize) / 2;

        let resized = resize(img, nw, nh);
        let raw = resized.as_raw();
        let mut t = Array4::<f32>::from_elem((1, 3, s, s), LETTERBOX_PAD);
        for y in 0..nh as usize {
            for x in 0..nw as usize {
                let idx = (y * nw as usize + x) * 3;
                for c in 0..3 {
                    t[[0, c, pad_y + y, pad_x + x]] = raw[idx + c] as f32 / 255.0;
                }
            }
        }

        let out = self.backend.run(t.view())?;
        if out.outputs.is_empty() {
            return Err(Error::Shape("person detector: empty output".into()));
        }
        let arr = out.outputs[0]
            .view()
            .into_dimensionality::<Ix3>()
            .map_err(|e| Error::Shape(format!("person detector output: {e}")))?;

        let mut found = match self.format {
            PersonOutputFormat::TransposedBoxes => decode_transposed(
                &arr,
                self.person_class,
                thr,
                pad_x as f32,
                pad_y as f32,
                scale_x,
                scale_y,
                iw as f32,
                ih as f32,
            )?,
            PersonOutputFormat::EndToEnd => decode_end_to_end(
                &arr,
                self.person_class,
                thr,
                pad_x as f32,
                pad_y as f32,
                scale_x,
                scale_y,
                iw as f32,
                ih as f32,
            )?,
        };

        found.sort_by(|a, b| b.0.total_cmp(&a.0));
        found.truncate(TOP_K);
        let mut keep: Vec<(f32, [f32; 4])> = Vec::new();
        for cand in found {
            if keep.iter().all(|k| iou(&k.1, &cand.1) <= NMS_IOU) {
                keep.push(cand);
            }
        }
        Ok(keep)
    }
}

#[allow(clippy::too_many_arguments)]
fn unletterbox(
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    pad_x: f32,
    pad_y: f32,
    scale_x: f32,
    scale_y: f32,
    iw: f32,
    ih: f32,
) -> Option<[f32; 4]> {
    if ![x0, y0, x1, y1].iter().all(|v| v.is_finite()) || scale_x <= 0.0 || scale_y <= 0.0 {
        return None;
    }
    let bx0 = ((x0 - pad_x) / scale_x).clamp(0.0, iw);
    let by0 = ((y0 - pad_y) / scale_y).clamp(0.0, ih);
    let bx1 = ((x1 - pad_x) / scale_x).clamp(0.0, iw);
    let by1 = ((y1 - pad_y) / scale_y).clamp(0.0, ih);
    if bx1 - bx0 >= 2.0 && by1 - by0 >= 2.0 {
        Some([bx0, by0, bx1, by1])
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_transposed(
    arr: &ndarray::ArrayView3<'_, f32>,
    person_class: usize,
    thr: f32,
    pad_x: f32,
    pad_y: f32,
    scale_x: f32,
    scale_y: f32,
    iw: f32,
    ih: f32,
) -> Result<Vec<(f32, [f32; 4])>> {
    let (b, ch, n) = arr.dim();
    let score_row = 4 + person_class;
    if b != 1 || ch <= score_row {
        return Err(Error::Shape(format!(
            "person detector transposed output {:?}, need batch=1 and channels > {score_row}",
            arr.dim()
        )));
    }
    let mut res = Vec::new();
    for i in 0..n {
        let score = arr[[0, score_row, i]];
        if !score.is_finite() || score < thr {
            continue;
        }
        let cx = arr[[0, 0, i]];
        let cy = arr[[0, 1, i]];
        let w = arr[[0, 2, i]];
        let h = arr[[0, 3, i]];
        if let Some(bbox) = unletterbox(
            cx - 0.5 * w,
            cy - 0.5 * h,
            cx + 0.5 * w,
            cy + 0.5 * h,
            pad_x,
            pad_y,
            scale_x,
            scale_y,
            iw,
            ih,
        ) {
            res.push((score.clamp(0.0, 1.0), bbox));
        }
    }
    Ok(res)
}

#[allow(clippy::too_many_arguments)]
fn decode_end_to_end(
    arr: &ndarray::ArrayView3<'_, f32>,
    person_class: usize,
    thr: f32,
    pad_x: f32,
    pad_y: f32,
    scale_x: f32,
    scale_y: f32,
    iw: f32,
    ih: f32,
) -> Result<Vec<(f32, [f32; 4])>> {
    let (b, k, cols) = arr.dim();
    if b != 1 || cols < 6 {
        return Err(Error::Shape(format!(
            "person detector end-to-end output {:?}, want (1, K, >=6)",
            arr.dim()
        )));
    }
    let mut res = Vec::new();
    for i in 0..k {
        let score = arr[[0, i, 4]];
        let raw_cls = arr[[0, i, 5]];
        if !score.is_finite() || !raw_cls.is_finite() || score < thr {
            continue;
        }
        let cls = raw_cls.round() as isize;
        if cls != person_class as isize {
            continue;
        }
        if let Some(bbox) = unletterbox(
            arr[[0, i, 0]],
            arr[[0, i, 1]],
            arr[[0, i, 2]],
            arr[[0, i, 3]],
            pad_x,
            pad_y,
            scale_x,
            scale_y,
            iw,
            ih,
        ) {
            res.push((score.clamp(0.0, 1.0), bbox));
        }
    }
    Ok(res)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex};

    use ndarray::{Array3, ArrayView4};

    use super::*;
    use crate::RawOutput;

    pub(crate) struct FakePerson {
        pub(crate) format: PersonOutputFormat,
        pub(crate) calls: Arc<Mutex<Vec<(usize, usize)>>>,
    }

    impl Backend for FakePerson {
        fn name(&self) -> String {
            "fake-person".into()
        }

        fn run(&mut self, input: ArrayView4<'_, f32>) -> Result<RawOutput> {
            let (_, _, h, w) = input.dim();
            self.calls.lock().unwrap().push((w, h));
            let out = match self.format {
                PersonOutputFormat::TransposedBoxes => {
                    let mut a = Array3::<f32>::zeros((1, 5, 3));
                    // High-score person centred at (320, 320), 200x400 in 640x640 letterbox.
                    a[[0, 0, 0]] = 320.0;
                    a[[0, 1, 0]] = 320.0;
                    a[[0, 2, 0]] = 200.0;
                    a[[0, 3, 0]] = 400.0;
                    a[[0, 4, 0]] = 0.88;
                    // Duplicate overlapping box suppressed by NMS.
                    a[[0, 0, 1]] = 324.0;
                    a[[0, 1, 1]] = 320.0;
                    a[[0, 2, 1]] = 200.0;
                    a[[0, 3, 1]] = 400.0;
                    a[[0, 4, 1]] = 0.72;
                    // Below review threshold.
                    a[[0, 0, 2]] = 100.0;
                    a[[0, 1, 2]] = 100.0;
                    a[[0, 2, 2]] = 80.0;
                    a[[0, 3, 2]] = 80.0;
                    a[[0, 4, 2]] = 0.10;
                    a
                }
                PersonOutputFormat::EndToEnd => {
                    let mut a = Array3::<f32>::zeros((1, 2, 6));
                    // Class 0 = person
                    a[[0, 0, 0]] = 220.0;
                    a[[0, 0, 1]] = 120.0;
                    a[[0, 0, 2]] = 420.0;
                    a[[0, 0, 3]] = 520.0;
                    a[[0, 0, 4]] = 0.85;
                    a[[0, 0, 5]] = 0.0;
                    // Class 2 = car (must be ignored)
                    a[[0, 1, 0]] = 10.0;
                    a[[0, 1, 1]] = 10.0;
                    a[[0, 1, 2]] = 100.0;
                    a[[0, 1, 3]] = 100.0;
                    a[[0, 1, 4]] = 0.95;
                    a[[0, 1, 5]] = 2.0;
                    a
                }
            };
            Ok(RawOutput {
                outputs: vec![out.into_dyn()],
            })
        }
    }

    #[test]
    fn decodes_letterboxed_transposed_and_end_to_end_outputs() {
        let calls = Arc::default();
        let mut pd = PersonDetector::new(Box::new(FakePerson {
            format: PersonOutputFormat::TransposedBoxes,
            calls: Arc::clone(&calls),
        }));
        // 1280x640 landscape -> scale = 0.5, nh = 320, pad_y = 160, pad_x = 0.
        // Box [220, 120, 420, 520] unletterboxes to x=[440, 840], y=[0, 640] (clamped).
        let img = RgbImage::new(1280, 640);
        let dets = pd.detect(&img, 0.1).unwrap();
        assert_eq!(dets.len(), 1);
        assert!((dets[0].0 - 0.88).abs() < 1e-6);
        assert_eq!(dets[0].1, [440.0, 0.0, 840.0, 640.0]);
        assert_eq!(*calls.lock().unwrap(), vec![(640, 640)]);

        let calls2 = Arc::default();
        let mut pd2 = PersonDetector::new(Box::new(FakePerson {
            format: PersonOutputFormat::EndToEnd,
            calls: Arc::clone(&calls2),
        }))
        .with_format(PersonOutputFormat::EndToEnd);
        let dets2 = pd2.detect(&img, 0.1).unwrap();
        assert_eq!(dets2.len(), 1);
        assert!((dets2[0].0 - 0.85).abs() < 1e-6);
        assert_eq!(dets2[0].1, [440.0, 0.0, 840.0, 640.0]);

        // Zero input_size returns Meta error instead of panicking.
        pd2.input_size = 0;
        assert!(pd2.detect(&img, 0.1).is_err());

        // NaN class_id and Inf box coordinates are strictly rejected.
        let mut bad = Array3::<f32>::zeros((1, 2, 6));
        bad[[0, 0, 0]] = 10.0;
        bad[[0, 0, 1]] = 10.0;
        bad[[0, 0, 2]] = 100.0;
        bad[[0, 0, 3]] = 100.0;
        bad[[0, 0, 4]] = 0.99;
        bad[[0, 0, 5]] = f32::NAN; // would saturate to 0 without is_finite guard
        bad[[0, 1, 0]] = f32::NEG_INFINITY;
        bad[[0, 1, 1]] = 0.0;
        bad[[0, 1, 2]] = f32::INFINITY;
        bad[[0, 1, 3]] = 100.0;
        bad[[0, 1, 4]] = 0.99;
        bad[[0, 1, 5]] = 0.0;
        assert!(
            decode_end_to_end(&bad.view(), 0, 0.1, 0.0, 0.0, 1.0, 1.0, 640.0, 640.0)
                .unwrap()
                .is_empty()
        );
    }
}
