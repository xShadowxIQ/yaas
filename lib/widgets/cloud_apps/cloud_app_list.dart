import 'package:flutter/material.dart';
import 'package:provider/provider.dart';
import '../../providers/device_state.dart';
import '../../providers/shizuku_state.dart';
import '../../src/bindings/bindings.dart';
import '../../providers/settings_state.dart';
import '../../src/l10n/app_localizations.dart';
import '../../utils/utils.dart';
import '../common/context_menu_region.dart';
import '../common/status_chip.dart';
import '../dialogs/downgrade_confirm_dialog.dart';
import 'cloud_app_details_dialog.dart';

class CachedAppData {
  final CloudApp app;
  final String formattedSize;
  final String formattedDate;
  // Precomputed lowercase strings
  final String fullNameLower;
  final String packageNameLower;

  const CachedAppData({
    required this.app,
    required this.formattedSize,
    required this.formattedDate,
    required this.fullNameLower,
    required this.packageNameLower,
  });
}

class CloudAppList extends StatelessWidget {
  static const cardPadding =
      EdgeInsets.symmetric(horizontal: 16.0, vertical: 4.0);
  static const listPadding = EdgeInsets.only(bottom: 24);

  final List<CachedAppData> apps;
  final bool showCheckboxes;
  final Set<String> selectedFullNames;
  final ValueChanged<String>? onSelectionChanged;
  final ScrollController scrollController;
  final Function(String, String) onDownload;
  final void Function(String, String, int, {bool clearData}) onInstall;
  final bool isSearching;

  const CloudAppList({
    super.key,
    required this.apps,
    required this.showCheckboxes,
    required this.selectedFullNames,
    required this.scrollController,
    required this.isSearching,
    this.onSelectionChanged,
    required this.onDownload,
    required this.onInstall,
  });

  @override
  Widget build(BuildContext context) {
    final l10n = AppLocalizations.of(context);
    if (apps.isEmpty) {
      return Center(
        child: Padding(
          padding: EdgeInsets.all(16.0),
          child: Text(isSearching ? l10n.noAppsFound : l10n.noAppsAvailable),
        ),
      );
    }

    return ListView.builder(
      controller: scrollController,
      padding: listPadding,
      itemCount: apps.length,
      prototypeItem: CloudAppListItem(
        cachedApp: apps.first,
        isSelected: selectedFullNames.contains(apps.first.app.fullName),
        onSelectionChanged: (selected) =>
            onSelectionChanged?.call(apps.first.app.fullName),
        showCheckbox: showCheckboxes,
        onDownload: onDownload,
        onInstall: onInstall,
      ),
      addAutomaticKeepAlives: false,
      addRepaintBoundaries: true,
      itemBuilder: (context, index) {
        final cachedApp = apps[index];
        return CloudAppListItem(
          cachedApp: cachedApp,
          isSelected: selectedFullNames.contains(cachedApp.app.fullName),
          onSelectionChanged: (selected) =>
              onSelectionChanged?.call(cachedApp.app.fullName),
          showCheckbox: showCheckboxes,
          onDownload: onDownload,
          onInstall: onInstall,
        );
      },
    );
  }
}

class CloudAppListItem extends StatelessWidget {
  const CloudAppListItem({
    super.key,
    required this.cachedApp,
    required this.isSelected,
    required this.onSelectionChanged,
    required this.showCheckbox,
    required this.onDownload,
    required this.onInstall,
  });

  final CachedAppData cachedApp;
  final bool isSelected;
  final ValueChanged<bool> onSelectionChanged;
  final bool showCheckbox;
  final Function(String, String) onDownload;
  final void Function(String, String, int, {bool clearData}) onInstall;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final textTheme = theme.textTheme;
    final l10n = AppLocalizations.of(context);

