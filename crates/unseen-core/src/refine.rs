//! Stage 2 fixed-slot ROI semantic refiner.
//!
//! Runs a compact fixed-shape (`[16, 4, 128, 256] -> [16, C + 1]`) visual-context
//! classifier with cross-slot self-attention on Stage-1 gray-zone candidates
//! (`[gray_lo, gray_hi)`). Host-side cropping and zero-padding keep the graph
//! 100% static so CoreML schedules a single Apple Neural Engine partition
//! (`1 CML / 0 CPU`) in ~1.8 ms.

use image::RgbImage;
use ndarray::{Array4, Ix2};

use crate::detect::Detection;
use crate::model::resize;
use crate::{Backend, Error, Result};

/// Fixed candidate slot count compiled into the refiner graph.
pub const REFINER_K: usize = 16;
/// Fixed ROI crop height.
pub const REFINER_H: usize = 128;
/// Fixed ROI crop width.
pub const REFINER_W: usize = 256;
/// Context expansion multiplier around each candidate bounding box.
pub const REFINER_CONTEXT_SCALE: f32 = 2.5;

const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const STD: [f32; 3] = [0.229, 0.224, 0.225];

/// Stage 2 semantic refiner operating on gray-zone detections.
pub struct RoiRefiner {
    backend: Box<dyn Backend>,
    num_classes: usize,
    /// Lower bound (inclusive) of Stage-1 score eligible for refinement.
    pub gray_lo: f32,
    /// Upper bound (exclusive) of Stage-1 score eligible for refinement.
    pub gray_hi: f32,
    /// Weight on the Stage-2 calibrated probability when blending with Stage 1.
    pub blend_alpha: f32,
    /// Background probability above which a candidate is strongly suppressed.
    pub bg_suppress_thr: f32,
    /// Minimum probability required to reassign a candidate's class.
    pub reassign_thr: f32,
}

impl RoiRefiner {
    pub fn new(backend: Box<dyn Backend>, num_classes: usize) -> Self {
        Self {
            backend,
            num_classes,
            gray_lo: 0.15,
            gray_hi: 0.65,
            blend_alpha: 0.65,
            bg_suppress_thr: 0.85,
            reassign_thr: 0.70,
        }
    }

    pub fn backend_name(&self) -> String {
        self.backend.name()
    }

    pub fn num_classes(&self) -> usize {
        self.num_classes
    }

