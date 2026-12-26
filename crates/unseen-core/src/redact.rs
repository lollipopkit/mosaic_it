use image::{Rgb, RgbImage};
use rand::rngs::SmallRng;
use rand::{RngExt, SeedableRng};
use serde::Serialize;

use crate::{Candidates, DetectOptions, Detection, Detector, Obb, RegionMask, Result, Selection, obb_coverage};

/// One region to redact: an oriented box plus an optional silhouette
/// [`RegionMask`] in the box's local `[0, 1] x [0, 1]` coordinates.
#[derive(Debug, Clone)]
pub struct RedactRegion {
    pub obb: Obb,
    pub mask: Option<RegionMask>,
}

impl RedactRegion {
    pub fn from_obb(obb: Obb) -> Self {
        Self { obb, mask: None }
    }

    pub fn with_mask(obb: Obb, mask: Option<RegionMask>) -> Self {
        Self { obb, mask }
    }
}

/// How a region is hidden. No style reads the original pixels inside the
/// region, so nothing inside can be recovered by de-pixelisation or
/// de-blurring; styles that match their surroundings sample only a ring of
/// pixels outside it.
#[derive(Debug, Clone, Copy)]
pub enum RedactStyle {
    Solid(Rgb<u8>),
    /// Mean colour of the ring around the region: blends into the background.
    Surround,
    /// Grey mosaic, a pattern derived from the block position only. `size`
    /// 0 picks a block size from the region's height.
    Blocks {
        size: u32,
    },
    /// Colour mosaic: each block takes a colour sampled from the ring around
    /// the region, from `seed`. `size` as for [`RedactStyle::Blocks`].
    Tinted {
        size: u32,
        seed: u64,
    },
    /// Random grey noise from `seed`.
    Noise {
        seed: u64,
    },
}

impl RedactStyle {
    /// Noise with a fresh seed from the OS.
    pub fn random_noise() -> Self {
        RedactStyle::Noise { seed: rand::random() }
    }

    /// Colour mosaic with a fresh seed from the OS.
    pub fn random_tinted() -> Self {
        RedactStyle::Tinted {
            size: 0,
            seed: rand::random(),
        }
    }
}

/// Width in pixels of the ring sampled around a region.
const RING: u32 = 4;

/// Pixel rectangle `[x0, y0, x1, y1)` for an axis-aligned box; empty for an
/// inverted box (or one a negative `pad` inverts).
fn rect(b: &[f32; 4], pad: f32, w: u32, h: u32) -> [u32; 4] {
    let x0 = (b[0] - pad).floor().clamp(0.0, w as f32) as u32;
    let y0 = (b[1] - pad).floor().clamp(0.0, h as f32) as u32;
    let x1 = (b[2] + pad).ceil().clamp(0.0, w as f32) as u32;
    let y1 = (b[3] + pad).ceil().clamp(0.0, h as f32) as u32;
    [x0, y0, x1.max(x0), y1.max(y0)]
}

/// Rasterisation geometry for one padded oriented box (and optional silhouette mask).
#[derive(Debug, Clone)]
struct RegionGeom {
    /// Clamped integer AABB `[x0, y0, x1, y1)` in image pixels.
    aabb: [u32; 4],
    /// Padded OBB centre and half-extents (for rasterisation & mosaic grid).
    cx: f32,
    cy: f32,
    hw: f32,
    hh: f32,
    /// Original unpadded, uncropped OBB centre and half-extents — exact
    /// coordinate frame for `mask` so border clipping and `pad` never shift or
    /// stretch a segmented silhouette.
    orig_cx: f32,
    orig_cy: f32,
    orig_hw: f32,
    orig_hh: f32,
    pad: f32,
    cos: f32,
    sin: f32,
    axis_aligned: bool,
    /// Original (or `pad`-dilated) silhouette mask in the unpadded OBB frame.
    mask: Option<RegionMask>,
    /// Mask dilated further by [`RING`] in mask cells, for `O(1)` silhouette-ring checks.
    ring_mask: Option<RegionMask>,
    /// Anti-aliasing smoothstep band width in mask-alpha units (`[0.5 - aa_band, 0.5]`),
    /// calibrated to ~1.5 screen pixels so silhouette edges stay crisp and stair-step-free
    /// while keeping every `contains_px` interior pixel 100% opaque.
    aa_band: f32,
}

impl RegionGeom {
    #[cfg(test)]
    fn from_obb(obb: &Obb, pad: f32, w: u32, h: u32) -> Self {
        Self::from_region(&RedactRegion::from_obb(*obb), pad, w, h)
    }

    fn from_region(region: &RedactRegion, pad: f32, w: u32, h: u32) -> Self {
        let obb = &region.obb;
        let (orig_cx, orig_cy) = obb.center();
        let (orig_bw, orig_bh) = obb.size();
        let (orig_hw, orig_hh) = (orig_bw * 0.5, orig_bh * 0.5);
        let mut g = if obb.is_axis_aligned() {
            let r = rect(&obb.bbox, pad, w, h);
            Self {
                aabb: r,
                cx: (r[0] + r[2]) as f32 * 0.5,
                cy: (r[1] + r[3]) as f32 * 0.5,
                hw: (r[2] - r[0]) as f32 * 0.5,
                hh: (r[3] - r[1]) as f32 * 0.5,
                orig_cx,
                orig_cy,
                orig_hw,
                orig_hh,
                pad,
                cos: 1.0,
                sin: 0.0,
                axis_aligned: true,
                mask: None,
                ring_mask: None,
                aa_band: 0.0,
            }
        } else {
            let padded = obb.padded(pad);
            let (bw, bh) = padded.size();
            if bw <= 0.0 || bh <= 0.0 {
                return Self {
                    aabb: [0, 0, 0, 0],
                    cx: 0.0,
                    cy: 0.0,
                    hw: 0.0,
                    hh: 0.0,
                    orig_cx,
                    orig_cy,
                    orig_hw,
                    orig_hh,
                    pad,
                    cos: 1.0,
                    sin: 0.0,
                    axis_aligned: false,
                    mask: None,
                    ring_mask: None,
                    aa_band: 0.0,
                };
            }
            let (cx, cy) = padded.center();
            let (sin, cos) = obb.angle.sin_cos();
            let ab = padded.aabb();
            let x0 = ab[0].floor().clamp(0.0, w as f32) as u32;
            let y0 = ab[1].floor().clamp(0.0, h as f32) as u32;
            let x1 = ab[2].ceil().clamp(0.0, w as f32) as u32;
            let y1 = ab[3].ceil().clamp(0.0, h as f32) as u32;
            Self {
                aabb: [x0, y0, x1.max(x0), y1.max(y0)],
                cx,
                cy,
                hw: bw * 0.5,
                hh: bh * 0.5,
                orig_cx,
                orig_cy,
                orig_hw,
                orig_hh,
                pad,
                cos,
                sin,
                axis_aligned: false,
                mask: None,
                ring_mask: None,
                aa_band: 0.0,
            }
        };
        if let Some(m) = &region.mask
            && !g.is_empty()
            && orig_bw > 0.0
            && orig_bh > 0.0
        {
            // Fold positive `pad` into mask-space dilation along each axis independently
            // so the silhouette stays locked to the uncropped original OBB coordinates.
            let (pad_rx, pad_ry) = if pad > 0.0 {
                (
                    ((pad * m.width() as f32) / orig_bw).ceil().clamp(1.0, 16.0) as u32,
                    ((pad * m.height() as f32) / orig_bh).ceil().clamp(1.0, 16.0) as u32,
                )
            } else {
                (0, 0)
            };
            let eff = if pad_rx > 0 || pad_ry > 0 {
                m.dilated_xy(pad_rx, pad_ry)
            } else {
                m.clone()
            };
            let ring_rx = ((RING as f32 * m.width() as f32) / orig_bw).ceil().clamp(1.0, 16.0) as u32;
            let ring_ry = ((RING as f32 * m.height() as f32) / orig_bh).ceil().clamp(1.0, 16.0) as u32;
            let du = m.width() as f32 / orig_bw;
            let dv = m.height() as f32 / orig_bh;
            g.aa_band = (0.45 * (du * dv).sqrt()).clamp(0.03, 0.35);
            g.ring_mask = Some(eff.dilated_xy(ring_rx, ring_ry));
            g.mask = Some(eff);
        }
        g
    }