    return Card(
      margin: const EdgeInsets.symmetric(horizontal: 16, vertical: 2),
      child: SizedBox(
        child: ContextMenuRegion(
          menuItems: (ctx) => _menuItems(ctx, l10n),
          onPrimaryTap:
              showCheckbox ? () => onSelectionChanged(!isSelected) : null,
          child: LayoutBuilder(
            builder: (context, constraints) {
              final textScale =
                  MediaQuery.textScalerOf(context).scale(14) / 14;
              final wide = constraints.maxWidth >= 1000 * textScale;
              return wide
                  ? _wideListTile(context, l10n, textTheme)
                  : _phoneItem(context, l10n, textTheme);
            },
          ),
        ),
      ),
    );
  }

  List<PopupMenuEntry<VoidCallback>> _menuItems(
    BuildContext ctx,
    AppLocalizations l10n,
  ) {
    return [
      PopupMenuItem(
        value: () => copyToClipboard(
          ctx,
          cachedApp.app.fullName,
          description: cachedApp.app.fullName,
        ),
        child: Text(l10n.copyFullName),
      ),
      PopupMenuItem(
        value: () => copyToClipboard(
          ctx,
          cachedApp.app.packageName,
          description: cachedApp.app.packageName,
        ),
        child: Text(l10n.copyPackageName),
      ),
      // On phones the details/download actions lose their icon buttons to the
      // long-press menu, so the app name gets the card width back.
      PopupMenuItem(
        value: () => showDialog(
          context: ctx,
          builder: (context) => CloudAppDetailsDialog(
            cachedApp: cachedApp,
            onDownload: onDownload,
            onInstall: _handleInstall,
          ),
        ),
        child: Text(l10n.appDetails),
      ),
      PopupMenuItem(
        value: () =>
            onDownload(cachedApp.app.fullName, cachedApp.app.truePackageName),
        child: Text(l10n.downloadToComputer),
      ),
    ];
  }

  /// Desktop layout: a ListTile with every action visible in the trailing row.
  Widget _wideListTile(
    BuildContext context,
    AppLocalizations l10n,
    TextTheme textTheme,
  ) {
    return ListTile(
      leading: showCheckbox
          ? Checkbox(
              value: isSelected,
              onChanged: (value) => onSelectionChanged(value ?? false),
            )
          : null,
      title: Text(
        cachedApp.app.fullName,
        softWrap: false,
        overflow: TextOverflow.ellipsis,
      ),
      subtitle: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(
            cachedApp.app.packageName,
            style: textTheme.bodyMedium?.copyWith(
              color: textTheme.bodyMedium?.color?.withValues(alpha: 0.6),
            ),
          ),
          Text(
            l10n.sizeAndDate(
              cachedApp.formattedSize,
              cachedApp.formattedDate,
            ),
            style: textTheme.bodySmall?.copyWith(
              color: textTheme.bodySmall?.color?.withValues(alpha: 0.6),
            ),
          ),
        ],
      ),
      contentPadding: CloudAppList.cardPadding,
      trailing: _wideTrailing(context, l10n),
    );
  }

  Widget _wideTrailing(BuildContext context, AppLocalizations l10n) {
    return Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        // This stinks, but idk how to align everything properly without reworking the whole layout
        Stack(
          alignment: Alignment.centerRight,
          children: [
            _InstalledStatusBadge(app: cachedApp.app),
            Container(
              transform: Matrix4.translationValues(0.0, 12.0, 0.0),
              child: Align(
                alignment: Alignment.bottomRight,
                child: _PopularityIndicator(app: cachedApp.app),
              ),
            ),
          ],
        ),
        const SizedBox(width: 8),
        _favoriteButton(context, l10n),
        const SizedBox(width: 8),
        IconButton(
          icon: const Icon(Icons.info_outline),
          tooltip: l10n.appDetails,
          onPressed: () {
            showDialog(
              context: context,
              builder: (context) => CloudAppDetailsDialog(
                cachedApp: cachedApp,
                onDownload: onDownload,
                onInstall: _handleInstall,
              ),
            );
          },
        ),
        const SizedBox(width: 8),
        IconButton(
          icon: const Icon(Icons.download),
          tooltip: l10n.downloadToComputer,
          onPressed: () {
            onDownload(
                cachedApp.app.fullName, cachedApp.app.truePackageName);
          },
        ),
        const SizedBox(width: 8),
        Consumer2<DeviceState, ShizukuState>(
          builder: (context, deviceState, shizukuState, _) {
            final canInstall = deviceState.isConnected || shizukuState.ready;
            return Tooltip(
              message: canInstall
                  ? l10n.downloadAndInstall
                  : l10n.downloadAndInstallNotConnected,
              child: OutlinedButton.icon(
                icon: const Icon(Icons.install_mobile),
                label: Text(l10n.install),
                onPressed: canInstall
                    ? () => _handleInstall(context)
                    : null,
              ),
            );
          },
        ),
      ],
    );
  }

  Widget _favoriteButton(BuildContext context, AppLocalizations l10n,
      {VisualDensity? density}) {
    return Consumer<SettingsState>(
      builder: (context, settings, _) {
        final original = cachedApp.app.truePackageName;
        final fav = settings.isFavorite(original);
        return IconButton(
          visualDensity: density,
          icon: Icon(
            fav ? Icons.star_rounded : Icons.star_outline_rounded,
            color: fav ? Theme.of(context).colorScheme.tertiary : null,
          ),
          tooltip: fav ? l10n.removeFromFavorites : l10n.addToFavorites,
          onPressed: () => settings.toggleFavorite(original, value: !fav),
        );
      },
    );
  }

  /// Phone layout. The desktop trailing row (badge + 3 icon buttons + a
  /// labeled button) is ~360dp on its own and squeezed the title/subtitle to
  /// zero width, wrapping the package name one character per line. Here every
  /// text gets full card width and the actions are compact icons.
  Widget _phoneItem(
    BuildContext context,
    AppLocalizations l10n,
    TextTheme textTheme,
  ) {
    return Padding(
      padding: CloudAppList.cardPadding,
      child: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              if (showCheckbox)
                Checkbox(
                  value: isSelected,
                  onChanged: (value) => onSelectionChanged(value ?? false),
                ),
              Expanded(
                child: Tooltip(
                  message: cachedApp.app.fullName,
                  child: Text(
                    cachedApp.app.fullName,
                    maxLines: 2,
                    overflow: TextOverflow.ellipsis,
                    style: textTheme.titleMedium,
                  ),
                ),
              ),
              const SizedBox(width: 8),
              _favoriteButton(context, l10n, density: VisualDensity.compact),
              IconButton(
                visualDensity: VisualDensity.compact,
                icon: const Icon(Icons.info_outline),
                tooltip: l10n.appDetails,
                onPressed: () {
                  showDialog(
                    context: context,
                    builder: (context) => CloudAppDetailsDialog(
                      cachedApp: cachedApp,
                      onDownload: onDownload,
                      onInstall: _handleInstall,
                    ),
                  );
                },
              ),
              Consumer2<DeviceState, ShizukuState>(
                builder: (context, deviceState, shizukuState, _) {
                  final canInstall =
                      deviceState.isConnected || shizukuState.ready;
                  return IconButton.filledTonal(
                    visualDensity: VisualDensity.compact,
                    tooltip: canInstall
                        ? l10n.downloadAndInstall
                        : l10n.downloadAndInstallNotConnected,
                    icon: const Icon(Icons.install_mobile),
                    onPressed: canInstall
                        ? () => _handleInstall(context)
                        : null,
                  );
                },
              ),
            ],
          ),
          const SizedBox(height: 2),
          Text(
            cachedApp.app.packageName,
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
            style: textTheme.bodyMedium?.copyWith(
              color: textTheme.bodyMedium?.color?.withValues(alpha: 0.6),
            ),
          ),
          const SizedBox(height: 2),
          Wrap(
            spacing: 12,
            runSpacing: 4,
            crossAxisAlignment: WrapCrossAlignment.center,
            children: [
              Text(
                l10n.sizeAndDate(
                  cachedApp.formattedSize,
                  cachedApp.formattedDate,
                ),
                style: textTheme.bodySmall?.copyWith(
                  color: textTheme.bodySmall?.color?.withValues(alpha: 0.6),
                ),
              ),
              _InstalledStatusBadge(app: cachedApp.app),
              _PopularityIndicator(app: cachedApp.app),
            ],
          ),
        ],
      ),
    );
  }

  Future<void> _handleInstall(BuildContext context) async {
    final deviceState = context.read<DeviceState>();
    final installed = deviceState.findInstalled(cachedApp.app.packageName);
    DowngradeConfirmResult? downgrade;
    if (installed != null &&
        installed.versionCode.toInt() > cachedApp.app.versionCode) {
      downgrade = await showDowngradeConfirmDialog(
        context,
        installed,
        cachedApp.app,
      );
      if (downgrade == null) return;
    }
    onInstall(
      cachedApp.app.fullName,
      cachedApp.app.truePackageName,
      cachedApp.app.size.toInt(),
      clearData: downgrade?.clearData ?? false,
    );
  }
}

