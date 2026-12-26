import 'dart:convert';
import 'dart:io';
import 'dart:math';

import 'package:flutter/services.dart';
import 'package:material_ui/material_ui.dart';
import 'package:path_provider/path_provider.dart';

import '../l10n/app_localizations.dart';
import 'adaptive_prefs.dart';
import 'app_icon.dart';
import 'app_icon_picker.dart';
import 'feedback_sheet.dart';
import 'intro_page.dart';
import 'l10n.dart';
import 'model_store.dart';
import 'rust/api.dart';
import 'store.dart';

import 'package:fl_lib/fl_lib.dart'
    show
        SegmentedTab,
        SegmentedTabs,
        SheetChoiceTile,
        SheetScaffold,
        libL10n,
        showResizableSheet;
import 'package:fl_lib/theme.dart';

/// App-wide settings, backed by [SettingStore].
class AppSettings {
  AppSettings({
    required this.fillStyle,
    required this.fillColor,
    this.threshold = ThresholdPreset.medium,
    this.offClasses = defaultOffClasses,
    this.adaptivePreselect = true,
    this.tileLarge = false,
    this.exportFormat = ExportFormat.png,
    this.exportMaxSide = 0,
  });

  ExportFormat exportFormat;

  /// Longest side of exported images in pixels; 0 keeps the original size.
  int exportMaxSide;

  /// How every selected box is hidden, in the editor and on export.
  FillStyle fillStyle;

  /// 0xRRGGBB for [FillStyle.solid].
  int fillColor;

  /// Scales the model's thresholds: low pre-selects more, high less.
  ThresholdPreset threshold;

  /// Adjust per-class pre-selection thresholds locally from user edits.
  bool adaptivePreselect;

  /// Tile oversized/ultra-long images into overlapping windows (false by default).
  bool tileLarge;

  /// Applies what the detector reads from the settings to [s].
  void applyTo(Session s) => s
    ..setOffClasses(classes: offClasses.toList())
    ..setThreshold(preset: threshold)
    ..setTileLarge(enabled: tileLarge);

  /// Classes detected but not pre-selected; the export check skips them.
  Set<String> offClasses;

  /// One seed per launch: random fills look the same in the preview and the
  /// export, and a video's fill does not flicker.
  static final _seed = BigInt.from(Random.secure().nextInt(1 << 32));

  Fill get fill => Fill(style: fillStyle, color: fillColor, seed: _seed);

  static SettingStore get _store => SettingStore.instance;

  static Future<AppSettings> load() async {
    await _migrateJson();
    return AppSettings(
      fillStyle:
          FillStyle.values.asNameMap()[_store.fillStyle.get()] ??
          FillStyle.solid,
      fillColor: _store.fillColor.get(),
      threshold:
          ThresholdPreset.values.asNameMap()[_store.threshold.get()] ??
          ThresholdPreset.medium,
      offClasses: _store.offClasses.get().toSet(),
      adaptivePreselect: _store.adaptivePreselect.get(),
      tileLarge: _store.tileLarge.get(),
      exportFormat:
          ExportFormat.values.asNameMap()[_store.exportFormat.get()] ??
          ExportFormat.png,
      exportMaxSide: _store.exportMaxSide.get(),
    );
  }

  Future<void> save() => Future.wait([
    _store.fillStyle.set(fillStyle.name),
    _store.fillColor.set(fillColor),
    _store.threshold.set(threshold.name),
    _store.offClasses.set(offClasses.toList()),
    _store.adaptivePreselect.set(adaptivePreselect),
    _store.tileLarge.set(tileLarge),
    _store.exportFormat.set(exportFormat.name),
    _store.exportMaxSide.set(exportMaxSide),
  ]);

