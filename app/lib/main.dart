import 'package:fl_lib/fl_lib.dart' hide EditorPage;
import 'package:fl_lib/generated/l10n/lib_l10n.dart';
import 'package:fl_lib/theme.dart';
import 'package:material_ui/material_ui.dart';
import 'package:path_provider/path_provider.dart';

import 'l10n/app_localizations.dart';
import 'src/editor_page.dart';
import 'src/intro_page.dart';
import 'src/model_store.dart';
import 'src/platform_bridge.dart';
import 'src/rust/frb_generated.dart';
import 'src/store.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  // Only what the theme and the settings store need from fl_lib: no sync
  // clients (Inits.initFlLibMain would read their tokens from the keychain).
  await Paths.init(_appName, dirs: const {PathDir.cache, PathDir.font});
  await PrefStore.shared.init();
  // Library/Application Support: Documents is shown in the Files app.
  await SqliteStore.openDatabase(
    dir: (await getApplicationSupportDirectory()).path,
  );
  await Future.wait([FlRust.ensureInitialized(), RustLib.init()]);
  ThemeHost.init(
    ThemeHost(
      store: () => SettingStore.instance,
      appName: _displayName,
      icons: ThemeIcons(),
    ),
  );
  runApp(const UnseenApp());
}

// Keep legacy Paths.init directory name ('Unseen') so existing desktop users'
// imported fonts and theme packages stay intact.
const _appName = 'Unseen';
const _displayName = 'MosaicIt';

/// Localization delegates for [UnseenApp], including `material_ui`'s own
/// [GlobalMaterialLocalizations] alongside the generated app strings.
const appLocalizationsDelegates = <LocalizationsDelegate<dynamic>>[
  LibLocalizations.delegate,
  ...GlobalMaterialLocalizations.delegates,
  ...AppLocalizations.localizationsDelegates,
];

class UnseenApp extends StatefulWidget {
  const UnseenApp({super.key});

  @override
  State<UnseenApp> createState() => _UnseenAppState();
}

class _UnseenAppState extends State<UnseenApp> {
  @override
  Widget build(BuildContext context) {
    final store = SettingStore.instance;
    return ListenableBuilder(
      // Theme settings and a previewed store theme both redraw the app.
      listenable: Listenable.merge([
        ThemePackages.preview,
        store.colorSeed.listenable(),
        store.themeMode.listenable(),
        store.appThemePackage.listenable(),
      ]),
      builder: (context, _) {
        final source = AppThemeSource.current();
        return MaterialApp(
          debugShowCheckedModeBanner: false,
          onGenerateTitle: (context) => AppLocalizations.of(context).appTitle,
          localizationsDelegates: appLocalizationsDelegates,
          supportedLocales: AppLocalizations.supportedLocales,
          theme: buildAppTheme(source),
          darkTheme: buildAppTheme(source, brightness: Brightness.dark),
          themeMode: ThemeMode.values[store.themeMode.get().clamp(0, 2)],
          home: const _L10n(child: _RootPage()),
        );
      },
    );
  }
}

class _RootPage extends StatefulWidget {
  const _RootPage();

  @override
  State<_RootPage> createState() => _RootPageState();
}

class _RootPageState extends State<_RootPage> {
  late bool _introSeen = SettingStore.instance.introSeen.get();

  @override
  void initState() {
    super.initState();
    PlatformBridge.ensureInitialized();
    // Preload the bundled model in the background while the user reads the
    // first-launch intro so detection is ready immediately in the editor.
    if (!_introSeen) ModelStore.preload();
  }

  @override
  Widget build(BuildContext context) {
    if (!_introSeen) {
      return MosaicIntroPage(onDone: () => setState(() => _introSeen = true));
    }
    return const EditorPage();
  }
}

/// Hands the current locale to fl_lib's own strings.
class _L10n extends StatefulWidget {
  const _L10n({required this.child});

  final Widget child;

  @override
  State<_L10n> createState() => _L10nState();
}

class _L10nState extends State<_L10n> {
  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    context.setLibL10n();
  }

  @override
  Widget build(BuildContext context) => widget.child;
}