class _InstalledStatusBadge extends StatelessWidget {
  const _InstalledStatusBadge({required this.app});

  final CloudApp app;

  @override
  Widget build(BuildContext context) {
    return Consumer<DeviceState>(builder: (context, deviceState, _) {
      final installed = deviceState.findInstalled(app.packageName);
      if (installed == null) {
        return const SizedBox.shrink();
      }

      final l10n = AppLocalizations.of(context);

      final int installedCode = installed.versionCode.toInt();
      final int cloudCode = app.versionCode;

      final (label, icon, tone) = switch (cloudCode.compareTo(installedCode)) {
        > 0 => (
            l10n.cloudStatusNewerVersion,
            Icons.arrow_upward_rounded,
            StatusTone.primary
          ),
        < 0 => (
            l10n.cloudStatusOlderVersion,
            Icons.arrow_downward_rounded,
            StatusTone.secondary
          ),
        _ => (
            l10n.cloudStatusInstalled,
            Icons.check_rounded,
            StatusTone.neutral
          ),
      };

      return StatusChip(
        label: label,
        icon: icon,
        tone: tone,
        tooltip: l10n.cloudStatusTooltip(
          '${installed.versionCode}',
          '${app.versionCode}',
        ),
      );
    });
  }
}

class _PopularityIndicator extends StatelessWidget {
  const _PopularityIndicator({required this.app});

