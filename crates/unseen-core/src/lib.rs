//! Shared core: model metadata, pre/post-processing, redaction, and the
//! [`Backend`] trait that inference implementations plug into.

mod backend;
mod calibrate;
mod detect;
mod eval;
mod face;
mod manifest;
mod mask;
mod model;
mod obb;
mod person;
mod propagate;
mod redact;
mod refine;
mod scale;
mod video;

pub use backend::{Backend, RawOutput};
pub use calibrate::{Calibration, Calibrator, ClassThreshold};
pub use detect::{
    Candidates, DetectOptions, Detection, Detector, LargeImageAdvice, Selection, Threshold, large_image_advice, nms,
};
pub use eval::{ClassReport, CocoDataset, EvalOptions, EvalReport, Evaluator, GtImage};
pub use face::{FACE, FaceDetector};
pub use manifest::{FORMAT, MIN_FORMAT, Manifest, ModelEntry, PUBLIC_KEY, blake3_file, default_manifest, sign};
pub use mask::{MASK_SIZE, PersonSegmenter, RegionMask, SEG_INPUT_SIZE};
pub use model::{
    ModelMeta, Resolution, UNCALIBRATED_REVIEW, UNCALIBRATED_SELECT, image_dimensions, is_camera_photo, load_image,
    tensor,
};
pub use obb::{Obb, canonicalize_angle, lerp_angle, obb_coverage, quad_to_obb};
pub use person::{PERSON, PERSON_INPUT_SIZE, PersonDetector, PersonOutputFormat};
pub use propagate::{FindOptions, Match, find_similar};
pub use redact::{
    ExportCheck, Patch, RedactRegion, RedactStyle, export_check, export_check_masked, export_check_masked_with_options,
    export_check_with_options, redact, redact_masked, redaction_patches, redaction_patches_masked,
};
pub use refine::{REFINER_CONTEXT_SCALE, REFINER_H, REFINER_K, REFINER_W, RoiRefiner};
pub use scale::{
    PHOTO_MAX_LONG, SHAPES, fit_inside, scale_for, scale_for_photo, scaled_size, shape_for, shape_for_single,
};
pub use video::{KeyframeOptions, Keyframes, Observation, Timeline, Track, Tracker};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("backend: {0}")]
    Backend(String),
    #[error("model output shape: {0}")]
    Shape(String),
    #[error("model metadata: {0}")]
    Meta(String),
    #[error("dataset: {0}")]
    Dataset(String),
    #[error("image: {0}")]
    Image(String),
}

pub type Result<T> = std::result::Result<T, Error>;
