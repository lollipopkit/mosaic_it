//! Person contour / silhouette masking for pixel-exact redaction.
//!
//! `RegionMask` stores a compact binary silhouette mask in the unpadded,
//! uncropped local `[0, 1] x [0, 1]` coordinates of the [`Obb`] it was
//! segmented from. Callers should re-segment (or fall back to rectangle mode)
//! whenever the user moves, resizes, or rotates the region.
//!
//! `PersonSegmenter` runs a bundled lightweight segmentation model (MediaPipe
//! Selfie Segmenter, Apache-2.0) on a context-padded crop of each detected
//! `person` box, then applies hole filling and morphological dilation to keep
//! hair, ears, and clothing outlines safely covered.

use std::collections::VecDeque;

use image::RgbImage;
use ndarray::Array4;

use crate::{Backend, Error, Obb, Result};

/// Input resolution expected by the bundled selfie segmentation model.
pub const SEG_INPUT_SIZE: usize = 256;
/// Stored mask resolution (matches segmenter native 256x256 output for smooth
/// anti-aliased contours without premature downsampling).
pub const MASK_SIZE: u32 = 256;
/// Fractional margin added to each side of a `person` box when cropping for
/// segmentation so the network sees surrounding background context.
const CONTEXT_MARGIN: f32 = 0.15;
/// Foreground probability threshold (slightly below 0.5 for privacy safety).
const FG_THRESHOLD: f32 = 0.45;
/// Morphological safety halo in [`MASK_SIZE`] pixels (~2.3% of box size).
const SAFETY_DILATE: u32 = 6;
/// Gaussian smoothing sigma (in mask cells) applied after circular safety
/// dilation to eliminate discrete grid stair-steps before bilinear AA rendering.
const EDGE_SMOOTH_SIGMA: f32 = 1.6;
/// If the segmented silhouette covers less than 8% or more than 98% of the box,
/// fall back cleanly to the full OBB rectangle (never under-redact a person).
const MIN_COVERAGE: f32 = 0.08;
const MAX_COVERAGE: f32 = 0.98;

