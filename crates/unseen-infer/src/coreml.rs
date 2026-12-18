//! Native Apple CoreML (`MLModel`) backend for `.mlmodelc` and `.mlpackage`
//! graphs on iOS and macOS.
//!
//! Uses `MLComputeUnitsCPUAndGPU` by default: on Apple Silicon iPhones and
//! iPads, pre-compiled `.mlmodelc` graphs with `EnumeratedShapes` load in
//! ~0.5-0.9 s with zero on-device compilation or multi-shape cache duplication,
//! while avoiding ANE compilation OOMs on Transformer layers.

use std::ffi::{CStr, CString, c_char, c_int};
use std::path::{Path, PathBuf};

use ndarray::{ArrayD, ArrayView4, IxDyn};
use unseen_core::{Backend, Error, RawOutput, Result, blake3_file};

const MAX_RANK: usize = 8;

#[repr(C)]
struct UnseenCoreMlHandle {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UnseenCoreMlTensorOut {
    data: *mut f32,
    len: usize,
    shape: [i64; MAX_RANK],
    rank: usize,
}

impl Default for UnseenCoreMlTensorOut {
    fn default() -> Self {
        Self {
            data: std::ptr::null_mut(),
            len: 0,
            shape: [0; MAX_RANK],
            rank: 0,
        }
    }
}

unsafe extern "C" {
    fn unseen_coreml_load(
        model_path: *const c_char,
        compute_mode: c_int,
        cache_path: *const c_char,
        output_names: *const *const c_char,
        num_outputs: usize,
        err_out: *mut *mut c_char,
    ) -> *mut UnseenCoreMlHandle;

    fn unseen_coreml_run(
        handle: *mut UnseenCoreMlHandle,
        input_data: *const f32,
        input_len: usize,
        input_shape: *const i64,
        input_rank: usize,
        output_names: *const *const c_char,
        num_outputs: usize,
        outputs_out: *mut UnseenCoreMlTensorOut,
        err_out: *mut *mut c_char,
    ) -> c_int;

    fn unseen_coreml_free_outputs(outs: *mut UnseenCoreMlTensorOut, count: usize);
    fn unseen_coreml_free_string(s: *mut c_char);
    fn unseen_coreml_free(handle: *mut UnseenCoreMlHandle);
}

#[derive(Debug, Clone, Default)]
pub struct CoreMlOptions {
    /// Directory for caching compiled `.mlmodelc` bundles when loading an
    /// uncompiled `.mlpackage`. Unused for pre-compiled `.mlmodelc`.
    pub cache_dir: Option<PathBuf>,
    /// Allow Apple Neural Engine scheduling (`MLComputeUnitsAll`). Defaults to
    /// `false` (`MLComputeUnitsCPUAndGPU`) for GPU-first Transformer detectors.
    pub allow_ane: bool,
    /// Force `MLComputeUnitsCPUOnly` (overrides `allow_ane`, used for CLI `--cpu`).
    pub cpu_only: bool,
}

pub struct CoreMlBackend {
    handle: *mut UnseenCoreMlHandle,
    output_names: Vec<CString>,
    provider: String,
}

// SAFETY: `MLModel` supports thread-safe prediction calls; `CoreMlBackend` is
// owned exclusively and serialized by the caller (`Backend: Send`).
unsafe impl Send for CoreMlBackend {}

impl Drop for CoreMlBackend {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { unseen_coreml_free(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

fn take_error(ptr: *mut c_char, fallback: &str) -> Error {
    if ptr.is_null() {
        return Error::Backend(fallback.into());
    }
    let msg = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    unsafe { unseen_coreml_free_string(ptr) };
    Error::Backend(format!("coreml: {msg}"))
}

fn path_to_cstring(p: &Path) -> Result<CString> {
    let s = p
        .to_str()
        .ok_or_else(|| Error::Backend(format!("non-UTF-8 path: {}", p.display())))?;
    CString::new(s).map_err(|_| Error::Backend(format!("interior NUL in path: {}", p.display())))
}

/// Returns whether `path` is a native CoreML model bundle (`.mlmodelc` or
/// `.mlpackage`).
pub fn is_coreml_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mlmodelc") || e.eq_ignore_ascii_case("mlpackage"))
}

impl CoreMlBackend {
    /// Loads a native CoreML `.mlmodelc` or `.mlpackage` model and verifies
    /// that all `output_names` exist as `MLMultiArray` outputs.
    pub fn load(model: &Path, output_names: Vec<String>, opts: CoreMlOptions) -> Result<Self> {
        if output_names.is_empty() {
            return Err(Error::Backend("coreml: output_names must not be empty".into()));
        }
        let c_names: Vec<CString> = output_names
            .into_iter()
            .map(|n| CString::new(n).map_err(|_| Error::Backend("coreml: interior NUL in output name".into())))
            .collect::<Result<Vec<_>>>()?;
        let name_ptrs: Vec<*const c_char> = c_names.iter().map(|n| n.as_ptr()).collect();

        let c_path = path_to_cstring(model)?;
        let c_cache = match (opts.cache_dir.as_deref(), model.extension().and_then(|e| e.to_str())) {
            (Some(dir), Some(ext)) if ext.eq_ignore_ascii_case("mlpackage") => {
                // Propagate hashing errors instead of falling back to a shared cache key.
                let hash = blake3_file(model)?;
                let cached = dir.join("coreml-native").join(format!("{hash}.mlmodelc"));
                Some(path_to_cstring(&cached)?)
            }
            _ => None,
        };

        let (compute_mode, provider) = if opts.cpu_only {
            (2, "coreml/cpu")
        } else if opts.allow_ane {
            (1, "coreml/all")
        } else {
            (0, "coreml/gpu")
        };

        let mut err_ptr: *mut c_char = std::ptr::null_mut();
        let handle = unsafe {
            unseen_coreml_load(
                c_path.as_ptr(),
                compute_mode,
                c_cache.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                name_ptrs.as_ptr(),
                name_ptrs.len(),
                &mut err_ptr,
            )
        };
        if handle.is_null() {
            return Err(take_error(err_ptr, "coreml: failed to load model"));
        }

        Ok(Self {
            handle,
            output_names: c_names,
            provider: provider.to_string(),
        })
    }

