//! Oriented bounding box (OBB) geometry: representation, exact polygon
//! intersection (Sutherland-Hodgman), rotated IoU, coverage, and interpolation.

use std::f32::consts::{FRAC_PI_2, PI};

use serde::{Deserialize, Serialize};

/// Oriented bounding box in image pixels (`+x` right, `+y` down):
/// unrotated rectangle `bbox = [left, top, right, bottom]` rotated clockwise
/// around its centre by `angle` radians in `[-pi/2, pi/2)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Obb {
    pub bbox: [f32; 4],
    #[serde(default)]
    pub angle: f32,
}

/// Wrap an angle in radians into `[-pi/2, pi/2)` (rectangle symmetry period pi).
pub fn canonicalize_angle(angle: f32) -> f32 {
    if !angle.is_finite() {
        return 0.0;
    }
    let a = (angle + FRAC_PI_2).rem_euclid(PI) - FRAC_PI_2;
    if a.abs() < 1e-7 { 0.0 } else { a }
}

/// Shortest-arc interpolation between two angles modulo `pi`, wrapped to `[-pi/2, pi/2)`.
pub fn lerp_angle(a: f32, b: f32, t: f32) -> f32 {
    let a = canonicalize_angle(a);
    let b = canonicalize_angle(b);
    let mut diff = b - a;
    if diff > FRAC_PI_2 {
        diff -= PI;
    } else if diff < -FRAC_PI_2 {
        diff += PI;
    }
    canonicalize_angle(a + diff * t)
}

impl From<[f32; 4]> for Obb {
    fn from(bbox: [f32; 4]) -> Self {
        Self { bbox, angle: 0.0 }
    }
}

impl Obb {
    pub fn new(bbox: [f32; 4], angle: f32) -> Self {
        Self {
            bbox,
            angle: canonicalize_angle(angle),
        }
    }

    pub fn from_xyxy(bbox: [f32; 4]) -> Self {
        Self { bbox, angle: 0.0 }
    }

    pub fn from_cxcywha(cx: f32, cy: f32, w: f32, h: f32, angle: f32) -> Self {
        let hw = w.max(0.0) * 0.5;
        let hh = h.max(0.0) * 0.5;
        Self::new([cx - hw, cy - hh, cx + hw, cy + hh], angle)
    }

    pub fn is_axis_aligned(&self) -> bool {
        self.angle.abs() < 1e-5
    }

    pub fn center(&self) -> (f32, f32) {
        ((self.bbox[0] + self.bbox[2]) * 0.5, (self.bbox[1] + self.bbox[3]) * 0.5)
    }

    pub fn size(&self) -> (f32, f32) {
        (
            (self.bbox[2] - self.bbox[0]).max(0.0),
            (self.bbox[3] - self.bbox[1]).max(0.0),
        )
    }

    pub fn area(&self) -> f32 {
        let (w, h) = self.size();
        w * h
    }

    /// Ordered corners `[TL, TR, BR, BL]` in image coordinates (clockwise).
    pub fn corners(&self) -> [(f32, f32); 4] {
        let (cx, cy) = self.center();
        let (w, h) = self.size();
        let (hw, hh) = (w * 0.5, h * 0.5);
        if self.is_axis_aligned() {
            return [
                (cx - hw, cy - hh),
                (cx + hw, cy - hh),
                (cx + hw, cy + hh),
                (cx - hw, cy + hh),
            ];
        }
        let (sin, cos) = self.angle.sin_cos();
        let (ux, uy) = (hw * cos, hw * sin);
        let (vx, vy) = (-hh * sin, hh * cos);
        [
            (cx - ux - vx, cy - uy - vy),
            (cx + ux - vx, cy + uy - vy),
            (cx + ux + vx, cy + uy + vy),
            (cx - ux + vx, cy - uy + vy),
        ]
    }

    /// Tight axis-aligned enclosing `[x0, y0, x1, y1]`.
    pub fn aabb(&self) -> [f32; 4] {
        if self.is_axis_aligned() {
            return self.bbox;
        }
        let (cx, cy) = self.center();
        let (w, h) = self.size();
        let (sin, cos) = self.angle.sin_cos();
        let hw = 0.5 * (w * cos.abs() + h * sin.abs());
        let hh = 0.5 * (w * sin.abs() + h * cos.abs());
        [cx - hw, cy - hh, cx + hw, cy + hh]
    }

