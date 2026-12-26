import 'dart:async';
import 'dart:math' as math;
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/gestures.dart'
    show PointerPanZoomEndEvent, PointerPanZoomStartEvent;
import 'package:material_ui/material_ui.dart';

import '../l10n/app_localizations.dart';
import 'boxes.dart';
import 'edit_session.dart';
import 'l10n.dart';
import 'rust/api.dart';

/// Converts straight RGBA bytes into premultiplied RGBA as required by
/// [ui.PixelFormat.rgba8888]. Avoids copying when every pixel is fully opaque
/// or transparent (the common case for rectangular redactions).
Uint8List premultiplyRgba(Uint8List straight) {
  var hasPartial = false;
  for (var i = 3; i < straight.length; i += 4) {
    final a = straight[i];
    if (a != 0 && a != 255) {
      hasPartial = true;
      break;
    }
  }
  if (!hasPartial) return straight;
  final out = Uint8List.fromList(straight);
  for (var i = 0; i + 3 < out.length; i += 4) {
    final a = out[i + 3];
    if (a == 0) {
      out[i] = 0;
      out[i + 1] = 0;
      out[i + 2] = 0;
    } else if (a < 255) {
      out[i] = (out[i] * a + 127) ~/ 255;
      out[i + 1] = (out[i + 1] * a + 127) ~/ 255;
      out[i + 2] = (out[i + 2] * a + 127) ~/ 255;
    }
  }
  return out;
}

/// [patches] as images where they go, in image pixels.
Future<List<(Rect, ui.Image)>> decodePatches(List<PreviewPatch> patches) =>
    Future.wait(
      patches
          .where((p) => p.width > 0 && p.height > 0 && p.rgba.isNotEmpty)
          .map((p) async {
            final done = Completer<ui.Image>();
            ui.decodeImageFromPixels(
              premultiplyRgba(p.rgba),
              p.width,
              p.height,
              ui.PixelFormat.rgba8888,
              done.complete,
            );
            return (
              Rect.fromLTWH(
                p.left.toDouble(),
                p.top.toDouble(),
                p.width.toDouble(),
                p.height.toDouble(),
              ),
              await done.future,
            );
          }),
    );

/// A dashed rectangle with [width] screen-pixel strokes; [px] is one screen
/// pixel in canvas units.
void drawDashedRect(
  Canvas canvas,
  Rect r,
  Color color,
  double px,
  double width,
) {
  final paint = Paint()
    ..style = PaintingStyle.stroke
    ..strokeWidth = width * px
    ..color = color;
  final dash = 5 * px;
  final gap = 3.5 * px;
  void line(Offset a, Offset b) {
    final len = (b - a).distance;
    if (len == 0) return;
    final dir = (b - a) / len;
    for (var t = 0.0; t < len; t += dash + gap) {
      final e = t + dash < len ? t + dash : len;
      canvas.drawLine(a + dir * t, a + dir * e, paint);
    }
  }

  line(r.topLeft, r.topRight);
  line(r.topRight, r.bottomRight);
  line(r.bottomRight, r.bottomLeft);
  line(r.bottomLeft, r.topLeft);
}

/// The shown image of [session] with its boxes.
///
/// - Tap toggles a box (or adds a tapped hidden detection).
/// - Long press makes the box active and calls [onLongPress] (its menu).
/// - Drag on the active box moves it, drag on a corner handle resizes it.
/// - With [drawing], a one-finger drag draws a box of [drawClass].
/// - Two fingers always zoom and pan.
class BoxEditor extends StatefulWidget {
  const BoxEditor({
    super.key,
    required this.session,
    this.drawing = false,
    this.drawClass = manualClass,
    this.fill,
    this.onLongPress,
    this.merging = false,
    this.mergeFrom,
    this.onMergePick,
    this.fitPadding = EdgeInsets.zero,
    this.peekOriginal = false,
    this.onNeedMask,
  });

  /// Called when a `person` box is newly drawn, tapped from hidden/suggested,
  /// or resized/moved/rotated so the parent can compute a fresh contour mask.
  final ValueChanged<EditBox>? onNeedMask;

