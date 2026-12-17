import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:provider/provider.dart';
import 'package:yaas/providers/app_state.dart';
import 'package:yaas/providers/settings_state.dart';
import 'package:yaas/src/bindings/bindings.dart' as messages;
import 'package:yaas/src/l10n/app_localizations.dart';
import 'package:yaas/widgets/common/app_update_banner.dart';
import 'package:yaas/widgets/common/status_bar.dart';
import 'package:yaas/navigation.dart';

/// A minimal testable widget that replicates the adaptive navigation logic
/// from [SinglePage] but accepts all dependencies as parameters.
class TestAdaptiveNavigation extends StatelessWidget {
  const TestAdaptiveNavigation({
    super.key,
    required this.pageIndex,
    required this.pageDefinitions,
    required this.appState,
    required this.settingsState,
    required this.currentPageKey,
  });

  final int pageIndex;
  final List<AppPageDefinition> pageDefinitions;
  final AppState appState;
  final SettingsState settingsState;
  final String currentPageKey;

  @override
  Widget build(BuildContext context) {
    final l10n = AppLocalizations.of(context);
    final destinations = pageDefinitions
        .map((page) => page.toNavigationDestination(l10n))
        .toList();

    final labelType = switch (settingsState.settings.navigationRailLabelVisibility) {
      messages.NavigationRailLabelVisibility.all => NavigationRailLabelType.all,
      messages.NavigationRailLabelVisibility.selected =>
        NavigationRailLabelType.selected,
    };

    return LayoutBuilder(
      builder: (context, constraints) {
        final isWide = constraints.maxWidth >= 600;
        return Scaffold(
          body: isWide
              ? Row(
                  children: [
                    SafeArea(
                      child: NavigationRail(
                        backgroundColor:
                            Theme.of(context).colorScheme.surfaceContainerLow,
                        labelType: labelType,
                        destinations: destinations,
                        selectedIndex: pageIndex,
                        onDestinationSelected: (_) {},
                      ),
                    ),
                    Expanded(
                      child: _buildPageBody(
                        pageIndex,
                        pageDefinitions,
                        appState,
                        currentPageKey,
                      ),
                    ),
                  ],
                )
              : Column(
                  children: [
                    Expanded(
                      child: _buildPageBody(
                        pageIndex,
                        pageDefinitions,
                        appState,
                        currentPageKey,
                      ),
                    ),
                    SafeArea(
                      child: NavigationBar(
                        selectedIndex: pageIndex,
                        onDestinationSelected: (_) {},
                        destinations: destinations
                            .map(
                              (d) => NavigationDestination(
                                icon: d.icon,
                                label: (d.label is Text)
                                    ? (d.label as Text).data ?? ''
                                    : '',
                              ),
                            )
                            .toList(),
                      ),
                    ),
                  ],
                ),
        );
      },
    );
  }

  Widget _buildPageBody(
    int pageIndex,
    List<AppPageDefinition> pageDefinitions,
    AppState appState,
    String currentPageKey,
  ) {
    return Column(
      children: [
        if (appState.coreVersionInfo?.releaseChannel == 'development' &&
            currentPageKey != 'about')
          const AppUpdateBanner(),
        Expanded(
          child: AnimatedSwitcher(
            duration: const Duration(milliseconds: 100),
            child: SizedBox.expand(
              key: ValueKey(currentPageKey),
              child: pageDefinitions[pageIndex].buildContent(),
            ),
          ),
        ),
        const StatusBar(),
      ],
    );
  }
}

void main() {
  group('AdaptiveNavigation', () {
    // Minimal page definitions for testing
    final testPages = [
      AppPageDefinition(
        key: 'home',
        icon: Icons.home,
        labelBuilder: (l10n) => 'Home',
        contentBuilder: () => const Text('Home Content'),
      ),
      AppPageDefinition(
        key: 'download',
        icon: Icons.cloud_download,
        labelBuilder: (l10n) => 'Download',
        contentBuilder: () => const Text('Download Content'),
      ),
    ];

    testWidgets('shows NavigationBar on narrow screens (<600dp)',
        (WidgetTester tester) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      await tester.pumpWidget(
        _buildTestApp(
          testPages: testPages,
          currentPageKey: 'home',
        ),
      );

      // Should find NavigationBar (bottom nav) on narrow screens
      expect(find.byType(NavigationBar), findsOneWidget);
      // Should NOT find NavigationRail on narrow screens
      expect(find.byType(NavigationRail), findsNothing);
    });

    testWidgets('shows NavigationRail on wide screens (>=600dp)',
        (WidgetTester tester) async {
      tester.view.physicalSize = const Size(800, 600);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      await tester.pumpWidget(
        _buildTestApp(
          testPages: testPages,
          currentPageKey: 'home',
        ),
      );

      // Should find NavigationRail (sidebar) on wide screens
      expect(find.byType(NavigationRail), findsOneWidget);
      // Should NOT find NavigationBar on wide screens
      expect(find.byType(NavigationBar), findsNothing);
    });

    testWidgets('switches navigation when resizing across breakpoint',
        (WidgetTester tester) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      await tester.pumpWidget(
        _buildTestApp(
          testPages: testPages,
          currentPageKey: 'home',
        ),
      );

      // Start narrow: NavigationBar
      expect(find.byType(NavigationBar), findsOneWidget);
      expect(find.byType(NavigationRail), findsNothing);

      // Resize to wide
      tester.view.physicalSize = const Size(800, 600);
      await tester.pump();

      // Now should show NavigationRail
      expect(find.byType(NavigationRail), findsOneWidget);
      expect(find.byType(NavigationBar), findsNothing);
    });
  });
}

Widget _buildTestApp({
  required List<AppPageDefinition> testPages,
  required String currentPageKey,
}) {
  final settingsState = SettingsState();
  final appState = AppState();

  // Override the pages for testing
  return MultiProvider(
    providers: [
      ChangeNotifierProvider.value(value: settingsState),
      ChangeNotifierProvider.value(value: appState),
    ],
    child: MaterialApp(
      localizationsDelegates: AppLocalizations.localizationsDelegates,
      supportedLocales: AppLocalizations.supportedLocales,
      theme: ThemeData(
        colorScheme: ColorScheme.fromSeed(
          seedColor: Colors.deepPurple,
          brightness: Brightness.dark,
        ),
      ),
      home: TestAdaptiveNavigation(
        pageIndex: 0,
        pageDefinitions: testPages,
        appState: appState,
        settingsState: settingsState,
        currentPageKey: currentPageKey,
      ),
    ),
  );
}