    /// Grow all 4 sides by `pad` pixels (negative `pad` shrinks).
    pub fn padded(&self, pad: f32) -> Self {
        Self {
            bbox: [
                self.bbox[0] - pad,
                self.bbox[1] - pad,
                self.bbox[2] + pad,
                self.bbox[3] + pad,
            ],
            angle: self.angle,
        }
    }

    /// Whether `(x, y)` lies inside (or on the boundary of) this box.
    /// Degenerate or inverted boxes (width or height <= 0) contain no points.
    pub fn contains(&self, x: f32, y: f32) -> bool {
        let (w, h) = self.size();
        if w <= 0.0 || h <= 0.0 {
            return false;
        }
        if self.is_axis_aligned() {
            return x >= self.bbox[0] && x <= self.bbox[2] && y >= self.bbox[1] && y <= self.bbox[3];
        }
        let (cx, cy) = self.center();
        let (dx, dy) = (x - cx, y - cy);
        let (sin, cos) = self.angle.sin_cos();
        let lx = dx * cos + dy * sin;
        let ly = -dx * sin + dy * cos;
        lx.abs() <= w * 0.5 && ly.abs() <= h * 0.5
    }

    /// Scale by `(kx, ky)`; exact corner projection when `kx != ky` on a rotated box.
    pub fn scale(&self, kx: f32, ky: f32) -> Self {
        if self.is_axis_aligned() || (kx - ky).abs() < 1e-6 {
            return Self::new(
                [
                    self.bbox[0] * kx,
                    self.bbox[1] * ky,
                    self.bbox[2] * kx,
                    self.bbox[3] * ky,
                ],
                self.angle,
            );
        }
        let c = self.corners();
        let scaled = c.map(|(x, y)| (x * kx, y * ky));
        quad_to_obb(scaled)
    }

    /// Clamp centre to `[0, w] x [0, h]`, preserving width, height, and angle
    /// continuously across all angles (including `angle == 0`, matching Python OBB eval).
    pub fn clamp_center(&self, w: f32, h: f32) -> Self {
        let (cx, cy) = self.center();
        let (bw, bh) = self.size();
        Self::from_cxcywha(cx.clamp(0.0, w), cy.clamp(0.0, h), bw, bh, self.angle)
    }

    /// Clip this oriented box to `[0, w] x [0, h]` along its own axes, returning
    /// the tightest same-angle enclosing OBB of the in-bounds polygon (so all
    /// clipped in-bounds pixels stay covered without leaking edge triangles).
    /// Returns `None` if no positive area remains inside the image.
    pub fn clip_to_rect(&self, w: f32, h: f32) -> Option<Self> {
        let (bw, bh) = self.size();
        if bw <= 0.0 || bh <= 0.0 || w <= 0.0 || h <= 0.0 {
            return None;
        }
        if self.is_axis_aligned() {
            let x0 = self.bbox[0].clamp(0.0, w);
            let y0 = self.bbox[1].clamp(0.0, h);
            let x1 = self.bbox[2].clamp(0.0, w);
            let y1 = self.bbox[3].clamp(0.0, h);
            if x1 - x0 <= 1e-3 || y1 - y0 <= 1e-3 {
                return None;
            }
            return Some(Self::from_xyxy([x0, y0, x1, y1]));
        }
        let mut poly: Vec<(f32, f32)> = self.corners().to_vec();
        for (ax, ay, bx, by) in [(0.0, 0.0, w, 0.0), (w, 0.0, w, h), (w, h, 0.0, h), (0.0, h, 0.0, 0.0)] {
            poly = clip_halfplane(&poly, ax, ay, bx, by);
            if poly.is_empty() {
                return None;
            }
        }
        if polygon_area(&poly) <= 1e-3 {
            return None;
        }
        let (sin, cos) = self.angle.sin_cos();
        let (mut u_min, mut u_max) = (f32::INFINITY, f32::NEG_INFINITY);
        let (mut v_min, mut v_max) = (f32::INFINITY, f32::NEG_INFINITY);
        for (x, y) in poly {
            let u = x * cos + y * sin;
            let v = -x * sin + y * cos;
            u_min = u_min.min(u);
            u_max = u_max.max(u);
            v_min = v_min.min(v);
            v_max = v_max.max(v);
        }
        let nw = (u_max - u_min).max(0.0);
        let nh = (v_max - v_min).max(0.0);
        if nw <= 1e-3 || nh <= 1e-3 {
            return None;
        }
        let cu = 0.5 * (u_min + u_max);
        let cv = 0.5 * (v_min + v_max);
        Some(Self::from_cxcywha(
            cu * cos - cv * sin,
            cu * sin + cv * cos,
            nw,
            nh,
            self.angle,
        ))
    }

