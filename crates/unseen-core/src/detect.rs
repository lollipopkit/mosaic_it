use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};

use image::RgbImage;
use serde::Serialize;

use crate::model::resize;
use crate::{
    Backend, Error, FACE, FaceDetector, ModelMeta, Obb, PERSON, PersonDetector, RawOutput, Resolution, Result,
    RoiRefiner, fit_inside, scale_for, scale_for_photo, scaled_size, shape_for, shape_for_single, tensor,
};

/// Horizontal overlap between neighbouring tiles, in pixels.
/// Wide enough that horizontal text lines (emails, addresses, card numbers)
/// stay whole in the tile that owns them.
pub const TILE_OVERLAP_X: usize = 384;
/// Vertical overlap between neighbouring tiles, in pixels.
/// Smaller than horizontal overlap to cut tile count on long screenshots and
/// tablets.
pub const TILE_OVERLAP_Y: usize = 192;
/// Maximum tile overlap across axes (kept for validation and compatibility).
pub const TILE_OVERLAP: usize = if TILE_OVERLAP_X >= TILE_OVERLAP_Y {
    TILE_OVERLAP_X
} else {
    TILE_OVERLAP_Y
};
/// Largest side a dynamic graph runs on at once so memory stays bounded.
pub const DYNAMIC_TILE: usize = 1280;
/// Maximum aspect ratio for adding a global overview pass on 2D-tiled
/// [`Resolution::Pt2`] inputs (covers 4:3, 3:2, 16:10, 16:9, cropped photos
/// and desktop screens while skipping tall scrolling screenshots and panoramas).
const OVERVIEW_MAX_ASPECT: f64 = 2.2;
/// Minimum shorter box side (in overview-tile pixels) kept from the overview
/// pass: smaller regions stay sharp in the 1:1 fine tiles, while large objects
/// (cropped physical documents, wide MRZs, large avatars/QRs) are recovered
/// without adding blurry tiny-text duplicates on desktop screenshots.
const OVERVIEW_MIN_SIDE: f32 = 20.0;
/// Ultra-wide lines (such as a 44-char passport MRZ in a 2-page vertical
/// photo) may sit just under [`OVERVIEW_MIN_SIDE`] in height while exceeding a
/// single fine tile in width; keep them when their long side reaches this
/// threshold in overview pixels and their short side is still legible.
const OVERVIEW_LONG_SIDE: f32 = 384.0;
const OVERVIEW_LONG_MIN_SIDE: f32 = 12.0;

/// Starts of the tiles covering a `len`-long axis with `tile`-long tiles and
/// `overlap` pixels of overlap, each with the range it owns: a detection is
/// kept only by the tile whose range holds its centre, and ranges split each
/// overlap down the middle.
pub(crate) fn tile_plan(len: usize, tile: usize, overlap: usize) -> Vec<(usize, f32, f32)> {
    if len <= tile {
        return vec![(0, f32::NEG_INFINITY, f32::INFINITY)];
    }
    assert!(tile > overlap, "tile {tile} must exceed overlap {overlap}");
    let step = tile - overlap;
    let mut tops: Vec<usize> = (0..).map(|i| i * step).take_while(|&y| y + tile < len).collect();
    tops.push(len - tile);
    let cut = |i: usize| (tops[i + 1] + tops[i] + tile) as f32 / 2.0;
    (0..tops.len())
        .map(|i| {
            let lo = if i == 0 { f32::NEG_INFINITY } else { cut(i - 1) };
            let hi = if i + 1 == tops.len() { f32::INFINITY } else { cut(i) };
            (tops[i], lo, hi)
        })
        .collect()
}

fn softplus(x: f32) -> f32 {
    if x > 20.0 { x } else { x.exp().ln_1p() }
}

#[derive(Debug, Clone, Serialize)]
pub struct Detection {
    pub class: String,
    pub class_id: usize,
    pub score: f32,
    /// Unrotated xyxy in original-image pixels; rotated by `angle` around its centre.
    pub bbox: [f32; 4],
    /// Clockwise rotation in radians, in `[-pi/2, pi/2)`.
    pub angle: f32,
}

impl Detection {
    pub fn obb(&self) -> Obb {
        Obb::new(self.bbox, self.angle)
    }
}

/// Advisory returned when an image exceeds the model's single-pass window by a
/// large margin, so the UI can let the user pick downscale vs tiling once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LargeImageAdvice {
    pub width: u32,
    pub height: u32,
    pub tile_count: usize,
    pub fitted_width: u32,
    pub fitted_height: u32,
}

#[derive(Debug, Clone)]
pub struct DetectOptions {
    /// Candidates below this score are dropped before NMS.
    pub min_score: f32,
    pub iou: f32,
    pub max_detections: usize,
    /// Image carries camera EXIF: downscale large camera frames to
    /// [`crate::PHOTO_MAX_LONG`] across all aspect ratios before tiling.
    pub camera_photo: bool,
    /// Opt-in overlapping tiling for ultra-long or ultra-large images.
    /// Defaults to `false` so every image runs in a single uncropped pass
    /// fitted to the best model input shape.
    pub tile_large: bool,
}

impl Default for DetectOptions {
    fn default() -> Self {
        Self {
            min_score: 0.05,
            iou: 0.6,
            max_detections: 500,
            camera_photo: false,
            tile_large: false,
        }
    }
}

/// Candidates of one image before NMS, kept per run of the graph so that
/// [`Detector::redetect`] can rerun only the runs an edit touches.
#[derive(Debug, Clone)]
pub struct Candidates {
    /// The detector that made them.
    detector: u64,
    /// Pixel hash of the image, when reusable by [`Detector::redetect`].
    image: Option<blake3::Hash>,
    size: (u32, u32),
    /// Size of the graph input `size` was scaled to.
    input: (u32, u32),
    /// Original over graph-input pixels, per axis: above 1 when the image was
    /// scaled down for the graph ([`Resolution::Pt2`]).
    scale: [f32; 2],
    min_score: f32,
    camera_photo: bool,
    tile_large: bool,
    /// Per run of the graph: (class, score, Obb in graph-input pixels).
    runs: Vec<Vec<(usize, f32, Obb)>>,
    /// Global overview pass candidates in graph-input pixels, when the input
    /// spans a 2D tile grid under [`Resolution::Pt2`].
    overview: Option<Vec<(usize, f32, Obb)>>,
    /// (score, xyxy in original pixels) from the face detector, if any.
    faces: Vec<(f32, [f32; 4])>,
    /// (score, xyxy in original pixels) from the dedicated person detector, if any.
    persons: Vec<(f32, [f32; 4])>,
}

impl Candidates {
    pub fn min_score(&self) -> f32 {
        self.min_score
    }

    pub fn camera_photo(&self) -> bool {
        self.camera_photo
    }

    pub fn tile_large(&self) -> bool {
        self.tile_large
    }
}

/// One run of the graph: the window at (`x`, `y`) of the graph's input size
/// (the padded image for a dynamic graph), and the x and y ranges whose
/// detection centres it keeps, in graph-input pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Tile {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    own_x: (f32, f32),
    own_y: (f32, f32),
}

/// `a` and `b` (same size) differ inside the original pixels tile `t` of
/// an image scaled by `scale` (original over graph-input pixels) is made
/// from: its window, widened by the resize filter's reach when scaled.
fn changed(a: &RgbImage, b: &RgbImage, t: &Tile, scale: [f32; 2]) -> bool {
    let (w, h) = (a.width() as usize, a.height() as usize);
    let span = |p: usize, n: usize, k: f32, len: usize| {
        // Bilinear downscaling by k reads k pixels either side.
        let pad = if k > 1.0 { (2.0 * k).ceil() as usize + 1 } else { 0 };
        let lo = ((p as f32 * k).floor() as usize).saturating_sub(pad);
        let hi = (((p + n) as f32 * k).ceil() as usize + pad).min(len);
        (lo.min(hi), hi)
    };
    let (x0, x1) = span(t.x, t.w, scale[0], w);
    let (y0, y1) = span(t.y, t.h, scale[1], h);
    (y0..y1).any(|y| {
        let r = (y * w + x0) * 3..(y * w + x1) * 3;
        a.as_raw()[r.clone()] != b.as_raw()[r]
    })
}

/// A user's preset over the model's thresholds. Only [`Threshold::Medium`]
/// keeps the calibration, and with it a calibrated model's recall guarantee.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Threshold {
    /// Pre-selects more: thresholds at two thirds.
    Low,
    #[default]
    Medium,
    /// Pre-selects less: thresholds at four thirds.
    High,
}

/// A scaled threshold stays reachable by a score.
const MAX_THRESHOLD: f32 = 0.95;

impl Threshold {
    fn scale(self) -> f32 {
        match self {
            Self::Low => 2.0 / 3.0,
            Self::Medium => 1.0,
            Self::High => 4.0 / 3.0,
        }
    }
}

/// How a detection is presented before the user edits the selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Selection {
    /// At or above the class's calibrated `select` threshold.
    Selected,
    /// At or above `review`, of a class that is off by default
    /// ([`Detector::set_off`]): shown unselected, not highlighted; the export
    /// check skips it.
    Suggested,
    /// Between `review` and `select`: shown unselected, highlighted.
    Review,
    /// Below `review`: not shown.
    Hidden,
}

/// Model metadata plus a backend, and optionally a face detector, dedicated
/// person detector, and Stage-2 ROI semantic refiner: image in, detections out.
pub struct Detector {
    pub meta: ModelMeta,
    backend: Box<dyn Backend>,
    faces: Option<FaceDetector>,
    persons: Option<PersonDetector>,
    refiner: Option<RoiRefiner>,
    /// Classes not pre-selected: see [`Selection::Suggested`].
    off: HashSet<String>,
    threshold: Threshold,
    /// Tells this detector's [`Candidates`] from another's.
    id: u64,
    /// Whether the backend has already run at least one inference (real or warmup).
    warmed: bool,
}

static NEXT_DETECTOR_ID: AtomicU64 = AtomicU64::new(0);

impl Detector {
    pub fn new(meta: ModelMeta, backend: Box<dyn Backend>) -> Self {
        Self {
            meta,
            backend,
            faces: None,
            persons: None,
            refiner: None,
            off: HashSet::new(),
            threshold: Threshold::default(),
            id: NEXT_DETECTOR_ID.fetch_add(1, Ordering::Relaxed),
            warmed: false,
        }
    }

    /// Adds [`FACE`] detections, with class id `meta.classes.len()`.
    /// Evaluation and calibration against the model's classes run without.
    pub fn with_faces(mut self, faces: FaceDetector) -> Self {
        self.faces = Some(faces);
        self.id = NEXT_DETECTOR_ID.fetch_add(1, Ordering::Relaxed);
        self
    }

    /// Attaches an independent lightweight [`PERSON`] detector that runs
    /// concurrently with the main detector and face detector.
    pub fn with_persons(mut self, persons: PersonDetector) -> Self {
        self.persons = Some(persons);
        self.id = NEXT_DETECTOR_ID.fetch_add(1, Ordering::Relaxed);
        self
    }

    /// Attaches a Stage-2 fixed-slot [`RoiRefiner`] for gray-zone candidates.
    pub fn with_refiner(mut self, refiner: RoiRefiner) -> Self {
        assert_eq!(
            refiner.num_classes(),
            self.meta.classes.len(),
            "refiner num_classes ({}) must match detector classes ({})",
            refiner.num_classes(),
            self.meta.classes.len()
        );
        self.refiner = Some(refiner);
        self.id = NEXT_DETECTOR_ID.fetch_add(1, Ordering::Relaxed);
        self
    }