  /// Moves settings.json (versions before the SQLite store) into the store.
  // TODO: remove once no install can still have settings.json.
  static Future<void> _migrateJson() async {
    final f = File(
      '${(await getApplicationSupportDirectory()).path}/settings.json',
    );
    if (!await f.exists()) return;
    try {
      final j = jsonDecode(await f.readAsString()) as Map<String, dynamic>;
      if (j['fillStyle'] case final String v) await _store.fillStyle.set(v);
      if (j['fillColor'] case final int v) await _store.fillColor.set(v);
    } on FormatException {
      // Unreadable: the store's defaults stand.
    }
    await f.delete();
  }
}

enum ExportFormat {
  png('png'),
  jpeg('jpg');

  const ExportFormat(this.extension);
  final String extension;
}

/// Longest sides offered for exported images; 0 keeps the original size.
const exportSides = [0, 2560, 1920, 1280];

/// Fill colours offered for solid redaction, 0xRRGGBB.
const fillSwatches = [
  0x000000,
  0xFFFFFF,
  0x8B8D98,
  0xFF4FA3,
  0xE5322D,
  0x1677FF,
];

class SettingsPage extends StatefulWidget {
  const SettingsPage({
    super.key,
    required this.settings,
    this.classes = const [],
    this.info,
    this.model,
    this.hasCustomModel = false,
    this.onChooseModel,
    this.onResetModel,
  });

  final AppSettings settings;

  /// The loaded model's classes, for [AppSettings.offClasses].
  final List<String> classes;

  /// The loaded model: its calibration and inference backend.
  final ModelInfo? info;

  /// Active session, used when preparing a redacted screenshot for web feedback.
  final Session? model;

  /// Whether a user-imported custom model overrides the bundled model.
  final bool hasCustomModel;

  /// Imports a model chosen by the user (advanced); returns whether a new model was loaded.
  final Future<bool> Function()? onChooseModel;

  /// Clears any user-imported model and reloads the bundled model.
  final Future<void> Function()? onResetModel;

  @override
  State<SettingsPage> createState() => _SettingsPageState();
}

enum _ModelAction { reset, choose }

class _SettingsPageState extends State<SettingsPage> {
  /// The launcher icon; null until read, or where it cannot be changed.
  AppIcon? _icon;
  _ModelAction? _activeModelAction;

  bool get _working => _activeModelAction != null;

  void _popThisRoute() {
    if (!mounted) return;
    final route = ModalRoute.of(context);
    if (route != null && route.isCurrent) {
      Navigator.of(context).pop();
    }
  }

  @override
  void initState() {
    super.initState();
    if (LauncherIcon.supported) _readIcon();
  }

  Future<void> _readIcon() async {
    final icon = await LauncherIcon.current();
    if (mounted) setState(() => _icon = icon);
  }

  Future<void> _pickIcon(AppIcon current) async {
    final icon = await showAppIconSheet(context, current);
    if (icon == null || icon == current) return;
    try {
      await LauncherIcon.set(icon);
    } on PlatformException catch (e) {
      if (!mounted) return;
      ScaffoldMessenger.of(context)
          .showSnackBar(SnackBar(content: Text(e.message ?? e.code)));
      return;
    }
    if (mounted) setState(() => _icon = icon);
  }

  void _set(void Function(AppSettings) f) {
    setState(() => f(widget.settings));
    widget.settings.save();
  }

  Future<void> _resetAdaptive(AppLocalizations t) async {
    await AdaptivePrefs.instance.reset();
    if (!mounted) return;
    setState(() {});
    ScaffoldMessenger.of(context)
        .showSnackBar(SnackBar(content: Text(t.adaptiveResetDone)));
  }

  String _styleName(AppLocalizations t) => switch (widget.settings.fillStyle) {
    FillStyle.solid => t.fillSolid,
    FillStyle.surround => t.fillSurround,
    FillStyle.blocks => t.fillBlocks,
    FillStyle.tinted => t.fillTinted,
    FillStyle.noise => t.fillNoise,
  };

  Future<void> _pickStyle() =>
      showFillSheet(context, widget.settings, () => setState(() {}));