    fn is_empty(&self) -> bool {
        self.aabb[0] >= self.aabb[2] || self.aabb[1] >= self.aabb[3]
    }

    #[inline]
    fn local(&self, x: u32, y: u32) -> (f32, f32) {
        let dx = x as f32 + 0.5 - self.cx;
        let dy = y as f32 + 0.5 - self.cy;
        (dx * self.cos + dy * self.sin, -dx * self.sin + dy * self.cos)
    }

    #[inline]
    fn orig_local(&self, x: u32, y: u32) -> (f32, f32) {
        let dx = x as f32 + 0.5 - self.orig_cx;
        let dy = y as f32 + 0.5 - self.orig_cy;
        if self.axis_aligned {
            (dx, dy)
        } else {
            (dx * self.cos + dy * self.sin, -dx * self.sin + dy * self.cos)
        }
    }

    /// Projects image pixel `(x, y)` into normalised local mask coordinates
    /// `(u, v) in [0, 1]^2` if it falls within the padded OBB bounds.
    #[inline]
    fn mask_uv(&self, x: u32, y: u32) -> Option<(f32, f32)> {
        if self.axis_aligned {
            if !(x >= self.aabb[0] && x < self.aabb[2] && y >= self.aabb[1] && y < self.aabb[3]) {
                return None;
            }
        } else {
            let (lx, ly) = self.local(x, y);
            if lx.abs() > self.hw || ly.abs() > self.hh {
                return None;
            }
        }
        let (ox, oy) = self.orig_local(x, y);
        let lim_x = self.orig_hw + self.pad.max(0.0);
        let lim_y = self.orig_hh + self.pad.max(0.0);
        if ox.abs() > lim_x || oy.abs() > lim_y {
            return None;
        }
        let u = ((ox + self.orig_hw) / (2.0 * self.orig_hw)).clamp(0.0, 1.0);
        let v = ((oy + self.orig_hh) / (2.0 * self.orig_hh)).clamp(0.0, 1.0);
        Some((u, v))
    }

    /// Anti-aliased coverage in `[0.0, 1.0]` for image pixel `(x, y)`.
    ///
    /// For ordinary (unmasked) boxes this is binary `0.0` or `1.0`. For
    /// contour-masked regions, every interior pixel (`contains_px == true`,
    /// `sample_uv >= 0.5`) returns `1.0` (100% opaque, zero source bleed),
    /// while a ~1.5-pixel screen-space band just outside the safety halo ramps
    /// smoothly via cubic Hermite `smoothstep` to eliminate jagged edges.
    #[inline]
    fn coverage_px(&self, x: u32, y: u32) -> f32 {
        let Some(m) = &self.mask else {
            return if self.contains_px(x, y) { 1.0 } else { 0.0 };
        };
        let Some((u, v)) = self.mask_uv(x, y) else {
            return 0.0;
        };
        let val = m.sample_uv(u, v);
        if val >= 0.5 {
            return 1.0;
        }
        let lo = 0.5 - self.aa_band;
        if val <= lo {
            return 0.0;
        }
        let t = (val - lo) / self.aa_band;
        t * t * (3.0 - 2.0 * t)
    }

    #[inline]
    fn contains_px(&self, x: u32, y: u32) -> bool {
        if let Some(m) = &self.mask {
            return self.mask_uv(x, y).is_some_and(|(u, v)| m.contains_uv(u, v));
        }
        if self.axis_aligned {
            return x >= self.aabb[0] && x < self.aabb[2] && y >= self.aabb[1] && y < self.aabb[3];
        }
        let (lx, ly) = self.local(x, y);
        lx.abs() <= self.hw && ly.abs() <= self.hh
    }

    #[inline]
    fn in_mask_ring(&self, x: u32, y: u32) -> bool {
        let Some(rm) = &self.ring_mask else {
            return false;
        };
        let (ox, oy) = self.orig_local(x, y);
        let lim_x = self.orig_hw + self.pad.max(0.0) + RING as f32;
        let lim_y = self.orig_hh + self.pad.max(0.0) + RING as f32;
        if ox.abs() > lim_x || oy.abs() > lim_y {
            return false;
        }
        let u = ((ox + self.orig_hw) / (2.0 * self.orig_hw)).clamp(0.0, 1.0);
        let v = ((oy + self.orig_hh) / (2.0 * self.orig_hh)).clamp(0.0, 1.0);
        rm.contains_uv(u, v)
    }

    /// Oriented bounding box tightly wrapping the foreground cells of `mask`
    /// in image pixels, if this region carries a non-empty contour mask.
    fn silhouette_obb(&self) -> Option<Obb> {
        let m = self.mask.as_ref()?;
        let [u0, v0, u1, v1] = m.fg_bounds_uv()?;
        let lx0 = (u0 - 0.5) * 2.0 * self.orig_hw;
        let lx1 = (u1 - 0.5) * 2.0 * self.orig_hw;
        let ly0 = (v0 - 0.5) * 2.0 * self.orig_hh;
        let ly1 = (v1 - 0.5) * 2.0 * self.orig_hh;
        let lcx = 0.5 * (lx0 + lx1);
        let lcy = 0.5 * (ly0 + ly1);
        let sw = (lx1 - lx0).max(1.0);
        let sh = (ly1 - ly0).max(1.0);
        let wcx = self.orig_cx + lcx * self.cos - lcy * self.sin;
        let wcy = self.orig_cy + lcx * self.sin + lcy * self.cos;
        let angle = if self.axis_aligned {
            0.0
        } else {
            self.sin.atan2(self.cos)
        };
        Some(Obb::new(
            [wcx - sw * 0.5, wcy - sh * 0.5, wcx + sw * 0.5, wcy + sh * 0.5],
            angle,
        ))
    }

    /// Approximate padded `(width, height)` in the region's own frame.
    fn local_dims(&self) -> (u32, u32) {
        if self.axis_aligned {
            (self.aabb[2] - self.aabb[0], self.aabb[3] - self.aabb[1])
        } else {
            (
                (2.0 * self.hw).ceil().max(0.0) as u32,
                (2.0 * self.hh).ceil().max(0.0) as u32,
            )
        }
    }
}

