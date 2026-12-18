use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, TryLockError};

use anyhow::{Context, Result};
use flutter_rust_bridge::frb;
use image::Rgb;
use unseen_core::{
    Candidates, DetectOptions, Detection, Detector, FindOptions, KeyframeOptions, Keyframes, ModelMeta, Obb,
    PersonSegmenter, RedactRegion, RedactStyle, RegionMask, Resolution, Selection, Threshold, Timeline, Tracker,
    blake3_file, export_check_masked_with_options, export_check_with_options, find_similar, image_dimensions,
    is_camera_photo, large_image_advice, load_image, redact, redact_masked, redaction_patches_masked,
};
use unseen_media::{Timestamp, VideoReader, VideoWriter};

use crate::frb_generated::StreamSink;

/// Images whose candidates a [`Session`] keeps for the export check.
const RECENT_CANDIDATES: usize = 32;

/// A loaded detector. The backend is not `Sync`, so calls are serialised.
#[frb(opaque)]
pub struct Session {
    det: Mutex<Detector>,
    /// Immutable metadata snapshot so `check_large_image` never blocks on GPU work.
    meta: ModelMeta,
    /// Immutable model info snapshot so sync `info()` never blocks the UI thread.
    info: ModelInfo,
    segmenter: Mutex<Option<PersonSegmenter>>,
    /// Classes off by default, applied to `det` whenever it is locked: setting
    /// them never waits for a running detection.
    off: Mutex<Vec<String>>,
    threshold: Mutex<ThresholdPreset>,
    /// Opt-in tiling for oversized/ultra-long images; false by default so images
    /// run in a single uncropped pass unless the user enables tiling.
    tile_large: AtomicBool,
    /// Candidates of the images detected on most recently, by path, so the
    /// export check reruns the detector only where redaction changed them.
    recent: Mutex<VecDeque<(String, Candidates)>>,
    path: PathBuf,
    /// Computed on first use: reading the weights again costs startup time.
    hashes: std::sync::OnceLock<ModelHashes>,
}

/// BLAKE3 of the weights and of the sidecar: which release
/// (models/manifest.toml) made the boxes.
#[derive(Clone)]
pub struct ModelHashes {
    pub model: String,
    pub sidecar: String,
}

#[derive(Clone)]
pub struct ModelInfo {
    pub classes: Vec<String>,
    pub backend: String,
    /// Calibration domain, if the model is calibrated.
    pub domain: Option<String>,
    /// The calibration data was human-verified; only then is the recall
    /// guarantee real.
    pub verified: bool,
    /// Unscaled `select` threshold per class, including built-in detectors
    /// such as `face`.
    pub select_thresholds: HashMap<String, f32>,
}

/// The user's threshold preset; medium is the model's own thresholds.
#[derive(Clone, Copy)]
pub enum ThresholdPreset {
    Low,
    Medium,
    High,
}

#[derive(Clone, Copy)]
pub enum RegionState {
    Selected,
    /// Of a class off by default: shown unselected, not highlighted.
    Suggested,
    Review,
    /// Below the review threshold: only in [`Detected::hidden`].
    Hidden,
}

pub struct Region {
    pub class_name: String,
    pub score: f32,
    pub state: RegionState,
    pub rect: PixelRect,
}

/// Row-major binary/alpha silhouette mask (`width * height` bytes, `>= 128`
/// redacted, `< 128` untouched) mapped onto a [`PixelRect`]'s local frame.
#[derive(Clone, Debug)]
pub struct RegionMaskData {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Unrotated xyxy in image pixels, rotated clockwise around its centre by
/// `angle` radians in `[-pi/2, pi/2)`, with an optional contour mask.
#[derive(Clone, Debug)]
pub struct PixelRect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub angle: f32,
    pub mask: Option<RegionMaskData>,
}

pub struct Detected {
    pub width: u32,
    pub height: u32,
    pub regions: Vec<Region>,
    /// Detections below the review threshold: outlined, and selected by a
    /// tap, so a missed value needs no hand-drawn box.
    pub hidden: Vec<Region>,
    /// The image has camera EXIF: a photo, outside the screenshot domain the
    /// model is calibrated on.
    pub camera_photo: bool,
}