    /// Refines up to [`REFINER_K`] gray-zone detections in-place, returning the
    /// number of candidates evaluated. Skips backend execution when no candidate
    /// falls inside `[gray_lo, gray_hi)`.
    ///
    /// Classes listed in `skip_classes` are neither evaluated nor chosen as
    /// reassignment targets (used to keep dedicated detectors such as
    /// [`crate::PersonDetector`] isolated from the main-model refiner).
    pub fn refine(
        &mut self,
        img: &RgbImage,
        dets: &mut [Detection],
        classes: &[String],
        skip_classes: &[usize],
    ) -> Result<usize> {
        let mut selected: Vec<usize> = dets
            .iter()
            .enumerate()
            .filter(|(_, d)| {
                d.class_id < self.num_classes
                    && !skip_classes.contains(&d.class_id)
                    && d.score >= self.gray_lo
                    && d.score < self.gray_hi
            })
            .map(|(i, _)| i)
            .collect();
        if selected.is_empty() {
            return Ok(0);
        }
        // Prioritize candidates closest to the 0.50 decision boundary.
        selected.sort_by(|&a, &b| {
            let da = (dets[a].score - 0.5).abs();
            let db = (dets[b].score - 0.5).abs();
            da.total_cmp(&db).then_with(|| dets[b].score.total_cmp(&dets[a].score))
        });
        selected.truncate(REFINER_K);

        let mut batch = Array4::<f32>::zeros((REFINER_K, 4, REFINER_H, REFINER_W));
        for (slot, &det_idx) in selected.iter().enumerate() {
            let aabb = dets[det_idx].obb().aabb();
            write_context_roi(img, aabb, &mut batch, slot);
        }

        let out = self.backend.run(batch.view())?;
        if out.outputs.is_empty() {
            return Err(Error::Shape("refiner: empty output".into()));
        }
        let probs = out.outputs[0]
            .view()
            .into_dimensionality::<Ix2>()
            .map_err(|e| Error::Shape(format!("refiner output: {e}")))?;
        let want = (REFINER_K, self.num_classes + 1);
        if probs.dim() != want {
            return Err(Error::Shape(format!(
                "refiner output {:?}, want {:?}",
                probs.dim(),
                want
            )));
        }

        let bg_col = self.num_classes;
        for (slot, &det_idx) in selected.iter().enumerate() {
            let d = &mut dets[det_idx];
            let raw_orig = probs[[slot, d.class_id]];
            let raw_bg = probs[[slot, bg_col]];
            if !raw_orig.is_finite() || !raw_bg.is_finite() {
                continue;
            }
            let p_orig = raw_orig.clamp(0.0, 1.0);
            let p_bg = raw_bg.clamp(0.0, 1.0);

            let (mut best_cls, mut best_p) = (d.class_id, p_orig);
            for c in 0..self.num_classes {
                if skip_classes.contains(&c) {
                    continue;
                }
                let raw_c = probs[[slot, c]];
                if !raw_c.is_finite() {
                    continue;
                }
                let p = raw_c.clamp(0.0, 1.0);
                if p > best_p {
                    best_p = p;
                    best_cls = c;
                }
            }

            if best_cls != d.class_id
                && best_p >= self.reassign_thr
                && best_p > 2.0 * p_orig
                && best_cls < classes.len()
            {
                d.class_id = best_cls;
                d.class = classes[best_cls].clone();
                d.score = ((1.0 - self.blend_alpha) * d.score + self.blend_alpha * best_p).clamp(0.0, 1.0);
            } else {
                let mut fused = (1.0 - self.blend_alpha) * d.score + self.blend_alpha * p_orig;
                if p_bg >= self.bg_suppress_thr {
                    fused = fused.min(1.0 - p_bg);
                }
                d.score = fused.clamp(0.0, 1.0);
            }
        }
        Ok(selected.len())
    }
}