/// Row-major binary/alpha silhouette mask scoped to an [`Obb`]'s local frame.
/// Values `>= 128` are inside the silhouette (redacted); `< 128` are outside.
/// Invariant: `width > 0`, `height > 0`, and `data.len() == width * height`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionMask {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl RegionMask {
    /// Creates a mask, returning `None` if dimensions are zero or `data` length
    /// does not match `width * height`.
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Option<Self> {
        let len = (width as usize).checked_mul(height as usize)?;
        if len == 0 || data.len() != len {
            return None;
        }
        Some(Self { width, height, data })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn into_data(self) -> Vec<u8> {
        self.data
    }

    /// Bilinearly sampled silhouette alpha in `[0.0, 1.0]` at normalised local
    /// coordinate `(u, v)` in `[0, 1] x [0, 1]`.
    #[inline]
    pub fn sample_uv(&self, u: f32, v: f32) -> f32 {
        if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
            return 0.0;
        }
        let (w, h) = (self.width as usize, self.height as usize);
        let xc = (u * w as f32 - 0.5).clamp(0.0, (w - 1) as f32);
        let yc = (v * h as f32 - 0.5).clamp(0.0, (h - 1) as f32);
        let x0 = xc.floor() as usize;
        let y0 = yc.floor() as usize;
        let x1 = (x0 + 1).min(w - 1);
        let y1 = (y0 + 1).min(h - 1);
        let fx = xc - x0 as f32;
        let fy = yc - y0 as f32;
        let p00 = self.data[y0 * w + x0] as f32;
        let p10 = self.data[y0 * w + x1] as f32;
        let p01 = self.data[y1 * w + x0] as f32;
        let p11 = self.data[y1 * w + x1] as f32;
        let val = p00 * (1.0 - fx) * (1.0 - fy) + p10 * fx * (1.0 - fy) + p01 * (1.0 - fx) * fy + p11 * fx * fy;
        (val / 255.0).clamp(0.0, 1.0)
    }

    /// Whether normalised local coordinate `(u, v)` in `[0, 1] x [0, 1]` falls
    /// inside the silhouette mask (`sample_uv >= 0.5`).
    #[inline]
    pub fn contains_uv(&self, u: f32, v: f32) -> bool {
        self.sample_uv(u, v) >= 0.5
    }

    /// Tight normalised bounding box `[u0, v0, u1, v1]` of foreground cells in
    /// `[0, 1] x [0, 1]`, or `None` if the mask is empty.
    pub fn fg_bounds_uv(&self) -> Option<[f32; 4]> {
        let (w, h) = (self.width as usize, self.height as usize);
        let (mut min_x, mut min_y) = (w, h);
        let (mut max_x, mut max_y) = (0usize, 0usize);
        let mut any = false;
        for y in 0..h {
            let row = y * w;
            for x in 0..w {
                if self.data[row + x] >= 128 {
                    any = true;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        if !any {
            return None;
        }
        Some([
            min_x as f32 / w as f32,
            min_y as f32 / h as f32,
            (max_x + 1) as f32 / w as f32,
            (max_y + 1) as f32 / h as f32,
        ])
    }

    /// Fraction of mask cells marked foreground (`>= 128`), in `[0, 1]`.
    pub fn coverage_ratio(&self) -> f32 {
        let on = self.data.iter().filter(|&&v| v >= 128).count();
        on as f32 / self.data.len() as f32
    }

    /// Flood-fills background pixels reachable from the mask border; any
    /// enclosed interior background holes are filled solid (`255`) so bright
    /// clothing or glasses never leave unredacted gaps inside a person.
    pub fn fill_holes(&mut self) {
        let (w, h) = (self.width as usize, self.height as usize);
        let mut reachable = vec![false; w * h];
        let mut q = VecDeque::new();

        let push = |x: usize, y: usize, reachable: &mut [bool], q: &mut VecDeque<(usize, usize)>| {
            let idx = y * w + x;
            if !reachable[idx] && self.data[idx] < 128 {
                reachable[idx] = true;
                q.push_back((x, y));
            }
        };

        for x in 0..w {
            push(x, 0, &mut reachable, &mut q);
            push(x, h - 1, &mut reachable, &mut q);
        }
        for y in 1..h.saturating_sub(1) {
            push(0, y, &mut reachable, &mut q);
            push(w - 1, y, &mut reachable, &mut q);
        }

        while let Some((x, y)) = q.pop_front() {
            if x > 0 {
                push(x - 1, y, &mut reachable, &mut q);
            }
            if x + 1 < w {
                push(x + 1, y, &mut reachable, &mut q);
            }
            if y > 0 {
                push(x, y - 1, &mut reachable, &mut q);
            }
            if y + 1 < h {
                push(x, y + 1, &mut reachable, &mut q);
            }
        }

        for (v, &bg) in self.data.iter_mut().zip(reachable.iter()) {
            *v = if bg { 0 } else { 255 };
        }
    }

    /// Fast `O(width * height)` separable grayscale dilation (sliding-window
    /// maximum via monotonic deque) with independent horizontal (`rx`) and
    /// vertical (`ry`) radii in mask cells. Preserves smooth alpha edges while
    /// producing exact binary results on `0/255` masks.
    pub fn dilated_xy(&self, rx: u32, ry: u32) -> Self {
        if rx == 0 && ry == 0 {
            return self.clone();
        }
        let (w, h) = (self.width as usize, self.height as usize);
        let rx = (rx as usize).min(w);
        let ry = (ry as usize).min(h);

        let mut deque: VecDeque<(usize, u8)> = VecDeque::with_capacity(w.max(h));

        // Pass 1: horizontal 1D sliding window maximum.
        let horiz = if rx == 0 {
            self.data.clone()
        } else {
            let mut buf = vec![0u8; w * h];
            for y in 0..h {
                let row = y * w;
                deque.clear();
                let init_hi = rx.min(w - 1);
                for x in 0..=init_hi {
                    let v = self.data[row + x];
                    while deque.back().is_some_and(|&(_, bv)| bv <= v) {
                        deque.pop_back();
                    }
                    deque.push_back((x, v));
                }
                for x in 0..w {
                    if let Some(&(idx, _)) = deque.front()
                        && idx + rx < x
                    {
                        deque.pop_front();
                    }
                    buf[row + x] = deque.front().map_or(0, |&(_, v)| v);
                    let next = x + rx + 1;
                    if next < w {
                        let v = self.data[row + next];
                        while deque.back().is_some_and(|&(_, bv)| bv <= v) {
                            deque.pop_back();
                        }
                        deque.push_back((next, v));
                    }
                }
            }
            buf
        };

        if ry == 0 {
            return Self {
                width: self.width,
                height: self.height,
                data: horiz,
            };
        }

        // Pass 2: vertical 1D sliding window maximum.
        let mut out = vec![0u8; w * h];
        for x in 0..w {
            deque.clear();
            let init_hi = ry.min(h - 1);
            for y in 0..=init_hi {
                let v = horiz[y * w + x];
                while deque.back().is_some_and(|&(_, bv)| bv <= v) {
                    deque.pop_back();
                }
                deque.push_back((y, v));
            }
            for y in 0..h {
                if let Some(&(idx, _)) = deque.front()
                    && idx + ry < y
                {
                    deque.pop_front();
                }
                out[y * w + x] = deque.front().map_or(0, |&(_, v)| v);
                let next = y + ry + 1;
                if next < h {
                    let v = horiz[next * w + x];
                    while deque.back().is_some_and(|&(_, bv)| bv <= v) {
                        deque.pop_back();
                    }
                    deque.push_back((next, v));
                }
            }
        }
        Self {
            width: self.width,
            height: self.height,
            data: out,
        }
    }

    /// Returns a copy dilated by an exact Euclidean circular disk of `radius`
    /// cells in `O(width * height)` via separable 1D parabolic distance transform.
    pub fn dilated(&self, radius: u32) -> Self {
        if radius == 0 {
            return self.clone();
        }
        let (w, h) = (self.width as usize, self.height as usize);
        let inf = (w as f32).powi(2) + (h as f32).powi(2) + 1.0;
        let mut dist = vec![inf; w * h];
        let mut any_fg = false;
        for (d, &v) in dist.iter_mut().zip(self.data.iter()) {
            if v >= 128 {
                *d = 0.0;
                any_fg = true;
            }
        }
        if !any_fg {
            return Self {
                width: self.width,
                height: self.height,
                data: vec![0u8; w * h],
            };
        }

        let max_n = w.max(h);
        let mut v_idx = vec![0usize; max_n];
        let mut z = vec![0.0f32; max_n + 1];
        let mut line_in = vec![0.0f32; max_n];
        let mut line_out = vec![0.0f32; max_n];

        // Pass 1: horizontal 1D squared distance transform.
        for y in 0..h {
            let row = y * w;
            line_in[..w].copy_from_slice(&dist[row..row + w]);
            edt_1d(&line_in[..w], &mut line_out[..w], &mut v_idx, &mut z);
            dist[row..row + w].copy_from_slice(&line_out[..w]);
        }

        // Pass 2: vertical 1D squared distance transform.
        for x in 0..w {
            for y in 0..h {
                line_in[y] = dist[y * w + x];
            }
            edt_1d(&line_in[..h], &mut line_out[..h], &mut v_idx, &mut z);
            for y in 0..h {
                dist[y * w + x] = line_out[y];
            }
        }

        let r2 = (radius as f32) * (radius as f32) + 1e-4;
        let out = dist.into_iter().map(|d2| if d2 <= r2 { 255 } else { 0 }).collect();
        Self {
            width: self.width,
            height: self.height,
            data: out,
        }
    }

    /// In-place circular dilation by `radius` cells.
    pub fn dilate(&mut self, radius: u32) {
        if radius > 0 {
            *self = self.dilated(radius);
        }
    }

    /// Separable Gaussian smoothing of the mask in-place (`sigma` in mask cells)
    /// so bilinear upsampling recovers a smooth, stair-step-free contour curve.
    pub fn smooth(&mut self, sigma: f32) {
        if !sigma.is_finite() || sigma <= 0.0 {
            return;
        }
        let max_dim = self.width.max(self.height) as f32;
        let radius = (sigma * 3.0).ceil().min(max_dim) as usize;
        if radius == 0 {
            return;
        }
        let inv2s2 = 0.5 / (sigma * sigma);
        let mut kernel = Vec::with_capacity(radius * 2 + 1);
        let mut sum = 0.0f32;
        for i in -(radius as isize)..=(radius as isize) {
            let w = (-(i * i) as f32 * inv2s2).exp();
            kernel.push(w);
            sum += w;
        }
        for w in &mut kernel {
            *w /= sum;
        }

        let (w, h) = (self.width as usize, self.height as usize);
        let mut tmp = vec![0.0f32; w * h];

        // Horizontal pass.
        for y in 0..h {
            let row = y * w;
            for x in 0..w {
                let mut acc = 0.0f32;
                for (ki, &kw) in kernel.iter().enumerate() {
                    let sx = (x as isize + ki as isize - radius as isize).clamp(0, w as isize - 1) as usize;
                    acc += self.data[row + sx] as f32 * kw;
                }
                tmp[row + x] = acc;
            }
        }

        // Vertical pass.
        for y in 0..h {
            let row = y * w;
            for x in 0..w {
                let mut acc = 0.0f32;
                for (ki, &kw) in kernel.iter().enumerate() {
                    let sy = (y as isize + ki as isize - radius as isize).clamp(0, h as isize - 1) as usize;
                    acc += tmp[sy * w + x] * kw;
                }
                self.data[row + x] = acc.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Felzenszwalb-Huttenlocher `O(n)` 1D squared Euclidean distance transform.
fn edt_1d(f: &[f32], d: &mut [f32], v: &mut [usize], z: &mut [f32]) {
    let n = f.len();
    if n == 0 {
        return;
    }
    let mut k = 0usize;
    v[0] = 0;
    z[0] = f32::NEG_INFINITY;
    z[1] = f32::INFINITY;
    for q in 1..n {
        let fq = f[q];
        let qf = q as f32;
        loop {
            let vk = v[k];
            let vkf = vk as f32;
            let s = ((fq + qf * qf) - (f[vk] + vkf * vkf)) / (2.0 * (qf - vkf));
            if s <= z[k] {
                if k == 0 {
                    v[0] = q;
                    z[0] = f32::NEG_INFINITY;
                    z[1] = f32::INFINITY;
                    break;
                }
                k -= 1;
            } else {
                k += 1;
                v[k] = q;
                z[k] = s;
                z[k + 1] = f32::INFINITY;
                break;
            }
        }
    }
    let mut j = 0usize;
    for (q, out) in d.iter_mut().enumerate().take(n) {
        let qf = q as f32;
        while z[j + 1] < qf {
            j += 1;
        }
        let dx = qf - v[j] as f32;
        *out = dx * dx + f[v[j]];
    }
}

/// Bilinear RGB sample from `img` with border-clamping, returned in `[0, 1]`.
#[inline]
fn sample_rgb(img: &RgbImage, x: f32, y: f32) -> [f32; 3] {
    let (w, h) = (img.width() as i32, img.height() as i32);
    let xc = x.clamp(0.0, (w - 1) as f32);
    let yc = y.clamp(0.0, (h - 1) as f32);
    let x0 = xc.floor() as i32;
    let y0 = yc.floor() as i32;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = xc - x0 as f32;
    let fy = yc - y0 as f32;
    let p00 = img.get_pixel(x0 as u32, y0 as u32).0;
    let p10 = img.get_pixel(x1 as u32, y0 as u32).0;
    let p01 = img.get_pixel(x0 as u32, y1 as u32).0;
    let p11 = img.get_pixel(x1 as u32, y1 as u32).0;
    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;
    [0, 1, 2].map(|c| (p00[c] as f32 * w00 + p10[c] as f32 * w10 + p01[c] as f32 * w01 + p11[c] as f32 * w11) / 255.0)
}

/// Bilinear sample from a `[H, W]` probability map.
#[inline]
fn sample_prob(prob: &[f32], w: usize, h: usize, x: f32, y: f32) -> f32 {
    let xc = x.clamp(0.0, (w - 1) as f32);
    let yc = y.clamp(0.0, (h - 1) as f32);
    let x0 = xc.floor() as usize;
    let y0 = yc.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = xc - x0 as f32;
    let fy = yc - y0 as f32;
    let p00 = prob[y0 * w + x0];
    let p10 = prob[y0 * w + x1];
    let p01 = prob[y1 * w + x0];
    let p11 = prob[y1 * w + x1];
    p00 * (1.0 - fx) * (1.0 - fy) + p10 * fx * (1.0 - fy) + p01 * (1.0 - fx) * fy + p11 * fx * fy
}

/// Neural person contour segmenter backed by any [`Backend`] taking
/// `[1, 3, 256, 256]` RGB `[0, 1]` NCHW and returning `[1, 1, H, W]` or
/// `[1, H, W, 1]` foreground probabilities in `[0, 1]`.
pub struct PersonSegmenter {
    backend: Box<dyn Backend>,
}

impl PersonSegmenter {
    pub fn new(backend: Box<dyn Backend>) -> Self {
        Self { backend }
    }

    /// Segments the person inside `obb` and returns a privacy-safe silhouette
    /// [`RegionMask`] in `obb`'s unpadded local coordinates, or `None` when the
    /// box is too small or segmentation fails coverage sanity bounds.
    pub fn segment(&mut self, img: &RgbImage, obb: &Obb) -> Result<Option<RegionMask>> {
        let (bw, bh) = obb.size();
        if bw < 20.0 || bh < 20.0 || img.width() == 0 || img.height() == 0 {
            return Ok(None);
        }
        let (cx, cy) = obb.center();
        let (sin, cos) = obb.angle.sin_cos();
        let scale = 1.0 + 2.0 * CONTEXT_MARGIN;
        let cw = bw * scale;
        let ch = bh * scale;

        let mut input = Array4::<f32>::zeros((1, 3, SEG_INPUT_SIZE, SEG_INPUT_SIZE));
        let plane = SEG_INPUT_SIZE * SEG_INPUT_SIZE;
        let raw = input.as_slice_mut().expect("standard layout");
        let (r_plane, gb) = raw.split_at_mut(plane);
        let (g_plane, b_plane) = gb.split_at_mut(plane);

        for iy in 0..SEG_INPUT_SIZE {
            let v = (iy as f32 + 0.5) / SEG_INPUT_SIZE as f32 - 0.5;
            let ly = v * ch;
            for ix in 0..SEG_INPUT_SIZE {
                let u = (ix as f32 + 0.5) / SEG_INPUT_SIZE as f32 - 0.5;
                let lx = u * cw;
                let wx = cx + lx * cos - ly * sin - 0.5;
                let wy = cy + lx * sin + ly * cos - 0.5;
                let [r, g, b] = sample_rgb(img, wx, wy);
                let idx = iy * SEG_INPUT_SIZE + ix;
                r_plane[idx] = r;
                g_plane[idx] = g;
                b_plane[idx] = b;
            }
        }

        let out = self.backend.run(input.view())?;
        let first = out
            .outputs
            .first()
            .ok_or_else(|| Error::Shape("person segmenter: missing output tensor".into()))?;
        let shape = first.shape();
        let (oh, ow, prob): (usize, usize, Vec<f32>) = match shape {
            [1, 1, h, w] => (*h, *w, first.iter().copied().collect()),
            [1, h, w, 1] => (*h, *w, first.iter().copied().collect()),
            _ => {
                return Err(Error::Shape(format!(
                    "person segmenter: unexpected output shape {shape:?}"
                )));
            }
        };

        // Crop back the inner OBB region [CONTEXT_MARGIN/scale, 1 - CONTEXT_MARGIN/scale].
        let margin_frac = CONTEXT_MARGIN / scale;
        let inner_frac = 1.0 / scale;
        let mw = MASK_SIZE as usize;
        let mh = MASK_SIZE as usize;
        let mut data = vec![0u8; mw * mh];
        for my in 0..mh {
            let v = margin_frac + ((my as f32 + 0.5) / mh as f32) * inner_frac;
            let py = v * oh as f32 - 0.5;
            for mx in 0..mw {
                let u = margin_frac + ((mx as f32 + 0.5) / mw as f32) * inner_frac;
                let px = u * ow as f32 - 0.5;
                if sample_prob(&prob, ow, oh, px, py) >= FG_THRESHOLD {
                    data[my * mw + mx] = 255;
                }
            }
        }

        let mut mask = RegionMask::new(MASK_SIZE, MASK_SIZE, data).expect("valid fixed dimensions");
        mask.fill_holes();
        mask.dilate(SAFETY_DILATE);
        let cov = mask.coverage_ratio();
        if !(MIN_COVERAGE..=MAX_COVERAGE).contains(&cov) {
            return Ok(None);
        }
        mask.smooth(EDGE_SMOOTH_SIGMA);
        Ok(Some(mask))
    }
}

#[cfg(test)]
mod tests {
    use ndarray::{ArrayD, ArrayView4, IxDyn};

    use super::*;
    use crate::RawOutput;

    struct DummySegBackend {
        radius_frac: f32,
    }

    impl Backend for DummySegBackend {
        fn name(&self) -> String {
            "dummy-seg".into()
        }

        fn run(&mut self, input: ArrayView4<'_, f32>) -> Result<RawOutput> {
            assert_eq!(input.shape(), &[1, 3, SEG_INPUT_SIZE, SEG_INPUT_SIZE]);
            let mut out = vec![0.0f32; SEG_INPUT_SIZE * SEG_INPUT_SIZE];
            let c = SEG_INPUT_SIZE as f32 * 0.5;
            let r = SEG_INPUT_SIZE as f32 * self.radius_frac;
            for y in 0..SEG_INPUT_SIZE {
                for x in 0..SEG_INPUT_SIZE {
                    let dx = x as f32 + 0.5 - c;
                    let dy = y as f32 + 0.5 - c;
                    if dx * dx + dy * dy <= r * r {
                        out[y * SEG_INPUT_SIZE + x] = 0.9;
                    }
                }
            }
            let arr = ArrayD::from_shape_vec(IxDyn(&[1, 1, SEG_INPUT_SIZE, SEG_INPUT_SIZE]), out).unwrap();
            Ok(RawOutput { outputs: vec![arr] })
        }
    }

    #[test]
    fn fill_holes_closes_interior_gap_only() {
        let mut data = vec![0u8; 49];
        for y in 1..6 {
            for x in 1..6 {
                if x == 1 || x == 5 || y == 1 || y == 5 {
                    data[y * 7 + x] = 255;
                }
            }
        }
        let mut mask = RegionMask::new(7, 7, data).unwrap();
        assert!(!mask.contains_uv(0.5, 0.5));
        mask.fill_holes();
        assert!(mask.contains_uv(0.5, 0.5));
        assert!(!mask.contains_uv(0.05, 0.05));
    }

    #[test]
    fn dilate_and_separable_dilated_xy_work_cleanly() {
        let idx = |y: usize, x: usize| y * 5 + x;
        let mut data = vec![0u8; 25];
        data[idx(2, 2)] = 255;
        let m = RegionMask::new(5, 5, data).unwrap();
        let disk = m.dilated(1);
        assert_eq!(disk.data().iter().filter(|&&v| v == 255).count(), 5);
        assert_eq!(disk.data()[idx(1, 2)], 255);
        assert_eq!(disk.data()[idx(1, 1)], 0);

        let rect = m.dilated_xy(2, 1);
        // 5 cols (0..=4) x 3 rows (1..=3) = 15 cells
        assert_eq!(rect.data().iter().filter(|&&v| v == 255).count(), 15);
        assert_eq!(rect.data()[idx(0, 2)], 0);
        assert_eq!(rect.data()[idx(1, 0)], 255);
    }

    #[test]
    fn segmenter_extracts_silhouette_and_guards_coverage() {
        let img = RgbImage::new(200, 200);
        let obb = Obb::new([40.0, 20.0, 160.0, 180.0], 0.25);

        let mut seg = PersonSegmenter::new(Box::new(DummySegBackend { radius_frac: 0.25 }));
        let mask = seg.segment(&img, &obb).unwrap().expect("expected valid mask");
        assert_eq!((mask.width(), mask.height()), (MASK_SIZE, MASK_SIZE));
        assert!(mask.contains_uv(0.5, 0.5));
        assert!(!mask.contains_uv(0.02, 0.02));
        assert!(mask.fg_bounds_uv().is_some());

        let mut empty = PersonSegmenter::new(Box::new(DummySegBackend { radius_frac: 0.01 }));
        assert!(empty.segment(&img, &obb).unwrap().is_none());

        let mut full = PersonSegmenter::new(Box::new(DummySegBackend { radius_frac: 0.9 }));
        assert!(full.segment(&img, &obb).unwrap().is_none());
    }

    #[test]
    fn large_radius_dilation_is_circular_and_smooth_produces_aa_ramp() {
        let mut data = vec![0u8; 31 * 31];
        data[15 * 31 + 15] = 255;
        let m = RegionMask::new(31, 31, data).unwrap();
        let disk = m.dilated(6);
        // Axial distance 6 is inside; diagonal (5, 5) has dist sqrt(50) > 6 -> outside (true circle, not square).
        assert_eq!(disk.data()[15 * 31 + 21], 255);
        assert_eq!(disk.data()[20 * 31 + 20], 0);
        // Diagonal (4, 4) has dist sqrt(32) <= 6 -> inside.
        assert_eq!(disk.data()[19 * 31 + 19], 255);

        let mut smoothed = disk.clone();
        smoothed.smooth(1.6);
        // Center stays solidly opaque; boundary gets intermediate smooth alpha values.
        assert_eq!(smoothed.data()[15 * 31 + 15], 255);
        assert!(smoothed.data().iter().any(|&v| v > 20 && v < 235));
        // Grayscale dilated_xy preserves smooth alpha values without binarizing.
        let grown = smoothed.dilated_xy(1, 1);
        assert!(grown.data().iter().any(|&v| v > 20 && v < 235));

        // Empty mask stays all-zero even when radius exceeds the mask diagonal.
        let empty = RegionMask::new(4, 4, vec![0u8; 16]).unwrap();
        let empty_dilated = empty.dilated(10);
        assert!(empty_dilated.data().iter().all(|&v| v == 0));

        // Non-finite sigmas are safely ignored without panicking or allocating.
        let mut non_finite = empty;
        non_finite.smooth(f32::INFINITY);
        non_finite.smooth(f32::NAN);
        assert!(non_finite.data().iter().all(|&v| v == 0));
    }
}