    fn person_class_id(&self) -> usize {
        self.meta
            .classes
            .iter()
            .position(|c| c == PERSON)
            .unwrap_or_else(|| self.meta.classes.len() + usize::from(self.faces.is_some()))
    }

    fn person_thresholds_active(&self) -> bool {
        self.persons
            .as_ref()
            .is_some_and(|p| p.replace_main_person || !self.meta.classes.iter().any(|c| c == PERSON))
    }

    /// Classes whose detections are [`Selection::Suggested`] instead of
    /// pre-selected.
    pub fn set_off(&mut self, classes: impl IntoIterator<Item = String>) {
        self.off = classes.into_iter().collect();
    }

    /// Moves every class's thresholds: see [`Threshold`].
    pub fn set_threshold(&mut self, threshold: Threshold) {
        self.threshold = threshold;
    }

    /// Every class a detection can have, in class id order.
    pub fn classes(&self) -> Vec<String> {
        let mut c = self.meta.classes.clone();
        if self.faces.is_some() {
            c.push(FACE.into());
        }
        if self.persons.is_some() && !c.iter().any(|name| name == PERSON) {
            c.push(PERSON.into());
        }
        c
    }

    /// Unscaled `select` threshold for every class, including built-in face and
    /// dedicated person detectors when loaded.
    pub fn base_select_thresholds(&self) -> std::collections::HashMap<String, f32> {
        let use_person_thr = self.person_thresholds_active();
        self.classes()
            .into_iter()
            .map(|c| {
                let select = match (&self.faces, &self.persons) {
                    (Some(f), _) if c == FACE => f.select,
                    (_, Some(p)) if c == PERSON && use_person_thr => p.select,
                    _ => self.meta.thresholds(&c).0,
                };
                (c, select)
            })
            .collect()
    }

    /// (select, review) thresholds of a class.
    pub fn thresholds(&self, class: &str) -> (f32, f32) {
        let use_person_thr = self.person_thresholds_active();
        let (select, review) = match (&self.faces, &self.persons) {
            (Some(f), _) if class == FACE => (f.select, f.review),
            (_, Some(p)) if class == PERSON && use_person_thr => (p.select, p.review),
            _ => self.meta.thresholds(class),
        };
        let scale = |t: f32| (t * self.threshold.scale()).min(MAX_THRESHOLD);
        (scale(select), scale(review))
    }

    /// Pre-selection state of a detection under the model's calibration (the
    /// face detector's operating points for faces).
    pub fn selection(&self, d: &Detection) -> Selection {
        let (select, review) = self.thresholds(&d.class);
        if d.score < review {
            Selection::Hidden
        } else if self.off.contains(&d.class) {
            Selection::Suggested
        } else if d.score >= select {
            Selection::Selected
        } else {
            Selection::Review
        }
    }

    pub fn backend_name(&self) -> String {
        let mut s = self.backend.name();
        if let Some(f) = &self.faces {
            s.push_str(&format!(", faces {}", f.backend_name()));
        }
        if let Some(p) = &self.persons {
            s.push_str(&format!(", persons {}", p.backend_name()));
        }
        if let Some(r) = &self.refiner {
            s.push_str(&format!(", refiner {}", r.backend_name()));
        }
        s
    }

    /// Preferred `[width, height]` bucket to warm up when the backend uses lazy
    /// GPU shader compilation: portrait on mobile phones, landscape on desktop.
    fn warmup_shape(&self, prefer_portrait: bool) -> Option<[u32; 2]> {
        if let Some(sz) = self.meta.input_size {
            return Some(sz);
        }
        if self.meta.shapes.is_empty() {
            return None;
        }
        let chosen = if prefer_portrait {
            self.meta
                .shapes
                .iter()
                .copied()
                .filter(|&[w, h]| h > w)
                .max_by_key(|&[w, h]| (h, w as u64 * h as u64))
        } else {
            self.meta
                .shapes
                .iter()
                .copied()
                .filter(|&[w, h]| w > h)
                .max_by_key(|&[w, h]| (w, w as u64 * h as u64))
        };
        chosen.or_else(|| self.meta.shapes.first().copied())
    }

    /// Eagerly runs one zero-filled inference on the primary bucket when the
    /// backend recommends warmup (e.g. native CoreML Metal GPU pipelines).
    /// Idempotent and skipped once any real inference has completed.
    pub fn warmup(&mut self) -> Result<bool> {
        if self.warmed || !self.backend.needs_warmup() {
            return Ok(false);
        }
        let Some([w, h]) = self.warmup_shape(cfg!(any(target_os = "ios", target_os = "android"))) else {
            return Ok(false);
        };
        let input = ndarray::Array4::<f32>::zeros((1, 3, h as usize, w as usize));
        let _ = self.backend.run(input.view())?;
        self.warmed = true;
        Ok(true)
    }

    /// Applies the optional Stage-2 [`RoiRefiner`] to gray-zone detections,
    /// followed by NMS, overlap suppression (`drop_covered`), and truncation.
    /// Skips dedicated [`PersonDetector`] classes so specialist outputs stay
    /// isolated and `replace_main_person` cannot be bypassed by reassignment.
    pub fn refine(&mut self, img: &RgbImage, mut dets: Vec<Detection>, opts: &DetectOptions) -> Result<Vec<Detection>> {
        let skip_person = self.persons.is_some().then(|| self.person_class_id());
        let skip_slice = skip_person.as_slice();
        if let Some(refiner) = &mut self.refiner {
            let refined = refiner.refine(img, &mut dets, &self.meta.classes, skip_slice)?;
            if refined > 0 {
                dets.retain(|d| d.score >= opts.min_score);
                dets = self.drop_covered(nms(dets, opts.iou));
                dets.truncate(opts.max_detections);
            }
        }
        Ok(dets)
    }

    /// Final detections from `c` on `img`: when a Stage-2 [`RoiRefiner`] is
    /// attached, refines gray-zone boxes after NMS and *before* `drop_covered`
    /// so a suppressed Stage-1 false positive never deletes an overlapping true
    /// positive.
    pub fn detections_for(&mut self, img: &RgbImage, c: &Candidates, opts: &DetectOptions) -> Result<Vec<Detection>> {
        if self.refiner.is_none() {
            return self.detections(c, opts);
        }
        let mut dets = self.nms_candidates(c, opts)?;
        let skip_person = self.persons.is_some().then(|| self.person_class_id());
        if let Some(refiner) = &mut self.refiner {
            let refined = refiner.refine(img, &mut dets, &self.meta.classes, skip_person.as_slice())?;
            if refined > 0 {
                dets.retain(|d| d.score >= opts.min_score);
                dets = nms(dets, opts.iou);
            }
        }
        let mut dets = self.drop_covered(dets);
        dets.truncate(opts.max_detections);
        Ok(dets)
    }

    /// Returns an advisory when `(w, h)` exceeds the model's single-pass shape
    /// enough that downscaling would shrink text noticeably or tiling would
    /// use many tiles / high memory, so the UI can ask the user to choose
    /// downscale vs tiling for this image once.
    pub fn large_image_advice(&self, w: u32, h: u32, camera_photo: bool) -> Option<LargeImageAdvice> {
        large_image_advice(&self.meta, w, h, camera_photo)
    }

    pub fn detect(&mut self, img: &RgbImage, opts: &DetectOptions) -> Result<Vec<Detection>> {
        let c = self.collect(img, opts.min_score, opts.camera_photo, opts.tile_large, None)?;
        self.detections_for(img, &c, opts)
    }

    /// Candidates scoring at least `min_score` on `img`, before NMS, to pass
    /// to [`Detector::detections`] and later to [`Detector::redetect`].
    pub fn candidates(&mut self, img: &RgbImage, min_score: f32) -> Result<Candidates> {
        self.candidates_for(img, min_score, false)
    }

    /// Like [`Detector::candidates`], optionally applying camera-photograph
    /// downscaling ([`crate::scale_for_photo`]) when `camera_photo` is true.
    pub fn candidates_for(&mut self, img: &RgbImage, min_score: f32, camera_photo: bool) -> Result<Candidates> {
        self.collect(img, min_score, camera_photo, false, Some(blake3::hash(img.as_raw())))
    }

    /// Like [`Detector::candidates_for`], honoring both `opts.camera_photo` and
    /// `opts.tile_large`.
    pub fn candidates_with_options(&mut self, img: &RgbImage, opts: &DetectOptions) -> Result<Candidates> {
        self.collect(
            img,
            opts.min_score,
            opts.camera_photo,
            opts.tile_large,
            Some(blake3::hash(img.as_raw())),
        )
    }

    /// Candidates on `out`, given `prev` from [`Detector::candidates`] on
    /// `src`: runs of the graph whose window `out` leaves unchanged keep their
    /// candidates, so the result equals a full run on `out`. Runs everything
    /// when `prev` is from another image or detector.
    pub fn redetect(&mut self, prev: &Candidates, src: &RgbImage, out: &RgbImage) -> Result<Candidates> {
        let same = prev.detector == self.id
            && src.dimensions() == out.dimensions()
            && prev.size == src.dimensions()
            && prev.image == Some(blake3::hash(src.as_raw()));
        if !same {
            return self.collect(
                out,
                prev.min_score,
                prev.camera_photo,
                prev.tile_large,
                Some(blake3::hash(out.as_raw())),
            );
        }
        let plan = self.plan_for(prev.input.0, prev.input.1, prev.tile_large);
        let dirty: Vec<bool> = plan.iter().map(|t| changed(src, out, t, prev.scale)).collect();
        if !dirty.iter().any(|&d| d) {
            return Ok(Candidates {
                detector: self.id,
                image: prev.image,
                size: out.dimensions(),
                input: prev.input,
                scale: prev.scale,
                min_score: prev.min_score,
                camera_photo: prev.camera_photo,
                tile_large: prev.tile_large,
                runs: prev.runs.clone(),
                overview: prev.overview.clone(),
                faces: prev.faces.clone(),
                persons: prev.persons.clone(),
            });
        }
        let input = if prev.input != out.dimensions() {
            Cow::Owned(resize(out, prev.input.0, prev.input.1))
        } else {
            Cow::Borrowed(out)
        };
        let ov_spec = if prev.tile_large {
            plan.first().and_then(|t| {
                overview_size(self.meta.resolution, input.width(), input.height(), t.w, t.h).map(|s| (t.w, t.h, s))
            })
        } else {
            None
        };
        let (runs, overview, faces, persons) = if self.faces.is_some() || self.persons.is_some() {
            let backend = self.backend.as_mut();
            let meta = &self.meta;
            let faces_opt = self.faces.as_mut();
            let persons_opt = self.persons.as_mut();
            std::thread::scope(|s| {
                let fh = faces_opt.map(|f| s.spawn(|| f.detect(out, prev.min_score)));
                let ph = persons_opt.map(|p| s.spawn(|| p.detect(out, prev.min_score)));
                let runs = plan
                    .iter()
                    .zip(&prev.runs)
                    .zip(&dirty)
                    .map(|((t, old), is_dirty)| {
                        if *is_dirty {
                            run_tile(backend, meta, &input, t, prev.min_score)
                        } else {
                            Ok(old.clone())
                        }
                    })
                    .collect::<Result<Vec<_>>>();
                let overview = match (&runs, ov_spec) {
                    (Ok(_), Some((tw, th, (ow, oh)))) => {
                        Some(run_overview(backend, meta, &input, tw, th, ow, oh, prev.min_score))
                    }
                    _ => None,
                };
                let faces = match fh {
                    Some(h) => h
                        .join()
                        .map_err(|_| Error::Backend("face detector thread panicked".into()))??,
                    None => Vec::new(),
                };
                let persons = match ph {
                    Some(h) => h
                        .join()
                        .map_err(|_| Error::Backend("person detector thread panicked".into()))??,
                    None => Vec::new(),
                };
                Ok::<_, Error>((runs?, overview.transpose()?, faces, persons))
            })?
        } else {
            let mut runs = Vec::with_capacity(prev.runs.len());
            for ((t, old), is_dirty) in plan.iter().zip(&prev.runs).zip(&dirty) {
                if *is_dirty {
                    runs.push(run_tile(self.backend.as_mut(), &self.meta, &input, t, prev.min_score)?);
                } else {
                    runs.push(old.clone());
                }
            }
            let overview = match ov_spec {
                Some((tw, th, (ow, oh))) => Some(run_overview(
                    self.backend.as_mut(),
                    &self.meta,
                    &input,
                    tw,
                    th,
                    ow,
                    oh,
                    prev.min_score,
                )?),
                None => None,
            };
            (runs, overview, Vec::new(), Vec::new())
        };
        Ok(Candidates {
            detector: self.id,
            image: Some(blake3::hash(out.as_raw())),
            size: out.dimensions(),
            input: prev.input,
            scale: prev.scale,
            min_score: prev.min_score,
            camera_photo: prev.camera_photo,
            tile_large: prev.tile_large,
            runs,
            overview,
            faces,
            persons,
        })
    }