/// Pixels in a ring of [`RING`] around `g`, strictly outside `g` and outside
/// every other redacted region in `all_regions` so adjacent or overlapping
/// boxes never leak private pixels into a neighbour's fill.
fn ring(img: &RgbImage, g: &RegionGeom, all_regions: &[RegionGeom]) -> Vec<Rgb<u8>> {
    if g.is_empty() {
        return Vec::new();
    }
    let (w, h) = img.dimensions();
    let [x0, y0, x1, y1] = g.aabb;
    // A rotated box's outer ring extends up to RING * (|cos| + |sin|) along image axes.
    let pad = if g.axis_aligned {
        RING
    } else {
        ((RING as f32) * (g.cos.abs() + g.sin.abs())).ceil() as u32
    };
    let (ox0, oy0) = (x0.saturating_sub(pad), y0.saturating_sub(pad));
    let (ox1, oy1) = ((x1 + pad).min(w), (y1 + pad).min(h));
    let mut v = Vec::new();
    let r_f = RING as f32;
    for y in oy0..oy1 {
        for x in ox0..ox1 {
            let in_ring = if g.mask.is_some() {
                !g.contains_px(x, y) && g.in_mask_ring(x, y)
            } else if g.axis_aligned {
                !(x >= x0 && x < x1 && y >= y0 && y < y1)
            } else {
                let (lx, ly) = g.local(x, y);
                let inside = lx.abs() <= g.hw && ly.abs() <= g.hh;
                !inside && lx.abs() <= g.hw + r_f && ly.abs() <= g.hh + r_f
            };
            if in_ring && !all_regions.iter().any(|other| other.contains_px(x, y)) {
                v.push(*img.get_pixel(x, y));
            }
        }
    }
    v
}

fn mean(px: &[Rgb<u8>]) -> Rgb<u8> {
    if px.is_empty() {
        return Rgb([128, 128, 128]);
    }
    let mut s = [0u64; 3];
    for p in px {
        for c in 0..3 {
            s[c] += p[c] as u64;
        }
    }
    let n = px.len() as u64;
    Rgb(s.map(|v| (v / n) as u8))
}

/// Block edge for a mosaic: `size`, or a third of the region's height.
fn block(size: u32, g: &RegionGeom) -> u32 {
    if size > 0 {
        size
    } else {
        (g.local_dims().1 / 3).clamp(4, 48)
    }
}

/// Where [`draw`] puts each region's pixels.
trait Canvas {
    /// Sets every inside pixel of `g` to `f(x, y)` (image coordinates), row by row.
    fn paint(&mut self, g: &RegionGeom, f: impl FnMut(u32, u32) -> Rgb<u8>);
}

impl Canvas for RgbImage {
    fn paint(&mut self, g: &RegionGeom, mut f: impl FnMut(u32, u32) -> Rgb<u8>) {
        let [x0, y0, x1, y1] = g.aabb;
        let stride = self.width() as usize * 3;
        let buf: &mut [u8] = self;
        for y in y0..y1 {
            let row = &mut buf[y as usize * stride..][x0 as usize * 3..x1 as usize * 3];
            for (x, p) in (x0..).zip(row.as_chunks_mut::<3>().0) {
                let alpha = g.coverage_px(x, y);
                if alpha >= 1.0 {
                    *p = f(x, y).0;
                } else if alpha > 0.0 {
                    let fg = f(x, y).0;
                    let inv = 1.0 - alpha;
                    for c in 0..3 {
                        p[c] = (fg[c] as f32 * alpha + p[c] as f32 * inv + 0.5) as u8;
                    }
                }
            }
        }
    }
}

/// Each box's AABB rectangle and the RGBA pixels drawn there (alpha 0 outside a
/// rotated or contour-masked box, anti-aliased along contour edges), in drawing order.
#[derive(Default)]
struct Fills(Vec<([u32; 4], Vec<u8>)>);

impl Canvas for Fills {
    fn paint(&mut self, g: &RegionGeom, mut f: impl FnMut(u32, u32) -> Rgb<u8>) {
        let [x0, y0, x1, y1] = g.aabb;
        let mut px = Vec::with_capacity(((x1 - x0) * (y1 - y0) * 4) as usize);
        for y in y0..y1 {
            for x in x0..x1 {
                let alpha = g.coverage_px(x, y);
                if alpha > 0.0 {
                    let [r, g_c, b] = f(x, y).0;
                    let a = (alpha * 255.0 + 0.5).clamp(1.0, 255.0) as u8;
                    px.extend_from_slice(&[r, g_c, b, a]);
                } else {
                    px.extend_from_slice(&[0, 0, 0, 0]);
                }
            }
        }
        self.0.push((g.aabb, px));
    }
}

/// The geometry of each region, grown by `pad` pixels, and the ring `style`
/// samples around it. Rings are sampled before any region is drawn, so one
/// region never takes its colours from a neighbour already redacted.
fn regions(img: &RgbImage, items: &[RedactRegion], pad: f32, style: RedactStyle) -> Vec<(RegionGeom, Vec<Rgb<u8>>)> {
    let (w, h) = img.dimensions();
    let geoms: Vec<RegionGeom> = items.iter().map(|r| RegionGeom::from_region(r, pad, w, h)).collect();
    let sample = matches!(style, RedactStyle::Surround | RedactStyle::Tinted { .. });
    let rings: Vec<Vec<Rgb<u8>>> = geoms
        .iter()
        .map(|g| if sample { ring(img, g, &geoms) } else { Vec::new() })
        .collect();
    geoms.into_iter().zip(rings).collect()
}

/// Draws each of `regions` in order.
fn draw(regions: &[(RegionGeom, Vec<Rgb<u8>>)], style: RedactStyle, canvas: &mut impl Canvas) {
    let mut rng = match style {
        RedactStyle::Noise { seed } | RedactStyle::Tinted { seed, .. } => Some(SmallRng::seed_from_u64(seed)),
        _ => None,
    };
    for (g, ring) in regions {
        let [x0, y0, x1, y1] = g.aabb;
        match style {
            RedactStyle::Solid(c) => canvas.paint(g, |_, _| c),
            RedactStyle::Surround => {
                let c = mean(ring);
                canvas.paint(g, |_, _| c)
            }
            RedactStyle::Blocks { size } => {
                let s = block(size, g);
                if g.axis_aligned {
                    canvas.paint(g, |x, y| {
                        let v = 96 + (((x / s) * 31 + (y / s) * 17) % 5) as u8 * 16;
                        Rgb([v, v, v])
                    })
                } else {
                    let sf = s as f32;
                    canvas.paint(g, |x, y| {
                        let (lx, ly) = g.local(x, y);
                        let bx = ((lx + g.hw) / sf).floor().max(0.0) as u32;
                        let by = ((ly + g.hh) / sf).floor().max(0.0) as u32;
                        let v = 96 + ((bx * 31 + by * 17) % 5) as u8 * 16;
                        Rgb([v, v, v])
                    })
                }
            }
            RedactStyle::Tinted { size, .. } => {
                let s = block(size, g);
                let rng = rng.as_mut().expect("seeded above");
                let base = mean(ring);
                let (lw, lh) = if g.axis_aligned {
                    (x1 - x0, y1 - y0)
                } else {
                    g.local_dims()
                };
                let (bw, bh) = (lw.div_ceil(s), lh.div_ceil(s));
                let colours: Vec<Rgb<u8>> = (0..bw * bh)
                    .map(|_| {
                        let p = if ring.is_empty() {
                            base
                        } else {
                            ring[rng.random_range(0..ring.len())]
                        };
                        // Pull towards the mean so blocks read as one patch.
                        Rgb([0, 1, 2].map(|c| ((p[c] as u16 + base[c] as u16 * 2) / 3) as u8))
                    })
                    .collect();
                if g.axis_aligned {
                    canvas.paint(g, |x, y| colours[(((y - y0) / s) * bw + (x - x0) / s) as usize])
                } else {
                    let sf = s as f32;
                    let (mw, mh) = (bw.saturating_sub(1), bh.saturating_sub(1));
                    canvas.paint(g, |x, y| {
                        let (lx, ly) = g.local(x, y);
                        let bx = (((lx + g.hw) / sf).floor().max(0.0) as u32).min(mw);
                        let by = (((ly + g.hh) / sf).floor().max(0.0) as u32).min(mh);
                        colours[(by * bw + bx) as usize]
                    })
                }
            }
            RedactStyle::Noise { .. } => {
                let rng = rng.as_mut().expect("seeded above");
                canvas.paint(g, |_, _| {
                    let v: u8 = rng.random();
                    Rgb([v, v, v])
                })
            }
        }
    }
}