  /// Kept clear when the image is fitted: what floats over the editor. The
  /// image still pans under it.
  final EdgeInsets fitPadding;

  /// Temporarily hides redaction fill patches so the user can inspect the
  /// underlying pixels while keeping box outlines visible.
  final bool peekOriginal;

  final EditSession session;
  final bool drawing;

  /// Class of boxes drawn with [drawing].
  final String drawClass;

  /// How selected boxes will be hidden; the editor shows exactly that.
  final Fill? fill;

  /// Called with the box and its rectangle on screen, for a menu beside it.
  final void Function(EditBox box, Rect onScreen)? onLongPress;

  /// The user picks boxes to merge: a tap on a box calls [onMergePick] with
  /// it instead of selecting it, a tap elsewhere with null (merging ends).
  final bool merging;

  /// The box the merge starts from, highlighted.
  final EditBox? mergeFrom;
  final ValueChanged<EditBox?>? onMergePick;

  @override
  State<BoxEditor> createState() => _BoxEditorState();
}

/// What a one-finger drag is doing.
sealed class _Grab {}

class _Move extends _Grab {
  _Move(this.box, this.start, this.from);
  final EditBox box;
  final Offset start;
  final Rect from;
}

class _Resize extends _Grab {
  _Resize(this.box, this.anchor);
  final EditBox box;

  /// The corner that stays put (in image coordinates).
  final Offset anchor;
}

class _Rotate extends _Grab {
  _Rotate(this.box);
  final EditBox box;
}

class _Draw extends _Grab {
  _Draw(this.start);
  final Offset start;
  Rect? rect;
}

class _BoxEditorState extends State<BoxEditor> {
  final _view = TransformationController();

  /// Image size, viewport and padding the view was last fitted for.
  (Size, Size, EdgeInsets)? _fittedFor;
  double _fitScale = 1;

  _Grab? _grab;
  EditSnapshot? _pendingSnapshot;
  bool _tapping = false;
  final _pointers = <int>{};
  final _panZooms = <int>{};

  /// Stays true for the entire touch cycle once a second pointer or trackpad
  /// pan/zoom activates, preventing trailing single-finger moves or taps from
  /// drawing, panning, or toggling boxes when fingers lift asynchronously.
  bool _multiGesture = false;

  /// Tracks overlapping boxes already cycled past at a tap position so repeated
  /// taps at the same spot reach every box underneath cleanly.
  ({Shot shot, Offset pos, Set<EditBox> skipped})? _tapCycle;

  /// Two or more fingers down: the view zooms and pans.
  bool get _multi => _pointers.length > 1;
  bool get _panZoomActive => _panZooms.isNotEmpty;

  /// Redaction previews of the selected boxes, and what they were made for.
  List<(Rect, ui.Image)> _previews = [];
  String? _previewKey;
  Timer? _previewTimer;

  EditSession get _s => widget.session;
  Shot get _shot => _s.shot;
  Size get _size => _shot.size;

  /// Screen pixels around a handle that still grab it.
  static const _handleReach = 22.0;

  /// Screen pixels above the top edge where the rotation handle sits.
  static const _rotateStem = 24.0;

  /// Screen pixels a drag on the active box must travel before moving starts,
  /// preventing finger jitter during a long-press from editing the active box.
  static const _moveSlop = 4.0;

  /// Angles within ~3 deg of horizontal snap cleanly to 0 when rotating.
  static const _snapRad = 0.052;
  static const _minScale = 0.05, _maxScale = 16.0;

  @override
  void initState() {
    super.initState();
    _s.addListener(_changed);
  }

  @override
  void didUpdateWidget(BoxEditor old) {
    super.didUpdateWidget(old);
    if (old.session != widget.session) {
      old.session.removeListener(_changed);
      final snap = _pendingSnapshot;
      _grab = null;
      _pendingSnapshot = null;
      if (snap != null) old.session.restore(snap, notify: false);
      widget.session.addListener(_changed);
      _tapCycle = null;
    } else if (old.drawing && !widget.drawing && _grab is _Draw) {
      _grab = null;
    }
  }