    /// Incremental detection for sequential frames (e.g. video keyframes):
    /// reuses unchanged tiles from `prev`, falling back to a full run on the
    /// first frame or if dimensions differ. Returns detections and the new
    /// [`Candidates`] for chaining into the next frame.
    pub fn detect_next(
        &mut self,
        prev: Option<(&RgbImage, &Candidates)>,
        img: &RgbImage,
        opts: &DetectOptions,
    ) -> Result<(Vec<Detection>, Candidates)> {
        let c = match prev {
            Some((src, prev_c))
                if prev_c.min_score <= opts.min_score
                    && prev_c.camera_photo == opts.camera_photo
                    && prev_c.tile_large == opts.tile_large =>
            {
                self.redetect(prev_c, src, img)?
            }
            _ => self.candidates_with_options(img, opts)?,
        };
        let dets = self.detections_for(img, &c, opts)?;
        Ok((dets, c))
    }

    /// `img` as the graph sees it: scaled down for a [`Resolution::Pt2`]
    /// model (and fitted into a single shape when `tile_large` is false), else
    /// itself.
    fn input<'a>(&self, img: &'a RgbImage, camera_photo: bool, tile_large: bool) -> Cow<'a, RgbImage> {
        let (w, h) = img.dimensions();
        let s = match self.meta.resolution {
            Resolution::Native => 1.0,
            Resolution::Pt2 => {
                if camera_photo {
                    scale_for_photo(w, h)
                } else {
                    scale_for(w, h)
                }
            }
        };
        let (mut sw, mut sh) = if s < 1.0 { scaled_size(w, h, s) } else { (w, h) };
        if !tile_large {
            let (tw, th) = self.single_shape(sw, sh);
            (sw, sh) = fit_inside(sw, sh, tw, th);
        }
        if (sw, sh) != (w, h) {
            Cow::Owned(resize(img, sw, sh))
        } else {
            Cow::Borrowed(img)
        }
    }

    /// Runs every run of the graph and the face detector over `img`.
    fn collect(
        &mut self,
        img: &RgbImage,
        min_score: f32,
        camera_photo: bool,
        tile_large: bool,
        image: Option<blake3::Hash>,
    ) -> Result<Candidates> {
        let input = self.input(img, camera_photo, tile_large);
        let plan = self.plan_for(input.width(), input.height(), tile_large);
        let ov_spec = if tile_large {
            plan.first().and_then(|t| {
                overview_size(self.meta.resolution, input.width(), input.height(), t.w, t.h).map(|s| (t.w, t.h, s))
            })
        } else {
            None
        };
        let (runs, overview, faces, persons) = if self.faces.is_some() || self.persons.is_some() {
            // Main detector (GPU/ANE), YuNet (CPU), and lightweight person
            // detector overlap on separate threads to hide auxiliary latency.
            let backend = self.backend.as_mut();
            let meta = &self.meta;
            let faces_opt = self.faces.as_mut();
            let persons_opt = self.persons.as_mut();
            std::thread::scope(|s| {
                let fh = faces_opt.map(|f| s.spawn(|| f.detect(img, min_score)));
                let ph = persons_opt.map(|p| s.spawn(|| p.detect(img, min_score)));
                let runs = plan
                    .iter()
                    .map(|t| run_tile(backend, meta, &input, t, min_score))
                    .collect::<Result<Vec<_>>>();
                let overview = match (&runs, ov_spec) {
                    (Ok(_), Some((tw, th, (ow, oh)))) => {
                        Some(run_overview(backend, meta, &input, tw, th, ow, oh, min_score))
                    }
                    _ => None,
                };
                let faces = match fh {
                    Some(h) => h
                        .join()
                        .map_err(|_| Error::Backend("face detector thread panicked".into()))??,
                    None => Vec::new(),
                };
                let persons = match ph {
                    Some(h) => h
                        .join()
                        .map_err(|_| Error::Backend("person detector thread panicked".into()))??,
                    None => Vec::new(),
                };
                Ok::<_, Error>((runs?, overview.transpose()?, faces, persons))
            })?
        } else {
            let runs = plan
                .iter()
                .map(|t| run_tile(self.backend.as_mut(), &self.meta, &input, t, min_score))
                .collect::<Result<Vec<_>>>()?;
            let overview = match ov_spec {
                Some((tw, th, (ow, oh))) => Some(run_overview(
                    self.backend.as_mut(),
                    &self.meta,
                    &input,
                    tw,
                    th,
                    ow,
                    oh,
                    min_score,
                )?),
                None => None,
            };
            (runs, overview, Vec::new(), Vec::new())
        };
        self.warmed = true;
        let (w, h) = img.dimensions();
        Ok(Candidates {
            detector: self.id,
            image,
            size: (w, h),
            input: input.dimensions(),
            scale: [w as f32 / input.width() as f32, h as f32 / input.height() as f32],
            min_score,
            camera_photo,
            tile_large,
            runs,
            overview,
            faces,
            persons,
        })
    }

    /// Decodes `c` into original-image pixels and runs class-wise NMS (before
    /// `drop_covered` and truncation).
    fn nms_candidates(&self, c: &Candidates, opts: &DetectOptions) -> Result<Vec<Detection>> {
        if c.detector != self.id {
            return Err(Error::Meta("candidates from another detector".into()));
        }
        if opts.min_score < c.min_score {
            return Err(Error::Meta(format!(
                "min_score {} below the candidates' {}",
                opts.min_score, c.min_score
            )));
        }
        let (w, h) = (c.size.0 as f32, c.size.1 as f32);
        let [kx, ky] = c.scale;
        let suppress_main_person = self.persons.as_ref().is_some_and(|p| p.replace_main_person);
        let cands = c
            .runs
            .iter()
            .flatten()
            .chain(c.overview.iter().flatten())
            .filter(|&&(k, score, _)| {
                score >= opts.min_score && (!suppress_main_person || self.meta.classes[k] != PERSON)
            })
            .filter_map(|&(k, score, b)| {
                let scaled = b.scale(kx, ky);
                let obb = if self.meta.obb {
                    scaled.clip_to_rect(w, h)?
                } else {
                    scaled.clamp_edges(w, h)
                };
                Some(Detection {
                    class: self.meta.classes[k].clone(),
                    class_id: k,
                    score,
                    bbox: obb.bbox,
                    angle: obb.angle,
                })
            })
            .collect::<Vec<_>>();
        let faces = c
            .faces
            .iter()
            .filter(|f| f.0 >= opts.min_score)
            .map(|&(score, b)| Detection {
                class: FACE.into(),
                class_id: self.meta.classes.len(),
                score,
                bbox: [
                    b[0].clamp(0.0, w),
                    b[1].clamp(0.0, h),
                    b[2].clamp(0.0, w),
                    b[3].clamp(0.0, h),
                ],
                angle: 0.0,
            });
        let person_id = self.person_class_id();
        let persons = c
            .persons
            .iter()
            .filter(|p| p.0 >= opts.min_score)
            .map(|&(score, b)| Detection {
                class: PERSON.into(),
                class_id: person_id,
                score,
                bbox: [
                    b[0].clamp(0.0, w),
                    b[1].clamp(0.0, h),
                    b[2].clamp(0.0, w),
                    b[3].clamp(0.0, h),
                ],
                angle: 0.0,
            });
        Ok(nms(cands.into_iter().chain(faces).chain(persons).collect(), opts.iou))
    }

    /// Final detections from `c`, which this detector made with a
    /// `min_score` at most `opts.min_score`: original-image pixels, then NMS.
    /// A face inside an avatar keeps its own box, so unselecting the avatar
    /// leaves the face selected.
    pub fn detections(&self, c: &Candidates, opts: &DetectOptions) -> Result<Vec<Detection>> {
        let mut dets = self.drop_covered(self.nms_candidates(c, opts)?);
        dets.truncate(opts.max_detections);
        Ok(dets)
    }

    /// `dets` (sorted by score) without boxes another box covers almost wholly
    /// and outranks. Class-wise NMS keeps a value read as two classes and a
    /// line with slightly taller/shifted tile fragments; the outranking box
    /// masks the same pixels and is pre-selected whenever they would be.
    ///
    /// Ranking is tiered by [`Selection`] (`Selected > Review > Suggested >
    /// Hidden`) so hidden low-score noise never suppresses visible boxes,
    /// then by `score / select_threshold`, then by larger area so a full box
    /// wins ties over a fragment. Suppression is strictly asymmetric
    /// (`share_inside`), so a shorter high-score box never deletes a wider
    /// full-field box. Faces stay independent, and body/avatar regions never
    /// swallow text/code boxes inside them.
    fn drop_covered(&self, dets: Vec<Detection>) -> Vec<Detection> {
        let obbs: Vec<Obb> = dets.iter().map(Detection::obb).collect();
        let tier = |d: &Detection| match self.selection(d) {
            Selection::Selected => 3u8,
            Selection::Review => 2,
            Selection::Suggested => 1,
            Selection::Hidden => 0,
        };
        let rank = |i: usize| {
            let d = &dets[i];
            (tier(d), d.score / self.thresholds(&d.class).0, obbs[i].area())
        };
        let mut order: Vec<usize> = (0..dets.len()).collect();
        order.sort_by(|&a, &b| rank(b).partial_cmp(&rank(a)).expect("finite scores"));
        let mut keep = vec![true; dets.len()];
        for (i, &a) in order.iter().enumerate() {
            if dets[a].class == FACE {
                continue;
            }
            keep[a] = !order[..i]
                .iter()
                .any(|&b| keep[b] && covered_by(&dets[a], &obbs[a], &dets[b], &obbs[b]));
        }
        dets.into_iter().zip(keep).filter_map(|(d, k)| k.then_some(d)).collect()
    }

    /// Graph input `(tw, th)` for a single uncropped pass (`tile_large == false`).
    fn single_shape(&self, w: u32, h: u32) -> (u32, u32) {
        single_shape_for(&self.meta, w, h)
    }

    /// The runs of the graph over a `w`x`h` graph input: a single uncropped
    /// pass when `tile_large` is false, or a grid of overlapping tiles when
    /// `tile_large` is true.
    fn plan_for(&self, w: u32, h: u32, tile_large: bool) -> Vec<Tile> {
        plan_for_meta(&self.meta, w, h, tile_large)
    }
}

