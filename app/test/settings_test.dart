import 'package:fl_lib/fl_lib.dart' show ResizableSheet, SheetGrip;
import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:unseen/l10n/app_localizations.dart';
import 'package:unseen/main.dart';
import 'package:unseen/src/app_icon.dart';
import 'package:unseen/src/rust/api.dart';
import 'package:unseen/src/settings.dart';

const _all18Classes = [
  'person_name',
  'address',
  'phone',
  'email',
  'id_number',
  'bank_card',
  'plate',
  'account_id',
  'avatar',
  'qr',
  'barcode',
  'finance',
  'organization',
  'device_id',
  'secret',
  'person',
  'health',
  'personal_info',
];

void main() {
  testWidgets(
    'showDefaultClassesSheet uses ResizableSheet safely below status bar and toggles single/all/none',
    (tester) async {
      tester.view.devicePixelRatio = 1.0;
      tester.view.physicalSize = const Size(393, 852);
      tester.view.padding = const FakeViewPadding(top: 59, bottom: 34);
      tester.view.viewPadding = const FakeViewPadding(top: 59, bottom: 34);
      addTearDown(tester.view.reset);

      final settings = AppSettings(
        fillStyle: FillStyle.solid,
        fillColor: 0x000000,
        offClasses: {'custom_unlisted'},
      );

      await tester.pumpWidget(
        MaterialApp(
          locale: const Locale('zh'),
          localizationsDelegates: appLocalizationsDelegates,
          supportedLocales: AppLocalizations.supportedLocales,
          home: Scaffold(
            body: Builder(
              builder: (ctx) => Center(
                child: ElevatedButton(
                  onPressed: () => showDefaultClassesSheet(
                    ctx,
                    settings,
                    _all18Classes,
                    (f) => f(settings),
                  ),
                  child: const Text('open'),
                ),
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('open'));
      await tester.pumpAndSettle();

      // Sheet rests at ~60% height below the top status bar / Dynamic Island.
      final sheetFinder = find.byType(ResizableSheet);
      expect(sheetFinder, findsOneWidget);
      final restTop = tester.getTopLeft(sheetFinder).dy;
      expect(restTop, greaterThan(59.0));
      expect(
        tester.getTopLeft(find.byType(SheetGrip)).dy,
        greaterThanOrEqualTo(59.0),
      );

      // Dragging the grip upward expands to max height without entering the 59px status bar.
      await tester.drag(find.byType(SheetGrip), const Offset(0, -600));
      await tester.pumpAndSettle();
      final expandedTop = tester.getTopLeft(sheetFinder).dy;
      expect(expandedTop, lessThan(restTop));
      expect(expandedTop, closeTo(59.0, 1.0));
      expect(
        tester.getTopLeft(find.byType(SheetGrip)).dy,
        greaterThanOrEqualTo(59.0),
      );

      // Single CheckboxListTile toggle works cleanly.
      await tester.tap(find.text('姓名'));
      await tester.pumpAndSettle();
      expect(settings.offClasses, contains('person_name'));
      await tester.tap(find.text('姓名'));
      await tester.pumpAndSettle();
      expect(settings.offClasses, isNot(contains('person_name')));

      // Select none / select all update all 18 classes while preserving unrelated offClasses.
      await tester.tap(find.text('全不选'));
      await tester.pumpAndSettle();
      expect(settings.offClasses, containsAll(_all18Classes));
      expect(settings.offClasses, contains('custom_unlisted'));

      await tester.tap(find.text('全选'));
      await tester.pumpAndSettle();
      for (final c in _all18Classes) {
        expect(settings.offClasses, isNot(contains(c)));
      }
      expect(settings.offClasses, contains('custom_unlisted'));

      // Dragging down from expanded returns to rest height, then tapping the barrier dismisses.
      await tester.drag(find.byType(SheetGrip), const Offset(0, 400));
      await tester.pumpAndSettle();
      expect(sheetFinder, findsOneWidget);
      expect(tester.getTopLeft(sheetFinder).dy, closeTo(restTop, 1.0));
      await tester.tapAt(const Offset(20, 100));
      await tester.pumpAndSettle();
      expect(sheetFinder, findsNothing);
    },
  );

  testWidgets(
    'showAppIconSheet uses ResizableSheet safely below status bar and returns tapped icon',
    (tester) async {
      tester.view.devicePixelRatio = 1.0;
      tester.view.physicalSize = const Size(393, 852);
      tester.view.padding = const FakeViewPadding(top: 59, bottom: 34);
      tester.view.viewPadding = const FakeViewPadding(top: 59, bottom: 34);
      addTearDown(tester.view.reset);

      AppIcon? picked;
      await tester.pumpWidget(
        MaterialApp(
          locale: const Locale('zh'),
          localizationsDelegates: appLocalizationsDelegates,
          supportedLocales: AppLocalizations.supportedLocales,
          home: Scaffold(
            body: Builder(
              builder: (ctx) => Center(
                child: ElevatedButton(
                  onPressed: () async {
                    picked = await showAppIconSheet(ctx, AppIcon.wine);
                  },
                  child: const Text('open-icon'),
                ),
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('open-icon'));
      await tester.pumpAndSettle();

      final sheetFinder = find.byType(ResizableSheet);
      expect(sheetFinder, findsOneWidget);
      expect(tester.getTopLeft(sheetFinder).dy, greaterThanOrEqualTo(59.0));

      // Tapping an icon pops with that AppIcon.
      await tester.tap(find.bySemanticsLabel('应用图标 2'));
      await tester.pumpAndSettle();
      expect(sheetFinder, findsNothing);
      expect(picked, equals(AppIcon.values[1]));

      // Re-open and dismiss via barrier tap.
      picked = AppIcon.wine;
      await tester.tap(find.text('open-icon'));
      await tester.pumpAndSettle();
      await tester.tapAt(const Offset(20, 100));
      await tester.pumpAndSettle();
      expect(sheetFinder, findsNothing);
      expect(picked, isNull);
    },
  );
}