  Future<void> _pickClasses() =>
      showDefaultClassesSheet(context, widget.settings, widget.classes, _set);

  @override
  Widget build(BuildContext context) {
    final t = AppLocalizations.of(context);
    final s = widget.settings;
    Widget header(String text) => Padding(
      padding: const EdgeInsets.fromLTRB(16, 20, 16, 6),
      child: Text(text, style: Theme.of(context).textTheme.labelLarge),
    );
    return Scaffold(
      appBar: AppBar(title: Text(t.settings)),
      body: AbsorbPointer(
        absorbing: _working,
        child: ListView(
          children: [
            header(t.appearance),
            ListTile(
              leading: const Icon(Icons.palette_outlined),
              title: Text(t.theme),
              trailing: const Icon(Icons.chevron_right),
              onTap: () => Navigator.of(context).push(
                MaterialPageRoute<void>(
                  builder: (_) => const _AppearancePage(),
                ),
              ),
            ),
            if (_icon case final icon?)
              ListTile(
                leading: const Icon(Icons.apps),
                title: Text(t.appIcon),
                trailing: AppIconPreview(icon, size: 32),
                onTap: () => _pickIcon(icon),
              ),
            header(t.redaction),
            ListTile(
              leading: const Icon(Icons.blur_on),
              title: Text(t.style),
              trailing: Text(_styleName(t)),
              onTap: _pickStyle,
            ),
            ListTile(
              leading: const Icon(Icons.tune),
              title: Text(t.threshold),
              trailing: SegmentedTabs<ThresholdPreset>(
                segments: [
                  for (final (v, label) in [
                    (ThresholdPreset.low, t.thresholdLow),
                    (ThresholdPreset.medium, t.thresholdMedium),
                    (ThresholdPreset.high, t.thresholdHigh),
                  ])
                    SegmentedTab(value: v, label: label),
                ],
                selected: s.threshold,
                onSelected: (v) => _set((s) => s.threshold = v),
              ),
            ),
            if (widget.classes.isNotEmpty)
              ListTile(
                leading: const Icon(Icons.checklist),
                title: Text(t.selectedByDefault),
                trailing: const Icon(Icons.chevron_right),
                onTap: _pickClasses,
              ),
            SwitchListTile(
              secondary: const Icon(Icons.auto_fix_high_outlined),
              title: Text(t.adaptivePreselectTitle),
              subtitle: AdaptivePrefs.instance.learnedCount > 0
                  ? Text(
                      t.adaptiveLearnedCount(
                        AdaptivePrefs.instance.learnedCount,
                      ),
                    )
                  : null,
              value: s.adaptivePreselect,
              onChanged: (v) => _set((s) => s.adaptivePreselect = v),
            ),
            SwitchListTile(
              secondary: const Icon(Icons.grid_view_outlined),
              title: Text(t.tileLargeImages),
              value: s.tileLarge,
              onChanged: (v) => _set((s) => s.tileLarge = v),
            ),
            if (AdaptivePrefs.instance.learnedCount > 0)
              ListTile(
                leading: const Icon(Icons.restart_alt),
                title: Text(t.adaptiveReset),
                onTap: () => _resetAdaptive(t),
              ),
            header(t.dataPrivacy),
            ListTile(
              leading: const Icon(Icons.flag_outlined),
              title: Text(t.feedbackTitle),
              trailing: const Icon(Icons.chevron_right),
              onTap: () => showFeedbackSheet(
                context,
                model: widget.model,
                info: widget.info,
                hasCustomModel: widget.hasCustomModel,
              ),
            ),
            header(t.model),
            if (widget.info case final i?)
              ListTile(
                leading: const Icon(Icons.info_outline),
                title: Text(
                  widget.hasCustomModel
                      ? t.customModel
                      : t.introBundledModelBody(ModelStore.bundledModelVersion),
                ),
                subtitle: Text(
                  '${i.backend} · ${t.modelClassCount(i.classes.length)}',
                ),
              ),
            if (widget.hasCustomModel && widget.onResetModel != null)
              ListTile(
                leading: const Icon(Icons.restore),
                title: Text(t.resetBundledModel),
                trailing: _activeModelAction == _ModelAction.reset
                    ? const SizedBox(
                        width: 18,
                        height: 18,
                        child: CircularProgressIndicator(strokeWidth: 2),
                      )
                    : null,
                enabled: !_working,
                onTap: () async {
                  if (_working) return;
                  setState(() => _activeModelAction = _ModelAction.reset);
                  try {
                    await widget.onResetModel!();
                    _popThisRoute();
                  } finally {
                    if (mounted) setState(() => _activeModelAction = null);
                  }
                },
              ),
            if (widget.onChooseModel case final choose?)
              ListTile(
                leading: const Icon(Icons.memory),
                title: Text(t.importModel),
                subtitle: Text(t.advanced),
                trailing: _activeModelAction == _ModelAction.choose
                    ? const SizedBox(
                        width: 18,
                        height: 18,
                        child: CircularProgressIndicator(strokeWidth: 2),
                      )
                    : null,
                enabled: !_working,
                onTap: () async {
                  if (_working) return;
                  setState(() => _activeModelAction = _ModelAction.choose);
                  try {
                    final changed = await choose();
                    if (changed) _popThisRoute();
                  } finally {
                    if (mounted) setState(() => _activeModelAction = null);
                  }
                },
              ),
            header(t.about),
            ListTile(
              leading: const Icon(Icons.wifi_off_rounded),
              title: Text(t.introOfflineTitle),
              subtitle: Text(platformNoNetPermBody(t)),
            ),
            ListTile(
              leading: const Icon(Icons.info_outline),
              title: Text(t.reviewIntro),
              trailing: const Icon(Icons.chevron_right),
              onTap: () => Navigator.of(context).push(
                MaterialPageRoute<void>(
                  builder: (ctx) => MosaicIntroPage(
                    onDone: () {
                      if (!ctx.mounted) return;
                      final route = ModalRoute.of(ctx);
                      if (route != null && route.isCurrent) {
                        Navigator.of(ctx).pop();
                      }
                    },
                  ),
                ),
              ),
            ),
            ListTile(
              leading: const Icon(Icons.code),
              title: Text(t.openSource),
              subtitle: const Text(mosaicRepoDisplay),
              trailing: const Icon(Icons.north_east, size: 18),
              onTap: () => openExternalUrl(mosaicRepoUrl),
            ),
            ListTile(
              leading: const Icon(Icons.description_outlined),
              title: Text(t.licenses),
              onTap: () => showLicensePage(context: context),
            ),
          ],
        ),
      ),
    );
  }
}

