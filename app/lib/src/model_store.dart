import 'dart:async';
import 'dart:io';

import 'package:flutter/services.dart';
import 'package:path_provider/path_provider.dart';

import 'rust/api.dart';

/// Model extensions this platform runs, ordered by preference: LiteRT's
/// `.tflite` on Android, native CoreML `.mlmodelc`/`.mlpackage` (with legacy
/// `.onnx` fallback) on Apple platforms, and `.onnx` elsewhere.
final modelExtensions = Platform.isAndroid
    ? const ['.tflite']
    : (Platform.isIOS || Platform.isMacOS)
    ? const ['.mlmodelc', '.mlpackage', '.onnx']
    : const ['.onnx'];

/// Fallback version label when `bundled.stamp` is absent (e.g. unit tests).
const defaultBundledModelVersion = '0.10.0';

bool _isBundleDirExt(String path) {
  final lower = path.toLowerCase();
  return lower.endsWith('.mlmodelc') || lower.endsWith('.mlpackage');
}

String _stripTrailingSep(String path) {
  var end = path.length;
  while (end > 1 && (path[end - 1] == '/' || path[end - 1] == '\\')) {
    end--;
  }
  return path.substring(0, end);
}

String _baseName(String path) {
  final norm = _stripTrailingSep(path);
  final slash = norm.lastIndexOf(RegExp(r'[/\\]'));
  return slash >= 0 ? norm.substring(slash + 1) : norm;
}

String _stripModelExt(String fileName) {
  final lower = fileName.toLowerCase();
  for (final ext in const [
    '.mlmodelc',
    '.mlpackage',
    '.onnx',
    '.tflite',
    '.bin',
  ]) {
    if (lower.endsWith(ext) && fileName.length > ext.length) {
      return fileName.substring(0, fileName.length - ext.length);
    }
  }
  final dot = fileName.lastIndexOf('.');
  return dot > 0 ? fileName.substring(0, dot) : fileName;
}

/// Keeps the active detector model (a [modelExtensions] file plus its `.json`
/// sidecar) completely offline: either the bundled model shipped inside the
/// app package, or a local model manually imported by the user.
class ModelStore {
  static const _androidChannel = MethodChannel(
    'com.lollipopkit.unseen/bundled_model',
  );

  static String? _cachedBundledVersion;
  static FileSystemEntity? _cachedBundledEntity;
  static Future<FileSystemEntity?>? _bundledInFlight;
  static Future<Session?>? _preloaded;
  static int _preloadGen = 0;
  static final _inFlightWarmups = <Session, Future<bool>>{};

  /// Version string read from `bundled.stamp` next to the bundled model
  /// (falling back to [defaultBundledModelVersion] before extraction or in tests).
  static String get bundledModelVersion =>
      _cachedBundledVersion ?? defaultBundledModelVersion;

  static Future<Directory> _dir() async {
    final d = Directory(
      '${(await getApplicationSupportDirectory()).path}/models',
    );
    return d.create(recursive: true);
  }

  static FileSystemEntity? _modelIn(Directory d) {
    if (!d.existsSync()) return null;
    final entries = d.listSync()..sort((a, b) => a.path.compareTo(b.path));
    for (final ext in modelExtensions) {
      final wantDir = _isBundleDirExt(ext);
      for (final e in entries) {
        if (!e.path.toLowerCase().endsWith(ext)) continue;
        if (wantDir ? e is! Directory : e is! File) continue;
        if (File('${e.path}.json').existsSync()) return e;
      }
    }
    return null;
  }

  static void _readStampNear(FileSystemEntity model) {
    final stamp = File('${model.parent.path}/bundled.stamp');
    if (!stamp.existsSync()) return;
    try {
      final firstLine = stamp.readAsLinesSync().firstOrNull?.trim();
      if (firstLine != null && firstLine.isNotEmpty) {
        _cachedBundledVersion = firstLine;
      }
    } catch (_) {}
  }

  /// A custom model imported manually by the user (overrides [bundled]).
  static Future<FileSystemEntity?> custom() async => _modelIn(await _dir());

  /// Whether a user-imported custom model is currently active.
  static Future<bool> hasCustomModel() async => await custom() != null;

  /// Waits for any in-flight background warmup on [s] to finish before
  /// disposing its native resources so model files are never deleted or
  /// replaced while still mapped on the GPU.
  static Future<void> disposeSession(Session? s) async {
    if (s == null) return;
    final inflight = _inFlightWarmups[s];
    if (inflight != null) {
      try {
        await inflight;
      } catch (_) {}
    }
    if (!s.isDisposed) {
      s.dispose();
    }
  }

  /// Waits for all in-flight background warmups to finish before mutating
  /// on-disk custom model bundles or loading a replacement model.
  static Future<void> awaitWarmups() async {
    if (_inFlightWarmups.isEmpty) return;
    await Future.wait(List<Future<bool>>.of(_inFlightWarmups.values));
  }

