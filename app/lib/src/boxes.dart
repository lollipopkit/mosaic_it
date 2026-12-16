import 'dart:io';
import 'dart:math' as math;

import 'package:material_ui/material_ui.dart';

import 'rust/api.dart';

/// Wrap rotation angle in radians into `[-pi/2, pi/2)`.
double canonicalizeAngle(double angle) {
  if (!angle.isFinite) return 0;
  var a = (angle + math.pi / 2) % math.pi;
  if (a < 0) a += math.pi;
  a -= math.pi / 2;
  return a.abs() < 1e-6 ? 0 : a;
}

/// Where a box came from.
enum BoxSource {
  /// The detector's pre-selection or review band.
  detector,

  /// Below the review threshold, added by a tap on its place.
  tapped,

  /// Drawn by the user.
  drawn,

  /// Added by find-all from a box the user picked.
  found,

  /// Reported by the export check as still readable.
  exportCheck,
}

/// A box in the editor: a detection or one the user drew.
class EditBox {
  EditBox({
    required this.rect,
    required this.className,
    required this.selected,
    required this.source,
    double angle = 0,
    this.score,
    this.review = false,
    this.suggested = false,
    this.mask,
    bool? useMask,
  }) : angle = canonicalizeAngle(angle),
       initialAngle = canonicalizeAngle(angle),
       initialSelected = selected,
       shownSelected = selected,
       initialClass = className,
       initialRect = rect,
       useMask = useMask ?? (mask != null);

  factory EditBox.fromRegion(
    Region r, {
    BoxSource source = BoxSource.detector,
  }) => EditBox(
    rect: Rect.fromLTRB(r.rect.left, r.rect.top, r.rect.right, r.rect.bottom),
    angle: r.rect.angle,
    className: r.className,
    score: r.score,
    selected: r.state == RegionState.selected,
    review: r.state == RegionState.review,
    suggested: r.state == RegionState.suggested,
    mask: r.rect.mask,
    source: source,
  );

  /// Unrotated image pixels; rotated clockwise by [angle] around `rect.center`.
  Rect rect;

  /// Clockwise rotation in radians, in `[-pi/2, pi/2)`.
  double angle;
  String className;

  /// Null for boxes the user added (drawn or found by find-all).
  final double? score;

  /// Below the calibrated threshold: shown unselected and highlighted.
  final bool review;

  /// Of a class off by default: shown unselected, not highlighted.
  final bool suggested;
  bool selected;

  /// Optional contour silhouette mask (e.g. for `person`), in local box frame.
  RegionMaskData? mask;

  /// When true and [mask] is present, redaction follows the silhouette contour.
  bool useMask;

  /// Boxes with the same group are one value printed over several lines (one
  /// box per line); null: a value of its own.
  int? group;

  final BoxSource source;

  /// State from the detector, before adaptive pre-selection or user edits.
  final bool initialSelected;

  /// Selection state shown to the user before manual edits (after local
  /// adaptive pre-selection).
  bool shownSelected;

  final String initialClass;
  final Rect initialRect;
  final double initialAngle;

  /// Null score: drawn or found by find-all.
  bool get manual => score == null;

  bool get isRotated => angle.abs() >= 1e-4;

  /// Converts image point [p] into the box's local rotated coordinates
  /// centred at `rect.center`.
  Offset toLocal(Offset p) {
    final c = rect.center;
    final dx = p.dx - c.dx;
    final dy = p.dy - c.dy;
    if (!isRotated) return Offset(dx, dy);
    final cos = math.cos(angle);
    final sin = math.sin(angle);
    return Offset(dx * cos + dy * sin, -dx * sin + dy * cos);
  }

  /// Converts local rotated offset [local] (relative to `rect.center`) to
  /// image coordinates.
  Offset toWorld(Offset local) {
    final c = rect.center;
    if (!isRotated) return c + local;
    final cos = math.cos(angle);
    final sin = math.sin(angle);
    return Offset(
      c.dx + local.dx * cos - local.dy * sin,
      c.dy + local.dx * sin + local.dy * cos,
    );
  }

  /// Four rotated corners `[topLeft, topRight, bottomRight, bottomLeft]` in
  /// image coordinates.
  List<Offset> get corners {
    if (!isRotated) {
      return [rect.topLeft, rect.topRight, rect.bottomRight, rect.bottomLeft];
    }
    final hw = rect.width * 0.5;
    final hh = rect.height * 0.5;
    return [
      toWorld(Offset(-hw, -hh)),
      toWorld(Offset(hw, -hh)),
      toWorld(Offset(hw, hh)),
      toWorld(Offset(-hw, hh)),
    ];
  }

  /// Axis-aligned enclosing rectangle in image coordinates.
  Rect get boundingRect {
    if (!isRotated) return rect;
    final c = rect.center;
    final cos = math.cos(angle).abs();
    final sin = math.sin(angle).abs();
    final hw = 0.5 * (rect.width * cos + rect.height * sin);
    final hh = 0.5 * (rect.width * sin + rect.height * cos);
    return Rect.fromLTRB(c.dx - hw, c.dy - hh, c.dx + hw, c.dy + hh);
  }

  /// Whether image point [p] lies inside this (possibly rotated) box,
  /// optionally inflated by [pad] pixels on each side.
  bool containsPoint(Offset p, {double pad = 0}) {
    if (!isRotated) {
      return pad == 0 ? rect.contains(p) : rect.inflate(pad).contains(p);
    }
    final l = toLocal(p);
    return l.dx.abs() <= rect.width * 0.5 + pad &&
        l.dy.abs() <= rect.height * 0.5 + pad;
  }