    /// Clamp axis-aligned edges to `[0, w] x [0, h]` (legacy HBB parity).
    pub fn clamp_edges(&self, w: f32, h: f32) -> Self {
        Self::from_xyxy([
            self.bbox[0].clamp(0.0, w),
            self.bbox[1].clamp(0.0, h),
            self.bbox[2].clamp(0.0, w),
            self.bbox[3].clamp(0.0, h),
        ])
    }

    /// Exact intersection area of two oriented boxes.
    pub fn inter_area(&self, other: &Obb) -> f32 {
        if self.is_axis_aligned() && other.is_axis_aligned() {
            let iw = (self.bbox[2].min(other.bbox[2]) - self.bbox[0].max(other.bbox[0])).max(0.0);
            let ih = (self.bbox[3].min(other.bbox[3]) - self.bbox[1].max(other.bbox[1])).max(0.0);
            return iw * ih;
        }
        let a = self.aabb();
        let b = other.aabb();
        if a[0] >= b[2] || a[2] <= b[0] || a[1] >= b[3] || a[3] <= b[1] {
            return 0.0;
        }
        let mut poly: Vec<(f32, f32)> = self.corners().to_vec();
        let clip = other.corners();
        for i in 0..4 {
            let (ax, ay) = clip[i];
            let (bx, by) = clip[(i + 1) % 4];
            poly = clip_halfplane(&poly, ax, ay, bx, by);
            if poly.is_empty() {
                return 0.0;
            }
        }
        polygon_area(&poly)
    }

    /// Exact rotated IoU in `[0, 1]`.
    pub fn iou(&self, other: &Obb) -> f32 {
        let inter = self.inter_area(other);
        if inter <= 0.0 {
            return 0.0;
        }
        let union = self.area() + other.area() - inter;
        if union <= 0.0 { 0.0 } else { inter / (union + 1e-9) }
    }

    /// Share of `self`'s area inside `other`.
    pub fn share_inside(&self, other: &Obb) -> f32 {
        let a = self.area();
        if a <= 0.0 {
            return 0.0;
        }
        self.inter_area(other) / a
    }

    /// Linearly interpolate two boxes (centre, size, and shortest-arc angle).
    pub fn lerp(&self, other: &Obb, t: f32) -> Self {
        if self.is_axis_aligned() && other.is_axis_aligned() {
            return Self::from_xyxy(std::array::from_fn(|i| {
                self.bbox[i] + (other.bbox[i] - self.bbox[i]) * t
            }));
        }
        let (cx0, cy0) = self.center();
        let (cx1, cy1) = other.center();
        let (w0, h0) = self.size();
        let (w1, h1) = other.size();
        Self::from_cxcywha(
            cx0 + (cx1 - cx0) * t,
            cy0 + (cy1 - cy0) * t,
            w0 + (w1 - w0) * t,
            h0 + (h1 - h0) * t,
            lerp_angle(self.angle, other.angle, t),
        )
    }
}

/// Fit a tight OBB to ordered corners `[TL, TR, BR, BL]` preserving the top/bottom reading axis.
pub fn quad_to_obb(q: [(f32, f32); 4]) -> Obb {
    let mut ex = 0.5 * ((q[1].0 - q[0].0) + (q[2].0 - q[3].0));
    let mut ey = 0.5 * ((q[1].1 - q[0].1) + (q[2].1 - q[3].1));
    if ex.hypot(ey) < 1e-6 {
        let evx = 0.5 * ((q[3].0 - q[0].0) + (q[2].0 - q[1].0));
        let evy = 0.5 * ((q[3].1 - q[0].1) + (q[2].1 - q[1].1));
        ex = evy;
        ey = -evx;
    }
    let ang = canonicalize_angle(ey.atan2(ex));
    let (sin, cos) = ang.sin_cos();
    let (mut u_min, mut u_max) = (f32::INFINITY, f32::NEG_INFINITY);
    let (mut v_min, mut v_max) = (f32::INFINITY, f32::NEG_INFINITY);
    for (x, y) in q {
        let u = x * cos + y * sin;
        let v = -x * sin + y * cos;
        u_min = u_min.min(u);
        u_max = u_max.max(u);
        v_min = v_min.min(v);
        v_max = v_max.max(v);
    }
    let cu = 0.5 * (u_min + u_max);
    let cv = 0.5 * (v_min + v_max);
    let cx = cu * cos - cv * sin;
    let cy = cu * sin + cv * cos;
    Obb::from_cxcywha(cx, cy, (u_max - u_min).max(0.0), (v_max - v_min).max(0.0), ang)
}