  final CloudApp app;

  @override
  Widget build(BuildContext context) {
    final pop = app.popularity;
    if (pop == null) return const SizedBox.shrink();

    final l10n = AppLocalizations.of(context);
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    final settingsState = context.watch<SettingsState>();
    final selectedRange = settingsState.popularityRange;

    final (value, periodLabel) = _getValueForRange(pop, selectedRange, l10n);

    final Color iconColor;
    if (value >= 70) {
      iconColor = Colors.orange.shade700;
    } else if (value >= 40) {
      iconColor = Colors.orange.shade400;
    } else {
      iconColor = scheme.onSurfaceVariant.withValues(alpha: 0.5);
    }

    final textColor = scheme.onSurfaceVariant.withValues(alpha: 0.6);

    return Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        Icon(
          Icons.local_fire_department_rounded,
          size: 16,
          color: iconColor,
        ),
        const SizedBox(width: 2),
        Text(
          l10n.popularityPercent(value),
          style: theme.textTheme.labelMedium?.copyWith(
            color: textColor,
          ),
        ),
      ],
    );
  }

  (int, String) _getValueForRange(
    Popularity pop,
    PopularityRange range,
    AppLocalizations l10n,
  ) {
    return switch (range) {
      PopularityRange.day1 => (pop.day1 ?? 0, l10n.popularityDay1),
      PopularityRange.day7 => (pop.day7 ?? 0, l10n.popularityDay7),
      PopularityRange.day30 => (pop.day30 ?? 0, l10n.popularityDay30),
    };
  }
}