fn single_shape_for(meta: &ModelMeta, w: u32, h: u32) -> (u32, u32) {
    match (meta.input_size, meta.resolution) {
        (Some([tw, th]), _) => (tw, th),
        (None, Resolution::Pt2) => {
            let [tw, th] = shape_for_single(w, h, &meta.shapes);
            (tw, th)
        }
        (None, Resolution::Native) => (
            (DYNAMIC_TILE as u32).min(w.div_ceil(32) * 32).max(32),
            (DYNAMIC_TILE as u32).min(h.div_ceil(32) * 32).max(32),
        ),
    }
}

fn plan_for_meta(meta: &ModelMeta, w: u32, h: u32, tile_large: bool) -> Vec<Tile> {
    if !tile_large {
        let (tw, th) = single_shape_for(meta, w, h);
        let (tw, th) = (tw as usize, th as usize);
        return vec![Tile {
            x: 0,
            y: 0,
            w: tw,
            h: th,
            own_x: (0.0, w.min(tw as u32) as f32),
            own_y: (0.0, h.min(th as u32) as f32),
        }];
    }
    let (tw, th) = match (meta.input_size, meta.resolution) {
        (Some([tw, th]), _) => (tw as usize, th as usize),
        (None, Resolution::Pt2) => {
            let [tw, th] = shape_for(w, h, &meta.shapes);
            (tw as usize, th as usize)
        }
        (None, Resolution::Native) => (
            DYNAMIC_TILE.min((w as usize).div_ceil(32) * 32),
            DYNAMIC_TILE.min((h as usize).div_ceil(32) * 32),
        ),
    };
    let (w, h) = (w as usize, h as usize);
    let cols = tile_plan(w, tw, TILE_OVERLAP_X);
    tile_plan(h, th, TILE_OVERLAP_Y)
        .into_iter()
        .flat_map(|(y, ylo, yhi)| {
            cols.iter().map(move |&(x, xlo, xhi)| Tile {
                x,
                y,
                w: tw,
                h: th,
                own_x: (xlo, xhi),
                own_y: (ylo, yhi),
            })
        })
        .collect()
}

/// Pure lock-free check for whether `(w, h)` warrants offering the user a
/// one-time downscale vs tiling choice under `meta`.
pub fn large_image_advice(meta: &ModelMeta, w: u32, h: u32, camera_photo: bool) -> Option<LargeImageAdvice> {
    if w == 0 || h == 0 {
        return None;
    }
    let s = match meta.resolution {
        Resolution::Native => 1.0,
        Resolution::Pt2 => {
            if camera_photo {
                scale_for_photo(w, h)
            } else {
                scale_for(w, h)
            }
        }
    };
    let (sw, sh) = if s < 1.0 { scaled_size(w, h, s) } else { (w, h) };
    let (tw, th) = single_shape_for(meta, sw, sh);
    if sw <= tw && sh <= th {
        return None;
    }
    let (fw, fh) = fit_inside(sw, sh, tw, th);
    let tile_count = plan_for_meta(meta, sw, sh, true).len();
    let shrink = (sw as f64 / fw as f64).max(sh as f64 / fh as f64);
    let megapixels = w as u64 * h as u64;
    if tile_count >= 2 && (shrink >= 1.35 || tile_count >= 4 || megapixels >= 8_000_000) {
        Some(LargeImageAdvice {
            width: w,
            height: h,
            tile_count,
            fitted_width: fw,
            fitted_height: fh,
        })
    } else {
        None
    }
}

/// Runs `backend` on tile `t` of `img` and decodes candidates into image
/// pixels, keeping those whose centre lies in the tile's own ranges.
fn run_tile(
    backend: &mut dyn Backend,
    meta: &ModelMeta,
    img: &RgbImage,
    t: &Tile,
    min_score: f32,
) -> Result<Vec<(usize, f32, Obb)>> {
    let out = backend.run(tensor(img, t.x, t.y, t.w, t.h).view())?;
    let mut raw = Vec::new();
    decode_tile(meta, &out, t, min_score, &mut raw)?;
    Ok(raw)
}

/// Overview dimensions `(ow, oh)` fitting inside `(tw, th)` when a
/// [`Resolution::Pt2`] graph input spans a 2D tile grid at moderate aspect.
fn overview_size(resolution: Resolution, w: u32, h: u32, tw: usize, th: usize) -> Option<(u32, u32)> {
    if resolution != Resolution::Pt2 || tw == 0 || th == 0 || (w as usize) <= tw || (h as usize) <= th {
        return None;
    }
    let (short, long) = (w.min(h) as f64, w.max(h) as f64);
    if long > OVERVIEW_MAX_ASPECT * short {
        return None;
    }
    let s = (tw as f64 / w as f64).min(th as f64 / h as f64);
    let (ow, oh) = scaled_size(w, h, s);
    Some((ow.min(tw as u32), oh.min(th as u32)))
}

/// Runs one downscaled global overview tile on the same `(tw, th)` graph shape
/// and maps boxes above [`OVERVIEW_MIN_SIDE`] (or ultra-wide lines above
/// [`OVERVIEW_LONG_SIDE`]) whose centres fall inside `(ow, oh)` back into
/// `input` pixels.
#[allow(clippy::too_many_arguments)]
fn run_overview(
    backend: &mut dyn Backend,
    meta: &ModelMeta,
    input: &RgbImage,
    tw: usize,
    th: usize,
    ow: u32,
    oh: u32,
    min_score: f32,
) -> Result<Vec<(usize, f32, Obb)>> {
    let ov = resize(input, ow, oh);
    let tile = Tile {
        x: 0,
        y: 0,
        w: tw,
        h: th,
        own_x: (0.0, ow as f32),
        own_y: (0.0, oh as f32),
    };
    let (kx, ky) = (input.width() as f32 / ow as f32, input.height() as f32 / oh as f32);
    let raw = run_tile(backend, meta, &ov, &tile, min_score)?;
    Ok(raw
        .into_iter()
        .filter(|(_, _, b)| {
            let (bw, bh) = b.size();
            let (short, long) = (bw.min(bh), bw.max(bh));
            short >= OVERVIEW_MIN_SIDE || (long >= OVERVIEW_LONG_SIDE && short >= OVERVIEW_LONG_MIN_SIDE)
        })
        .map(|(k, score, b)| (k, score, b.scale(kx, ky)))
        .collect())
}

/// Decodes one run's outputs (see [`RawOutput`]) into candidates in image
/// pixels, keeping those whose centre lies in the tile's own ranges.
/// Mirrors the training code's decoding.
fn decode_tile(
    meta: &ModelMeta,
    out: &RawOutput,
    t: &Tile,
    min_score: f32,
    raw: &mut Vec<(usize, f32, Obb)>,
) -> Result<()> {
    let c = meta.classes.len();
    let box_c = if meta.obb { 6 } else { 4 };
    if out.outputs.len() != 2 * meta.strides.len() {
        return Err(Error::Shape(format!(
            "{} outputs for {} strides",
            out.outputs.len(),
            meta.strides.len()
        )));
    }
    for (level, &stride) in meta.strides.iter().enumerate() {
        let (scores, boxes) = (
            view4(&out.outputs[2 * level], stride)?,
            view4(&out.outputs[2 * level + 1], stride)?,
        );
        let (_, sc, h, w) = scores.dim();
        if sc != c || boxes.dim() != (1, box_c, h, w) {
            return Err(Error::Shape(format!(
                "stride {stride}: scores {:?}, boxes {:?}, {c} classes (obb={})",
                scores.dim(),
                boxes.dim(),
                meta.obb,
            )));
        }
        let s = stride as f32;
        for y in 0..h {
            for x in 0..w {
                let (cx, cy) = ((x as f32 + 0.5) * s + t.x as f32, (y as f32 + 0.5) * s + t.y as f32);
                let mut obb = None;
                for k in 0..c {
                    let score = scores[[0, k, y, x]];
                    if score < min_score {
                        continue;
                    }
                    let b = *obb.get_or_insert_with(|| {
                        let d = |i: usize| softplus(boxes[[0, i, y, x]]) * s;
                        let (l, top, r, bot) = (d(0), d(1), d(2), d(3));
                        if meta.obb {
                            let (c2, s2) = (boxes[[0, 4, y, x]], boxes[[0, 5, y, x]]);
                            let angle = if c2.abs() < 1e-6 && s2.abs() < 1e-6 {
                                0.0
                            } else {
                                0.5 * s2.atan2(c2)
                            };
                            let (sin, cos) = angle.sin_cos();
                            let (dx, dy) = ((r - l) * 0.5, (bot - top) * 0.5);
                            let mx = cx + dx * cos - dy * sin;
                            let my = cy + dx * sin + dy * cos;
                            Obb::from_cxcywha(mx, my, l + r, top + bot, angle)
                        } else {
                            // TODO: remove 4-channel HBB decode path once format < 4 models are retired.
                            Obb::from_xyxy([cx - l, cy - top, cx + r, cy + bot])
                        }
                    });
                    let (mx, my) = b.center();
                    if mx >= t.own_x.0 && mx < t.own_x.1 && my >= t.own_y.0 && my < t.own_y.1 {
                        raw.push((k, score, b));
                    }
                }
            }
        }
    }
    Ok(())
}

fn view4(a: &ndarray::ArrayD<f32>, stride: u32) -> Result<ndarray::ArrayView4<'_, f32>> {
    a.view()
        .into_dimensionality()
        .map_err(|e| Error::Shape(format!("stride {stride}: {e}")))
}

/// Share of `a`'s area inside `b` from which `a` counts as covered for
/// non-body boxes (catches slightly taller/shifted tile fragments and
/// cross-class duplicates while keeping wider full-field boxes intact).
const COVERED: f32 = 0.78;
/// Stricter coverage threshold between two body/avatar regions so adjacent
/// people in a group photo are not merged away.
const BODY_COVERED: f32 = 0.90;

fn is_body_class(class: &str) -> bool {
    class == "person" || class == "avatar"
}

fn covered_by(a: &Detection, a_obb: &Obb, b: &Detection, b_obb: &Obb) -> bool {
    if a.class == FACE || b.class == FACE {
        return false;
    }
    let a_body = is_body_class(&a.class);
    let b_body = is_body_class(&b.class);
    // `person` uses a silhouette contour mask rather than full-box fill, so a
    // body/avatar box must never suppress distinct text/code boxes inside it.
    if b_body && !a_body {
        return false;
    }
    let thr = if a_body && b_body { BODY_COVERED } else { COVERED };
    a_obb.share_inside(b_obb) >= thr
}