/// fl_lib's appearance settings: theme mode, colour, presets, fonts.
class _AppearancePage extends StatefulWidget {
  const _AppearancePage();

  @override
  State<_AppearancePage> createState() => _AppearancePageState();
}

class _AppearancePageState extends State<_AppearancePage> {
  @override
  Widget build(BuildContext context) {
    final a = ThemeAppearance(context, (f) {
      if (mounted) setState(f);
    });
    // Exclude fl_lib's theme-package installer row because it offers URL
    // downloads, keeping the app strictly offline.
    final installLabel = libL10n.appearanceThemeInstall;
    return Scaffold(
      appBar: AppBar(title: Text(AppLocalizations.of(context).theme)),
      body: ListView(
        children: [
          for (final r in [
            ...a.themeRows().where((r) => r.label != installLabel),
            ...a.fontRows(),
          ])
            r.build(),
        ],
      ),
    );
  }
}

/// Picks which model classes are pre-selected by default.
Future<void> showDefaultClassesSheet(
  BuildContext context,
  AppSettings settings,
  List<String> classes,
  void Function(void Function(AppSettings)) update,
) => showResizableSheet<void>(
  context,
  builder: (context) => StatefulBuilder(
    builder: (context, setSheet) {
      final l = AppLocalizations.of(context);
      final off = settings.offClasses;
      final allOn = classes.every((c) => !off.contains(c));
      final noneOn = classes.every(off.contains);
      return SheetScaffold.rows(
        title: Text(l.selectedByDefault),
        actions: [
          TextButton(
            onPressed: allOn
                ? null
                : () {
                    update((s) => s.offClasses = {...off}..removeAll(classes));
                    setSheet(() {});
                  },
            child: Text(l.selectAll),
          ),
          TextButton(
            onPressed: noneOn
                ? null
                : () {
                    update((s) => s.offClasses = {...off, ...classes});
                    setSheet(() {});
                  },
            child: Text(l.selectNone),
          ),
        ],
        rows: [
          for (final c in classes)
            CheckboxListTile(
              title: Text(classLabel(l, c)),
              value: !off.contains(c),
              onChanged: (on) {
                update(
                  (s) => s.offClasses = on == true
                      ? ({...off}..remove(c))
                      : {...off, c},
                );
                setSheet(() {});
              },
            ),
        ],
      );
    },
  ),
);