  @override
  void dispose() {
    _s.removeListener(_changed);
    final snap = _pendingSnapshot;
    _grab = null;
    _pendingSnapshot = null;
    if (snap != null) _s.restore(snap, notify: false);
    _view.dispose();
    _previewTimer?.cancel();
    for (final (_, im) in _previews) {
      im.dispose();
    }
    super.dispose();
  }

  void _changed() {
    if (!_tapping) _tapCycle = null;
    if (_fittedFor?.$1 != _size) _fittedFor = null;
    final grabbedBox = switch (_grab) {
      _Move(:final box) => box,
      _Resize(:final box) => box,
      _Rotate(:final box) => box,
      _Draw() || null => null,
    };
    if (grabbedBox != null) {
      if (!_shot.boxes.contains(grabbedBox)) {
        _grab = null;
        _pendingSnapshot = null;
      } else if (_s.active != grabbedBox) {
        final snap = _pendingSnapshot;
        _grab = null;
        _pendingSnapshot = null;
        if (snap != null) _s.restore(snap, notify: false);
      }
    }
    setState(() {});
  }

  double get _zoom => _view.value.getMaxScaleOnAxis();

  // --- previews -----------------------------------------------------------

  /// Schedules new previews when the selection or the fill changed. The old
  /// ones stay on screen until the new ones are decoded.
  void _refreshPreviews() {
    final f = widget.fill;
    final selected = [
      for (final b in _shot.boxes)
        if (b.selected) b.toPixelRect(),
    ];
    final path = _shot.image.path;
    final key = f == null
        ? null
        : '$path ${f.style} ${f.color} ${f.seed} ${[for (final r in selected) '${r.left},${r.top},${r.right},${r.bottom}@${r.angle.toStringAsFixed(4)}#${r.mask == null ? 0 : identityHashCode(r.mask)}'].join(';')}';
    if (key == _previewKey) return;
    _previewKey = key;
    _previewTimer?.cancel();
    if (f == null || selected.isEmpty) {
      _setPreviews([]);
      return;
    }
    _previewTimer = Timer(const Duration(milliseconds: 80), () async {
      final patches = await redactionPreview(
        imagePath: path,
        rects: selected,
        fill: f,
      );
      final next = await decodePatches(patches);
      if (!mounted || key != _previewKey) {
        for (final (_, im) in next) {
          im.dispose();
        }
        return;
      }
      _setPreviews(next);
    });
  }

  void _setPreviews(List<(Rect, ui.Image)> next) {
    final old = _previews;
    setState(() => _previews = next);
    for (final (_, im) in old) {
      im.dispose();
    }
  }

  // --- geometry -----------------------------------------------------------

  /// Fits the image into [viewport]. When only the viewport or padding
  /// changed (rotation, fold, a bar appearing), the zoom relative to the fit
  /// and the image point at the centre are kept.
  void _fit(Size viewport) {
    final pad = widget.fitPadding;
    final key = (_size, viewport, pad);
    if (_fittedFor == key) return;
    Size deflate(Size v, EdgeInsets p) => Size(
      math.max(0.0, v.width - p.horizontal),
      math.max(0.0, v.height - p.vertical),
    );
    Offset centre(Size v, EdgeInsets p) =>
        Offset(p.left, p.top) + deflate(v, p).center(Offset.zero);
    final area = deflate(viewport, pad);
    final fit = math.min(area.width / _size.width, area.height / _size.height);
    if (!fit.isFinite || fit <= 0) return;
    final clampedFit = fit.clamp(_minScale, _maxScale);
    final old = _fittedFor;
    _fittedFor = key;
    var zoom = clampedFit;
    var focus = _size.center(Offset.zero);
    if (old != null && old.$1 == _size) {
      zoom = (_zoom / _fitScale * clampedFit).clamp(_minScale, _maxScale);
      focus = MatrixUtils.transformPoint(
        Matrix4.inverted(_view.value),
        centre(old.$2, old.$3),
      );
    }
    _fitScale = clampedFit;
    final t = centre(viewport, pad) - focus * zoom;
    _view.value = Matrix4.identity()
      ..translateByDouble(t.dx, t.dy, 0, 1)
      ..scaleByDouble(zoom, zoom, zoom, 1);
  }