    /// Loads a region detector CoreML model whose outputs follow `ModelMeta::strides`
    /// (`scores_s{s}`, `box_s{s}` for each stride).
    pub fn for_detector(model: &Path, strides: &[u32], opts: CoreMlOptions) -> Result<Self> {
        let mut names = Vec::with_capacity(strides.len() * 2);
        for &s in strides {
            names.push(format!("scores_s{s}"));
            names.push(format!("box_s{s}"));
        }
        Self::load(model, names, opts)
    }
}

impl Backend for CoreMlBackend {
    fn name(&self) -> String {
        self.provider.clone()
    }

    fn needs_warmup(&self) -> bool {
        self.provider != "coreml/cpu"
    }

    fn run(&mut self, input: ArrayView4<'_, f32>) -> Result<RawOutput> {
        let contiguous = input.as_standard_layout();
        let slice = contiguous
            .as_slice()
            .ok_or_else(|| Error::Backend("coreml: input tensor is not contiguous".into()))?;
        let dims = contiguous.shape();
        let in_shape = [dims[0] as i64, dims[1] as i64, dims[2] as i64, dims[3] as i64];

        let name_ptrs: Vec<*const c_char> = self.output_names.iter().map(|n| n.as_ptr()).collect();
        let mut raw_outs = vec![UnseenCoreMlTensorOut::default(); name_ptrs.len()];
        let mut err_ptr: *mut c_char = std::ptr::null_mut();

        let status = unsafe {
            unseen_coreml_run(
                self.handle,
                slice.as_ptr(),
                slice.len(),
                in_shape.as_ptr(),
                in_shape.len(),
                name_ptrs.as_ptr(),
                name_ptrs.len(),
                raw_outs.as_mut_ptr(),
                &mut err_ptr,
            )
        };
        if status != 0 {
            return Err(take_error(err_ptr, "coreml: inference failed"));
        }

        let mut outputs = Vec::with_capacity(raw_outs.len());
        let build_result: Result<()> = (|| {
            for t in &raw_outs {
                if t.data.is_null() || t.rank == 0 || t.rank > MAX_RANK {
                    return Err(Error::Backend("coreml: malformed output tensor".into()));
                }
                let shape: Vec<usize> = t.shape[..t.rank].iter().map(|&d| d as usize).collect();
                let data = unsafe { std::slice::from_raw_parts(t.data, t.len) }.to_vec();
                let arr = ArrayD::from_shape_vec(IxDyn(&shape), data)
                    .map_err(|e| Error::Shape(format!("coreml output shape {shape:?}: {e}")))?;
                outputs.push(arr);
            }
            Ok(())
        })();

        unsafe { unseen_coreml_free_outputs(raw_outs.as_mut_ptr(), raw_outs.len()) };
        build_result?;
        Ok(RawOutput { outputs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_coreml_extensions() {
        assert!(is_coreml_path(Path::new("/tmp/unseen-det.mlmodelc")));
        assert!(is_coreml_path(Path::new("/tmp/unseen-det.MLPACKAGE")));
        assert!(!is_coreml_path(Path::new("/tmp/unseen-det.onnx")));
        assert!(!is_coreml_path(Path::new("/tmp/unseen-det.tflite")));
    }

    #[test]
    fn missing_model_returns_backend_error() {
        let err = CoreMlBackend::for_detector(
            Path::new("/nonexistent/unseen-det.mlmodelc"),
            &[8, 16, 32],
            CoreMlOptions::default(),
        )
        .err()
        .expect("missing model should error");
        assert!(matches!(err, Error::Backend(_)));
    }
}