  /// Invalidates any in-flight or completed preloaded session, waiting for
  /// active file reads and warmups to finish before disposing the native session.
  static Future<void> _invalidatePreload() async {
    _preloadGen++;
    final pending = _preloaded;
    _preloaded = null;
    if (pending != null) {
      try {
        await disposeSession(await pending);
      } catch (_) {}
    }
  }

  static const _bundledDirName = 'bundled';

  /// Removes any user-imported custom model so [load] falls back to [bundled].
  static Future<void> clearCustom() async {
    await _invalidatePreload();
    await awaitWarmups();
    final d = await _dir();
    for (final e in d.listSync()) {
      if (_baseName(e.path) == _bundledDirName) continue;
      await e.delete(recursive: true);
    }
  }

  /// Resolves the model bundled inside the app package (zero networking).
  ///
  /// - iOS / macOS: opened directly from the read-only app bundle.
  /// - Android: streamed once from APK `assets/models/` into app support.
  static Future<FileSystemEntity?> bundled() {
    if (_cachedBundledEntity != null && _cachedBundledEntity!.existsSync()) {
      return Future.value(_cachedBundledEntity);
    }
    return _bundledInFlight ??= () async {
      try {
        final found = await _resolveBundled();
        _cachedBundledEntity = found;
        return found;
      } finally {
        _bundledInFlight = null;
      }
    }();
  }

  static Future<FileSystemEntity?> _resolveBundled() async {
    if (Platform.isAndroid) {
      final dest = '${(await _dir()).path}/$_bundledDirName';
      final path = await _androidChannel.invokeMethod<String>('extract', {
        'dir': dest,
      });
      if (path == null) return null;
      final f = File(path);
      if (f.existsSync() && File('${f.path}.json').existsSync()) {
        _readStampNear(f);
        return f;
      }
      return null;
    }
    final exeDir = File(Platform.resolvedExecutable).parent;
    final candidates = <Directory>[
      if (Platform.isMacOS) Directory('${exeDir.parent.path}/Resources/models'),
      if (Platform.isIOS) Directory('${exeDir.path}/models'),
      Directory('${exeDir.path}/data/flutter_assets/models'),
      Directory('${exeDir.path}/models'),
    ];
    for (final dir in candidates) {
      if (_modelIn(dir) case final found?) {
        _readStampNear(found);
        return found;
      }
    }
    return null;
  }

  /// Reads the bundled version label from `bundled.stamp` when available.
  static Future<String> resolveBundledVersion() async {
    if (_cachedBundledVersion != null) return _cachedBundledVersion!;
    try {
      await bundled();
    } catch (_) {}
    return bundledModelVersion;
  }

  /// The active stored model (custom override first, otherwise bundled).
  static Future<FileSystemEntity?> current() async =>
      await custom() ?? await bundled();

  /// Eagerly warms lazy GPU shader pipelines in the background so the first
  /// user image hits the warm path. Safe if [s] is disposed concurrently and
  /// tracked so cleanup waits before releasing or deleting model bundles.
  static void warmupInBackground(Session? s) {
    if (s == null || s.isDisposed || _inFlightWarmups.containsKey(s)) return;
    try {
      final f = s.warmup().catchError((_) => false);
      _inFlightWarmups[s] = f;
      unawaited(
        f.whenComplete(() {
          if (identical(_inFlightWarmups[s], f)) {
            _inFlightWarmups.remove(s);
          }
        }),
      );
    } catch (_) {
      // Guard synchronous FRB disposal errors before a Future is returned.
    }
  }

  /// Starts loading the active model in the background (e.g. while the user
  /// reads the first-launch IntroPage) so [takePreloadedOrLoad] finishes immediately.
  static void preload() {
    if (_preloaded != null) return;
    final gen = _preloadGen;
    _preloaded = load().then((s) {
      if (gen != _preloadGen) {
        unawaited(disposeSession(s));
        return null;
      }
      return s;
    }, onError: (_) => null);
  }

  /// Returns an already-preloaded session if available, otherwise calls [load].
  static Future<Session?> takePreloadedOrLoad() async {
    final pending = _preloaded;
    _preloaded = null;
    if (pending != null) {
      final s = await pending;
      if (s != null) return s;
    }
    return load();
  }

  static Future<Directory> _copyDir(Directory src, String dstPath) async {
    final dst = await Directory(dstPath).create(recursive: true);
    for (final entity in src.listSync(recursive: false, followLinks: false)) {
      if (entity is Link) {
        throw FileSystemException(
          'Symlinks are not allowed inside model bundles',
          entity.path,
        );
      }
      final name = _baseName(entity.path);
      if (entity is Directory) {
        await _copyDir(entity, '${dst.path}/$name');
      } else if (entity is File) {
        await entity.copy('${dst.path}/$name');
      }
    }
    return dst;
  }