/// Copies opaque pixels of RGBA `src` covering `sr` that fall inside RGBA `dst`
/// covering `dr`, only over pixels where `dst` is already opaque (so each
/// patch keeps its own rotated silhouette while showing later overlaps).
fn blit(dst: &mut [u8], dr: [u32; 4], src: &[u8], sr: [u32; 4]) {
    let (x0, x1) = (dr[0].max(sr[0]), dr[2].min(sr[2]));
    let (y0, y1) = (dr[1].max(sr[1]), dr[3].min(sr[3]));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let (dw, sw) = ((dr[2] - dr[0]) as usize * 4, (sr[2] - sr[0]) as usize * 4);
    for y in y0..y1 {
        let d_row = (y - dr[1]) as usize * dw + (x0 - dr[0]) as usize * 4;
        let s_row = (y - sr[1]) as usize * sw + (x0 - sr[0]) as usize * 4;
        for px in 0..(x1 - x0) as usize {
            let d = d_row + px * 4;
            let s = s_row + px * 4;
            let sa = src[s + 3];
            let da = dst[d + 3];
            if sa != 0 && da != 0 {
                if sa == 255 {
                    dst[d..d + 3].copy_from_slice(&src[s..s + 3]);
                } else {
                    let a = sa as f32 / 255.0;
                    let inv = 1.0 - a;
                    for c in 0..3 {
                        dst[d + c] = (src[s + c] as f32 * a + dst[d + c] as f32 * inv + 0.5) as u8;
                    }
                }
            }
        }
    }
}

/// Overwrites each oriented box, grown by `pad` pixels, in place.
pub fn redact(img: &mut RgbImage, boxes: &[Obb], pad: f32, style: RedactStyle) {
    let items: Vec<RedactRegion> = boxes.iter().copied().map(RedactRegion::from_obb).collect();
    redact_masked(img, &items, pad, style);
}

/// Overwrites each region (oriented box, optionally clipped to a silhouette
/// [`RegionMask`]), grown by `pad` pixels, in place.
pub fn redact_masked(img: &mut RgbImage, items: &[RedactRegion], pad: f32, style: RedactStyle) {
    let regions = regions(img, items, pad, style);
    draw(&regions, style, img);
}

/// A redacted region for previews: its AABB rectangle and RGBA pixels
/// (alpha 0 outside a rotated or contour-masked region).
pub struct Patch {
    pub rect: [u32; 4],
    pub rgba: Vec<u8>,
}

/// What [`redact`] would draw for each box (including overlapping boxes drawn
/// over it), without copying the image.
pub fn redaction_patches(img: &RgbImage, boxes: &[Obb], pad: f32, style: RedactStyle) -> Vec<Patch> {
    let items: Vec<RedactRegion> = boxes.iter().copied().map(RedactRegion::from_obb).collect();
    redaction_patches_masked(img, &items, pad, style)
}

/// What [`redact_masked`] would draw for each region (including contour masks
/// and overlapping regions drawn over it), without copying the image.
pub fn redaction_patches_masked(img: &RgbImage, items: &[RedactRegion], pad: f32, style: RedactStyle) -> Vec<Patch> {
    let mut fills = Fills::default();
    draw(&regions(img, items, pad, style), style, &mut fills);
    let mut fills = fills.0;
    for i in 0..fills.len() {
        let (head, later) = fills.split_at_mut(i + 1);
        let (r, px) = &mut head[i];
        for (o, top) in later.iter() {
            blit(px, *r, top, *o);
        }
    }
    fills.into_iter().map(|(rect, rgba)| Patch { rect, rgba }).collect()
}

/// Result of the pre-export self-check.
#[derive(Debug, Serialize)]
pub struct ExportCheck {
    /// Pre-selected detections on the output that are not inside a redacted
    /// region: something private may still be visible.
    pub surviving: Vec<Detection>,
    /// Indices of boxes whose output pixels correlate with the source pixels.
    pub correlated: Vec<usize>,
}

impl ExportCheck {
    pub fn passed(&self) -> bool {
        self.surviving.is_empty() && self.correlated.is_empty()
    }
}

/// Correlation above this between source and output luma in a box fails the
/// check. Independent fills land near 0.
const MAX_CORRELATION: f64 = 0.2;

/// Correlation of an independent fill over `n` independent units has a
/// standard deviation of about 1/sqrt(n); a box fails only beyond this many
/// of them, so mosaics with few blocks do not fail by chance.
const SIGMAS: f64 = 4.0;

/// Independent units a style draws in `g`: blocks for mosaics, pixels else.
fn units(style: RedactStyle, g: &RegionGeom) -> f64 {
    let (w, h) = g.local_dims();
    let cov = g.mask.as_ref().map_or(1.0, |m| m.coverage_ratio().max(0.05) as f64);
    let raw = match style {
        RedactStyle::Blocks { size } | RedactStyle::Tinted { size, .. } => {
            let s = block(size, g);
            (w.div_ceil(s) * h.div_ceil(s)) as f64
        }
        _ => (w * h) as f64,
    };
    raw * cov
}

/// Fraction of `d`'s interior covered by any pixel-active redacted region in `geoms`.
fn masked_coverage(d: &Obb, geoms: &[RegionGeom], w: u32, h: u32) -> f32 {
    let (bw, bh) = d.size();
    if bw <= 0.0 || bh <= 0.0 || w == 0 || h == 0 {
        return 0.0;
    }
    let (cx, cy) = d.center();
    let (sin, cos) = d.angle.sin_cos();
    const N: usize = 16;
    let mut hit = 0u32;
    let mut total = 0u32;
    for iy in 0..N {
        let ly = ((iy as f32 + 0.5) / N as f32 - 0.5) * bh;
        for ix in 0..N {
            let lx = ((ix as f32 + 0.5) / N as f32 - 0.5) * bw;
            let wx = cx + lx * cos - ly * sin;
            let wy = cy + lx * sin + ly * cos;
            if wx < 0.0 || wy < 0.0 || wx >= w as f32 || wy >= h as f32 {
                continue;
            }
            total += 1;
            let px = wx as u32;
            let py = wy as u32;
            if geoms.iter().any(|g| g.contains_px(px, py)) {
                hit += 1;
            }
        }
    }
    if total == 0 { 0.0 } else { hit as f32 / total as f32 }
}