  /// The below-threshold detections a tap on an empty spot adds (not drawn:
  /// most are noise): not where a box already is (a weaker duplicate of it,
  /// or one a tap has added).
  List<EditBox> get _offered => [
    for (final h in _shot.hidden)
      if (!_covered(h)) h,
  ];

  /// Boxes under [p] ordered for tap selection with a strict total order:
  /// sort by area ascending, group adjacent comparable-area boxes (within 2x
  /// of the group's smallest area), and rank each group by selected first,
  /// then higher score, then smaller area.
  List<EditBox> _hitsAt(Offset p) {
    final hits = [
      for (final b in _shot.boxes)
        if (b.containsPoint(p)) b,
    ];
    if (hits.length <= 1) return hits;
    hits.sort((a, b) => a.area.compareTo(b.area));
    final out = <EditBox>[];
    var i = 0;
    while (i < hits.length) {
      final anchor = hits[i].area;
      var j = i + 1;
      while (j < hits.length &&
          (anchor <= 0 ? hits[j].area <= 0 : hits[j].area <= anchor * 2.0)) {
        j++;
      }
      final group = hits.sublist(i, j)
        ..sort((a, b) {
          if (a.selected != b.selected) return a.selected ? -1 : 1;
          final sa = a.score ?? 1.0;
          final sb = b.score ?? 1.0;
          final sc = sb.compareTo(sa);
          if (sc != 0) return sc;
          return a.area.compareTo(b.area);
        });
      out.addAll(group);
      i = j;
    }
    return out;
  }

  /// Highest-confidence hidden candidate under [p] (breaking ties by smaller
  /// area) so tapping an unboxed region never grabs a tiny noise fragment.
  EditBox? _hitHidden(Offset p) {
    EditBox? best;
    for (final b in _offered) {
      if (!b.containsPoint(p)) continue;
      if (best == null) {
        best = b;
        continue;
      }
      final sc = (b.score ?? 0.0).compareTo(best.score ?? 0.0);
      if (sc > 0 || (sc == 0 && b.area < best.area)) {
        best = b;
      }
    }
    return best;
  }

  /// Image-coordinate centre of the rotation handle of [b].
  Offset _rotateHandle(EditBox b) =>
      b.toWorld(Offset(0, -b.rect.height * 0.5 - _rotateStem / _zoom));

  /// The corner of the active box near [p], as the opposite (fixed) corner.
  Offset? _handleAnchor(EditBox b, Offset p) {
    final reach = _handleReach / _zoom;
    final cs = b.corners;
    for (var i = 0; i < 4; i++) {
      if ((cs[i] - p).distance <= reach) return cs[(i + 2) % 4];
    }
    return null;
  }

  Rect _clamp(Rect r) => r.intersect(Offset.zero & _size);

  // --- pointers -----------------------------------------------------------

  Offset _toScene(Offset viewportPos) => _view.toScene(viewportPos);

  void _panZoomStart(PointerPanZoomStartEvent e) {
    _panZooms.add(e.pointer);
    _multiGesture = true;
    _end(cancel: true);
    setState(() {});
  }

  void _panZoomEnd(PointerPanZoomEndEvent e) {
    if (!_panZooms.remove(e.pointer)) return;
    setState(() {});
  }

  void _down(PointerDownEvent e) {
    final fresh = _pointers.isEmpty;
    _pointers.add(e.pointer);
    if (fresh && !_panZoomActive) _multiGesture = false;
    if (_multi || _panZoomActive) {
      _multiGesture = true;
      // A second finger (anywhere in the viewport, inside or outside the image)
      // switches the cycle to zoom/pan and cancels any in-progress draw/edit.
      _end(cancel: true);
      setState(() {});
      return;
    }
    final p = _toScene(e.localPosition);
    final a = _s.active;
    _Grab? g;
    if (a != null) {
      final reach = _handleReach / _zoom;
      if ((_rotateHandle(a) - p).distance <= reach) {
        g = _Rotate(a);
      } else {
        final anchor = _handleAnchor(a, p);
        if (anchor != null) {
          g = _Resize(a, anchor);
        } else if (a.containsPoint(p)) {
          g = _Move(a, p, a.rect);
        }
      }
    }
    if (g == null && widget.drawing && (Offset.zero & _size).contains(p)) {
      g = _Draw(p);
    }
    if (g != null) {
      _pendingSnapshot = null;
      setState(() => _grab = g);
    }
  }