  /// Copies a model and its sidecar, picked together by the user, validates
  /// that the runtime can open it, and only then replaces any previous custom
  /// model so a corrupt import never breaks the active installation.
  static Future<Session> importAndOpen(List<String> paths) async {
    await _invalidatePreload();
    await awaitWarmups();
    final (rawModel, rawSidecar) = pickModelFiles(paths);
    final model = _stripTrailingSep(rawModel);
    final sidecar = _stripTrailingSep(rawSidecar);
    final isDir = FileSystemEntity.isDirectorySync(model);
    final String ext;
    if (isDir) {
      final lower = model.toLowerCase();
      if (lower.endsWith('.mlmodelc')) {
        ext = '.mlmodelc';
      } else if (lower.endsWith('.mlpackage')) {
        ext = '.mlpackage';
      } else {
        throw const ModelPickError.notOneModel();
      }
    } else {
      // Pickers may rename what they copy (Android's file_selector gives a
      // file without a registered MIME type another extension), so the format
      // comes from the content.
      final raf = await File(model).open();
      try {
        ext = modelExtension(await raf.read(8));
      } finally {
        await raf.close();
      }
    }
    if (!modelExtensions.contains(ext)) {
      throw const ModelPickError.notOneModel();
    }
    final stem = _stripModelExt(_baseName(model));
    final name = '$stem$ext';
    final d = await _dir();
    final stage = await Directory(
      '${d.path}/.import-${DateTime.now().microsecondsSinceEpoch}',
    ).create(recursive: true);
    try {
      final FileSystemEntity stagedModel = isDir
          ? await _copyDir(Directory(model), '${stage.path}/$name')
          : await File(model).copy('${stage.path}/$name');
      final stagedSidecar = await File(sidecar)
          .copy('${stagedModel.path}.json');
      // Validate before touching the active custom model directory.
      final validated = await open(stagedModel);
      validated.dispose();
      for (final e in d.listSync()) {
        if (e.path == stage.path || _baseName(e.path) == _bundledDirName) {
          continue;
        }
        await e.delete(recursive: true);
      }
      final FileSystemEntity dst = isDir
          ? await (stagedModel as Directory).rename('${d.path}/$name')
          : await (stagedModel as File).rename('${d.path}/$name');
      await stagedSidecar.rename('${dst.path}.json');
      return await open(dst);
    } finally {
      if (stage.existsSync()) {
        await stage.delete(recursive: true);
      }
    }
  }

  /// Loads the active model (custom override, falling back to bundled).
  static Future<Session?> load() async {
    final customEntity = await custom();
    if (customEntity != null) {
      return open(customEntity);
    }
    final bundledEntity = await bundled();
    return bundledEntity == null ? null : open(bundledEntity);
  }

  /// Loads [model], keeping compiled hardware models in the app's cache
  /// directory so later loads skip compilation.
  static Future<Session> open(FileSystemEntity model) async => Session.load(
    modelPath: model.path,
    cacheDir: (await getApplicationCacheDirectory()).path,
  );
}

/// Why picked files are not a model and its sidecar; the UI words it.
class ModelPickError implements Exception {
  const ModelPickError.notOneModel() : sidecarFor = null;
  const ModelPickError.noSidecar(String model) : sidecarFor = model;

  /// The model file name whose `.json` sidecar is missing; null when the
  /// pick did not hold exactly one model file.
  final String? sidecarFor;
}

/// The extension of a model file whose first bytes are [head]: `.tflite`
/// for a LiteRT flatbuffer (identifier `TFL3`), else `.onnx`.
String modelExtension(List<int> head) =>
    head.length >= 8 && String.fromCharCodes(head.sublist(4, 8)) == 'TFL3'
    ? '.tflite'
    : '.onnx';

/// The model and its sidecar among picked [paths]: exactly one file that is
/// not `.json` (its name may not tell the format: [modelExtension]), and
/// `<model>.json` or else the only `.json`.
(String, String) pickModelFiles(List<String> paths) {
  final norm = [for (final p in paths) _stripTrailingSep(p)];
  final models = norm.where((p) => !p.toLowerCase().endsWith('.json')).toList();
  final json = norm.where((p) => p.toLowerCase().endsWith('.json')).toList();
  if (models.length != 1) throw const ModelPickError.notOneModel();
  final model = models.single;
  final name = _baseName(model);
  final exact = json.where(
    (p) => _baseName(p).toLowerCase() == '$name.json'.toLowerCase(),
  );
  if (exact.isNotEmpty) return (model, exact.first);
  if (json.length == 1) return (model, json.single);
  throw ModelPickError.noSidecar(name);
}
