import 'dart:io';
import 'dart:math' as math;
import 'dart:typed_data';

import 'package:material_ui/material_ui.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:unseen/src/boxes.dart';
import 'package:unseen/src/edit_session.dart';
import 'package:unseen/src/rust/api.dart';

void main() {
  test('mergeFound selects covered boxes and adds the rest', () {
    final covered = EditBox(
      rect: const Rect.fromLTRB(0, 0, 100, 20),
      className: 'phone',
      score: 0.2,
      selected: false,
      source: BoxSource.detector,
    );
    final boxes = [covered];
    final added = mergeFound(boxes, const [
      Rect.fromLTRB(2, 1, 101, 21),
      Rect.fromLTRB(0, 200, 100, 220),
    ], 'phone');
    expect(added, 1);
    expect(covered.selected, isTrue);
    expect(boxes, hasLength(2));
    expect(boxes.last.manual, isTrue);
    expect(boxes.last.source, BoxSource.found);
    expect(covered.initialSelected, isFalse);
    expect(boxes.last.className, 'phone');
  });

  test('iou', () {
    expect(
      iou(const Rect.fromLTRB(0, 0, 10, 10), const Rect.fromLTRB(0, 0, 10, 10)),
      1,
    );
    expect(
      iou(
        const Rect.fromLTRB(0, 0, 10, 10),
        const Rect.fromLTRB(20, 20, 30, 30),
      ),
      0,
    );
    expect(
      iou(const Rect.fromLTRB(0, 0, 10, 10), const Rect.fromLTRB(5, 0, 15, 10)),
      closeTo(1 / 3, 1e-9),
    );
  });

  test('rotated EditBox hit-test, corners, bounds and undo/redo', () {
    final b = EditBox(
      rect: Rect.fromCenter(
        center: const Offset(100, 100),
        width: 100,
        height: 20,
      ),
      angle: math.pi / 4, // 45 deg
      className: 'barcode',
      selected: true,
      source: BoxSource.detector,
    );
    expect(b.isRotated, isTrue);
    expect(b.containsPoint(const Offset(100, 100)), isTrue);
    // Point along rotated +x axis (dx=30, dy=30) is inside; perpendicular (dx=30, dy=-30) is outside.
    expect(b.containsPoint(const Offset(130, 130)), isTrue);
    expect(b.containsPoint(const Offset(130, 70)), isFalse);
    expect(b.boundingRect.width, greaterThan(80));
    expect(b.corners, hasLength(4));
    expect(canonicalizeAngle(math.pi * 0.75), closeTo(-math.pi / 4, 1e-6));

    final session = EditSession([
      Shot(File('a.jpg'), const Size(400, 400), [b]),
    ]);
    session.record();
    b.angle = -0.3;
    session.changed();
    expect(b.angle, closeTo(-0.3, 1e-6));
    session.undo();
    expect(b.angle, closeTo(math.pi / 4, 1e-6));
    session.redo();
    expect(b.angle, closeTo(-0.3, 1e-6));

    // Exact rotated IoU distinguishes crossed elongated bars from identical ones.
    final barA = EditBox(
      rect: Rect.fromCenter(
        center: const Offset(100, 100),
        width: 100,
        height: 16,
      ),
      angle: 0.5,
      className: 'barcode',
      selected: true,
      source: BoxSource.detector,
    );
    final barB = EditBox(
      rect: Rect.fromCenter(
        center: const Offset(100, 100),
        width: 100,
        height: 16,
      ),
      angle: -0.5,
      className: 'barcode',
      selected: false,
      source: BoxSource.detector,
    );
    expect(barA.obbIou(barA), closeTo(1.0, 1e-4));
    expect(barA.obbIou(barB), lessThan(0.35));
    expect(barA.shareInside(barB), lessThan(0.4));
  });

  test('contour mask toggles and restores via undo/redo', () {
    final mask = RegionMaskData(
      width: 4,
      height: 4,
      data: Uint8List.fromList(List.filled(16, 255)),
    );
    final b = EditBox(
      rect: const Rect.fromLTRB(10, 10, 110, 210),
      className: 'person',
      selected: true,
      source: BoxSource.detector,
      mask: mask,
    );
    expect(b.useMask, isTrue);
    expect(b.toPixelRect().mask, isNotNull);

    final session = EditSession([
      Shot(File('p.jpg'), const Size(400, 400), [b]),
    ]);
    session.toggleMask(b);
    expect(b.useMask, isFalse);
    expect(b.toPixelRect().mask, isNull);
    session.undo();
    expect(b.useMask, isTrue);
    expect(b.toPixelRect().mask, isNotNull);
    session.redo();
    expect(b.useMask, isFalse);

    // Reclassifying away from 'person' drops the contour mask, and undo restores it.
    session.undo();
    expect(b.useMask, isTrue);
    expect(b.mask, isNotNull);
    session.reclass(b, 'face');
    expect(b.className, 'face');
    expect(b.mask, isNull);
    expect(b.useMask, isFalse);
    expect(b.toPixelRect().mask, isNull);
    session.undo();
    expect(b.className, 'person');
    expect(b.mask, same(mask));
    expect(b.useMask, isTrue);

    // Merging a person box into a non-person target also drops its mask.
    final email = EditBox(
      rect: const Rect.fromLTRB(10, 220, 200, 250),
      className: 'email',
      selected: true,
      source: BoxSource.detector,
    );
    session.shot.boxes.add(email);
    session.merge(email, b);
    expect(b.className, 'email');
    expect(b.mask, isNull);
    expect(b.useMask, isFalse);
    session.undo();
    expect(b.className, 'person');
    expect(b.mask, same(mask));
    expect(b.useMask, isTrue);
  });
}