  void _move(PointerMoveEvent e) {
    if (_multiGesture || _panZoomActive) return;
    final g = _grab;
    if (g == null) {
      // One finger on nothing to grab moves the view. Done here, not by the
      // viewer, so a drag that starts on a box never pans first.
      if (!widget.drawing) {
        _view.value = Matrix4.translationValues(
          e.localDelta.dx,
          e.localDelta.dy,
          0,
        )..multiply(_view.value);
      }
      return;
    }
    final p = _toScene(e.localPosition);
    // Ignore tiny finger jitter before starting a move so a long-press on the
    // active box never edits it or drops its silhouette mask.
    if (_pendingSnapshot == null &&
        g is _Move &&
        (p - g.start).distance < _moveSlop / _zoom) {
      return;
    }
    // Capture a pending snapshot before the first mutation; it is committed
    // only when the gesture finishes normally so cancelling never touches
    // undo/redo history.
    if (_pendingSnapshot == null && g is! _Draw) {
      _pendingSnapshot = _s.capture();
      // Clear any stale contour mask before geometry changes so an edited box
      // never paints an offset silhouette; `_end` requests a fresh mask.
      final movedBox = switch (g) {
        _Move(:final box) => box,
        _Resize(:final box) => box,
        _Rotate(:final box) => box,
        _Draw() => null,
      };
      if (movedBox != null && movedBox.mask != null) {
        movedBox
          ..mask = null
          ..useMask = false;
      }
    }
    setState(() {
      switch (g) {
        case _Move(:final box, :final start, :final from):
          final shifted = from.shift(p - start);
          final probe = EditBox(
            rect: shifted,
            angle: box.angle,
            className: box.className,
            selected: box.selected,
            source: box.source,
          ).boundingRect;
          // Keep whole inside the image; if wider/taller than the image, keep centre inside.
          final double dx;
          if (probe.width >= _size.width) {
            dx = shifted.center.dx.clamp(0.0, _size.width) - shifted.center.dx;
          } else if (probe.left < 0) {
            dx = -probe.left;
          } else if (probe.right > _size.width) {
            dx = _size.width - probe.right;
          } else {
            dx = 0.0;
          }
          final double dy;
          if (probe.height >= _size.height) {
            dy = shifted.center.dy.clamp(0.0, _size.height) - shifted.center.dy;
          } else if (probe.top < 0) {
            dy = -probe.top;
          } else if (probe.bottom > _size.height) {
            dy = _size.height - probe.bottom;
          } else {
            dy = 0.0;
          }
          box.rect = shifted.shift(Offset(dx, dy));
        case _Resize(:final box, :final anchor):
          if (!box.isRotated) {
            box.rect = _clamp(Rect.fromPoints(anchor, p));
          } else {
            final q = Offset(
              p.dx.clamp(0.0, _size.width),
              p.dy.clamp(0.0, _size.height),
            );
            final d = q - anchor;
            final cos = math.cos(box.angle);
            final sin = math.sin(box.angle);
            final maxDim = math.max(_size.width, _size.height);
            final rawU = d.dx * cos + d.dy * sin;
            final rawV = -d.dx * sin + d.dy * cos;
            final su = rawU < 0 ? -1.0 : 1.0;
            final sv = rawV < 0 ? -1.0 : 1.0;
            final du = rawU.abs().clamp(4.0, maxDim);
            final dv = rawV.abs().clamp(4.0, maxDim);
            // Reconstruct centre directly from anchor + signed local vector so
            // the fixed opposite corner never drifts when clamped.
            final signedU = su * du;
            final signedV = sv * dv;
            final center =
                anchor +
                Offset(
                  (signedU * cos - signedV * sin) * 0.5,
                  (signedU * sin + signedV * cos) * 0.5,
                );
            box.rect = Rect.fromCenter(center: center, width: du, height: dv);
          }
        case _Rotate(:final box):
          final c = box.rect.center;
          final raw = math.atan2(p.dy - c.dy, p.dx - c.dx) + math.pi / 2;
          final ang = canonicalizeAngle(raw);
          box.angle = ang.abs() < _snapRad ? 0 : ang;
        case _Draw():
          g.rect = _clamp(Rect.fromPoints(g.start, p));
      }
    });
  }