/// Picks the app launcher icon colourway.
Future<AppIcon?> showAppIconSheet(BuildContext context, AppIcon current) =>
    showResizableSheet<AppIcon>(
      context,
      builder: (context) => SheetScaffold(
        title: Text(AppLocalizations.of(context).appIcon),
        contentPadding: EdgeInsets.zero,
        child: SingleChildScrollView(child: AppIconPicker(current: current)),
      ),
    );

/// The fill styles and colours, saving each change to [settings].
Future<void> showFillSheet(
  BuildContext context,
  AppSettings settings,
  VoidCallback onChanged,
) => showResizableSheet<void>(
  context,
  restLimit: SheetScaffold.restLimit,
  builder: (context) => StatefulBuilder(
    builder: (context, setSheet) => SheetScaffold(
      title: Text(AppLocalizations.of(context).fillStyle),
      contentPadding: EdgeInsets.zero,
      child: SingleChildScrollView(
        child: FillPicker(
          settings: settings,
          onChanged: () {
            settings.save();
            setSheet(() {});
            onChanged();
          },
        ),
      ),
    ),
  ),
);

/// Fill styles, each beside a sample of it, and the colours of a solid fill.
class FillPicker extends StatelessWidget {
  const FillPicker({
    super.key,
    required this.settings,
    required this.onChanged,
  });

  final AppSettings settings;

  /// After [settings] changed; the caller saves and redraws.
  final VoidCallback onChanged;

  @override
  Widget build(BuildContext context) {
    final t = AppLocalizations.of(context);
    final scheme = Theme.of(context).colorScheme;
    final text = Theme.of(context).textTheme;
    final s = settings;
    Widget header(String label) => Padding(
      padding: const EdgeInsets.fromLTRB(16, 14, 16, 6),
      child: Text(
        label,
        style: text.labelLarge?.copyWith(color: scheme.onSurfaceVariant),
      ),
    );
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        for (final (v, label) in [
          (FillStyle.solid, t.fillSolid),
          (FillStyle.surround, t.fillSurround),
          (FillStyle.blocks, t.fillBlocks),
          (FillStyle.tinted, t.fillTinted),
          (FillStyle.noise, t.fillNoise),
        ])
          SheetChoiceTile(
            leading: FillSwatch(style: v, color: s.fillColor),
            title: label,
            selected: v == s.fillStyle,
            onTap: () {
              s.fillStyle = v;
              onChanged();
            },
          ),
        if (s.fillStyle == FillStyle.solid) ...[
          const Divider(indent: 16, endIndent: 16),
          header(t.colour),
          Padding(
            padding: const EdgeInsets.fromLTRB(12, 0, 12, 12),
            child: Wrap(
              spacing: 6,
              runSpacing: 6,
              children: [
                for (final c in fillSwatches)
                  _ColourDot(
                    color: Color(0xFF000000 | c),
                    selected: c == s.fillColor,
                    ring: scheme.primary,
                    onTap: () {
                      s.fillColor = c;
                      onChanged();
                    },
                  ),
              ],
            ),
          ),
        ],
      ],
    );
  }
}

