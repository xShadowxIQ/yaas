import 'package:flutter/material.dart';
import 'package:yaas/navigation.dart';

/// Adaptive navigation widget that switches between [NavigationRail] (wide screens)
/// and [NavigationBar] (narrow/portrait screens) based on the available width.
///
/// The breakpoint is at 600dp (standard Flutter tablet breakpoint).
class AdaptiveNavigation extends StatelessWidget {
  const AdaptiveNavigation({
    super.key,
    required this.pageIndex,
    required this.destinations,
    required this.onDestinationSelected,
    required this.labelType,
    required this.currentPageKey,
    required this.appState,
    required this.pageDefinitions,
  });

  final int pageIndex;
  final List<NavigationRailDestination> destinations;
  final ValueChanged<int> onDestinationSelected;
  final NavigationRailLabelType labelType;
  final String currentPageKey;
  final AppState appState;
  final List<AppPageDefinition> pageDefinitions;

  @override
  Widget build(BuildContext context) {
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
                        onDestinationSelected: onDestinationSelected,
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
                        onDestinationSelected: onDestinationSelected,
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