  void _up(PointerEvent e) {
    final wasMulti = _multi;
    _pointers.remove(e.pointer);
    _end(cancel: e is PointerCancelEvent || _multiGesture);
    if (wasMulti != _multi) setState(() {});
  }

  void _end({required bool cancel}) {
    final g = _grab;
    if (g == null) return;
    final snap = _pendingSnapshot;
    _pendingSnapshot = null;
    setState(() => _grab = null);
    if (g is _Draw) {
      final r = g.rect;
      final min = 3 / _fitScale;
      if (cancel || r == null || r.width < min || r.height < min) return;
      _s.record();
      final b = EditBox(
        rect: r,
        className: widget.drawClass,
        selected: true,
        source: BoxSource.drawn,
      );
      _shot.boxes.add(b);
      _s.changed();
      if (b.className == 'person') widget.onNeedMask?.call(b);
    } else if (snap != null) {
      if (cancel) {
        _s.restore(snap);
        return;
      }
      _tapCycle = null;
      _s.commit(snap);
      _s.changed();
      final edited = switch (g) {
        _Move(:final box) => box,
        _Resize(:final box) => box,
        _Rotate(:final box) => box,
        _Draw() => null,
      };
      if (edited != null && edited.className == 'person') {
        widget.onNeedMask?.call(edited);
      }
    }
  }

  // --- taps ---------------------------------------------------------------

  void _tap(TapUpDetails d) {
    if (_multiGesture || _panZoomActive) return;
    final p = d.localPosition;
    final hits = _hitsAt(p);
    var shown = hits.isEmpty ? null : hits.first;
    var activeCycle = _tapCycle;
    if (activeCycle != null &&
        (activeCycle.shot != _shot ||
            (activeCycle.pos - p).distance > 14.0 / _zoom)) {
      activeCycle = null;
    }
    // When multiple boxes overlap at `p`, skip boxes already cycled past on
    // previous taps at this spot so every overlapping box stays reachable.
    if (hits.length > 1 && activeCycle != null) {
      final next = hits.where((h) => !activeCycle!.skipped.contains(h));
      if (next.isNotEmpty) {
        shown = next.first;
      } else {
        activeCycle = null;
        shown = hits.first;
      }
    }
    if (widget.merging) {
      _tapCycle = null;
      widget.onMergePick?.call(shown);
      return;
    }
    if (shown == null) {
      _tapCycle = null;
      _s.active = null;
      final low = _hitHidden(p);
      if (low == null) return;
      _tapping = true;
      try {
        _s.record();
        final added = EditBox(
          rect: low.rect,
          angle: low.angle,
          className: low.className,
          score: low.score,
          selected: true,
          source: BoxSource.tapped,
        );
        _shot.boxes.add(added);
        _s.changed();
        if (added.className == 'person') widget.onNeedMask?.call(added);
      } finally {
        _tapping = false;
      }
      return;
    }
    final b = shown;
    _tapping = true;
    try {
      _s.record();
      if (b.source == BoxSource.tapped) {
        // Added by a tap, so a tap takes it away again.
        _tapCycle = null;
        _shot.boxes.remove(b);
        _s.active = null;
        _s.changed();
        return;
      }
      // A value over several lines is redacted whole.
      final on = !b.selected;
      if (hits.length > 1) {
        final skipped = {...?activeCycle?.skipped, b};
        _tapCycle = (shot: _shot, pos: p, skipped: skipped);
      } else {
        _tapCycle = null;
      }
      for (final x in _s.groupOf(b)) {
        x.selected = on;
        if (on && x.className == 'person' && x.mask == null) {
          widget.onNeedMask?.call(x);
        }
      }
      _s.active = null;
      _s.changed();
    } finally {
      _tapping = false;
    }
  }