/// Whether `g` in `out` still follows `src`: correlation beyond chance for
/// what `style` draws there.
fn correlated(src: &RgbImage, out: &RgbImage, g: &RegionGeom, style: RedactStyle) -> bool {
    let limit = MAX_CORRELATION.max(SIGMAS / units(style, g).max(1.0).sqrt());
    correlation(src, out, g).is_some_and(|c| c.abs() > limit)
}

/// Re-runs the detector on `out` and compares it with `src` inside every
/// redacted box. `boxes`, `pad` and `style` must be what [`redact`] was given.
/// `prev`, candidates on `src` from [`Detector::candidates`], lets the
/// detector rerun only where `out` differs; the result is the same.
pub fn export_check(
    det: &mut Detector,
    src: &RgbImage,
    out: &RgbImage,
    prev: Option<&Candidates>,
    boxes: &[Obb],
    pad: f32,
    style: RedactStyle,
) -> Result<ExportCheck> {
    let items: Vec<RedactRegion> = boxes.iter().copied().map(RedactRegion::from_obb).collect();
    export_check_masked(det, src, out, prev, &items, pad, style)
}

/// Like [`export_check`] with explicit [`DetectOptions`].
#[allow(clippy::too_many_arguments)]
pub fn export_check_with_options(
    det: &mut Detector,
    src: &RgbImage,
    out: &RgbImage,
    prev: Option<&Candidates>,
    boxes: &[Obb],
    pad: f32,
    style: RedactStyle,
    opts: &DetectOptions,
) -> Result<ExportCheck> {
    let items: Vec<RedactRegion> = boxes.iter().copied().map(RedactRegion::from_obb).collect();
    export_check_masked_with_options(det, src, out, prev, &items, pad, style, opts)
}

fn is_covered_by_redactions(
    d: &Detection,
    unmasked_padded: &[Obb],
    has_masks: bool,
    geoms: &[RegionGeom],
    silhouette_obbs: &[Obb],
    w: u32,
    h: u32,
) -> bool {
    let dobb = d.obb();
    // Fully covered by ordinary (unmasked) redacted boxes -> covered.
    if !unmasked_padded.is_empty() && obb_coverage(&dobb, unmasked_padded) >= 0.9 {
        return true;
    }
    if !has_masks {
        return false;
    }
    // Pixel-exact coverage across all masked & unmasked regions.
    let mcov = masked_coverage(&dobb, geoms, w, h);
    if mcov >= 0.9 {
        return true;
    }
    // A contour-redacted person leaves a human-shaped mosaic silhouette that
    // the detector can re-detect as `person` with box coverage ~0.35-0.75.
    // Treat it as covered only when it is a `person` detection whose box
    // aligns closely with an already-redacted silhouette's tight OBB.
    d.class == "person" && mcov >= 0.25 && silhouette_obbs.iter().any(|s| dobb.iou(s) >= 0.6)
}

/// Mask-aware version of [`export_check`] for [`redact_masked`].
pub fn export_check_masked(
    det: &mut Detector,
    src: &RgbImage,
    out: &RgbImage,
    prev: Option<&Candidates>,
    items: &[RedactRegion],
    pad: f32,
    style: RedactStyle,
) -> Result<ExportCheck> {
    let opts = DetectOptions {
        camera_photo: prev.is_some_and(Candidates::camera_photo),
        tile_large: prev.is_some_and(Candidates::tile_large),
        ..Default::default()
    };
    export_check_masked_with_options(det, src, out, prev, items, pad, style, &opts)
}

/// Mask-aware [`export_check`] with explicit [`DetectOptions`] (e.g.
/// `camera_photo: true` so cache-miss export checks keep camera-photo scaling).
#[allow(clippy::too_many_arguments)]
pub fn export_check_masked_with_options(
    det: &mut Detector,
    src: &RgbImage,
    out: &RgbImage,
    prev: Option<&Candidates>,
    items: &[RedactRegion],
    pad: f32,
    style: RedactStyle,
    opts: &DetectOptions,
) -> Result<ExportCheck> {
    let (w, h) = out.dimensions();
    let has_masks = items.iter().any(|r| r.mask.is_some());
    let geoms: Vec<RegionGeom> = items.iter().map(|r| RegionGeom::from_region(r, pad, w, h)).collect();
    let padded: Vec<Obb> = items
        .iter()
        .map(|r| {
            let b = &r.obb;
            if b.is_axis_aligned() {
                Obb::from_xyxy(rect(&b.bbox, pad, w, h).map(|v| v as f32))
            } else {
                b.padded(pad)
            }
        })
        .collect();
    let unmasked_padded: Vec<Obb> = items
        .iter()
        .zip(padded.iter())
        .filter(|(r, _)| r.mask.is_none())
        .map(|(_, p)| *p)
        .collect();
    let silhouette_obbs: Vec<Obb> = geoms.iter().filter_map(RegionGeom::silhouette_obb).collect();
    let cands = match prev {
        Some(p)
            if p.min_score() <= opts.min_score
                && p.camera_photo() == opts.camera_photo
                && p.tile_large() == opts.tile_large =>
        {
            det.redetect(p, src, out)?
        }
        _ => det.candidates_with_options(out, opts)?,
    };
    let surviving = det
        .detections_for(out, &cands, opts)?
        .into_iter()
        .filter(|d| {
            det.selection(d) == Selection::Selected
                && !is_covered_by_redactions(d, &unmasked_padded, has_masks, &geoms, &silhouette_obbs, w, h)
        })
        .collect();
    let correlated = if src.dimensions() == out.dimensions() {
        geoms
            .iter()
            .enumerate()
            .filter(|(_, g)| correlated(src, out, g, style))
            .map(|(i, _)| i)
            .collect()
    } else {
        // A resized output cannot be compared pixel for pixel; every box is
        // reported so the caller cannot mistake this for a pass.
        (0..items.len()).collect()
    };
    Ok(ExportCheck { surviving, correlated })
}