/// Advisory returned when an image exceeds the single-pass input window enough
/// that the user may choose downscale vs tiling once for this image.
pub struct ImageAdvice {
    pub width: u32,
    pub height: u32,
    pub tile_count: u32,
    pub fitted_width: u32,
    pub fitted_height: u32,
}

pub enum FillStyle {
    /// One colour, [`Fill::color`].
    Solid,
    /// The mean colour around each region.
    Surround,
    /// Grey mosaic.
    Blocks,
    /// Colour mosaic sampled around each region.
    Tinted,
    Noise,
}

/// How regions are hidden. The app keeps one `seed` per image or video, so
/// the preview shows exactly what export writes and a video does not flicker.
pub struct Fill {
    pub style: FillStyle,
    /// 0xRRGGBB, for [`FillStyle::Solid`].
    pub color: u32,
    pub seed: u64,
}

/// A redacted region's pixels for previews: `width` x `height` RGBA at
/// (`left`, `top`) in image pixels.
pub struct PreviewPatch {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct ExportOutcome {
    /// The file was written: the check passed or `force` was set.
    pub written: bool,
    /// Pre-selected detections still visible in the output.
    pub surviving: Vec<Region>,
    /// Indices into the given rects whose output correlates with the source.
    pub correlated: Vec<u32>,
}

/// Pixels added around every redacted rect.
const PAD: f32 = 4.0;
/// Floor for below-review tap-to-add candidates (`Detected::hidden`) so
/// background noise never crowds out real missed regions.
const HIDDEN_MIN_SCORE: f32 = 0.20;

fn region(d: &Detection, state: RegionState) -> Region {
    Region {
        class_name: d.class.clone(),
        score: d.score,
        state,
        rect: pixel_rect(d.obb()),
    }
}

impl From<Fill> for RedactStyle {
    fn from(f: Fill) -> Self {
        match f.style {
            FillStyle::Solid => RedactStyle::Solid(Rgb([(f.color >> 16) as u8, (f.color >> 8) as u8, f.color as u8])),
            FillStyle::Surround => RedactStyle::Surround,
            FillStyle::Blocks => RedactStyle::Blocks { size: 0 },
            FillStyle::Tinted => RedactStyle::Tinted { size: 0, seed: f.seed },
            FillStyle::Noise => RedactStyle::Noise { seed: f.seed },
        }
    }
}

fn regions_of(rects: &[PixelRect]) -> Vec<RedactRegion> {
    rects
        .iter()
        .map(|r| {
            let obb = Obb::new([r.left, r.top, r.right, r.bottom], r.angle);
            let mask = r
                .mask
                .as_ref()
                .and_then(|m| RegionMask::new(m.width, m.height, m.data.clone()));
            RedactRegion::with_mask(obb, mask)
        })
        .collect()
}

/// What export would draw over each of `rects`, for the editor to overlay.
pub fn redaction_preview(image_path: String, rects: Vec<PixelRect>, fill: Fill) -> Result<Vec<PreviewPatch>> {
    let img = open(&image_path)?;
    Ok(redaction_patches_masked(&img, &regions_of(&rects), PAD, fill.into())
        .into_iter()
        .map(|p| PreviewPatch {
            left: p.rect[0],
            top: p.rect[1],
            width: p.rect[2] - p.rect[0],
            height: p.rect[3] - p.rect[1],
            rgba: p.rgba,
        })
        .collect())
}

fn pixel_rect(o: Obb) -> PixelRect {
    PixelRect {
        left: o.bbox[0],
        top: o.bbox[1],
        right: o.bbox[2],
        bottom: o.bbox[3],
        angle: o.angle,
        mask: None,
    }
}

fn mask_data(m: RegionMask) -> RegionMaskData {
    RegionMaskData {
        width: m.width(),
        height: m.height(),
        data: m.into_data(),
    }
}

fn open(path: &str) -> Result<image::RgbImage> {
    Ok(load_image(Path::new(path))?)
}

/// The backend of `model`, the face detector and the person contour segmenter:
/// LiteRT on Android (GPU, else XNNPACK), which runs `.tflite` models only;
/// elsewhere ONNX Runtime on the platform's hardware provider.
/// Failure to load the optional contour segmenter degrades cleanly to `None`
/// (rectangle/OBB redaction) rather than blocking detector startup.
#[cfg(target_os = "android")]
fn backends(
    model: &Path,
    _meta: &ModelMeta,
    cache_dir: Option<PathBuf>,
) -> anyhow::Result<(
    Box<dyn unseen_core::Backend>,
    unseen_core::FaceDetector,
    Option<PersonSegmenter>,
)> {
    use unseen_infer::{LiteRtBackend, LiteRtOptions, litert_face_detector, litert_person_segmenter};
    anyhow::ensure!(
        model.extension().is_some_and(|e| e == "tflite"),
        "Android runs .tflite models"
    );
    let opts = LiteRtOptions {
        cache_dir,
        ..Default::default()
    };
    let seg = match litert_person_segmenter(&opts) {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("unseen-ffi: person segmenter unavailable, falling back to box redaction: {e}");
            None
        }
    };
    Ok((
        Box::new(LiteRtBackend::load(model, &opts)?),
        litert_face_detector(&opts)?,
        seg,
    ))
}