/// Class-wise greedy rotated NMS. Output is sorted by descending score.
pub fn nms(mut dets: Vec<Detection>, iou_thr: f32) -> Vec<Detection> {
    dets.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut keep: Vec<Detection> = Vec::with_capacity(dets.len().min(512));
    for d in dets {
        let d_obb = d.obb();
        if keep
            .iter()
            .all(|k| k.class_id != d.class_id || k.obb().iou(&d_obb) <= iou_thr)
        {
            keep.push(d);
        }
    }
    keep
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use image::Rgb;
    use ndarray::{Array4, ArrayView4};

    use super::*;

    /// Scores from each cell's mean per channel plus the input's overall
    /// mean, so any change in a run's input moves all of its outputs.
    struct Fake(Arc<AtomicUsize>);

    impl Backend for Fake {
        fn name(&self) -> String {
            "fake".into()
        }

        fn run(&mut self, input: ArrayView4<'_, f32>) -> Result<RawOutput> {
            self.0.fetch_add(1, Ordering::Relaxed);
            let (_, _, h, w) = input.dim();
            let all = input.mean().unwrap_or(0.0);
            let mut outputs = Vec::new();
            let px = input.as_standard_layout();
            let px = px.as_slice().expect("contiguous");
            for stride in [8, 16] {
                let (oh, ow) = (h / stride, w / stride);
                let mut cell = vec![0f32; 3 * oh * ow];
                for (row, line) in px.chunks_exact(w).enumerate() {
                    let (c, y) = (row / h, row % h / stride);
                    for (x, v) in line.iter().enumerate() {
                        cell[(c * oh + y) * ow + x / stride] += v;
                    }
                }
                let at = |c: usize, y: usize, x: usize| cell[(c * oh + y) * ow + x] / (stride * stride) as f32;
                outputs.push(
                    Array4::from_shape_fn((1, 2, oh, ow), |(_, k, y, x)| {
                        (((at(k, y, x) * 13.7 + 0.01 * all).sin() - 0.9995) * 2000.0).clamp(0.0, 1.0)
                    })
                    .into_dyn(),
                );
                outputs.push(
                    Array4::from_shape_fn((1, 4, oh, ow), |(_, i, y, x)| at(2, y, x) + i as f32 * 0.1).into_dyn(),
                );
            }
            Ok(RawOutput { outputs })
        }
    }

    fn fake(input_size: Option<[u32; 2]>) -> (Detector, Arc<AtomicUsize>) {
        fake_at(input_size, Resolution::Native)
    }

    fn fake_at(input_size: Option<[u32; 2]>, resolution: Resolution) -> (Detector, Arc<AtomicUsize>) {
        let meta = ModelMeta {
            classes: vec!["a".into(), "b".into()],
            strides: vec![8, 16],
            input_size,
            shapes: match resolution {
                Resolution::Native => vec![],
                Resolution::Pt2 => crate::SHAPES.to_vec(),
            },
            resolution,
            obb: false,
            calibration: None,
        };
        let runs = Arc::new(AtomicUsize::new(0));
        (Detector::new(meta, Box::new(Fake(Arc::clone(&runs)))), runs)
    }

    fn key(d: &[Detection]) -> Vec<(usize, u32, [u32; 4], u32)> {
        d.iter()
            .map(|d| {
                (
                    d.class_id,
                    d.score.to_bits(),
                    d.bbox.map(f32::to_bits),
                    d.angle.to_bits(),
                )
            })
            .collect()
    }

    fn page(w: u32, h: u32) -> RgbImage {
        RgbImage::from_fn(w, h, |x, y| {
            let text = (y / 37) % 3 == 0 && (x / 9 + y / 5) % 4 != 0;
            if text {
                Rgb([10, 10, 20])
            } else {
                Rgb([(x % 211) as u8, (y % 199) as u8, ((x * y) % 253) as u8])
            }
        })
    }

    #[test]
    fn redetect_equals_a_full_run() {
        for (input_size, resolution, size) in [
            (Some([736, 768]), Resolution::Native, (1290, 2400)),
            (Some([736, 768]), Resolution::Native, (390, 700)),
            (None, Resolution::Native, (1290, 1600)),
            // Scaled to 786x1709, two 896x1280 tiles.
            (None, Resolution::Pt2, (1206, 2622)),
        ] {
            let (mut det, runs) = fake_at(input_size, resolution);
            let src = page(size.0, size.1);
            let opts = DetectOptions {
                tile_large: true,
                ..Default::default()
            };
            let prev = det.candidates_with_options(&src, &opts).unwrap();
            let before = key(&det.detections(&prev, &opts).unwrap());
            let full_runs = runs.swap(0, Ordering::Relaxed);
            // One box inside a tile, one across a tile boundary.
            for boxes in [
                vec![[40.0, 300.0, 300.0, 340.0]],
                vec![[40.0, 300.0, 300.0, 340.0], [10.0, 900.0, 380.0, 960.0]],
            ] {
                let mut out = src.clone();
                let boxes: Vec<Obb> = boxes.into_iter().map(Obb::from_xyxy).collect();
                crate::redact(&mut out, &boxes, 2.0, crate::RedactStyle::Noise { seed: 1 });
                let want = det.detect(&out, &opts).unwrap();
                runs.store(0, Ordering::Relaxed);
                let c = det.redetect(&prev, &src, &out).unwrap();
                let got = det.detections(&c, &opts).unwrap();
                assert_eq!(key(&got), key(&want), "{input_size:?} {size:?}");
                // Redaction changes what the detector sees.
                assert!(!want.is_empty() && key(&want) != before);
                let reran = runs.swap(0, Ordering::Relaxed);
                if size.1 > 2000 && boxes.len() == 1 {
                    assert!(reran < full_runs, "{reran} of {full_runs} runs");
                }
            }
            // Candidates from another image are not reused.
            let other = page(size.0, size.1 + 1);
            let mut out = src.clone();
            out.put_pixel(0, 0, Rgb([1, 2, 3]));
            let stale = det.candidates_with_options(&other, &opts).unwrap();
            let c = det.redetect(&stale, &src, &out).unwrap();
            let got = det.detections(&c, &opts).unwrap();
            assert_eq!(key(&got), key(&det.detect(&out, &opts).unwrap()));
            // Nor are another detector's: the fallback is one full run.
            let (mut twin, twin_runs) = fake_at(input_size, resolution);
            let theirs = twin.candidates_with_options(&src, &opts).unwrap();
            let full = twin_runs.swap(0, Ordering::Relaxed);
            runs.store(0, Ordering::Relaxed);
            let c = det.redetect(&theirs, &src, &out).unwrap();
            assert_eq!(runs.load(Ordering::Relaxed), full);
            let got = det.detections(&c, &opts).unwrap();
            assert_eq!(key(&got), key(&det.detect(&out, &opts).unwrap()));
        }
    }

    /// One `avatar` box on the stride-32 cell (1, 1): xyxy (16, 16, 80, 80) in
    /// input pixels, scored `score` (none on inputs under 64 px tall).
    struct Avatar(f32);

    impl Backend for Avatar {
        fn name(&self) -> String {
            "avatar".into()
        }

        fn run(&mut self, input: ArrayView4<'_, f32>) -> Result<RawOutput> {
            let (_, _, h, w) = input.dim();
            let (oh, ow) = (h / 32, w / 32);
            let mut scores = Array4::<f32>::zeros((1, 1, oh, ow));
            if oh > 1 {
                scores[[0, 0, 1, 1]] = self.0;
            }
            // softplus(x) * 32 = 32: x = ln(e - 1).
            let boxes = Array4::from_elem((1, 4, oh, ow), (std::f32::consts::E - 1.0).ln());
            Ok(RawOutput {
                outputs: vec![scores.into_dyn(), boxes.into_dyn()],
            })
        }
    }

    fn with_faces(avatar: f32) -> (Detector, crate::face::tests::Sizes) {
        let meta = ModelMeta {
            classes: vec!["avatar".into()],
            strides: vec![32],
            input_size: None,
            shapes: vec![],
            resolution: crate::Resolution::Native,
            obb: false,
            calibration: None,
        };
        let runs = Arc::default();
        let faces = FaceDetector::new(Box::new(crate::face::tests::Fake(Arc::clone(&runs))));
        (Detector::new(meta, Box::new(Avatar(avatar))).with_faces(faces), runs)
    }

    #[test]
    fn faces_are_detections_of_their_own_class() {
        // The fake's native face is (16, 0, 48, 32), inside no avatar; the
        // 640 pass finds it again at (18, 0, 54, 36) and NMS keeps one.
        let (mut det, _) = with_faces(0.0);
        assert_eq!(det.classes(), ["avatar", FACE]);
        let dets = det.detect(&RgbImage::new(720, 400), &DetectOptions::default()).unwrap();
        let faces: Vec<_> = dets.iter().filter(|d| d.class == FACE).collect();
        assert_eq!(faces.len(), 1);
        assert!(
            faces
                .iter()
                .all(|d| d.class_id == 1 && det.selection(d) == Selection::Selected)
        );
        assert!(det.backend_name().contains("faces fake"));
    }

    #[test]
    fn threshold_presets_scale_the_thresholds() {
        let (mut det, _) = with_faces(0.0);
        let img = RgbImage::new(720, 400);
        let dets = det.detect(&img, &DetectOptions::default()).unwrap();
        let mut face = dets.into_iter().find(|d| d.class == FACE).unwrap();
        let (select, _) = det.thresholds(FACE);
        face.score = select;
        assert_eq!(det.selection(&face), Selection::Selected);
        det.set_threshold(Threshold::High);
        assert_ne!(det.selection(&face), Selection::Selected);
        face.score = select * 0.8;
        det.set_threshold(Threshold::Medium);
        assert_ne!(det.selection(&face), Selection::Selected);
        det.set_threshold(Threshold::Low);
        assert_eq!(det.selection(&face), Selection::Selected);
    }

    #[test]
    fn an_off_class_is_suggested_and_skipped_by_the_export_check() {
        let (mut det, _) = with_faces(0.0);
        let img = RgbImage::new(720, 400);
        let style = crate::RedactStyle::Solid(image::Rgb([0, 0, 0]));
        let faces_left = |det: &mut Detector| {
            let check = crate::export_check(det, &img, &img, None, &[], 0.0, style).unwrap();
            check.surviving.iter().filter(|d| d.class == FACE).count()
        };
        assert_eq!(faces_left(&mut det), 1);
        det.set_off([FACE.to_string()]);
        let dets = det.detect(&img, &DetectOptions::default()).unwrap();
        let face = dets.iter().find(|d| d.class == FACE).unwrap();
        assert_eq!(det.selection(face), Selection::Suggested);
        assert_eq!(faces_left(&mut det), 0);
    }

    #[test]
    fn a_face_inside_a_selected_avatar_keeps_its_box() {
        // The fake's face (16, 0, 48, 32) lies within the avatar
        // (16, 16, 80, 80) grown over it: unselecting the avatar must leave
        // the face to redact.
        struct Big;
        impl Backend for Big {
            fn name(&self) -> String {
                "big".into()
            }
            fn run(&mut self, input: ArrayView4<'_, f32>) -> Result<RawOutput> {
                let (_, _, h, w) = input.dim();
                let mut scores = Array4::<f32>::zeros((1, 1, h / 32, w / 32));
                scores[[0, 0, 0, 0]] = 0.9;
                // Centre (16, 16), 96 px each way: (0, 0, 112, 112) clamped.
                let boxes = Array4::from_elem((1, 4, h / 32, w / 32), 3f32.exp_m1().ln());
                Ok(RawOutput {
                    outputs: vec![scores.into_dyn(), boxes.into_dyn()],
                })
            }
        }
        let meta = ModelMeta {
            classes: vec!["avatar".into()],
            strides: vec![32],
            input_size: None,
            shapes: vec![],
            resolution: crate::Resolution::Native,
            obb: false,
            calibration: None,
        };
        let faces = FaceDetector::new(Box::new(crate::face::tests::Fake(Arc::default())));
        let mut det = Detector::new(meta, Box::new(Big)).with_faces(faces);
        let dets = det.detect(&RgbImage::new(720, 400), &DetectOptions::default()).unwrap();
        let mut classes: Vec<&str> = dets.iter().map(|d| d.class.as_str()).collect();
        classes.sort();
        assert_eq!(classes, ["avatar", FACE]);
    }

    #[test]
    fn face_boxes_stay_inside_the_image() {
        // The fake's 640-pass face on a 40 px tall image runs past its bottom.
        let (mut det, _) = with_faces(0.0);
        let img = RgbImage::new(720, 20);
        for d in det.detect(&img, &DetectOptions::default()).unwrap() {
            assert!(
                d.bbox[0] >= 0.0 && d.bbox[1] >= 0.0 && d.bbox[2] <= 720.0 && d.bbox[3] <= 20.0,
                "{:?}",
                d.bbox
            );
        }
    }

    #[test]
    fn redetect_reuses_faces_only_on_an_unchanged_image() {
        let (mut det, runs) = with_faces(0.9);
        let opts = DetectOptions::default();
        let src = page(720, 400);
        let prev = det.candidates(&src, opts.min_score).unwrap();
        let first = runs.lock().unwrap().len();
        let same = det.redetect(&prev, &src, &src.clone()).unwrap();
        assert_eq!(runs.lock().unwrap().len(), first, "unchanged: no face run");
        assert_eq!(
            key(&det.detections(&same, &opts).unwrap()),
            key(&det.detections(&prev, &opts).unwrap())
        );
        let mut out = src.clone();
        out.put_pixel(5, 5, Rgb([1, 2, 3]));
        det.redetect(&prev, &src, &out).unwrap();
        assert_eq!(runs.lock().unwrap().len(), 2 * first, "changed: faces rerun");
    }

    #[test]
    fn detections_reject_candidates_they_cannot_finish() {
        let (mut a, _) = fake(None);
        let (b, _) = fake(None);
        let c = a.candidates(&page(390, 300), 0.2).unwrap();
        let opts = DetectOptions::default();
        assert!(
            b.detections(
                &c,
                &DetectOptions {
                    min_score: 0.2,
                    ..opts.clone()
                }
            )
            .is_err()
        );
        assert!(a.detections(&c, &opts).is_err(), "min_score 0.05 below 0.2");
        assert!(a.detections(&c, &DetectOptions { min_score: 0.3, ..opts }).is_ok());
    }

    #[test]
    fn scaled_detections_are_in_original_pixels() {
        let meta = ModelMeta {
            classes: vec!["avatar".into()],
            strides: vec![32],
            input_size: None,
            shapes: crate::SHAPES.to_vec(),
            resolution: Resolution::Pt2,
            obb: false,
            calibration: None,
        };
        let mut det = Detector::new(meta, Box::new(Avatar(0.9)));
        let tiled = DetectOptions {
            tile_large: true,
            ..Default::default()
        };
        // A phone screenshot runs at 786x1709 when tiling is enabled: (16, 16, 80, 80) there.
        let d = det.detect(&page(1206, 2622), &tiled).unwrap();
        let near = |d: &[Detection], want: [f32; 4]| {
            assert_eq!(d.len(), 1);
            assert!(
                d[0].bbox.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-3),
                "{:?}",
                d[0].bbox
            );
        };
        let (kx, ky) = (1206.0 / 786.0, 2622.0 / 1709.0);
        near(&d, [16.0 * kx, 16.0 * ky, 80.0 * kx, 80.0 * ky]);
        // A desktop screenshot is not scaled when tiling is enabled.
        near(
            &det.detect(&page(1920, 1080), &tiled).unwrap(),
            [16.0, 16.0, 80.0, 80.0],
        );
        // Default (`tile_large == false`) fits a large image into 1 uncropped pass.
        let default_cands = det.candidates(&page(1920, 1080), 0.2).unwrap();
        assert_eq!(default_cands.runs.len(), 1);
        assert!(default_cands.overview.is_none());
        assert!(!default_cands.tile_large());
        assert_eq!(default_cands.input, (1280, 720));
        let plan = det.plan_for(5120, 1440, true);
        assert_eq!(plan.len(), 12);
        assert!(plan.iter().all(|t| (t.w, t.h) == (1280, 896)));
    }

    #[test]
    fn covered_boxes_give_way_to_the_box_that_outranks_them() {
        let (mut det, _) = fake(None);
        let line = d(0, 0.5, [0.0, 0.0, 100.0, 20.0]);
        let part = d(0, 0.4, [50.0, 1.0, 99.0, 19.0]);
        let other_class = d(1, 0.35, [1.0, 0.0, 100.0, 20.0]);
        let apart = d(1, 0.9, [0.0, 50.0, 100.0, 70.0]);
        let classes = det.meta.classes.clone();
        let named = |v: Vec<Detection>| {
            v.into_iter()
                .map(|mut x| {
                    x.class = classes[x.class_id].clone();
                    x
                })
                .collect::<Vec<_>>()
        };
        let got = det.drop_covered(named(vec![apart.clone(), line.clone(), part, other_class]));
        assert_eq!(
            got.iter().map(|x| x.bbox).collect::<Vec<_>>(),
            vec![apart.bbox, line.bbox]
        );
        // A class switched off never outranks one that is on.
        det.set_off(["a".to_string()]);
        let got = det.drop_covered(named(vec![line.clone(), d(1, 0.35, [1.0, 0.0, 100.0, 20.0])]));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].class, "b");
    }

    #[test]
    fn drop_covered_suppresses_taller_fragments_preserves_wider_boxes_and_tiers_hidden() {
        let meta = ModelMeta {
            classes: vec!["id_number".into(), "organization".into(), "person".into()],
            strides: vec![8, 16],
            input_size: None,
            shapes: vec![],
            resolution: Resolution::Native,
            obb: false,
            calibration: None,
        };
        let mut det = Detector::new(meta, Box::new(Fake(Arc::default())));
        let mk = |cid: usize, cls: &str, score: f32, bbox: [f32; 4]| Detection {
            class: cls.into(),
            class_id: cid,
            score,
            bbox,
            angle: 0.0,
        };
        // Full MRZ line (h=80) with a slightly taller overlapping cross-class fragment (h=94 -> share_inside ~0.85)
        // and a cross-class duplicate: both weaker fragments must be dropped.
        let mrz = mk(0, "id_number", 0.75, [100.0, 100.0, 900.0, 180.0]);
        let taller_frag = mk(1, "organization", 0.42, [250.0, 94.0, 650.0, 188.0]);
        let dup_same = mk(1, "organization", 0.40, [105.0, 96.0, 880.0, 184.0]);
        // High-score short box inside a lower-score wider full box must NOT drop the full box!
        let short_hi = mk(1, "organization", 0.90, [0.0, 0.0, 100.0, 20.0]);
        let full_lo = mk(0, "id_number", 0.55, [0.0, 0.0, 195.0, 20.0]);
        // Text box inside a large `person` portrait must NOT be swallowed by `person`, even at high IoU.
        let person = mk(2, "person", 0.85, [0.0, 300.0, 400.0, 800.0]);
        let badge = mk(0, "id_number", 0.60, [50.0, 350.0, 350.0, 750.0]);
        let got = det.drop_covered(vec![
            short_hi.clone(),
            person.clone(),
            mrz.clone(),
            badge.clone(),
            full_lo.clone(),
            taller_frag,
            dup_same,
        ]);
        let bboxes: Vec<[f32; 4]> = got.iter().map(|x| x.bbox).collect();
        assert_eq!(
            bboxes,
            vec![short_hi.bbox, person.bbox, mrz.bbox, badge.bbox, full_lo.bbox]
        );

        // A low-score Hidden box of an enabled class must NEVER suppress a Suggested box of an off class.
        det.set_off(["organization".into()]);
        let suggested = mk(1, "organization", 0.95, [10.0, 10.0, 200.0, 50.0]);
        let hidden_noise = mk(0, "id_number", 0.06, [10.0, 10.0, 200.0, 50.0]);
        let got2 = det.drop_covered(vec![suggested.clone(), hidden_noise]);
        assert_eq!(got2.len(), 1);
        assert_eq!(got2[0].class, "organization");
    }

    #[test]
    fn obb_clip_to_rect_trims_overhanging_edges_and_keeps_angle() {
        let obb = Obb::from_cxcywha(20.0, 50.0, 100.0, 20.0, 0.0);
        let c = obb.clip_to_rect(200.0, 100.0).unwrap();
        assert_eq!(c.bbox, [0.0, 40.0, 70.0, 60.0]);
        let rot = Obb::from_cxcywha(10.0, 50.0, 60.0, 20.0, 0.3);
        let rc = rot.clip_to_rect(200.0, 100.0).unwrap();
        assert!((rc.angle - 0.3).abs() < 1e-6);
        let (cx, cy) = rc.center();
        assert!(cx > 0.0 && cx < 200.0 && cy > 0.0 && cy < 100.0);
        assert!(rc.size().0 < 45.0, "expected trimmed width, got {:?}", rc.size());
        assert!(
            Obb::from_cxcywha(-50.0, 50.0, 20.0, 20.0, 0.3)
                .clip_to_rect(200.0, 100.0)
                .is_none()
        );
    }

    #[test]
    fn tiles_own_every_pixel_once() {
        let (det, _) = fake(Some([736, 768]));
        for (w, h) in [(1206, 2622), (2880, 1800), (500, 300), (736, 768)] {
            let plan = det.plan_for(w, h, true);
            for (x, y) in [(0, 0), (w - 1, h - 1), (w / 2, h / 3), (w / 3 + 1, h - 2)] {
                let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
                let owners = plan
                    .iter()
                    .filter(|t| x >= t.own_x.0 && x < t.own_x.1 && y >= t.own_y.0 && y < t.own_y.1)
                    .collect::<Vec<_>>();
                assert_eq!(owners.len(), 1, "{w}x{h} ({x}, {y})");
                let t = owners[0];
                assert!(x >= t.x as f32 && x < (t.x + t.w) as f32 && y >= t.y as f32 && y < (t.y + t.h) as f32);
            }
        }
        // A dynamic graph runs once over a small image padded to 32, and in
        // DYNAMIC_TILE tiles over a large one.
        let (det, _) = fake(None);
        assert_eq!(
            det.plan_for(1000, 700, true)
                .iter()
                .map(|t| (t.w, t.h))
                .collect::<Vec<_>>(),
            vec![(1024, 704)]
        );
        let plan = det.plan_for(1206, 2622, true);
        assert_eq!(plan.len(), 3);
        assert!(plan.iter().all(|t| (t.w, t.h) == (1216, DYNAMIC_TILE)));
    }

    fn d(class_id: usize, score: f32, bbox: [f32; 4]) -> Detection {
        Detection {
            class: String::new(),
            class_id,
            score,
            bbox,
            angle: 0.0,
        }
    }

    #[test]
    fn decodes_6ch_obb_and_runs_rotated_nms() {
        struct Tilted(f32);
        impl Backend for Tilted {
            fn name(&self) -> String {
                "tilted".into()
            }
            fn run(&mut self, input: ArrayView4<'_, f32>) -> Result<RawOutput> {
                let (_, _, h, w) = input.dim();
                let (oh, ow) = (h / 32, w / 32);
                let mut scores = Array4::<f32>::zeros((1, 1, oh, ow));
                let mut boxes = Array4::<f32>::zeros((1, 6, oh, ow));
                let theta = self.0;
                // Cell (2, 2) centre = (80, 80); softplus(x) * 32 = 32 -> l=t=r=b=32, w=64, h=64
                let sp1 = (std::f32::consts::E - 1.0).ln();
                scores[[0, 0, 2, 2]] = 0.9;
                for i in 0..4 {
                    boxes[[0, i, 2, 2]] = sp1;
                }
                boxes[[0, 4, 2, 2]] = (2.0 * theta).cos();
                boxes[[0, 5, 2, 2]] = (2.0 * theta).sin();
                Ok(RawOutput {
                    outputs: vec![scores.into_dyn(), boxes.into_dyn()],
                })
            }
        }
        let meta = ModelMeta {
            classes: vec!["plate".into()],
            strides: vec![32],
            input_size: None,
            shapes: vec![],
            resolution: Resolution::Native,
            obb: true,
            calibration: None,
        };
        let mut det = Detector::new(meta, Box::new(Tilted(0.35)));
        let dets = det.detect(&RgbImage::new(160, 160), &DetectOptions::default()).unwrap();
        assert_eq!(dets.len(), 1);
        assert!((dets[0].angle - 0.35).abs() < 1e-4, "{:?}", dets[0]);
        assert!((dets[0].obb().center().0 - 80.0).abs() < 1e-3);
        // Crossed rotated bars survive rotated NMS.
        let a = Detection {
            class: "plate".into(),
            class_id: 0,
            score: 0.9,
            bbox: [60.0, 90.0, 140.0, 110.0],
            angle: 0.5,
        };
        let b = Detection {
            class: "plate".into(),
            class_id: 0,
            score: 0.8,
            bbox: [60.0, 90.0, 140.0, 110.0],
            angle: -0.5,
        };
        assert_eq!(nms(vec![a, b], 0.5).len(), 2);
    }

    #[test]
    fn tiles_cover_the_input_and_own_disjoint_ranges() {
        assert_eq!(
            tile_plan(1000, 1280, TILE_OVERLAP_X),
            vec![(0, f32::NEG_INFINITY, f32::INFINITY)]
        );
        let plan = tile_plan(3000, 1280, TILE_OVERLAP_X);
        let tops: Vec<usize> = plan.iter().map(|p| p.0).collect();
        assert_eq!(tops, vec![0, 896, 1720]);
        // Last tile ends at the bottom; ranges chain without gaps.
        assert_eq!(tops[2] + 1280, 3000);
        for w in plan.windows(2) {
            assert_eq!(w[0].2, w[1].1);
            // Each cut leaves at least half the overlap on both sides.
            let (prev_end, next_top) = ((w[0].0 + 1280) as f32, w[1].0 as f32);
            assert!(
                w[0].2 - next_top >= TILE_OVERLAP_X as f32 / 2.0 && prev_end - w[0].2 >= TILE_OVERLAP_X as f32 / 2.0
            );
        }
        // Vertical overlap is smaller, so tall axes need fewer tiles.
        let vplan = tile_plan(5214, 1280, TILE_OVERLAP_Y);
        assert_eq!(vplan.len(), 5);
        for w in vplan.windows(2) {
            assert_eq!(w[0].2, w[1].1);
            let (prev_end, next_top) = ((w[0].0 + 1280) as f32, w[1].0 as f32);
            assert!(
                w[0].2 - next_top >= TILE_OVERLAP_Y as f32 / 2.0 && prev_end - w[0].2 >= TILE_OVERLAP_Y as f32 / 2.0
            );
        }
    }

    #[test]
    fn nms_suppresses_same_class_only() {
        let out = nms(
            vec![
                d(0, 0.5, [0., 0., 10., 10.]),
                d(0, 0.9, [1., 1., 10., 10.]),
                d(1, 0.8, [0., 0., 10., 10.]),
            ],
            0.5,
        );
        let got: Vec<_> = out.iter().map(|x| (x.class_id, x.score)).collect();
        assert_eq!(got, vec![(0, 0.9), (1, 0.8)]);
    }

    #[test]
    fn detect_next_chains_across_frames_and_skips_unchanged_tiles() {
        let (mut det, calls) = fake(Some([736, 768]));
        let opts = DetectOptions {
            tile_large: true,
            ..Default::default()
        };
        let f1 = RgbImage::from_pixel(736, 1500, Rgb([10, 10, 10]));
        let (_, c1) = det.detect_next(None, &f1, &opts).unwrap();
        let first_calls = calls.load(Ordering::Relaxed);
        assert!(first_calls >= 2);

        // Identical frame 2 reuses every tile (0 backend calls).
        let f2 = f1.clone();
        let (_, c2) = det.detect_next(Some((&f1, &c1)), &f2, &opts).unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), first_calls);

        // Frame 3 edits only the bottom tile; chained from c2, only that tile reruns.
        let mut f3 = f2.clone();
        f3.put_pixel(100, 1450, Rgb([250, 250, 250]));
        let (_, _c3) = det.detect_next(Some((&f2, &c2)), &f3, &opts).unwrap();
        let after_f3 = calls.load(Ordering::Relaxed);
        assert!(after_f3 > first_calls && after_f3 < first_calls * 2);
    }

    #[test]
    fn camera_photo_candidates_and_redetect_preserve_photo_scale() {
        let (mut det, _calls) = fake_at(None, Resolution::Pt2);
        let img = RgbImage::new(2268, 4032);
        let cands = det.candidates_for(&img, 0.2, true).unwrap();
        assert!(cands.camera_photo());
        assert_eq!(cands.input, (720, 1280));
        assert_eq!(cands.runs.len(), 1);
        let mut edited = img.clone();
        edited.put_pixel(100, 100, Rgb([255, 0, 0]));
        let redet = det.redetect(&cands, &img, &edited).unwrap();
        assert!(redet.camera_photo());
        assert_eq!(redet.input, (720, 1280));
        assert_eq!(redet.runs.len(), 1);

        // Fallback path (`!same`, e.g. different `src` pixels) must still keep `camera_photo`.
        let fallback = det.redetect(&cands, &edited, &edited).unwrap();
        assert!(fallback.camera_photo());
        assert_eq!(fallback.input, (720, 1280));
        assert_eq!(fallback.runs.len(), 1);

        // `detect_next` respects `opts.camera_photo` on first frame and when toggled.
        let photo_opts = DetectOptions {
            min_score: 0.2,
            camera_photo: true,
            ..Default::default()
        };
        let (_, next_photo) = det.detect_next(None, &img, &photo_opts).unwrap();
        assert!(next_photo.camera_photo());
        assert_eq!(next_photo.input, (720, 1280));
        let screenshot_opts = DetectOptions {
            min_score: 0.2,
            camera_photo: false,
            tile_large: true,
            ..Default::default()
        };
        let (_, next_screen) = det
            .detect_next(Some((&img, &next_photo)), &edited, &screenshot_opts)
            .unwrap();
        assert!(!next_screen.camera_photo());
        assert!(next_screen.tile_large());
        assert_eq!(next_screen.input, (2268, 4032));
        assert!(next_screen.overview.is_some());

        // Toggling `tile_large` back to false invalidates tiled candidates and runs 1 uncropped pass.
        let single_opts = DetectOptions {
            min_score: 0.2,
            camera_photo: false,
            tile_large: false,
            ..Default::default()
        };
        let (_, next_single) = det
            .detect_next(Some((&edited, &next_screen)), &edited, &single_opts)
            .unwrap();
        assert!(!next_single.tile_large());
        assert_eq!(next_single.runs.len(), 1);
        assert!(next_single.overview.is_none());
    }

    #[test]
    fn large_image_advice_only_prompts_on_genuinely_oversized_images() {
        let gpu_meta = ModelMeta {
            classes: vec!["avatar".into()],
            strides: vec![32],
            input_size: None,
            shapes: vec![[896, 1792], [896, 1280], [1280, 896], [1280, 1280]],
            resolution: Resolution::Pt2,
            obb: false,
            calibration: None,
        };
        let det = Detector::new(gpu_meta, Box::new(Avatar(0.9)));
        // Standard iPhone 16 Pro screenshot fits inside 896x1792 with zero shrink -> no prompt.
        assert_eq!(det.large_image_advice(1206, 2622, false), None);
        // Normal 12MP camera photo scales cleanly to 1280x960 -> no prompt.
        assert_eq!(det.large_image_advice(4032, 3024, true), None);
        // Ultra-long scrolling screenshot -> prompt with multi-tile count & fitted size.
        let long_adv = det
            .large_image_advice(1206, 6000, false)
            .expect("long screenshot advice");
        assert!(long_adv.tile_count >= 3);
        assert_eq!(long_adv.fitted_height, 1792);
        // 4K desktop screenshot -> prompt.
        let desk_adv = det.large_image_advice(3840, 2160, false).expect("4K desktop advice");
        assert!(desk_adv.tile_count >= 6);
        assert_eq!((desk_adv.fitted_width, desk_adv.fitted_height), (1280, 720));
    }

    #[test]
    fn overview_pass_runs_on_2d_pt2_grids_filters_tiny_boxes_and_matches_redetect() {
        assert_eq!(
            overview_size(Resolution::Pt2, 3111, 2227, 1280, 1280),
            Some((1280, 916))
        );
        assert_eq!(
            overview_size(Resolution::Pt2, 2268, 4032, 1280, 1280),
            Some((720, 1280))
        );
        assert_eq!(overview_size(Resolution::Pt2, 786, 1709, 896, 1280), None);
        assert_eq!(overview_size(Resolution::Pt2, 1280, 864, 1280, 896), None);
        assert_eq!(overview_size(Resolution::Pt2, 1440, 5000, 1280, 1280), None);
        assert_eq!(overview_size(Resolution::Native, 3111, 2227, 1280, 1280), None);
        assert_eq!(overview_size(Resolution::Pt2, 3111, 2227, 0, 1280), None);

        // 2000x1600 Pt2 input tiles into 2x2 (1280x896) fine tiles + 1 overview run = 5 runs when tile_large=true.
        let (mut det, runs) = fake_at(None, Resolution::Pt2);
        let opts = DetectOptions {
            tile_large: true,
            ..Default::default()
        };
        let src = page(2000, 1600);
        let prev = det.candidates_with_options(&src, &opts).unwrap();
        assert_eq!(prev.runs.len(), 4);
        assert!(prev.overview.is_some());
        let full_runs = runs.swap(0, Ordering::Relaxed);
        assert_eq!(full_runs, 5);

        // Unchanged image reuses all 4 tiles and the overview (0 backend calls).
        let same = det.redetect(&prev, &src, &src.clone()).unwrap();
        assert_eq!(runs.load(Ordering::Relaxed), 0);
        assert_eq!(
            key(&det.detections(&same, &opts).unwrap()),
            key(&det.detections(&prev, &opts).unwrap())
        );

        // Localized edit in top-left corner reruns only tile 0 + overview (2 of 5 runs)
        // and matches a full run bit-for-bit.
        let mut edited = src.clone();
        edited.put_pixel(10, 10, Rgb([250, 10, 10]));
        let want = det.detect(&edited, &opts).unwrap();
        runs.store(0, Ordering::Relaxed);
        let c = det.redetect(&prev, &src, &edited).unwrap();
        let reran = runs.load(Ordering::Relaxed);
        assert_eq!(reran, 2, "expected 1 dirty tile + 1 overview run, got {reran}");
        assert_eq!(key(&det.detections(&c, &opts).unwrap()), key(&want));

        // `!same` fallback on 2D Pt2 also runs full tiles + overview cleanly.
        runs.store(0, Ordering::Relaxed);
        let fallback = det.redetect(&prev, &edited, &edited).unwrap();
        assert_eq!(runs.load(Ordering::Relaxed), full_runs);
        assert_eq!(key(&det.detections(&fallback, &opts).unwrap()), key(&want));

        // Overview with `faces.is_some()` runs face detection in parallel and matches full run.
        let (det_with_faces_base, face_backend_runs) = fake_at(None, Resolution::Pt2);
        let mut det_with_faces =
            det_with_faces_base.with_faces(FaceDetector::new(Box::new(crate::face::tests::Fake(Arc::default()))));
        let f_prev = det_with_faces.candidates_with_options(&src, &opts).unwrap();
        let f_want = det_with_faces.detect(&edited, &opts).unwrap();
        face_backend_runs.store(0, Ordering::Relaxed);
        let f_redet = det_with_faces.redetect(&f_prev, &src, &edited).unwrap();
        assert_eq!(face_backend_runs.load(Ordering::Relaxed), 2);
        assert_eq!(key(&det_with_faces.detections(&f_redet, &opts).unwrap()), key(&f_want));

        // Overview filters out tiny boxes (< OVERVIEW_MIN_SIDE) and boxes whose
        // centres fall inside the zero-padded dead zone (mx >= ow), while keeping
        // big boxes and ultra-wide thin lines (>= OVERVIEW_LONG_SIDE).
        struct OverviewFilterBackend;
        impl Backend for OverviewFilterBackend {
            fn name(&self) -> String {
                "overview_filter".into()
            }
            fn run(&mut self, input: ArrayView4<'_, f32>) -> Result<RawOutput> {
                let (_, _, h, w) = input.dim();
                let (oh, ow) = (h / 32, w / 32);
                let mut scores = Array4::<f32>::zeros((1, 4, oh, ow));
                let mut boxes = Array4::<f32>::zeros((1, 6, oh, ow));
                // Detect overview run by right-side padding zeros (2000x1600 -> 1120x896 inside 1280x896).
                if input[[0, 0, h - 1, w - 1]] == 0.0 && input[[0, 1, h - 1, w - 1]] == 0.0 {
                    // Class 0: tiny 10x10 box at cell (2, 2) -> dropped (< 20).
                    let tiny = (5.0f32 / 32.0).exp_m1().ln();
                    scores[[0, 0, 2, 2]] = 0.95;
                    for i in 0..4 {
                        boxes[[0, i, 2, 2]] = tiny;
                    }
                    // Class 1: big rotated 64x64 box at cell (10, 10) -> kept.
                    let big = 1.0f32.exp_m1().ln();
                    scores[[0, 1, 10, 10]] = 0.95;
                    for i in 0..4 {
                        boxes[[0, i, 10, 10]] = big;
                    }
                    let theta = 0.30f32;
                    boxes[[0, 4, 10, 10]] = (2.0 * theta).cos();
                    boxes[[0, 5, 10, 10]] = (2.0 * theta).sin();
                    // Class 2: padded dead-zone box at cell (10, 38) -> cx = 1232 >= ow (1120) -> dropped.
                    scores[[0, 2, 10, 38]] = 0.95;
                    for i in 0..4 {
                        boxes[[0, i, 10, 38]] = big;
                    }
                    // Class 3: ultra-wide thin MRZ line 448x16 at cell (20, 15) -> kept via OVERVIEW_LONG_SIDE.
                    let half_w = (224.0f32 / 32.0).exp_m1().ln();
                    let half_h = (8.0f32 / 32.0).exp_m1().ln();
                    scores[[0, 3, 20, 15]] = 0.95;
                    boxes[[0, 0, 20, 15]] = half_w;
                    boxes[[0, 2, 20, 15]] = half_w;
                    boxes[[0, 1, 20, 15]] = half_h;
                    boxes[[0, 3, 20, 15]] = half_h;
                }
                Ok(RawOutput {
                    outputs: vec![scores.into_dyn(), boxes.into_dyn()],
                })
            }
        }
        let meta = ModelMeta {
            classes: vec!["tiny".into(), "big".into(), "pad".into(), "mrz".into()],
            strides: vec![32],
            input_size: None,
            shapes: crate::SHAPES.to_vec(),
            resolution: Resolution::Pt2,
            obb: true,
            calibration: None,
        };
        let mut filter_det = Detector::new(meta, Box::new(OverviewFilterBackend));
        let non_zero = RgbImage::from_pixel(2000, 1600, Rgb([200, 200, 200]));
        let dets = filter_det.detect(&non_zero, &opts).unwrap();
        let mut classes: Vec<&str> = dets.iter().map(|d| d.class.as_str()).collect();
        classes.sort();
        assert_eq!(classes, ["big", "mrz"]);
        let big = dets.iter().find(|d| d.class == "big").unwrap();
        // Mapped from overview (1120x896) back to (2000x1600): centre (336, 336) * (2000/1120, 1600/896) = (600, 600).
        let (cx, cy) = big.obb().center();
        assert!((cx - 600.0).abs() < 1e-1 && (cy - 600.0).abs() < 1e-1, "{cx},{cy}");
        assert!((big.angle - 0.30).abs() < 1e-3, "angle={}", big.angle);
    }

    #[test]
    fn concurrent_person_decoupling_and_stage2_refiner_integration() {
        use crate::person::tests::FakePerson;
        use crate::{PersonOutputFormat, REFINER_K};
        use ndarray::Array2;

        // Main detector emits one gray-zone `address` (0.40) and one weak `person` (0.35).
        struct MainStub;
        impl Backend for MainStub {
            fn name(&self) -> String {
                "main-stub".into()
            }
            fn run(&mut self, input: ArrayView4<'_, f32>) -> Result<RawOutput> {
                let (_, _, h, w) = input.dim();
                let (oh, ow) = (h / 32, w / 32);
                let mut scores = Array4::<f32>::zeros((1, 2, oh, ow));
                let mut boxes = Array4::<f32>::zeros((1, 4, oh, ow));
                let d = 1.0f32.exp_m1().ln();
                scores[[0, 0, 2, 2]] = 0.40; // address (gray zone)
                scores[[0, 1, 4, 4]] = 0.35; // main-model person (should be replaced)
                for (r, c) in [(2, 2), (4, 4)] {
                    for i in 0..4 {
                        boxes[[0, i, r, c]] = d;
                    }
                }
                Ok(RawOutput {
                    outputs: vec![scores.into_dyn(), boxes.into_dyn()],
                })
            }
        }

        // Stage-2 refiner suppresses the gray-zone `address` candidate as background.
        struct SuppressRefiner;
        impl Backend for SuppressRefiner {
            fn name(&self) -> String {
                "suppress-refiner".into()
            }
            fn run(&mut self, _input: ArrayView4<'_, f32>) -> Result<RawOutput> {
                let mut p = Array2::<f32>::zeros((REFINER_K, 3));
                p[[0, 0]] = 0.04;
                p[[0, 2]] = 0.94; // background
                Ok(RawOutput {
                    outputs: vec![p.into_dyn()],
                })
            }
        }

        let meta = ModelMeta {
            classes: vec!["address".into(), "person".into()],
            strides: vec![32],
            input_size: None,
            shapes: vec![],
            resolution: Resolution::Native,
            obb: false,
            calibration: None,
        };
        let person_calls = Arc::default();
        let mut det = Detector::new(meta, Box::new(MainStub))
            .with_faces(FaceDetector::new(Box::new(crate::face::tests::Fake(Arc::default()))))
            .with_persons(PersonDetector::new(Box::new(FakePerson {
                format: PersonOutputFormat::TransposedBoxes,
                calls: Arc::clone(&person_calls),
            })))
            .with_refiner(RoiRefiner::new(Box::new(SuppressRefiner), 2));

        assert!(det.backend_name().contains("faces fake"));
        assert!(det.backend_name().contains("persons fake-person"));
        assert!(det.backend_name().contains("refiner suppress-refiner"));
        assert_eq!(det.classes(), vec!["address", "person", "face"]);

        let img = RgbImage::new(640, 640);
        let opts = DetectOptions {
            min_score: 0.10,
            ..Default::default()
        };
        let out = det.detect(&img, &opts).unwrap();
        assert_eq!(person_calls.lock().unwrap().len(), 1);
        // Gray-zone address suppressed below min_score (1.0 - 0.94 = 0.06 < 0.10).
        assert!(
            out.iter().all(|d| d.class != "address"),
            "address should be suppressed: {out:?}"
        );
        // Dedicated person detector owns `person` (score 0.88, replacing main 0.35), keeping class_id = 1.
        let persons: Vec<_> = out.iter().filter(|d| d.class == "person").collect();
        assert_eq!(persons.len(), 1);
        assert_eq!(persons[0].class_id, 1);
        assert!((persons[0].score - 0.88).abs() < 1e-6);
        // Face detector ran concurrently alongside both.
        assert!(out.iter().any(|d| d.class == "face"));
    }

    #[test]
    fn warmup_runs_once_for_lazy_gpu_backends_and_picks_expected_bucket() {
        struct WarmupStub {
            recommend: bool,
            seen: Arc<std::sync::Mutex<Vec<(usize, usize)>>>,
        }
        impl Backend for WarmupStub {
            fn name(&self) -> String {
                "warmup-stub".into()
            }
            fn needs_warmup(&self) -> bool {
                self.recommend
            }
            fn run(&mut self, input: ArrayView4<'_, f32>) -> Result<RawOutput> {
                let (_, _, h, w) = input.dim();
                self.seen.lock().unwrap().push((w, h));
                let s = Array4::<f32>::zeros((1, 1, h / 32, w / 32));
                let b = Array4::<f32>::zeros((1, 4, h / 32, w / 32));
                Ok(RawOutput {
                    outputs: vec![s.into_dyn(), b.into_dyn()],
                })
            }
        }

        let meta = ModelMeta {
            classes: vec!["email".into()],
            strides: vec![32],
            input_size: None,
            shapes: vec![[896, 1792], [1280, 896], [1280, 1280], [1792, 896]],
            resolution: Resolution::Pt2,
            obb: false,
            calibration: None,
        };

        // Backends that do not request warmup are untouched.
        let seen_no = Arc::default();
        let mut det_no = Detector::new(
            meta.clone(),
            Box::new(WarmupStub {
                recommend: false,
                seen: Arc::clone(&seen_no),
            }),
        );
        assert!(!det_no.warmup().unwrap());
        assert!(seen_no.lock().unwrap().is_empty());

        // Lazy GPU backends warm up once and are idempotent afterwards.
        let seen_yes = Arc::default();
        let mut det_yes = Detector::new(
            meta.clone(),
            Box::new(WarmupStub {
                recommend: true,
                seen: Arc::clone(&seen_yes),
            }),
        );
        assert_eq!(det_yes.warmup_shape(true), Some([896, 1792]));
        assert_eq!(det_yes.warmup_shape(false), Some([1792, 896]));
        assert!(det_yes.warmup().unwrap());
        assert!(!det_yes.warmup().unwrap());
        assert_eq!(seen_yes.lock().unwrap().len(), 1);

        // Once a real detection runs, subsequent warmup is skipped.
        let seen_det = Arc::default();
        let mut det_after = Detector::new(
            meta,
            Box::new(WarmupStub {
                recommend: true,
                seen: Arc::clone(&seen_det),
            }),
        );
        det_after
            .detect(&RgbImage::new(640, 480), &DetectOptions::default())
            .unwrap();
        assert_eq!(seen_det.lock().unwrap().len(), 1);
        assert!(!det_after.warmup().unwrap());
        assert_eq!(seen_det.lock().unwrap().len(), 1);
    }
}