/// Pearson correlation of luma inside `g`; `None` when either side is flat
/// (a constant fill carries no information about the source).
fn correlation(a: &RgbImage, b: &RgbImage, g: &RegionGeom) -> Option<f64> {
    let luma = |p: &Rgb<u8>| 0.299 * p[0] as f64 + 0.587 * p[1] as f64 + 0.114 * p[2] as f64;
    let [x0, y0, x1, y1] = g.aabb;
    let (mut n, mut sa, mut sb, mut saa, mut sbb, mut sab) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
    for y in y0..y1 {
        for x in x0..x1 {
            if !g.contains_px(x, y) {
                continue;
            }
            let (u, v) = (luma(a.get_pixel(x, y)), luma(b.get_pixel(x, y)));
            n += 1.0;
            sa += u;
            sb += v;
            saa += u * u;
            sbb += v * v;
            sab += u * v;
        }
    }
    let va = saa - sa * sa / n;
    let vb = sbb - sb * sb / n;
    if n < 2.0 || va < 1e-6 * n || vb < 1e-6 * n {
        return None;
    }
    Some((sab - sa * sb / n) / (va * vb).sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obbs(bs: &[[f32; 4]]) -> Vec<Obb> {
        bs.iter().copied().map(Obb::from_xyxy).collect()
    }

    #[test]
    fn output_does_not_depend_on_source_pixels() {
        for style in [RedactStyle::Blocks { size: 8 }, RedactStyle::Noise { seed: 7 }] {
            check_independent(style);
        }
    }

    #[test]
    fn redacted_regions_do_not_correlate() {
        let src = RgbImage::from_fn(64, 64, |x, y| Rgb([(x * 4) as u8, (y * 4) as u8, 200]));
        let boxes = obbs(&[[10.0, 10.0, 50.0, 30.0]]);
        let g = RegionGeom::from_obb(&boxes[0], 2.0, 64, 64);
        for style in [
            RedactStyle::Solid(Rgb([0, 0, 0])),
            RedactStyle::Noise { seed: 1 },
            RedactStyle::Surround,
            RedactStyle::Tinted { size: 0, seed: 1 },
        ] {
            let mut out = src.clone();
            redact(&mut out, &boxes, 2.0, style);
            assert!(!correlated(&src, &out, &g, style), "{style:?}");
        }
        // Untouched pixels correlate perfectly and fail under every style.
        let r = correlation(&src, &src, &g).unwrap();
        assert!((r - 1.0).abs() < 1e-9);
        for style in [RedactStyle::Noise { seed: 1 }, RedactStyle::Tinted { size: 0, seed: 1 }] {
            assert!(correlated(&src, &src, &g, style));
        }
    }

    #[test]
    fn rotated_redaction_only_overwrites_tilted_box_and_keeps_ring_outside() {
        let obb = Obb::from_cxcywha(64.0, 64.0, 60.0, 16.0, 0.5);
        let g = RegionGeom::from_obb(&obb, 2.0, 128, 128);
        let outside = |x: u32, y: u32| Rgb([(x * 2) as u8, (y * 2) as u8, 180]);
        let a = RgbImage::from_fn(128, 128, |x, y| {
            if g.contains_px(x, y) {
                Rgb([0, 0, 0])
            } else {
                outside(x, y)
            }
        });
        let b = RgbImage::from_fn(128, 128, |x, y| {
            if g.contains_px(x, y) {
                Rgb([250, 10, 80])
            } else {
                outside(x, y)
            }
        });
        for style in [
            RedactStyle::Solid(Rgb([10, 20, 30])),
            RedactStyle::Surround,
            RedactStyle::Blocks { size: 6 },
            RedactStyle::Tinted { size: 6, seed: 7 },
            RedactStyle::Noise { seed: 9 },
        ] {
            let (mut oa, mut ob) = (a.clone(), b.clone());
            redact(&mut oa, &[obb], 2.0, style);
            redact(&mut ob, &[obb], 2.0, style);
            // Independent of pixels inside the rotated box.
            assert_eq!(oa, ob, "{style:?}");
            // Corners of the AABB outside the rotated box stay untouched.
            assert_eq!(*oa.get_pixel(g.aabb[0], g.aabb[1]), outside(g.aabb[0], g.aabb[1]));
            // Preview patch has alpha=0 outside and exact RGB inside.
            let patches = redaction_patches(&a, &[obb], 2.0, style);
            assert_eq!(patches.len(), 1);
            let p = &patches[0];
            assert_eq!(p.rect, g.aabb);
            let pw = (p.rect[2] - p.rect[0]) as usize;
            let mut has_transparent = false;
            let mut has_opaque = false;
            for y in p.rect[1]..p.rect[3] {
                for x in p.rect[0]..p.rect[2] {
                    let idx = ((y - p.rect[1]) as usize * pw + (x - p.rect[0]) as usize) * 4;
                    if g.contains_px(x, y) {
                        has_opaque = true;
                        let q = oa.get_pixel(x, y);
                        assert_eq!(&p.rgba[idx..idx + 4], &[q[0], q[1], q[2], 255]);
                    } else {
                        has_transparent = true;
                        assert_eq!(p.rgba[idx + 3], 0);
                    }
                }
            }
            assert!(has_transparent && has_opaque);
        }
        // Source-vs-redacted rotated correlation check passes.
        let mut out = a.clone();
        redact(&mut out, &[obb], 2.0, RedactStyle::Noise { seed: 3 });
        assert!(!correlated(&a, &out, &g, RedactStyle::Noise { seed: 3 }));
    }

    #[test]
    fn surround_ring_excludes_other_redacted_boxes() {
        // Two adjacent boxes within 2 px of each other: box B lies inside box A's
        // 4 px ring. Changing pixels inside box B must not change box A's Surround fill.
        let box_a = Obb::from_xyxy([20.0, 20.0, 60.0, 36.0]);
        let box_b = Obb::from_xyxy([20.0, 38.0, 60.0, 54.0]);
        let g_b = RegionGeom::from_obb(&box_b, 0.0, 100, 100);
        let mut img1 = RgbImage::from_pixel(100, 100, Rgb([200, 200, 200]));
        let mut img2 = img1.clone();
        for y in 0..100 {
            for x in 0..100 {
                if g_b.contains_px(x, y) {
                    img1.put_pixel(x, y, Rgb([0, 0, 0]));
                    img2.put_pixel(x, y, Rgb([255, 0, 255]));
                }
            }
        }
        redact(&mut img1, &[box_a, box_b], 0.0, RedactStyle::Surround);
        redact(&mut img2, &[box_a, box_b], 0.0, RedactStyle::Surround);
        assert_eq!(img1, img2);
    }

    #[test]
    fn surround_styles_read_only_outside_the_region() {
        let boxes = obbs(&[[10.0, 10.0, 50.0, 30.0]]);
        let outside = |x: u32, y: u32| Rgb([(x * 4) as u8, (y * 4) as u8, 200]);
        let r = rect(&boxes[0].bbox, 2.0, 64, 64);
        let inside = |x: u32, y: u32| x >= r[0] && x < r[2] && y >= r[1] && y < r[3];
        let mut a = RgbImage::from_fn(64, 64, |x, y| if inside(x, y) { Rgb([0, 0, 0]) } else { outside(x, y) });
        let mut b = RgbImage::from_fn(
            64,
            64,
            |x, y| if inside(x, y) { Rgb([255, 9, 77]) } else { outside(x, y) },
        );
        for style in [RedactStyle::Surround, RedactStyle::Tinted { size: 6, seed: 3 }] {
            redact(&mut a, &boxes, 2.0, style);
            redact(&mut b, &boxes, 2.0, style);
            assert_eq!(a, b, "{style:?}");
        }
    }

    /// The previous in-place [`redact`] for axis-aligned boxes.
    fn reference(img: &mut RgbImage, boxes: &[[f32; 4]], pad: f32, style: RedactStyle) {
        let (w, h) = img.dimensions();
        let mut rng = match style {
            RedactStyle::Noise { seed } | RedactStyle::Tinted { seed, .. } => Some(SmallRng::seed_from_u64(seed)),
            _ => None,
        };
        let rects: Vec<[u32; 4]> = boxes.iter().map(|b| rect(b, pad, w, h)).collect();
        let geoms: Vec<RegionGeom> = rects
            .iter()
            .map(|&r| RegionGeom::from_obb(&Obb::from_xyxy(r.map(|v| v as f32)), 0.0, w, h))
            .collect();
        let rings: Vec<Vec<Rgb<u8>>> = match style {
            RedactStyle::Surround | RedactStyle::Tinted { .. } => geoms.iter().map(|g| ring(img, g, &geoms)).collect(),
            _ => vec![Vec::new(); rects.len()],
        };
        for (&r, ring) in rects.iter().zip(&rings) {
            let [x0, y0, x1, y1] = r;
            let g = RegionGeom::from_obb(&Obb::from_xyxy(r.map(|v| v as f32)), 0.0, w, h);
            match style {
                RedactStyle::Solid(c) => paint(img, r, |_, _| c),
                RedactStyle::Surround => {
                    let c = mean(ring);
                    paint(img, r, |_, _| c);
                }
                RedactStyle::Blocks { size } => {
                    let s = block(size, &g);
                    paint(img, r, |x, y| {
                        let v = 96 + (((x / s) * 31 + (y / s) * 17) % 5) as u8 * 16;
                        Rgb([v, v, v])
                    });
                }
                RedactStyle::Tinted { size, .. } => {
                    let s = block(size, &g);
                    let rng = rng.as_mut().expect("seeded above");
                    let base = mean(ring);
                    let (bw, bh) = ((x1 - x0).div_ceil(s), (y1 - y0).div_ceil(s));
                    let colours: Vec<Rgb<u8>> = (0..bw * bh)
                        .map(|_| {
                            let p = if ring.is_empty() {
                                base
                            } else {
                                ring[rng.random_range(0..ring.len())]
                            };
                            Rgb([0, 1, 2].map(|c| ((p[c] as u16 + base[c] as u16 * 2) / 3) as u8))
                        })
                        .collect();
                    paint(img, r, |x, y| colours[(((y - y0) / s) * bw + (x - x0) / s) as usize]);
                }
                RedactStyle::Noise { .. } => {
                    let rng = rng.as_mut().expect("seeded above");
                    paint(img, r, |_, _| {
                        let v: u8 = rng.random();
                        Rgb([v, v, v])
                    });
                }
            }
        }
    }
    fn paint(img: &mut RgbImage, [x0, y0, x1, y1]: [u32; 4], mut f: impl FnMut(u32, u32) -> Rgb<u8>) {
        for y in y0..y1 {
            for x in x0..x1 {
                img.put_pixel(x, y, f(x, y));
            }
        }
    }

    #[test]
    fn redact_and_patches_match_the_reference() {
        let src = RgbImage::from_fn(97, 80, |x, y| Rgb([(x * 4) as u8, (y * 3) as u8, (x ^ y) as u8]));
        let raw_boxes = [
            [10.0, 10.0, 50.0, 30.0],
            [40.0, 20.0, 70.0, 60.0],
            [5.0, 40.0, 20.0, 60.0],
            [-8.0, 70.0, 30.0, 95.0],
            [90.0, -3.0, 120.0, 12.0],
            [200.0, 200.0, 210.0, 210.0],
            [12.0, 12.0, 30.0, 25.0],
        ];
        let boxes = obbs(&raw_boxes);
        for style in [
            RedactStyle::Solid(Rgb([1, 2, 3])),
            RedactStyle::Surround,
            RedactStyle::Blocks { size: 0 },
            RedactStyle::Blocks { size: 7 },
            RedactStyle::Tinted { size: 0, seed: 5 },
            RedactStyle::Tinted { size: 6, seed: 9 },
            RedactStyle::Noise { seed: 3 },
        ] {
            let mut want = src.clone();
            reference(&mut want, &raw_boxes, 2.0, style);
            let mut got = src.clone();
            redact(&mut got, &boxes, 2.0, style);
            assert_eq!(got, want, "{style:?}");
            let patches = redaction_patches(&src, &boxes, 2.0, style);
            assert_eq!(patches.len(), boxes.len());
            for (p, b) in patches.iter().zip(&raw_boxes) {
                let [x0, y0, x1, y1] = rect(b, 2.0, 97, 80);
                assert_eq!(p.rect, [x0, y0, x1, y1]);
                let old: Vec<u8> = (y0..y1)
                    .flat_map(|y| (x0..x1).map(move |x| (x, y)))
                    .flat_map(|(x, y)| {
                        let q = want.get_pixel(x, y);
                        [q[0], q[1], q[2], 255]
                    })
                    .collect();
                assert_eq!(p.rgba, old, "{style:?} {b:?}");
            }
        }
    }

    #[test]
    fn inverted_boxes_draw_nothing() {
        let src = RgbImage::from_fn(64, 64, |x, y| Rgb([(x * 4) as u8, (y * 4) as u8, 9]));
        let valid = Obb::from_xyxy([10.0, 10.0, 40.0, 30.0]);
        let with = [
            Obb::from_xyxy([50.0, 20.0, 30.0, 40.0]),
            valid,
            Obb::from_xyxy([20.0, 40.0, 24.0, 44.0]),
        ];
        for style in [
            RedactStyle::Solid(Rgb([1, 2, 3])),
            RedactStyle::Surround,
            RedactStyle::Blocks { size: 0 },
            RedactStyle::Tinted { size: 0, seed: 5 },
            RedactStyle::Noise { seed: 3 },
        ] {
            let (mut a, mut b) = (src.clone(), src.clone());
            redact(&mut a, &with, -3.0, style);
            redact(&mut b, &[valid], -3.0, style);
            assert_eq!(a, b, "{style:?}");
            let p = redaction_patches(&src, &with, -3.0, style);
            assert!(p[0].rgba.is_empty() && p[2].rgba.is_empty(), "{style:?}");
            assert_eq!(p[1].rgba, redaction_patches(&src, &[valid], -3.0, style)[0].rgba);
            assert!(!correlated(
                &src,
                &a,
                &RegionGeom::from_obb(&with[0], -3.0, 64, 64),
                style
            ));
        }
    }

    fn check_independent(style: RedactStyle) {
        let boxes = obbs(&[[10.0, 10.0, 50.0, 30.0]]);
        let mut a = RgbImage::from_pixel(64, 64, Rgb([0, 0, 0]));
        let mut b = RgbImage::from_fn(64, 64, |x, y| Rgb([(x * 4) as u8, (y * 4) as u8, 200]));
        redact(&mut a, &boxes, 2.0, style);
        redact(&mut b, &boxes, 2.0, style);
        for y in 8..32 {
            for x in 8..52 {
                assert_eq!(a.get_pixel(x, y), b.get_pixel(x, y));
            }
        }
    }

    #[test]
    fn contour_masked_redaction_preserves_background_corners_and_isolates_ring() {
        // 32x32 circular mask centred inside [16, 16, 80, 80]
        let mut mask_data = vec![0u8; 32 * 32];
        for y in 0..32 {
            for x in 0..32 {
                let dx = x as f32 + 0.5 - 16.0;
                let dy = y as f32 + 0.5 - 16.0;
                if dx * dx + dy * dy <= 10.0 * 10.0 {
                    mask_data[y * 32 + x] = 255;
                }
            }
        }
        let mask = RegionMask::new(32, 32, mask_data).unwrap();
        let item = RedactRegion::with_mask(Obb::from_xyxy([16.0, 16.0, 80.0, 80.0]), Some(mask));
        let g = RegionGeom::from_region(&item, 0.0, 96, 96);
        let bg_color = Rgb([10, 180, 90]);
        let src_a = RgbImage::from_fn(96, 96, |x, y| {
            if g.contains_px(x, y) {
                Rgb([250, 20, 20])
            } else {
                bg_color
            }
        });
        let src_b = RgbImage::from_fn(96, 96, |x, y| {
            if g.contains_px(x, y) {
                Rgb([15, 25, 240])
            } else {
                bg_color
            }
        });

        let mut out_a = src_a.clone();
        let mut out_b = src_b.clone();
        let style = RedactStyle::Tinted { size: 6, seed: 42 };
        redact_masked(&mut out_a, std::slice::from_ref(&item), 0.0, style);
        redact_masked(&mut out_b, std::slice::from_ref(&item), 0.0, style);

        // Box corners outside silhouette are untouched background.
        assert_eq!(*out_a.get_pixel(17, 17), bg_color);
        assert_eq!(*out_a.get_pixel(78, 78), bg_color);
        // Centre inside silhouette is redacted identically regardless of source inside mask.
        assert_ne!(*out_a.get_pixel(48, 48), Rgb([250, 20, 20]));
        assert_eq!(out_a.get_pixel(48, 48), out_b.get_pixel(48, 48));

        // Preview patch has alpha=0 at corners, alpha=255 at centre, and smooth AA alpha along boundary.
        let patches = redaction_patches_masked(&src_a, &[item], 0.0, style);
        assert_eq!(patches.len(), 1);
        let p = &patches[0];
        let pw = (p.rect[2] - p.rect[0]) as usize;
        assert_eq!(p.rgba[3], 0); // top-left corner transparent
        assert_eq!(p.rgba[(32 * pw + 32) * 4 + 3], 255); // centre opaque
        assert!(
            p.rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 0 && px[3] < 255),
            "expected anti-aliased edge pixels in preview patch"
        );
        // Every pixel inside contains_px must remain 100% opaque (zero source bleed).
        for y in p.rect[1]..p.rect[3] {
            for x in p.rect[0]..p.rect[2] {
                if g.contains_px(x, y) {
                    let idx = ((y - p.rect[1]) as usize * pw + (x - p.rect[0]) as usize) * 4;
                    assert_eq!(p.rgba[idx + 3], 255);
                }
            }
        }
    }

    #[test]
    fn masked_redaction_with_pad_and_clipped_edge_preserves_silhouette_alignment() {
        // Right-half mask in [0, 1]^2 on a box clipped past the left image border: [-60, 10, 40, 90].
        // Uncropped x-span is [-60, 40] (width 100), so u in [0.7, 1.0] corresponds to x in [10, 40].
        // With pad = 4.0, mask dilation expands slightly around x=10..40, but pixels near x=0..3
        // (u in [0.60, 0.63]) must stay OUTSIDE the mask (no left-edge shift into clipped space).
        let mut data = vec![0u8; 64 * 64];
        for y in 0..64 {
            for x in 45..64 {
                data[y * 64 + x] = 255;
            }
        }
        let mask = RegionMask::new(64, 64, data).unwrap();
        let item = RedactRegion::with_mask(Obb::from_xyxy([-60.0, 10.0, 40.0, 90.0]), Some(mask));
        let g = RegionGeom::from_region(&item, 4.0, 100, 100);
        // Inside uncropped right strip x=30, y=50 (u=0.905) must be inside.
        assert!(g.contains_px(30, 50));
        // Near left border x=1, y=50 (u=0.615 < 45/64 - pad) must stay outside.
        assert!(!g.contains_px(1, 50));

        // Rotated OBB with a horizontal band mask along local v in [0.4, 0.6].
        let mut band = vec![0u8; 32 * 32];
        for y in 13..19 {
            for x in 4..28 {
                band[y * 32 + x] = 255;
            }
        }
        let rot_mask = RegionMask::new(32, 32, band).unwrap();
        let rot_obb = Obb::from_cxcywha(64.0, 64.0, 80.0, 40.0, std::f32::consts::FRAC_PI_4);
        let rot_item = RedactRegion::with_mask(rot_obb, Some(rot_mask));
        let rg = RegionGeom::from_region(&rot_item, 2.0, 128, 128);
        // Centre (64, 64) and point along rotated +x axis (84, 84) lie on the band.
        assert!(rg.contains_px(64, 64));
        assert!(rg.contains_px(84, 84));
        // Point along rotated +y axis (52, 76) is inside the OBB but outside the band.
        assert!(!rg.contains_px(52, 76));
    }

    #[test]
    fn export_check_masked_filter_allows_redacted_silhouette_but_flags_exposed_face_or_second_person() {
        // Person silhouette occupying a centered vertical figure (~45% of OBB area) inside [20, 10, 120, 190].
        let mut data = vec![0u8; 64 * 64];
        for y in 4..62 {
            for x in 18..46 {
                data[y * 64 + x] = 255;
            }
        }
        let mask = RegionMask::new(64, 64, data).unwrap();
        let item = RedactRegion::with_mask(Obb::from_xyxy([20.0, 10.0, 120.0, 190.0]), Some(mask));
        let geoms = vec![RegionGeom::from_region(&item, 2.0, 200, 200)];
        let silhouette_obbs: Vec<Obb> = geoms.iter().filter_map(RegionGeom::silhouette_obb).collect();
        assert_eq!(silhouette_obbs.len(), 1);
        let sil_bbox = silhouette_obbs[0].bbox;

        // 1) Re-detected `person` matching the already-redacted silhouette -> covered (no false alarm).
        let self_person = Detection {
            class: "person".into(),
            class_id: 0,
            score: 0.75,
            bbox: sil_bbox,
            angle: 0.0,
        };
        assert!(is_covered_by_redactions(
            &self_person,
            &[],
            true,
            &geoms,
            &silhouette_obbs,
            200,
            200
        ));

        // 2) Exposed `face` in the unmasked top-left corner of the box -> NOT covered (must fail check).
        let corner_face = Detection {
            class: "face".into(),
            class_id: 1,
            score: 0.85,
            bbox: [22.0, 12.0, 44.0, 38.0],
            angle: 0.0,
        };
        assert!(!is_covered_by_redactions(
            &corner_face,
            &[],
            true,
            &geoms,
            &silhouette_obbs,
            200,
            200
        ));

        // 3) Exposed `face` overlapping the silhouette box shape -> still NOT covered if unmasked area > 10%
        //    (only `person` gets the silhouette-IoU exception).
        let wide_face = Detection {
            class: "face".into(),
            class_id: 1,
            score: 0.85,
            bbox: [20.0, 10.0, 120.0, 190.0],
            angle: 0.0,
        };
        assert!(!is_covered_by_redactions(
            &wide_face,
            &[],
            true,
            &geoms,
            &silhouette_obbs,
            200,
            200
        ));

        // 4) Second `person` peeking out of the unmasked right side -> NOT covered (low silhouette IoU).
        let second_person = Detection {
            class: "person".into(),
            class_id: 0,
            score: 0.80,
            bbox: [95.0, 20.0, 160.0, 175.0],
            angle: 0.0,
        };
        assert!(!is_covered_by_redactions(
            &second_person,
            &[],
            true,
            &geoms,
            &silhouette_obbs,
            200,
            200
        ));
    }
}