/// Fraction of `gt` inside the union of `preds`, sampled on a 16x4 grid in `gt`'s local frame.
pub fn obb_coverage(gt: &Obb, preds: &[Obb]) -> f32 {
    const GX: usize = 16;
    const GY: usize = 4;
    if preds.is_empty() {
        return 0.0;
    }
    let (cx, cy) = gt.center();
    let (w, h) = gt.size();
    let (sin, cos) = gt.angle.sin_cos();
    let mut hit = 0usize;
    for j in 0..GY {
        let ly = ((j as f32 + 0.5) / GY as f32 - 0.5) * h;
        for i in 0..GX {
            let lx = ((i as f32 + 0.5) / GX as f32 - 0.5) * w;
            let x = cx + lx * cos - ly * sin;
            let y = cy + lx * sin + ly * cos;
            hit += preds.iter().any(|p| p.contains(x, y)) as usize;
        }
    }
    hit as f32 / (GX * GY) as f32
}

/// Clip a 2D polygon to the inside half-plane of clockwise directed edge `a -> b`
/// (`(b - a) x (p - a) >= 0` in image coords where `+x` right, `+y` down).
fn clip_halfplane(poly: &[(f32, f32)], ax: f32, ay: f32, bx: f32, by: f32) -> Vec<(f32, f32)> {
    if poly.is_empty() {
        return Vec::new();
    }
    let (ex, ey) = (bx - ax, by - ay);
    let inside = |p: (f32, f32)| ex * (p.1 - ay) - ey * (p.0 - ax);
    let mut out = Vec::with_capacity(poly.len() + 1);
    let mut prev = *poly.last().unwrap();
    let mut prev_d = inside(prev);
    for &curr in poly {
        let curr_d = inside(curr);
        if curr_d >= 0.0 {
            if prev_d < 0.0 {
                let t = prev_d / (prev_d - curr_d);
                out.push((prev.0 + t * (curr.0 - prev.0), prev.1 + t * (curr.1 - prev.1)));
            }
            out.push(curr);
        } else if prev_d >= 0.0 {
            let t = prev_d / (prev_d - curr_d);
            out.push((prev.0 + t * (curr.0 - prev.0), prev.1 + t * (curr.1 - prev.1)));
        }
        prev = curr;
        prev_d = curr_d;
    }
    out
}

fn polygon_area(poly: &[(f32, f32)]) -> f32 {
    if poly.len() < 3 {
        return 0.0;
    }
    let mut s = 0.0f32;
    for i in 0..poly.len() {
        let (x0, y0) = poly[i];
        let (x1, y1) = poly[(i + 1) % poly.len()];
        s += x0 * y1 - x1 * y0;
    }
    s.abs() * 0.5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotated_iou_and_coverage() {
        let a = Obb::from_cxcywha(100.0, 100.0, 80.0, 20.0, 0.5);
        let b = Obb::from_cxcywha(100.0, 100.0, 80.0, 20.0, -0.5);
        assert!((a.iou(&a) - 1.0).abs() < 1e-4);
        let cross = a.iou(&b);
        assert!(cross > 0.05 && cross < 0.35, "cross={cross}");
        assert!((obb_coverage(&a, &[a]) - 1.0).abs() < 1e-6);
        assert!(obb_coverage(&a, &[b]) < 0.4);
    }

    #[test]
    fn quad_roundtrip_and_angle_lerp() {
        let o = Obb::from_cxcywha(120.0, 80.0, 90.0, 24.0, 0.35);
        let r = quad_to_obb(o.corners());
        assert!((r.angle - o.angle).abs() < 1e-4);
        assert!((r.iou(&o) - 1.0).abs() < 1e-4);
        // Crossing the +-pi/2 boundary takes the short arc.
        let mid = lerp_angle(1.5, -1.5, 0.5);
        assert!(mid.abs() > 1.4, "mid={mid}");
    }
}