  /// A box of the shot already covers most of [line].
  bool _covered(EditBox line) =>
      _shot.boxes.any((b) => line.shareInside(b) > 0.6);

  void _longPress(LongPressStartDetails d) {
    if (_multiGesture || _panZoomActive) return;
    if (_grab != null && _pendingSnapshot != null) return;
    _grab = null;
    _tapCycle = null;
    final hits = _hitsAt(d.localPosition);
    if (hits.isEmpty) return;
    final idx = _s.active == null ? -1 : hits.indexOf(_s.active!);
    final b = idx >= 0 ? hits[(idx + 1) % hits.length] : hits.first;
    _s.active = b;
    final onScreen = MatrixUtils.transformRect(_view.value, b.boundingRect);
    widget.onLongPress?.call(b, onScreen);
  }

  @override
  Widget build(BuildContext context) {
    final l10n = AppLocalizations.of(context);
    final scheme = Theme.of(context).colorScheme;
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (mounted) _refreshPreviews();
    });
    return LayoutBuilder(
      builder: (context, c) {
        _fit(c.biggest);
        return Listener(
          behavior: HitTestBehavior.translucent,
          onPointerDown: _down,
          onPointerMove: _move,
          onPointerUp: _up,
          onPointerCancel: _up,
          onPointerPanZoomStart: _panZoomStart,
          onPointerPanZoomEnd: _panZoomEnd,
          child: InteractiveViewer(
            transformationController: _view,
            constrained: false,
            boundaryMargin: const EdgeInsets.all(double.infinity),
            minScale: _minScale,
            maxScale: _maxScale,
            // The viewer pans only with two fingers or trackpad pan/zoom;
            // one-finger panning is in [_move].
            panEnabled: _multi || _panZoomActive,
            child: GestureDetector(
              onTapUp: _tap,
              onLongPressStart: _longPress,
              child: SizedBox.fromSize(
                size: _size,
                child: Stack(
                  fit: StackFit.expand,
                  children: [
                    // Rounded by a constant amount on screen.
                    ListenableBuilder(
                      listenable: _view,
                      builder: (context, image) => ClipRRect(
                        borderRadius: BorderRadius.circular(13 / _zoom),
                        child: image,
                      ),
                      child: Image.file(
                        _shot.image,
                        key: ValueKey(_shot.image.path),
                        fit: BoxFit.fill,
                        filterQuality: FilterQuality.medium,
                      ),
                    ),
                    ListenableBuilder(
                      listenable: _view,
                      builder: (context, _) => CustomPaint(
                        painter: _BoxPainter(
                          boxes: _shot.boxes,
                          active: _s.active,
                          mergeFrom: widget.mergeFrom,
                          drawing: switch (_grab) {
                            _Draw(:final rect) => rect,
                            _ => null,
                          },
                          zoom: _zoom,
                          label: (c) => classLabel(l10n, c),
                          previews: widget.peekOriginal ? const [] : _previews,
                          accent: scheme.primary,
                          score: (s) => s.toStringAsFixed(2),
                        ),
                      ),
                    ),
                  ],
                ),
              ),
            ),
          ),
        );
      },
    );
  }
}

class _BoxPainter extends CustomPainter {
  _BoxPainter({
    required this.boxes,
    required this.active,
    required this.mergeFrom,
    required this.drawing,
    required this.zoom,
    required this.label,
    required this.previews,
    required this.accent,
    required this.score,
  });

  final List<EditBox> boxes;

  final EditBox? active;

  /// The box a merge starts from; highlighted until the second is picked.
  final EditBox? mergeFrom;
  final Rect? drawing;
  final double zoom;

  /// Display name of a class.
  final String Function(String) label;

  /// Redaction previews of the selected boxes.
  final List<(Rect, ui.Image)> previews;
  final Color accent;
  final String Function(double) score;

