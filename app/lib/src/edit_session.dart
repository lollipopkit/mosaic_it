import 'package:material_ui/material_ui.dart';

import 'boxes.dart';
import 'rust/api.dart';

/// A batch of opened images under edit: which one is shown, the box being
/// edited, and undo / redo of every change to boxes.
///
/// Callers mutate boxes between [record] and [changed]: [record] saves the
/// shot's boxes as they were, so [undo] can put them back.
class EditSession extends ChangeNotifier {
  EditSession(this.shots);

  final List<Shot> shots;
  int _index = 0;
  EditBox? _active;
  final _undo = <EditSnapshot>[];
  final _redo = <EditSnapshot>[];

  /// Snapshots kept per direction; older ones are dropped.
  static const historyLimit = 100;

  int get index => _index;
  Shot get shot => shots[_index];

  set index(int i) {
    if (i == _index) return;
    _index = i;
    _active = null;
    notifyListeners();
  }

  /// The box being moved, resized or re-classed; drawn with handles.
  EditBox? get active => _active;
  set active(EditBox? b) {
    if (b == _active) return;
    _active = b;
    notifyListeners();
  }

  /// Boxes changed: redraw everything that shows them.
  void changed() => notifyListeners();

  bool get canUndo => _undo.isNotEmpty;
  bool get canRedo => _redo.isNotEmpty;

  /// Saves [shot]'s boxes (defaults to the current one) before a change.
  void record([Shot? shot]) => commit(capture(shot));

  /// Captures a snapshot of [shot]'s boxes without mutating undo/redo history.
  /// Pair with [commit] when a gesture succeeds or [restore] if cancelled.
  EditSnapshot capture([Shot? shot]) => EditSnapshot._of(shot ?? this.shot);

  /// Records a previously [capture]d pre-edit snapshot onto the undo stack.
  void commit(EditSnapshot before) {
    _undo.add(before);
    if (_undo.length > historyLimit) _undo.removeAt(0);
    _redo.clear();
  }

  /// Restores a previously [capture]d snapshot without touching undo/redo
  /// history, used when an in-progress gesture is cancelled.
  ///
  /// Pass `notify: false` when called during widget lifecycle hooks
  /// (`didUpdateWidget`, `dispose`) or inside an existing listener callback.
  void restore(EditSnapshot snapshot, {bool notify = true}) {
    snapshot._restore();
    if (snapshot._shot == shot && !snapshot._shot.boxes.contains(_active)) {
      _active = null;
    }
    if (notify) notifyListeners();
  }

  void undo() => _swap(_undo, _redo);
  void redo() => _swap(_redo, _undo);

  void _swap(List<EditSnapshot> from, List<EditSnapshot> to) {
    if (from.isEmpty) return;
    final s = from.removeLast();
    to.add(EditSnapshot._of(s._shot));
    s._restore();
    _index = shots.indexOf(s._shot);
    if (!s._shot.boxes.contains(_active)) _active = null;
    notifyListeners();
  }

  /// [b] and the boxes of the same value (its group) in the shown shot.
  List<EditBox> groupOf(EditBox b) => b.group == null
      ? [b]
      : [
          for (final x in shot.boxes)
            if (x.group == b.group) x,
        ];

  /// Makes [b] (and its group) part of [a]'s value: one group, [a]'s class,
  /// all selected. Recorded for undo.
  void merge(EditBox a, EditBox b) {
    if (groupOf(a).contains(b)) return;
    record();
    final id =
        a.group ??
        b.group ??
        shot.boxes.fold<int>(
          0,
          (m, x) => x.group != null && x.group! >= m ? x.group! + 1 : m,
        );
    for (final x in [...groupOf(a), ...groupOf(b)]) {
      x
        ..group = id
        ..className = a.className
        ..selected = true;
      if (a.className != 'person') {
        x
          ..mask = null
          ..useMask = false;
      }
    }
    changed();
  }

  /// Gives [b]'s value class [c] and selects it. Recorded for undo.
  void reclass(EditBox b, String c) {
    final parts = groupOf(b);
    if (parts.every((x) => x.className == c && x.selected)) return;
    record();
    for (final x in parts) {
      x
        ..className = c
        ..selected = true;
      if (c != 'person') {
        x
          ..mask = null
          ..useMask = false;
      }
    }
    changed();
  }

  /// Deletes [b]'s value (every line of it). Recorded for undo.
  void remove(EditBox b) {
    record();
    final parts = groupOf(b);
    shot.boxes.removeWhere(parts.contains);
    if (parts.contains(_active)) _active = null;
    changed();
  }

  /// Makes every box of [b]'s value a value of its own. Recorded for undo.
  void split(EditBox b) {
    if (b.group == null) return;
    record();
    for (final x in groupOf(b)) {
      x.group = null;
    }
    changed();
  }

  /// Toggles contour-mask vs rectangle redaction on [b]. Recorded for undo.
  void toggleMask(EditBox b) {
    if (b.mask == null) return;
    record();
    b.useMask = !b.useMask;
    changed();
  }

  /// Selected boxes across the batch.
  int get selectedCount =>
      shots.fold(0, (n, s) => n + s.boxes.where((b) => b.selected).length);
}

/// One shot's boxes and their mutable state at one moment.
class EditSnapshot {
  EditSnapshot._of(this._shot)
    : _boxes = [
        for (final b in _shot.boxes)
          (
            b,
            b.rect,
            b.angle,
            b.className,
            b.selected,
            b.group,
            b.mask,
            b.useMask,
          ),
      ];

  final Shot _shot;
  final List<(EditBox, Rect, double, String, bool, int?, RegionMaskData?, bool)>
  _boxes;

  void _restore() {
    _shot.boxes = [
      for (final (b, rect, angle, cls, sel, group, mask, useMask) in _boxes)
        b
          ..rect = rect
          ..angle = angle
          ..className = cls
          ..selected = sel
          ..group = group
          ..mask = mask
          ..useMask = useMask,
    ];
  }
}