  PixelRect toPixelRect() => PixelRect(
    left: rect.left,
    top: rect.top,
    right: rect.right,
    bottom: rect.bottom,
    angle: angle,
    mask: useMask ? mask : null,
  );

  double get area => math.max(0.0, rect.width) * math.max(0.0, rect.height);

  /// Exact intersection area with [other] via Sutherland-Hodgman polygon clipping.
  double interArea(EditBox other) {
    if (!isRotated && !other.isRotated) {
      final i = rect.intersect(other.rect);
      return (i.width > 0 && i.height > 0) ? i.width * i.height : 0;
    }
    if (!boundingRect.overlaps(other.boundingRect)) return 0;
    var poly = corners;
    final clip = other.corners;
    for (var i = 0; i < 4; i++) {
      final a = clip[i];
      final b = clip[(i + 1) % 4];
      poly = _clipHalfplane(poly, a, b);
      if (poly.isEmpty) return 0;
    }
    return _polygonArea(poly);
  }

  /// Exact rotated IoU in `[0, 1]`.
  double obbIou(EditBox other) {
    final inter = interArea(other);
    if (inter <= 0) return 0;
    final union = area + other.area - inter;
    return union <= 0 ? 0 : inter / union;
  }

  /// Share of this box's area lying inside [other].
  double shareInside(EditBox other) {
    final a = area;
    return a <= 0 ? 0 : interArea(other) / a;
  }

  bool overlapsBox(EditBox other) => interArea(other) > 0;
}

List<Offset> _clipHalfplane(List<Offset> poly, Offset a, Offset b) {
  if (poly.isEmpty) return const [];
  final ex = b.dx - a.dx;
  final ey = b.dy - a.dy;
  double inside(Offset p) => ex * (p.dy - a.dy) - ey * (p.dx - a.dx);
  final out = <Offset>[];
  var prev = poly.last;
  var prevD = inside(prev);
  for (final curr in poly) {
    final currD = inside(curr);
    if (currD >= 0) {
      if (prevD < 0) {
        final t = prevD / (prevD - currD);
        out.add(
          Offset(
            prev.dx + t * (curr.dx - prev.dx),
            prev.dy + t * (curr.dy - prev.dy),
          ),
        );
      }
      out.add(curr);
    } else if (prevD >= 0) {
      final t = prevD / (prevD - currD);
      out.add(
        Offset(
          prev.dx + t * (curr.dx - prev.dx),
          prev.dy + t * (curr.dy - prev.dy),
        ),
      );
    }
    prev = curr;
    prevD = currD;
  }
  return out;
}

double _polygonArea(List<Offset> poly) {
  if (poly.length < 3) return 0;
  var s = 0.0;
  for (var i = 0; i < poly.length; i++) {
    final a = poly[i];
    final b = poly[(i + 1) % poly.length];
    s += a.dx * b.dy - b.dx * a.dy;
  }
  return s.abs() * 0.5;
}

const manualClass = 'manual';

/// Stable colour per class.
Color classColor(String name) {
  const palette = [
    Color(0xFFE5484D),
    Color(0xFF30A46C),
    Color(0xFF3E63DD),
    Color(0xFFF76B15),
    Color(0xFF8E4EC6),
    Color(0xFF12A594),
    Color(0xFFD6409F),
    Color(0xFF978365),
    Color(0xFF0090FF),
    Color(0xFFAB4ABA),
    Color(0xFF5BB98B),
  ];
  if (name == manualClass) return const Color(0xFF8B8D98);
  final h = name.codeUnits.fold<int>(0, (a, c) => (a * 31 + c) & 0x7fffffff);
  return palette[h % palette.length];
}

/// One opened image and its boxes.
class Shot {
  Shot(
    this.image,
    this.size,
    this.boxes, {
    this.hidden = const [],
    this.cameraPhoto = false,
    this.tileLarge,
  });

  /// [image] with what the model found on it.
  factory Shot.detected(File image, Detected d, {bool? tileLarge}) => Shot(
    image,
    Size(d.width.toDouble(), d.height.toDouble()),
    d.regions.map(EditBox.fromRegion).toList(),
    hidden: d.hidden.map(EditBox.fromRegion).toList(),
    cameraPhoto: d.cameraPhoto,
    tileLarge: tileLarge,
  );

  /// Detections below the review threshold: outlined in the redact editor,
  /// where a tap on one adds a selected [BoxSource.tapped] copy to [boxes].
  /// Never changed themselves.
  final List<EditBox> hidden;

  final File image;

  /// A camera photo, outside the screenshot domain the model is calibrated on.
  final bool cameraPhoto;

  /// Tiling mode active when this shot was detected, forwarded to export
  /// self-check so cache misses match the detection pass.
  final bool? tileLarge;

  /// Pixels; box coordinates use it.
  final Size size;
  List<EditBox> boxes;

  String get name => image.uri.pathSegments.last;
}

double iou(Rect a, Rect b) {
  final i = a.intersect(b);
  if (i.width <= 0 || i.height <= 0) return 0;
  final inter = i.width * i.height;
  return inter / (a.width * a.height + b.width * b.height - inter);
}

/// Selects boxes already covering a found region and adds the rest as
/// selected boxes of [className]. Returns how many were added.
int mergeFound(List<EditBox> boxes, Iterable<Rect> found, String className) {
  var added = 0;
  for (final r in found) {
    final probe = EditBox(
      rect: r,
      className: className,
      selected: true,
      source: BoxSource.found,
    );
    final existing = boxes.where((b) => b.obbIou(probe) > 0.5).toList();
    if (existing.isNotEmpty) {
      for (final b in existing) {
        b.selected = true;
      }
    } else {
      boxes.add(probe);
      added++;
    }
  }
  return added;
}
