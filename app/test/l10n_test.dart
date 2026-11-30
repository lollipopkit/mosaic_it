import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:unseen/l10n/app_localizations.dart';
import 'package:unseen/main.dart';

void main() {
  testWidgets('material_ui localizations resolve with PopupMenuButton', (
    tester,
  ) async {
    late MaterialLocalizations l10n;
    await tester.pumpWidget(
      MaterialApp(
        locale: const Locale('zh'),
        localizationsDelegates: appLocalizationsDelegates,
        supportedLocales: AppLocalizations.supportedLocales,
        home: Scaffold(
          appBar: AppBar(
            actions: [
              PopupMenuButton<int>(
                itemBuilder: (_) => const [
                  PopupMenuItem(value: 1, child: Text('Item')),
                ],
              ),
            ],
          ),
          body: Builder(
            builder: (context) {
              l10n = MaterialLocalizations.of(context);
              return const SizedBox.shrink();
            },
          ),
        ),
      ),
    );
    expect(tester.takeException(), isNull);
    expect(l10n.moreButtonTooltip, isNotEmpty);
    expect(find.byType(PopupMenuButton<int>), findsOneWidget);
  });

  test('supportedLocales matches the 17 ServerBox locales and loads every locale', () async {
    final tags =
        AppLocalizations.supportedLocales.map((l) => l.toLanguageTag()).toList()
          ..sort();
    expect(tags, [
      'az',
      'de',
      'en',
      'es',
      'fa',
      'fr',
      'id',
      'it',
      'ja',
      'ko',
      'nl',
      'pt',
      'ru',
      'tr',
      'uk',
      'zh',
      'zh-Hant',
    ]);
    for (final locale in AppLocalizations.supportedLocales) {
      final l10n = await AppLocalizations.delegate.load(locale);
      expect(l10n.appTitle, isNotEmpty, reason: 'appTitle empty for $locale');
      expect(
        l10n.selectMedia,
        isNotEmpty,
        reason: 'selectMedia empty for $locale',
      );
      expect(
        l10n.feedbackTitle,
        isNotEmpty,
        reason: 'feedbackTitle empty for $locale',
      );
    }
    // Slavic CLDR `one` matches 21, 31, etc. — verify placeholder is preserved.
    final ru = await AppLocalizations.delegate.load(const Locale('ru'));
    expect(ru.exportedImages(21), contains('21'));
    expect(ru.adaptiveLearnedCount(21), contains('21'));
    final uk = await AppLocalizations.delegate.load(const Locale('uk'));
    expect(uk.exportedImages(21), contains('21'));
    expect(uk.adaptiveLearnedCount(21), contains('21'));
  });

  test('iOS and macOS Apple bundles register every supported locale', () async {
    final expectedTitles = <String, String>{};
    for (final locale in AppLocalizations.supportedLocales) {
      final tag = locale.toLanguageTag();
      final region = tag == 'zh' ? 'zh-Hans' : tag;
      final l10n = await AppLocalizations.delegate.load(locale);
      expectedTitles[region] = l10n.appTitle;
    }
    final expectedRegions = expectedTitles.keys.toSet();

    final entryPattern = RegExp(
      r'^\s*"([^"]+)"\s*=\s*"((?:[^"\\]|\\.)*)"\s*;\s*$',
      multiLine: true,
    );
    final fileRefPattern = RegExp(
      r'([0-9A-F]{24})\s*/\*[^*]*\*/\s*=\s*\{[^}]*isa = PBXFileReference;[^}]*path = "?([^";]+)\.lproj/InfoPlist\.strings"?;',
    );
    final variantGroupPattern = RegExp(
      r'([0-9A-F]{24})\s*/\*\s*InfoPlist\.strings\s*\*/\s*=\s*\{\s*isa = PBXVariantGroup;\s*children = \(([^)]*)\);',
      dotAll: true,
    );
    final uuidPattern = RegExp(r'[0-9A-F]{24}');

    for (final platform in ['ios', 'macos']) {
      final runnerDir = Directory('$platform/Runner');
      final lprojRegions = runnerDir
          .listSync()
          .whereType<Directory>()
          .map((d) => d.uri.pathSegments.where((s) => s.isNotEmpty).last)
          .where((name) => name.endsWith('.lproj') && name != 'Base.lproj')
          .map((name) => name.substring(0, name.length - '.lproj'.length))
          .toSet();
      expect(
        lprojRegions,
        equals(expectedRegions),
        reason:
            '$platform/Runner .lproj directories must match supportedLocales',
      );

      for (final entry in expectedTitles.entries) {
        final region = entry.key;
        final expectedTitle = entry.value;
        final stringsFile = File(
          '$platform/Runner/$region.lproj/InfoPlist.strings',
        );
        expect(
          stringsFile.existsSync(),
          isTrue,
          reason: 'Missing ${stringsFile.path}',
        );
        final pairs = {
          for (final m in entryPattern.allMatches(
            stringsFile.readAsStringSync(),
          ))
            m.group(1)!: m.group(2)!,
        };
        expect(
          pairs['CFBundleDisplayName'],
          equals(expectedTitle),
          reason: '${stringsFile.path} CFBundleDisplayName mismatch',
        );
        expect(
          pairs['CFBundleName'],
          equals(expectedTitle),
          reason: '${stringsFile.path} CFBundleName mismatch',
        );
        if (platform == 'ios') {
          expect(
            pairs['NSPhotoLibraryAddUsageDescription'],
            isNotEmpty,
            reason:
                '${stringsFile.path} missing NSPhotoLibraryAddUsageDescription',
          );
        }
      }

      final pbxproj = File('$platform/Runner.xcodeproj/project.pbxproj')
          .readAsStringSync();

      final knownMatch = RegExp(
        r'knownRegions = \(([^)]*)\);',
        dotAll: true,
      ).firstMatch(pbxproj);
      expect(
        knownMatch,
        isNotNull,
        reason: 'Missing knownRegions in $platform pbxproj',
      );
      final knownRegions = knownMatch!
          .group(1)!
          .split(',')
          .map((s) => s.trim().replaceAll('"', ''))
          .where((s) => s.isNotEmpty && s != 'Base')
          .toSet();
      expect(
        knownRegions,
        equals(expectedRegions),
        reason: '$platform knownRegions must match supportedLocales',
      );

      final fileRefsByUuid = {
        for (final m in fileRefPattern.allMatches(pbxproj))
          m.group(1)!: m.group(2)!,
      };
      final vgMatch = variantGroupPattern.firstMatch(pbxproj);
      expect(
        vgMatch,
        isNotNull,
        reason: 'Missing InfoPlist.strings PBXVariantGroup in $platform',
      );
      final vgUuid = vgMatch!.group(1)!;
      final vgRegions = uuidPattern
          .allMatches(vgMatch.group(2)!)
          .map((m) => fileRefsByUuid[m.group(0)!])
          .toSet();
      expect(
        vgRegions,
        equals(expectedRegions),
        reason:
            '$platform InfoPlist.strings PBXVariantGroup must list every locale',
      );

      final buildFileMatch = RegExp(
        '([0-9A-F]{24})\\s*/\\*[^*]*\\*/\\s*=\\s*\\{[^}]*isa = PBXBuildFile;[^}]*fileRef = $vgUuid\\b',
      ).firstMatch(pbxproj);
      expect(
        buildFileMatch,
        isNotNull,
        reason:
            '$platform InfoPlist.strings PBXVariantGroup missing PBXBuildFile',
      );
      final buildFileUuid = buildFileMatch!.group(1)!;
      final resourcesPhaseMatch = RegExp(
        r'isa = PBXResourcesBuildPhase;\s*buildActionMask = [^;]+;\s*files = \(([^)]*)\);',
        dotAll: true,
      ).allMatches(pbxproj);
      final inResources = resourcesPhaseMatch.any(
        (m) => uuidPattern
            .allMatches(m.group(1)!)
            .any((u) => u.group(0) == buildFileUuid),
      );
      expect(
        inResources,
        isTrue,
        reason:
            '$platform InfoPlist.strings PBXBuildFile not in PBXResourcesBuildPhase',
      );
    }
  });
}