#[cfg(not(target_os = "android"))]
fn backends(
    model: &Path,
    meta: &ModelMeta,
    cache_dir: Option<PathBuf>,
) -> anyhow::Result<(
    Box<dyn unseen_core::Backend>,
    unseen_core::FaceDetector,
    Option<PersonSegmenter>,
)> {
    use unseen_infer::{OrtBackend, OrtOptions, face_detector, person_segmenter};
    let seg = match person_segmenter() {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("unseen-ffi: person segmenter unavailable, falling back to box redaction: {e}");
            None
        }
    };
    #[cfg(target_vendor = "apple")]
    if unseen_infer::is_coreml_path(model) {
        let opts = unseen_infer::CoreMlOptions {
            cache_dir,
            ..Default::default()
        };
        let backend = unseen_infer::CoreMlBackend::for_detector(model, &meta.strides, opts)?;
        return Ok((Box::new(backend), face_detector()?, seg));
    }
    let opts = OrtOptions {
        per_shape: meta.resolution == Resolution::Pt2,
        cache_dir,
        ..Default::default()
    };
    Ok((Box::new(OrtBackend::load_with(model, opts)?), face_detector()?, seg))
}

impl Session {
    /// `cache_dir` keeps compiled hardware models between loads. Faces and
    /// person contour masks come from the built-in sidecar models.
    pub fn load(model_path: String, cache_dir: Option<String>) -> Result<Session> {
        let path = Path::new(&model_path);
        let meta = ModelMeta::load(path)?;
        let (backend, faces, segmenter) =
            backends(path, &meta, cache_dir.map(PathBuf::from)).with_context(|| format!("loading {model_path}"))?;
        let det = Detector::new(meta.clone(), backend).with_faces(faces);
        let cal = det.meta.calibration.as_ref();
        let info = ModelInfo {
            classes: det.classes(),
            backend: det.backend_name(),
            domain: cal.map(|c| c.domain.clone()),
            verified: cal.is_some_and(|c| c.verified),
            select_thresholds: det.base_select_thresholds(),
        };
        Ok(Session {
            det: Mutex::new(det),
            meta,
            info,
            segmenter: Mutex::new(segmenter),
            off: Mutex::default(),
            threshold: Mutex::new(ThresholdPreset::Medium),
            tile_large: AtomicBool::new(false),
            recent: Mutex::default(),
            path: path.to_path_buf(),
            hashes: Default::default(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Detector> {
        // A panic mid-call leaves the detector itself intact.
        let mut det = self.det.lock().unwrap_or_else(|e| e.into_inner());
        det.set_off(self.off.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned());
        det.set_threshold(match *self.threshold.lock().unwrap_or_else(|e| e.into_inner()) {
            ThresholdPreset::Low => Threshold::Low,
            ThresholdPreset::Medium => Threshold::Medium,
            ThresholdPreset::High => Threshold::High,
        });
        det
    }

    #[frb(sync)]
    pub fn info(&self) -> ModelInfo {
        let mut info = self.info.clone();
        if let Ok(det) = self.det.try_lock() {
            info.backend = det.backend_name();
        }
        info
    }

    /// Classes detected but not pre-selected, and skipped by the export check.
    #[frb(sync)]
    pub fn set_off_classes(&self, classes: Vec<String>) {
        *self.off.lock().unwrap_or_else(|e| e.into_inner()) = classes;
    }

    /// Scales every class's thresholds: low pre-selects more, high less.
    #[frb(sync)]
    pub fn set_threshold(&self, preset: ThresholdPreset) {
        *self.threshold.lock().unwrap_or_else(|e| e.into_inner()) = preset;
    }

    /// Sets the default tiling mode for oversized/ultra-long images (`false` =
    /// single uncropped pass by default; `true` = overlapping tiling).
    #[frb(sync)]
    pub fn set_tile_large(&self, enabled: bool) {
        self.tile_large.store(enabled, Ordering::Relaxed);
    }

    /// Eagerly warms up lazy GPU shader pipelines on the primary input bucket
    /// so the first user image hits the warm path. Non-blocking if another
    /// warmup or detection is already using the backend.
    pub fn warmup(&self) -> Result<bool> {
        let mut det = match self.det.try_lock() {
            Ok(g) => g,
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
        };
        Ok(det.warmup()?)
    }

    /// Inspects image header dimensions + EXIF without decoding pixels and
    /// returns an advisory if the image is oversized enough to offer a one-time
    /// downscale vs tiling choice.
    pub fn check_large_image(&self, image_path: String) -> Result<Option<ImageAdvice>> {
        let path = Path::new(&image_path);
        let (w, h) = image_dimensions(path)?;
        let camera_photo = is_camera_photo(path);
        Ok(large_image_advice(&self.meta, w, h, camera_photo).map(|a| ImageAdvice {
            width: a.width,
            height: a.height,
            tile_count: a.tile_count as u32,
            fitted_width: a.fitted_width,
            fitted_height: a.fitted_height,
        }))
    }

    /// The model files' hashes, read from disk on first call. The app replaces
    /// the files only together with the session, so they match what was loaded.
    pub fn hashes(&self) -> Result<ModelHashes> {
        if let Some(h) = self.hashes.get() {
            return Ok(h.clone());
        }
        let h = ModelHashes {
            model: blake3_file(&self.path)?,
            sidecar: blake3_file(&ModelMeta::sidecar(&self.path))?,
        };
        Ok(self.hashes.get_or_init(|| h).clone())
    }

    /// Detections to show (pre-selected ones and the review band) and the
    /// hidden ones below it.
    pub fn detect(&self, image_path: String) -> Result<Detected> {
        self.detect_with_options(image_path, None)
    }

    /// Like [`Session::detect`], with an optional one-time `tile_large` override
    /// (`Some(true)` = tile this image once, `Some(false)` = downscale whole
    /// image once, `None` = use session default).
    pub fn detect_with_options(&self, image_path: String, tile_large: Option<bool>) -> Result<Detected> {
        let img = open(&image_path)?;
        let camera_photo = is_camera_photo(Path::new(&image_path));
        let tile_large = tile_large.unwrap_or_else(|| self.tile_large.load(Ordering::Relaxed));
        let (cands, mut regions, hidden) = {
            let mut det = self.lock();
            let opts = DetectOptions {
                camera_photo,
                tile_large,
                ..Default::default()
            };
            let cands = det.candidates_with_options(&img, &opts)?;
            let min_review = det
                .classes()
                .iter()
                .map(|c| det.thresholds(c).1)
                .fold(HIDDEN_MIN_SCORE, f32::min);
            let ui_opts = DetectOptions {
                min_score: HIDDEN_MIN_SCORE.min(min_review).max(opts.min_score),
                ..opts
            };
            let (mut hidden, regions) = det
                .detections_for(&img, &cands, &ui_opts)?
                .iter()
                .map(|d| match det.selection(d) {
                    Selection::Selected => region(d, RegionState::Selected),
                    Selection::Suggested => region(d, RegionState::Suggested),
                    Selection::Review => region(d, RegionState::Review),
                    Selection::Hidden => region(d, RegionState::Hidden),
                })
                .partition::<Vec<_>, _>(|r| matches!(r.state, RegionState::Hidden));
            hidden.retain(|r| r.score >= HIDDEN_MIN_SCORE);
            (cands, regions, hidden)
        };
        // Compute silhouette contour masks for active (`Selected`/`Review`) `person`
        // detections; `Suggested` (class disabled) regions are segmented on demand.
        if regions
            .iter()
            .any(|r| r.class_name == "person" && !matches!(r.state, RegionState::Suggested))
        {
            let mut seg_guard = self.segmenter.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(seg) = seg_guard.as_mut() {
                for r in &mut regions {
                    if r.class_name == "person" && !matches!(r.state, RegionState::Suggested) {
                        let obb = Obb::new([r.rect.left, r.rect.top, r.rect.right, r.rect.bottom], r.rect.angle);
                        match seg.segment(&img, &obb) {
                            Ok(Some(m)) => r.rect.mask = Some(mask_data(m)),
                            Ok(None) => {}
                            Err(e) => eprintln!("unseen-ffi: person segmentation failed: {e}"),
                        }
                    }
                }
            }
        }
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        recent.retain(|(p, _)| *p != image_path);
        if recent.len() == RECENT_CANDIDATES {
            recent.pop_front();
        }
        recent.push_back((image_path.clone(), cands));
        drop(recent);
        Ok(Detected {
            width: img.width(),
            height: img.height(),
            regions,
            hidden,
            camera_photo,
        })
    }

    /// Computes a person silhouette contour mask inside `rect` on demand
    /// (for manually drawn, edited, or tapped `person` boxes).
    pub fn segment_region(&self, image_path: String, rect: PixelRect) -> Result<Option<RegionMaskData>> {
        let img = open(&image_path)?;
        let obb = Obb::new([rect.left, rect.top, rect.right, rect.bottom], rect.angle);
        let mut seg_guard = self.segmenter.lock().unwrap_or_else(|e| e.into_inner());
        let Some(seg) = seg_guard.as_mut() else {
            return Ok(None);
        };
        Ok(seg.segment(&img, &obb)?.map(mask_data))
    }

    /// Redacts `rects`, runs the export self-check (skipped when `force` is
    /// set) and writes `out_path` (format from its extension, no metadata).
    /// `max_side` scales the written image down so its longer side is at most
    /// that many pixels; `jpeg_quality` (1..=100) overrides the default JPEG
    /// quality when writing `.jpg`/`.jpeg`. The check runs at full size.
    #[allow(clippy::too_many_arguments)]
    pub fn redact_and_export(
        &self,
        image_path: String,
        out_path: String,
        rects: Vec<PixelRect>,
        fill: Fill,
        force: bool,
        max_side: Option<u32>,
        jpeg_quality: Option<u8>,
        tile_large: Option<bool>,
    ) -> Result<ExportOutcome> {
        let src = open(&image_path)?;
        let items = regions_of(&rects);
        let style: RedactStyle = fill.into();
        let mut out = src.clone();
        redact_masked(&mut out, &items, PAD, style);
        if force {
            write_image(&out, Path::new(&out_path), max_side, jpeg_quality)
                .with_context(|| format!("writing {out_path}"))?;
            return Ok(ExportOutcome {
                written: true,
                surviving: vec![],
                correlated: vec![],
            });
        }
        let prev = self
            .recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(p, _)| *p == image_path)
            .map(|(_, c)| c.clone());
        let opts = DetectOptions {
            camera_photo: is_camera_photo(Path::new(&image_path)),
            tile_large: tile_large
                .or_else(|| prev.as_ref().map(Candidates::tile_large))
                .unwrap_or_else(|| self.tile_large.load(Ordering::Relaxed)),
            ..Default::default()
        };
        let check =
            export_check_masked_with_options(&mut self.lock(), &src, &out, prev.as_ref(), &items, PAD, style, &opts)?;
        let written = check.passed();
        if written {
            write_image(&out, Path::new(&out_path), max_side, jpeg_quality)
                .with_context(|| format!("writing {out_path}"))?;
        }
        Ok(ExportOutcome {
            written,
            surviving: check
                .surviving
                .iter()
                .map(|d| region(d, RegionState::Selected))
                .collect(),
            correlated: check.correlated.iter().map(|&i| i as u32).collect(),
        })
    }
}

/// JPEG quality of exported images: no visible artefacts on UI text.
const JPEG_QUALITY: u8 = 92;

/// Writes `img` in the format of `path`'s extension, scaled down to `max_side`.
fn write_image(img: &image::RgbImage, path: &Path, max_side: Option<u32>, jpeg_quality: Option<u8>) -> Result<()> {
    let scaled;
    let img = match max_side {
        Some(m) if img.width().max(img.height()) > m => {
            let k = m as f64 / img.width().max(img.height()) as f64;
            let (w, h) = (
                ((img.width() as f64 * k).round() as u32).max(1),
                ((img.height() as f64 * k).round() as u32).max(1),
            );
            scaled = image::imageops::resize(img, w, h, image::imageops::FilterType::Lanczos3);
            &scaled
        }
        _ => img,
    };
    let jpeg = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"));
    if jpeg {
        let q = jpeg_quality.unwrap_or(JPEG_QUALITY).clamp(1, 100);
        let out = std::io::BufWriter::new(std::fs::File::create(path)?);
        image::codecs::jpeg::JpegEncoder::new_with_quality(out, q).encode_image(img)?;
    } else {
        img.save(path)?;
    }
    Ok(())
}

/// Regions that look like `rect` of `image_path`, searched in `target_path`
/// (same scale assumed) or, without one, in the same image excluding `rect`.
pub fn find_similar_regions(
    image_path: String,
    rect: PixelRect,
    target_path: Option<String>,
) -> Result<Vec<PixelRect>> {
    let img = open(&image_path)?;
    let q = Obb::new([rect.left, rect.top, rect.right, rect.bottom], rect.angle).aabb();
    let found = match target_path.filter(|t| *t != image_path) {
        Some(t) => find_similar(&img, q, &open(&t)?, None, &FindOptions::default()),
        None => find_similar(&img, q, &img, Some(q), &FindOptions::default()),
    };
    Ok(found.into_iter().map(|m| pixel_rect(Obb::from_xyxy(m.bbox))).collect())
}

/// One object across a video (`unseen_core::Track`), indexed by its
/// position in [`VideoSummary::tracks`].
pub struct VideoTrack {
    pub class_name: String,
    pub state: RegionState,
    /// Frames of the keyframes it was detected on, ascending.
    pub frames: Vec<u32>,
}

pub struct VideoSummary {
    pub width: u32,
    pub height: u32,
    pub frames: u32,
    /// Seconds per frame index, as decoded.
    pub times: Vec<f64>,
    pub keyframes: Vec<u32>,
    pub tracks: Vec<VideoTrack>,
    /// The source has sound, which export can copy (off by default).
    pub has_audio: bool,
}

pub struct TrackBox {
    pub track: u32,
    pub rect: PixelRect,
}

pub struct FrameCheck {
    pub frame: u32,
    pub surviving: Vec<Region>,
}

pub struct VideoExportOptions {
    /// Indices into [`VideoSummary::tracks`] to redact.
    pub tracks: Vec<u32>,
    pub fill: Fill,
    /// Copy the source's audio (it is dropped otherwise).
    pub keep_audio: bool,
    /// Write even if the self-check fails.
    pub force: bool,
}

pub struct ExportResult {
    /// Written: the check passed on every keyframe, or `force` was set.
    pub written: bool,
    /// The first keyframe whose self-check failed.
    pub failed: Option<FrameCheck>,
}

pub struct ExportProgress {
    /// Frames processed so far.
    pub frames: u32,
    /// Set on the last event only.
    pub result: Option<ExportResult>,
}

/// A video under analysis and export. Analysis keeps one JPEG per
/// keyframe in `cache_dir`: frames between two keyframes show the first
/// one's content, so those images are the preview for every frame.
struct AnalysedVideo {
    timeline: Timeline,
    times: Vec<Timestamp>,
    size: (u32, u32),
    tile_large: bool,
}

#[frb(opaque)]
pub struct VideoProject {
    path: PathBuf,
    cache_dir: PathBuf,
    analysed: Option<AnalysedVideo>,
}

fn keyframe_file(dir: &Path, frame: usize) -> PathBuf {
    dir.join(format!("kf{frame:06}.jpg"))
}

/// Class name of tracks the user added.
const MANUAL: &str = "manual";

impl VideoProject {
    #[frb(sync)]
    pub fn new(video_path: String, cache_dir: String) -> Result<VideoProject> {
        std::fs::create_dir_all(&cache_dir).with_context(|| format!("creating {cache_dir}"))?;
        Ok(VideoProject {
            path: video_path.into(),
            cache_dir: cache_dir.into(),
            analysed: None,
        })
    }

    fn keyframe_file(&self, frame: usize) -> PathBuf {
        keyframe_file(&self.cache_dir, frame)
    }

    /// Decodes the video, detects on keyframes and links tracks; reports
    /// frames decoded to `progress`.
    pub fn analyze(&mut self, session: &Session, progress: StreamSink<u32>) -> Result<()> {
        let reader = VideoReader::open(&self.path).with_context(|| format!("opening {}", self.path.display()))?;
        let size = reader.size();
        let mut keys = Keyframes::new(KeyframeOptions::default());
        let mut tracker = Tracker::new();
        let tile_large = session.tile_large.load(Ordering::Relaxed);
        let det_opts = DetectOptions {
            tile_large,
            ..Default::default()
        };
        let mut prev: Option<(image::RgbImage, Candidates)> = None;
        let mut times = Vec::new();
        for (i, frame) in reader.enumerate() {
            let frame = frame?;
            if keys.push(i, &frame.image) {
                let mut det = session.lock();
                let (dets, cands) = det.detect_next(prev.as_ref().map(|(img, c)| (img, c)), &frame.image, &det_opts)?;
                let dets = dets
                    .into_iter()
                    .map(|d| {
                        let s = det.selection(&d);
                        (d, s)
                    })
                    .collect();
                drop(det);
                tracker.add(i, dets);
                let f = std::fs::File::create(self.keyframe_file(i))?;
                image::codecs::jpeg::JpegEncoder::new_with_quality(std::io::BufWriter::new(f), 90)
                    .encode_image(&frame.image)?;
                prev = Some((frame.image, cands));
            }
            times.push(frame.time);
            // A closed stream means nobody is listening; keep going.
            let _ = progress.add(times.len() as u32);
        }
        anyhow::ensure!(!times.is_empty(), "no frames in {}", self.path.display());
        self.analysed = Some(AnalysedVideo {
            timeline: tracker.finish(times.len()),
            times,
            size,
            tile_large,
        });
        Ok(())
    }

    fn analysed(&self) -> Result<&AnalysedVideo> {
        self.analysed.as_ref().context("the video has not been analysed")
    }

    #[frb(sync)]
    pub fn summary(&self) -> Result<VideoSummary> {
        let AnalysedVideo {
            timeline: tl,
            times,
            size: (w, h),
            ..
        } = self.analysed()?;
        Ok(VideoSummary {
            width: *w,
            height: *h,
            frames: tl.frames as u32,
            times: times.iter().map(|t| t.seconds()).collect(),
            keyframes: tl.keyframes.iter().map(|&k| k as u32).collect(),
            has_audio: unseen_media::has_audio(&self.path)?,
            tracks: tl
                .tracks
                .iter()
                .map(|t| VideoTrack {
                    class_name: t.class.clone(),
                    state: match t.selection {
                        Selection::Selected => RegionState::Selected,
                        Selection::Suggested => RegionState::Suggested,
                        Selection::Review | Selection::Hidden => RegionState::Review,
                    },
                    frames: t.observations.iter().map(|o| o.frame as u32).collect(),
                })
                .collect(),
        })
    }

    /// The image showing `frame`: the JPEG of the last keyframe at or before it.
    #[frb(sync)]
    pub fn preview_path(&self, frame: u32) -> Result<String> {
        let tl = &self.analysed()?.timeline;
        let i = tl.keyframes.partition_point(|&k| k <= frame as usize);
        let k = tl.keyframes[i.max(1) - 1];
        Ok(self.keyframe_file(k).to_string_lossy().into_owned())
    }

    /// Adds a track for a region the user drew on `frame`, followed across
    /// keyframes by template matching. Returns its index in the summary.
    pub fn add_manual(&mut self, frame: u32, rect: PixelRect) -> Result<u32> {
        let cache = self.cache_dir.clone();
        let tl = &mut self
            .analysed
            .as_mut()
            .context("the video has not been analysed")?
            .timeline;
        let i = tl.add_manual(
            frame as usize,
            Obb::new([rect.left, rect.top, rect.right, rect.bottom], rect.angle),
            MANUAL,
            |k| load_image(&keyframe_file(&cache, k)),
        )?;
        Ok(i as u32)
    }

    /// Every track's box in `frame`.
    #[frb(sync)]
    pub fn boxes_at(&self, frame: u32) -> Result<Vec<TrackBox>> {
        let tl = &self.analysed()?.timeline;
        Ok(tl
            .tracks
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                tl.box_at(t, frame as usize).map(|b| TrackBox {
                    track: i as u32,
                    rect: pixel_rect(b),
                })
            })
            .collect())
    }

    /// Redacts the chosen tracks in every frame and writes an H.264 MP4.
    /// The export self-check runs on each keyframe; on the first failure
    /// the export stops and writes nothing, unless forced.
    pub fn export(
        &self,
        session: &Session,
        out_path: String,
        opts: VideoExportOptions,
        events: StreamSink<ExportProgress>,
    ) -> Result<()> {
        let VideoExportOptions {
            tracks,
            fill,
            keep_audio,
            force,
        } = opts;
        let AnalysedVideo {
            timeline: tl,
            size: (w, h),
            tile_large,
            ..
        } = self.analysed()?;
        let det_opts = DetectOptions {
            tile_large: *tile_large,
            ..Default::default()
        };
        let keep: Vec<&unseen_core::Track> = tracks.iter().filter_map(|&i| tl.tracks.get(i as usize)).collect();
        let style: RedactStyle = fill.into();
        let out = PathBuf::from(&out_path);
        // Written beside the target and renamed at the end, so a failed or
        // interrupted export never leaves a partial file under the name.
        let partial = out.with_extension("partial.mp4");
        let mut writer = VideoWriter::create(&partial, *w, *h, keep_audio.then_some(self.path.as_path()))?;
        let reader = VideoReader::open(&self.path)?;
        let (mut failed, mut done) = (None, 0);
        for (i, frame) in reader.enumerate() {
            let frame = frame?;
            let boxes: Vec<Obb> = keep.iter().filter_map(|t| tl.box_at(t, i)).collect();
            let mut img = frame.image.clone();
            redact(&mut img, &boxes, PAD, style);
            if tl.keyframes.binary_search(&i).is_ok() {
                let check = export_check_with_options(
                    &mut session.lock(),
                    &frame.image,
                    &img,
                    None,
                    &boxes,
                    PAD,
                    style,
                    &det_opts,
                )?;
                if !check.passed() && failed.is_none() {
                    failed = Some(FrameCheck {
                        frame: i as u32,
                        surviving: check
                            .surviving
                            .iter()
                            .map(|d| region(d, RegionState::Selected))
                            .collect(),
                    });
                    if !force {
                        break;
                    }
                }
            }
            writer.write(&img, frame.time)?;
            done = i as u32 + 1;
            let _ = events.add(ExportProgress {
                frames: done,
                result: None,
            });
        }
        let written = failed.is_none() || force;
        if written {
            writer.finish()?;
            std::fs::rename(&partial, &out).with_context(|| format!("writing {out_path}"))?;
        } else {
            writer.discard();
            let _ = std::fs::remove_file(&partial);
        }
        let _ = events.add(ExportProgress {
            frames: done,
            result: Some(ExportResult { written, failed }),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn write_image_scales_down_and_encodes_by_extension() {
        let dir = std::env::temp_dir().join(format!("unseen-write-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = image::RgbImage::from_pixel(400, 100, image::Rgb([10, 200, 30]));
        for (name, max, size, format) in [
            ("a.png", None, (400, 100), image::ImageFormat::Png),
            ("b.JPG", Some(200), (200, 50), image::ImageFormat::Jpeg),
            ("c.png", Some(1000), (400, 100), image::ImageFormat::Png),
        ] {
            let p = dir.join(name);
            super::write_image(&img, &p, max, None).unwrap();
            let r = image::ImageReader::open(&p).unwrap().with_guessed_format().unwrap();
            assert_eq!(r.format(), Some(format), "{name}");
            assert_eq!(r.into_dimensions().unwrap(), size, "{name}");
        }
        let noisy = image::RgbImage::from_fn(200, 200, |x, y| {
            image::Rgb([(x * 13 % 256) as u8, (y * 29 % 256) as u8, ((x + y) * 7 % 256) as u8])
        });
        let hi = dir.join("hi.jpg");
        let lo = dir.join("lo.jpg");
        super::write_image(&noisy, &hi, None, Some(92)).unwrap();
        super::write_image(&noisy, &lo, None, Some(40)).unwrap();
        assert!(std::fs::metadata(&lo).unwrap().len() < std::fs::metadata(&hi).unwrap().len());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