/// Crops a `REFINER_CONTEXT_SCALE` expanded window around `bbox_xyxy`, resizes
/// to `REFINER_W x REFINER_H`, normalizes RGB with ImageNet statistics, and
/// fills channel 3 with a binary mask of `bbox_xyxy` inside the crop.
/// Mirrors `unseen_train.refiner.crop_context_roi`.
fn write_context_roi(img: &RgbImage, bbox_xyxy: [f32; 4], dst: &mut Array4<f32>, slot: usize) {
    let (im_wu, im_hu) = (img.width(), img.height());
    if im_wu == 0 || im_hu == 0 {
        return;
    }
    let (im_w, im_h) = (im_wu as f32, im_hu as f32);
    let [x0, y0, x1, y1] = bbox_xyxy;
    if ![x0, y0, x1, y1].iter().all(|v| v.is_finite()) {
        return;
    }
    let bw = (x1 - x0).max(4.0);
    let bh = (y1 - y0).max(4.0);
    let cx = 0.5 * (x0 + x1);
    let cy = 0.5 * (y0 + y1);
    let mut cw = (bw * REFINER_CONTEXT_SCALE).max(64.0);
    let mut ch = (bh * REFINER_CONTEXT_SCALE).max(32.0);
    let target_ar = REFINER_W as f32 / REFINER_H as f32;
    if cw / ch < target_ar * 0.5 {
        cw = ch * target_ar * 0.5;
    } else if cw / ch > target_ar * 2.0 {
        ch = cw / (target_ar * 2.0);
    }
    let ix0 = ((cx - 0.5 * cw).floor().clamp(0.0, (im_wu - 1) as f32)) as u32;
    let iy0 = ((cy - 0.5 * ch).floor().clamp(0.0, (im_hu - 1) as f32)) as u32;
    let ix1 = ((cx + 0.5 * cw).ceil().clamp((ix0 + 1) as f32, im_w)) as u32;
    let iy1 = ((cy + 0.5 * ch).ceil().clamp((iy0 + 1) as f32, im_h)) as u32;
    let crop_w = ix1.saturating_sub(ix0).max(1);
    let crop_h = iy1.saturating_sub(iy0).max(1);

    let sub = image::imageops::crop_imm(img, ix0, iy0, crop_w, crop_h).to_image();
    let resized = resize(&sub, REFINER_W as u32, REFINER_H as u32);
    let raw = resized.as_raw();
    for y in 0..REFINER_H {
        for x in 0..REFINER_W {
            let idx = (y * REFINER_W + x) * 3;
            for c in 0..3 {
                let v = raw[idx + c] as f32 / 255.0;
                dst[[slot, c, y, x]] = (v - MEAN[c]) / STD[c];
            }
        }
    }

    let sx = REFINER_W as f32 / crop_w as f32;
    let sy = REFINER_H as f32 / crop_h as f32;
    let mx0 = ((x0 - ix0 as f32) * sx).floor().clamp(0.0, (REFINER_W - 1) as f32) as usize;
    let my0 = ((y0 - iy0 as f32) * sy).floor().clamp(0.0, (REFINER_H - 1) as f32) as usize;
    let mx1 = (((x1 - ix0 as f32) * sx).ceil() as usize).clamp(mx0 + 1, REFINER_W);
    let my1 = (((y1 - iy0 as f32) * sy).ceil() as usize).clamp(my0 + 1, REFINER_H);
    for y in my0..my1 {
        for x in mx0..mx1 {
            dst[[slot, 3, y, x]] = 1.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use ndarray::{Array2, ArrayView4};

    use super::*;
    use crate::RawOutput;

    type CallShapes = Arc<Mutex<Vec<(usize, usize, usize, usize)>>>;

    struct FakeRefiner {
        probs: Array2<f32>,
        calls: CallShapes,
        last_mask_sums: Arc<Mutex<Vec<f32>>>,
    }

    impl Backend for FakeRefiner {
        fn name(&self) -> String {
            "fake-refiner".into()
        }

        fn run(&mut self, input: ArrayView4<'_, f32>) -> Result<RawOutput> {
            self.calls.lock().unwrap().push(input.dim());
            let mut sums = Vec::with_capacity(REFINER_K);
            for slot in 0..REFINER_K {
                let mut s = 0.0f32;
                for y in 0..REFINER_H {
                    for x in 0..REFINER_W {
                        s += input[[slot, 3, y, x]];
                    }
                }
                sums.push(s);
            }
            *self.last_mask_sums.lock().unwrap() = sums;
            Ok(RawOutput {
                outputs: vec![self.probs.clone().into_dyn()],
            })
        }
    }

    fn det(cls: &str, class_id: usize, score: f32, bbox: [f32; 4]) -> Detection {
        Detection {
            class: cls.into(),
            class_id,
            score,
            bbox,
            angle: 0.0,
        }
    }

    #[test]
    fn skips_backend_when_no_gray_zone_candidates() {
        let calls = Arc::default();
        let masks = Arc::default();
        let probs = Array2::<f32>::zeros((REFINER_K, 4));
        let mut r = RoiRefiner::new(
            Box::new(FakeRefiner {
                probs,
                calls: Arc::clone(&calls),
                last_mask_sums: masks,
            }),
            3,
        );
        let img = RgbImage::new(400, 600);
        let classes = vec!["person_name".into(), "address".into(), "finance".into()];
        let mut dets = vec![
            det("person_name", 0, 0.85, [10.0, 10.0, 100.0, 40.0]),
            det("finance", 2, 0.08, [10.0, 60.0, 100.0, 90.0]),
        ];
        assert_eq!(r.refine(&img, &mut dets, &classes, &[]).unwrap(), 0);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn refines_promotes_suppresses_and_reassigns_with_zero_padded_slots() {
        let calls = Arc::default();
        let masks = Arc::default();
        let mut probs = Array2::<f32>::zeros((REFINER_K, 4));
        // Slot 0 (det 0, closest to 0.50: score 0.48): strong background -> suppressed.
        probs[[0, 1]] = 0.05;
        probs[[0, 3]] = 0.92;
        // Slot 1 (det 1, score 0.35): strong class 2 (finance) -> promoted.
        probs[[1, 2]] = 0.90;
        probs[[1, 3]] = 0.05;
        // Slot 2 (det 2, score 0.25, orig class 0): strongly reassigned to class 1.
        probs[[2, 0]] = 0.10;
        probs[[2, 1]] = 0.82;
        probs[[2, 3]] = 0.08;

        let mut r = RoiRefiner::new(
            Box::new(FakeRefiner {
                probs,
                calls: Arc::clone(&calls),
                last_mask_sums: Arc::clone(&masks),
            }),
            3,
        );
        let img = RgbImage::new(400, 600);
        let classes = vec!["person_name".into(), "address".into(), "finance".into()];
        let mut dets = vec![
            det("address", 1, 0.48, [40.0, 40.0, 180.0, 80.0]),
            det("finance", 2, 0.35, [40.0, 120.0, 180.0, 160.0]),
            det("person_name", 0, 0.25, [40.0, 200.0, 180.0, 240.0]),
            det("person_name", 0, 0.90, [40.0, 300.0, 180.0, 340.0]), // untouched (>= 0.65)
            // Out-of-bounds box must never panic when cropping context ROI.
            det("address", 1, 0.20, [900.0, 900.0, 960.0, 940.0]),
        ];

        let n = r.refine(&img, &mut dets, &classes, &[]).unwrap();
        assert_eq!(n, 4);
        assert_eq!(*calls.lock().unwrap(), vec![(REFINER_K, 4, REFINER_H, REFINER_W)]);

        // Active slots 0..4 have positive box masks; padded slots 4..16 are strictly zero.
        let msums = masks.lock().unwrap();
        assert!(msums[0] > 100.0 && msums[1] > 100.0 && msums[2] > 100.0);
        assert!(msums[4..].iter().all(|&s| s == 0.0));

        // Slot 0 suppressed below 0.10.
        assert!(dets[0].score < 0.10, "expected suppression, got {}", dets[0].score);
        // Slot 1 promoted above 0.65.
        assert!(dets[1].score > 0.65, "expected promotion, got {}", dets[1].score);
        // Slot 2 reassigned to address (class_id 1) and promoted.
        assert_eq!(dets[2].class_id, 1);
        assert_eq!(dets[2].class, "address");
        assert!(dets[2].score > 0.55);
        // High-confidence det 3 untouched.
        assert!((dets[3].score - 0.90).abs() < 1e-6);

        // NaN backend probabilities leave Stage-1 scores intact, and skip_classes isolates targets.
        let mut nan_probs = Array2::<f32>::from_elem((REFINER_K, 4), f32::NAN);
        nan_probs[[0, 2]] = 0.95; // ignored if skip_classes contains 2
        let mut r_nan = RoiRefiner::new(
            Box::new(FakeRefiner {
                probs: nan_probs,
                calls: Arc::default(),
                last_mask_sums: Arc::default(),
            }),
            3,
        );
        let mut d_nan = vec![det("address", 1, 0.42, [20.0, 20.0, 80.0, 60.0])];
        r_nan.refine(&img, &mut d_nan, &classes, &[2]).unwrap();
        assert!((d_nan[0].score - 0.42).abs() < 1e-6);
    }
}