  static void _withRotation(Canvas canvas, EditBox b, VoidCallback draw) {
    if (!b.isRotated) {
      draw();
      return;
    }
    final c = b.rect.center;
    canvas
      ..save()
      ..translate(c.dx, c.dy)
      ..rotate(b.angle)
      ..translate(-c.dx, -c.dy);
    draw();
    canvas.restore();
  }

  @override
  void paint(Canvas canvas, Size size) {
    // Constant on-screen widths whatever the zoom.
    final px = 1 / zoom;
    for (final (r, im) in previews) {
      canvas.drawImageRect(
        im,
        Offset.zero & Size(im.width.toDouble(), im.height.toDouble()),
        r,
        Paint()..filterQuality = FilterQuality.medium,
      );
    }
    // Paint unselected dashed suggestions underneath selected solid borders so
    // low-confidence outlines never obscure active redactions.
    for (final selectedPass in const [false, true]) {
      for (final b in boxes) {
        if (b.selected != selectedPass) continue;
        final c = classColor(b.className);
        _withRotation(canvas, b, () {
          if (b.selected) {
            canvas.drawRRect(
              RRect.fromRectAndRadius(
                b.rect.inflate(px),
                Radius.circular(3 * px),
              ),
              Paint()
                ..style = PaintingStyle.stroke
                ..strokeWidth = 1.5 * px
                ..color = c,
            );
          } else {
            drawDashedRect(canvas, b.rect, c.withValues(alpha: 0.55), px, 1.5);
          }
        });
      }
    }
    if (active case final a?) {
      final c = classColor(a.className);
      _withRotation(canvas, a, () {
        canvas.drawRect(
          a.rect,
          Paint()
            ..style = PaintingStyle.stroke
            ..strokeWidth = 2 * px
            ..color = c,
        );
        // Rotation stem + circular knob above top-centre edge.
        final topMid = a.rect.topCenter;
        final knob = topMid - Offset(0, _BoxEditorState._rotateStem * px);
        canvas
          ..drawLine(
            topMid,
            knob,
            Paint()
              ..strokeWidth = 1.5 * px
              ..color = c,
          )
          ..drawCircle(knob, 6 * px, Paint()..color = Colors.white)
          ..drawCircle(
            knob,
            6 * px,
            Paint()
              ..style = PaintingStyle.stroke
              ..strokeWidth = 2 * px
              ..color = c,
          );
        for (final h in [
          a.rect.topLeft,
          a.rect.topRight,
          a.rect.bottomLeft,
          a.rect.bottomRight,
        ]) {
          canvas
            ..drawCircle(h, 6 * px, Paint()..color = Colors.white)
            ..drawCircle(
              h,
              6 * px,
              Paint()
                ..style = PaintingStyle.stroke
                ..strokeWidth = 2 * px
                ..color = c,
            );
        }
      });
      final tp = TextPainter(
        text: TextSpan(
          text: [
            label(a.className),
            if (a.score case final s?) score(s),
          ].join(' '),
          style: TextStyle(
            fontSize: 12 * px,
            fontWeight: FontWeight.w500,
            color: c.computeLuminance() > .4 ? Colors.black : Colors.white,
          ),
        ),
        textDirection: TextDirection.ltr,
      )..layout();
      final bounds = a.boundingRect;
      final chip = Rect.fromLTWH(
        bounds.left,
        bounds.top - tp.height - 4 * px,
        tp.width + 10 * px,
        tp.height + 2 * px,
      );
      canvas.drawRRect(
        RRect.fromRectAndRadius(chip, Radius.circular(4 * px)),
        Paint()..color = c,
      );
      tp.paint(canvas, chip.topLeft + Offset(5 * px, px));
    }
    if (mergeFrom case final m?) {
      _withRotation(canvas, m, () {
        canvas.drawRect(
          m.rect.inflate(3 * px),
          Paint()
            ..style = PaintingStyle.stroke
            ..strokeWidth = 3 * px
            ..color = accent,
        );
      });
    }
    if (drawing case final d?) drawDashedRect(canvas, d, accent, px, 2);
  }

  @override
  bool shouldRepaint(_BoxPainter old) => true;
}