class _ColourDot extends StatelessWidget {
  const _ColourDot({
    required this.color,
    required this.selected,
    required this.ring,
    required this.onTap,
  });

  final Color color;
  final bool selected;
  final Color ring;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) => Semantics(
    selected: selected,
    button: true,
    child: InkResponse(
      onTap: onTap,
      radius: 24,
      child: Container(
        width: 40,
        height: 40,
        padding: const EdgeInsets.all(3),
        decoration: BoxDecoration(
          shape: BoxShape.circle,
          border: Border.all(
            color: selected ? ring : Colors.transparent,
            width: 2,
          ),
        ),
        child: DecoratedBox(
          decoration: BoxDecoration(color: color, shape: BoxShape.circle),
        ),
      ),
    ),
  );
}

/// A small sample of how [style] hides a region.
class FillSwatch extends StatelessWidget {
  const FillSwatch({
    super.key,
    required this.style,
    required this.color,
    this.size = 30,
  });

  final FillStyle style;

  /// 0xRRGGBB of a solid fill.
  final int color;
  final double size;

  @override
  Widget build(BuildContext context) {
    final outline = Theme.of(context).colorScheme.outlineVariant;
    return Container(
      width: size,
      height: size,
      foregroundDecoration: BoxDecoration(
        borderRadius: BorderRadius.circular(size / 4),
        border: Border.all(color: outline),
      ),
      child: ClipRRect(
        borderRadius: BorderRadius.circular(size / 4),
        child: CustomPaint(painter: _SwatchPainter(style, color)),
      ),
    );
  }
}

class _SwatchPainter extends CustomPainter {
  _SwatchPainter(this.style, this.color);

  final FillStyle style;
  final int color;

  static const _tinted = [
    Color(0xFFE5484D),
    Color(0xFFF76B15),
    Color(0xFFE2B33C),
    Color(0xFF30A46C),
    Color(0xFF12A594),
    Color(0xFF0090FF),
    Color(0xFF3E63DD),
    Color(0xFF8E4EC6),
    Color(0xFFD6409F),
  ];

  @override
  void paint(Canvas canvas, Size size) {
    void grid(int n, Color Function(int x, int y) at) {
      final c = size.width / n;
      for (var y = 0; y < n; y++) {
        for (var x = 0; x < n; x++) {
          canvas.drawRect(
            Rect.fromLTWH(x * c, y * c, c, c),
            Paint()..color = at(x, y),
          );
        }
      }
    }

    switch (style) {
      case FillStyle.solid:
        canvas.drawRect(
          Offset.zero & size,
          Paint()..color = Color(0xFF000000 | color),
        );
      case FillStyle.surround:
        canvas.drawRect(
          Offset.zero & size,
          Paint()..color = const Color(0xFF1F1F25),
        );
      case FillStyle.blocks:
        grid(
          4,
          (x, y) => (x + y).isEven
              ? const Color(0xFF3A3A3A)
              : const Color(0xFF707070),
        );
      case FillStyle.tinted:
        grid(3, (x, y) => _tinted[y * 3 + x]);
      case FillStyle.noise:
        grid(
          10,
          (x, y) => (x * 7 + y * 13) % 3 == 0
              ? const Color(0xFF262626)
              : const Color(0xFF4C4C4C),
        );
    }
  }

  @override
  bool shouldRepaint(_SwatchPainter old) =>
      old.style != style || old.color != color;
}
