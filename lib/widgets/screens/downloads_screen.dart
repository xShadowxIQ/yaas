import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:intl/intl.dart';
import 'package:provider/provider.dart';
import '../../utils/sideload_utils.dart';
import '../../src/bindings/bindings.dart';
import '../../src/l10n/app_localizations.dart';
import '../../providers/device_state.dart';
import '../../providers/shizuku_state.dart';
import '../../providers/cloud_apps_state.dart';
import '../../providers/app_state.dart';
import '../../utils/utils.dart';
import '../common/page_scaffold.dart';
import '../common/status_chip.dart';

const _listPadding = EdgeInsets.only(bottom: 24);
const _cardMargin = EdgeInsets.symmetric(horizontal: 16, vertical: 2);
const _cardPadding = EdgeInsets.symmetric(horizontal: 16, vertical: 4);

enum DownloadsSortOption {
  name,
  date,
  size,
}

class DownloadsScreen extends StatefulWidget {
  const DownloadsScreen({super.key});

  @override
  State<DownloadsScreen> createState() => _DownloadsScreenState();
}

class _DownloadsScreenState extends State<DownloadsScreen> {
  List<DownloadEntry> _entries = const [];
  bool _loading = false;
  String? _error;
  Map<String, int> _latestDownloadedByPackage = const {};
  DownloadsSortOption _sortOption = DownloadsSortOption.date;
  bool _sortAscending = false;
  bool _initialized = false;
  final _scrollController = ScrollController();
  double _lastScrollOffset = 0.0;
  List<String> _foundApks = const [];
  bool _scanningApks = false;

  /// Recursively finds installable APKs under the downloaded release folders.
  ///
  /// On Android the downloads tree lives in app-specific external storage which
  /// the system Files app cannot browse, so without this scan a successfully
  /// downloaded game can be impossible for the user to locate and install.
  Future<void> _scanForApks(List<DownloadEntry> entries) async {
    if (_scanningApks) return;
    setState(() => _scanningApks = true);
    final found = <String>{};
    try {
      final roots = <String>{};
      for (final e in entries) {
        final p = e.path;
        if (p.isEmpty) continue;
        roots.add(p);
        final parent = File(p).parent.path;
        if (parent.isNotEmpty && parent != p) roots.add(parent);
      }
      for (final root in roots) {
        final dir = Directory(root);
        if (!dir.existsSync()) continue;
        try {
          await for (final entity
              in dir.list(recursive: true, followLinks: false)) {
            if (entity is File &&
                entity.path.toLowerCase().endsWith('.apk')) {
              found.add(entity.path);
            }
          }
        } catch (_) {
          // A single unreadable subfolder must not hide the APKs found elsewhere.
        }
      }
    } finally {
      if (mounted) {
        setState(() {
          _foundApks = found.toList()..sort();
          _scanningApks = false;
        });
      }
    }
  }

  /// Returns the release folder ([DownloadEntry.path]) that contains [apk].
  String? _releaseFolderForApk(String apk) {
    for (final e in _entries) {
      final p = e.path;
      if (p.isEmpty) continue;
      if (apk.startsWith('${p}${Platform.pathSeparator}')) {
        return p;
      }
    }
    return null;
  }

  @override
  void initState() {
    super.initState();
    _scrollController.addListener(() {
      if (_scrollController.hasClients) {
        _lastScrollOffset = _scrollController.position.pixels;
      }
    });
    _loadDownloads();
    DownloadsChanged.rustSignalStream.listen((_) {
      if (mounted) _loadDownloads();
    });
  }

  @override
  void dispose() {
    _scrollController.dispose();
    super.dispose();
  }

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    if (_initialized) return;
    final appState = context.read<AppState>();
    _sortOption = switch (appState.downloadsSortKey) {
      'name' => DownloadsSortOption.name,
      'size' => DownloadsSortOption.size,
      _ => DownloadsSortOption.date,
    };
    _sortAscending = appState.downloadsSortAscending;
    _initialized = true;
  }

  Future<void> _loadDownloads() async {
    setState(() {
      _loading = true;
      _error = null;
    });
    GetDownloadsResponse.rustSignalStream.take(1).listen((event) {
      final msg = event.message;
      if (!mounted) return;
      setState(() {
        _loading = false;
        _error = msg.error;
        _entries = msg.entries;
        // Precompute newest downloaded version per package (for update checking)
        final latest = <String, int>{};
        for (final e in _entries) {
          final pkg = e.packageName;
          final code = e.versionCode;
          if (pkg == null || pkg.isEmpty || code == null) continue;
          final prev = latest[pkg];
          if (prev == null || code > prev) {
            latest[pkg] = code;
          }
        }
        _latestDownloadedByPackage = latest;
      });
      _scanForApks(msg.entries);
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (!_scrollController.hasClients) return;
        final max = _scrollController.position.maxScrollExtent;
        _scrollController.jumpTo(_lastScrollOffset.clamp(0.0, max));
      });
    });
    GetDownloadsRequest().sendSignalToRust();
  }

  Future<void> _refresh() async {
    await _loadDownloads();
  }

  /// Card listing every installable APK found under the downloads tree, so a
  /// game whose release folder is hard to browse (Android/data restrictions)
  /// can still be located and sideloaded from inside the app.
  Widget _buildFoundApksCard(AppLocalizations l10n) {
    final theme = Theme.of(context);
    final sep = Platform.pathSeparator;
    return Card(
      margin: const EdgeInsets.fromLTRB(16, 8, 16, 0),
      child: Padding(
        padding: const EdgeInsets.all(12),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                const Icon(Icons.android, size: 18),
                const SizedBox(width: 8),
                Expanded(
                  child: Text(
                    'APK files found (${_foundApks.length})',
                    style: theme.textTheme.titleSmall,
                  ),
                ),
                if (_scanningApks)
                  const SizedBox(
                    width: 14,
                    height: 14,
                    child: CircularProgressIndicator(strokeWidth: 2),
                  ),
              ],
            ),
            const SizedBox(height: 4),
            Text(
              'Install a downloaded game directly:',
              style: theme.textTheme.bodySmall,
            ),
            const SizedBox(height: 4),
            ..._foundApks.map((apk) {
              final parts = apk.split(sep);
              final name = parts.isEmpty ? apk : parts.last;
              final releaseFolder =
                  _releaseFolderForApk(apk) ?? File(apk).parent.path;
              final folder = releaseFolder.split(sep).last;
              return ListTile(
                dense: true,
                contentPadding: EdgeInsets.zero,
                leading: const Icon(Icons.install_mobile),
                title: Text(
                  name,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                ),
                subtitle: Text(
                  folder,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                ),
                trailing: FilledButton.icon(
                  icon: const Icon(Icons.download, size: 18),
                  label: Text(l10n.install),
                  onPressed: () => _installFoundApk(releaseFolder),
                ),
              );
            }),
          ],
        ),
      ),
    );
  }

  /// Installs the release folder for the found APK via the local dir
  /// installer (TaskInstallLocalApp), so the OBB in the folder is pushed.
  Future<void> _installFoundApk(String folder) async {
    for (final entry in _entries) {
      if (entry.path == folder) {
        await _installEntry(entry);
        return;
      }
    }
    SideloadUtils.installApp(folder, true);
  }

  Future<void> _installEntry(DownloadEntry entry) async {
    final size = entry.totalSize.toInt();
    final proceed = await SideloadUtils.confirmIfLowSpace(context, size);
    if (!proceed) return;
    SideloadUtils.installApp(entry.path, true,
        packageName: entry.packageName);
  }

  List<DownloadEntry> _sortedEntries() {
    final entries = [..._entries];
    entries.sort((a, b) {
      final nameA = a.name.toLowerCase();
      final nameB = b.name.toLowerCase();
      int result;

      switch (_sortOption) {
        case DownloadsSortOption.name:
          result = nameA.compareTo(nameB);
          break;
        case DownloadsSortOption.date:
          result = a.timestamp.toInt().compareTo(b.timestamp.toInt());
          if (result == 0) {
            result = nameA.compareTo(nameB);
          }
          break;
        case DownloadsSortOption.size:
          result = a.totalSize.toInt().compareTo(b.totalSize.toInt());
          if (result == 0) {
            result = nameA.compareTo(nameB);
          }
          break;
      }

      return _sortAscending ? result : -result;
    });
    return entries;
  }

  Widget _buildSortButton() {
    final l10n = AppLocalizations.of(context);

    bool isSelected(String key, bool ascending) {
      return _sortOption.name == key && _sortAscending == ascending;
    }

    PopupMenuItem<(String, bool)> buildItem(
      String key,
      bool ascending,
      String label, {
      String? description,
    }) {
      final child = Row(
        children: [
          Icon(isSelected(key, ascending)
              ? Icons.radio_button_checked
              : Icons.radio_button_unchecked),
          const SizedBox(width: 8),
          Text(label, semanticsLabel: description),
        ],
      );
      return PopupMenuItem(
        value: (key, ascending),
        child: description == null
            ? child
            : Tooltip(
                message: description,
                excludeFromSemantics: true,
                child: child,
              ),
      );
    }

    return PopupMenuButton<(String, bool)>(
      tooltip: l10n.sortBy,
      icon: const Icon(Icons.sort),
      initialValue: (_sortOption.name, _sortAscending),
      itemBuilder: (context) => [
        PopupMenuItem(
          enabled: false,
          child: Text(l10n.sortBy),
        ),
        buildItem('name', true, l10n.sortNameAsc,
            description: l10n.sortNameAscDescription),
        buildItem('name', false, l10n.sortNameDesc,
            description: l10n.sortNameDescDescription),
        buildItem('date', true, l10n.sortDateOldest),
        buildItem('date', false, l10n.sortDateNewest),
        buildItem('size', true, l10n.sortSizeSmallest,
            description: l10n.sortSizeSmallestDescription),
        buildItem('size', false, l10n.sortSizeLargest,
            description: l10n.sortSizeLargestDescription),
      ],
      onSelected: (value) {
        final (key, ascending) = value;
        setState(() {
          _sortOption = DownloadsSortOption.values.byName(key);
          _sortAscending = ascending;
        });
        context.read<AppState>().setDownloadsSort(key, ascending);
      },
    );
  }

  @override
  Widget build(BuildContext context) {
    final l10n = AppLocalizations.of(context);
    final entries = _sortedEntries();
    return PageScaffold(
      title: l10n.downloadsTitle,
      actions: [
        if (MediaQuery.sizeOf(context).width < 600) ...[
          IconButton(
            tooltip: l10n.refresh,
            onPressed: _refresh,
            icon: const Icon(Icons.refresh),
          ),
          _buildSortButton(),
          PopupMenuButton<void>(
            icon: const Icon(Icons.more_vert),
            itemBuilder: (context) => [
              PopupMenuItem(
                child: IconButton(
                  tooltip: l10n.deleteAllDownloads,
                  onPressed: _confirmDeleteAllDownloads,
                  icon: const Icon(Icons.delete_sweep),
                ),
              ),
              PopupMenuItem(
                child: IconButton(
                  tooltip: l10n.openDownloadsFolder,
                  onPressed: _openDownloadsRoot,
                  icon: const Icon(Icons.folder_open),
                ),
              ),
            ],
          ),
        ] else ...[
          IconButton(
            tooltip: l10n.deleteAllDownloads,
            onPressed: _confirmDeleteAllDownloads,
            icon: const Icon(Icons.delete_sweep),
          ),
          IconButton(
            tooltip: l10n.openDownloadsFolder,
            onPressed: _openDownloadsRoot,
            icon: const Icon(Icons.folder_open),
          ),
          _buildSortButton(),
          IconButton(
            tooltip: l10n.refresh,
            onPressed: _refresh,
            icon: const Icon(Icons.refresh),
          ),
        ],
      ],
      body: _loading
          ? const Center(child: CircularProgressIndicator())
          : _error != null
              ? Center(child: Text(_error!))
              : _entries.isEmpty
                  ? Center(child: Text(l10n.noDownloadsFound))
                  : Column(
                      children: [
                        if (_foundApks.isNotEmpty)
                          _buildFoundApksCard(l10n),
                        Expanded(
                          child: ListView.builder(
                            controller: _scrollController,
                            padding: _listPadding,
                            itemCount: entries.length,
                            itemBuilder: (context, index) => _DownloadTile(
                              entry: entries[index],
                              newestDownloadedForPackage:
                                  _latestDownloadedByPackage[
                                      entries[index].packageName ?? ''],
                              onInstall: () =>
                                  _installEntry(entries[index]),
                              onOpenFolder: () =>
                                  _openFolder(entries[index].path),
                              onDelete: () =>
                                  _confirmAndDelete(entries[index]),
                            ),
                          ),
                        ),
                      ],
                    ),
    );
  }

  Future<void> _openFolder(String folderPath) async {
    try {
      if (Platform.isLinux) {
        await Process.run('xdg-open', [folderPath]);
      } else if (Platform.isMacOS) {
        await Process.run('open', [folderPath]);
      } else if (Platform.isWindows) {
        await Process.run('explorer', [folderPath]);
      } else if (Platform.isAndroid) {
        // Hand the path to the native side: files are exposed through a
        // FileProvider uri, directories through a SAF document uri, so the
        // system file manager can actually browse them (Android 13+ blocks
        // file managers from browsing Android/data/<pkg> directly).
        try {
          final channel = MethodChannel('yaas/storage');
          await channel.invokeMethod<bool>(
            'openPath',
            <String, String>{'path': folderPath},
          );
        } catch (_) {
          // Fallback: copy the path and surface the in-app APK list,
          // which is the supported way to locate and install downloaded games.
          _scanForApks(_entries);
          if (mounted) {
            final l10n = AppLocalizations.of(context);
            SideloadUtils.showInfoToast(
              context,
              l10n.unsupportedPlatform,
              l10n.folderPathCopied,
            );
          }
        }
      } else {
        // Unknown platform: copy the path and surface the in-app APK list.
        _scanForApks(_entries);
        if (mounted) {
          final l10n = AppLocalizations.of(context);
          SideloadUtils.showInfoToast(
            context,
            l10n.unsupportedPlatform,
            l10n.folderPathCopied,
          );
        }
      }
    } catch (e) {
      if (mounted) {
        SideloadUtils.showErrorToast(
          context,
          AppLocalizations.of(context).unableToOpenFolder(folderPath),
        );
      }
    }
  }

  void _openDownloadsRoot() {
    GetDownloadsDirectoryResponse.rustSignalStream
        .take(1)
        .listen((event) async {
      final path = event.message.path;
      await _openFolder(path);
    });
    GetDownloadsDirectoryRequest().sendSignalToRust();
  }

  void _deleteAllDownloads() {
    DeleteAllDownloadsResponse.rustSignalStream.take(1).listen((event) {
      final msg = event.message;
      if (!mounted) return;
      if (msg.error != null) {
        SideloadUtils.showErrorToast(context, msg.error!);
      } else {
        final l10n = AppLocalizations.of(context);
        final text = l10n.deleteAllDownloadsResult(
            msg.removed.toString(), msg.skipped.toString());
        SideloadUtils.showInfoToast(context, l10n.deleteAllDownloads, text);
        _loadDownloads();
      }
    });
    DeleteAllDownloadsRequest().sendSignalToRust();
  }

  Future<void> _confirmDeleteAllDownloads() async {
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (context) => AlertDialog(
        title: Text(AppLocalizations.of(context).deleteAllDownloadsTitle),
        content: Text(AppLocalizations.of(context).deleteAllDownloadsConfirm),
        actions: [
          TextButton(
            onPressed: () => Navigator.of(context).pop(false),
            child: Text(AppLocalizations.of(context).commonCancel),
          ),
          FilledButton(
            onPressed: () => Navigator.of(context).pop(true),
            child: Text(AppLocalizations.of(context).delete),
          ),
        ],
      ),
    );
    if (confirmed == true) {
      _deleteAllDownloads();
    }
  }

  Future<void> _confirmAndDelete(DownloadEntry entry) async {
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (context) => AlertDialog(
        title: Text(AppLocalizations.of(context).deleteDownloadTitle),
        content: Text(
            AppLocalizations.of(context).deleteDownloadConfirm(entry.name)),
        actions: [
          TextButton(
            onPressed: () => Navigator.of(context).pop(false),
            child: Text(AppLocalizations.of(context).commonCancel),
          ),
          FilledButton(
            onPressed: () => Navigator.of(context).pop(true),
            child: Text(AppLocalizations.of(context).delete),
          ),
        ],
      ),
    );

    if (confirmed != true) return;

    DeleteDownloadResponse.rustSignalStream.take(1).listen((event) {
      final msg = event.message;
      if (!mounted) return;
      if (msg.error != null) {
        SideloadUtils.showErrorToast(context, msg.error!);
      } else {
        SideloadUtils.showInfoToast(context,
            AppLocalizations.of(context).downloadDeletedTitle, entry.name);
        _loadDownloads();
      }
    });
    DeleteDownloadRequest(path: entry.path).sendSignalToRust();
  }
}

class _DownloadTile extends StatelessWidget {
  final DownloadEntry entry;
  final int? newestDownloadedForPackage;
  final VoidCallback onInstall;
  final VoidCallback onOpenFolder;
  final VoidCallback onDelete;

  const _DownloadTile({
    required this.entry,
    required this.newestDownloadedForPackage,
    required this.onInstall,
    required this.onOpenFolder,
    required this.onDelete,
  });

  @override
  Widget build(BuildContext context) {
    final l10n = AppLocalizations.of(context);
    final theme = Theme.of(context);
    final locale = Localizations.localeOf(context).toString();
    final timestamp = entry.timestamp.toInt();
    final date = timestamp == 0
        ? null
        : DateTime.fromMillisecondsSinceEpoch(timestamp, isUtc: true).toLocal();
    final dateLabel =
        date == null ? l10n.unknownTime : DateFormat.yMMMd(locale).format(date);
    final fullDate = date == null
        ? l10n.unknownTime
        : formatDateTime(context, date) ??
            DateFormat.yMMMd(locale).add_Hm().format(date);
    final sizeLabel = formatSize(entry.totalSize.toInt(), 2);
    final package = entry.packageName ?? '';
    final version = entry.versionCode;
    final metadata = package.isEmpty
        ? ''
        : version == null
            ? package
            : '$package • v$version';
    final metadataStyle = theme.textTheme.bodyMedium?.copyWith(
      color: theme.colorScheme.onSurfaceVariant,
    );
    final dateText = Tooltip(
      message: fullDate,
      child: Text(dateLabel, style: metadataStyle),
    );
    final sizeText = Text(
      sizeLabel,
      textAlign: TextAlign.end,
      style: metadataStyle?.copyWith(
        fontFeatures: const [FontFeature.tabularFigures()],
      ),
    );
    final textScale = MediaQuery.textScalerOf(context).scale(14) / 14;

    return Card(
      margin: _cardMargin,
      child: LayoutBuilder(
        builder: (context, constraints) {
          final showColumns = constraints.maxWidth >= 1000 * textScale;
          return Padding(
            padding: _cardPadding,
            child: ConstrainedBox(
              constraints: const BoxConstraints(minHeight: 64),
              child: showColumns
                  ? _wideRow(context, l10n, theme, metadataStyle, metadata,
                      textScale, dateText, sizeText)
                  : _narrowColumn(context, l10n, theme, metadataStyle, metadata,
                      dateText, sizeText),
            ),
          );
        },
      ),
    );
  }

  /// Wide (desktop) layout: fixed date/size columns and a fixed badge column.
  Widget _wideRow(
    BuildContext context,
    AppLocalizations l10n,
    ThemeData theme,
    TextStyle? metadataStyle,
    String metadata,
    double textScale,
    Widget dateText,
    Widget sizeText,
  ) {
    return Row(
      children: [
        Expanded(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Tooltip(
                message: entry.name,
                child: Text(
                  entry.name,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: theme.textTheme.titleMedium,
                ),
              ),
              if (metadata.isNotEmpty)
                Tooltip(
                  message: metadata,
                  child: Text(
                    metadata,
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: metadataStyle,
                  ),
                ),
            ],
          ),
        ),
        const SizedBox(width: 24),
        SizedBox(width: 140 * textScale, child: dateText),
        const SizedBox(width: 16),
        SizedBox(width: 88 * textScale, child: sizeText),
        const SizedBox(width: 24),
        SizedBox(
          width: 160 * textScale,
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.end,
            children: [
              _InstalledDownloadBadge(entry: entry),
              _DownloadedNewerBadge(
                entry: entry,
                newestDownloadedForPackage: newestDownloadedForPackage,
              ),
            ],
          ),
        ),
        const SizedBox(width: 16),
        _buildActions(context, l10n),
      ],
    );
  }

  /// Narrow (phone) layout. Everything is wrapped or expanded so nothing can
  /// overflow: the fixed-width date/size/badge columns of the wide layout are
  /// what squeezed the text column to zero width on phones (one character per
  /// line) and clipped the Install button off the right edge.
  Widget _narrowColumn(
    BuildContext context,
    AppLocalizations l10n,
    ThemeData theme,
    TextStyle? metadataStyle,
    String metadata,
    Widget dateText,
    Widget sizeText,
  ) {
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Row(
          crossAxisAlignment: CrossAxisAlignment.center,
          children: [
            Expanded(
              child: Tooltip(
                message: entry.name,
                child: Text(
                  entry.name,
                  maxLines: 2,
                  overflow: TextOverflow.ellipsis,
                  style: theme.textTheme.titleMedium,
                ),
              ),
            ),
            const SizedBox(width: 12),
            _buildActions(context, l10n, compact: true),
          ],
        ),
        if (metadata.isNotEmpty)
          Padding(
            padding: const EdgeInsets.only(top: 2),
            child: Tooltip(
              message: metadata,
              child: Text(
                metadata,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: metadataStyle,
              ),
            ),
          ),
        Padding(
          padding: const EdgeInsets.only(top: 6),
          child: Wrap(
            spacing: 12,
            runSpacing: 4,
            crossAxisAlignment: WrapCrossAlignment.center,
            children: [
              dateText,
              sizeText,
              _InstalledDownloadBadge(entry: entry),
              _DownloadedNewerBadge(
                entry: entry,
                newestDownloadedForPackage: newestDownloadedForPackage,
              ),
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildActions(
    BuildContext context,
    AppLocalizations l10n, {
    bool compact = false,
  }) {
    final density = compact ? VisualDensity.compact : null;
    return Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        IconButton(
          tooltip: l10n.delete,
          icon: const Icon(Icons.delete_outline),
          visualDensity: density,
          onPressed: onDelete,
        ),
        SizedBox(width: compact ? 0 : 8),
        IconButton(
          tooltip: l10n.openFolderTooltip,
          icon: const Icon(Icons.folder_open),
          visualDensity: density,
          onPressed: onOpenFolder,
        ),
        SizedBox(width: compact ? 0 : 8),
        Consumer2<DeviceState, ShizukuState>(
          builder: (context, deviceState, shizukuState, _) {
            final canInstall = deviceState.isConnected || shizukuState.ready;
            if (compact) {
              // Icon-only install on phones: the labeled pill is ~130dp wide
              // and, combined with the icon buttons, overflowed the screen.
              return IconButton.filledTonal(
                tooltip: canInstall
                    ? l10n.install
                    : l10n.connectDeviceToInstall,
                icon: const Icon(Icons.install_mobile),
                visualDensity: VisualDensity.compact,
                onPressed: canInstall ? onInstall : null,
              );
            }
            if (!canInstall) {
              return Tooltip(
                message: l10n.connectDeviceToInstall,
                child: FilledButton.icon(
                  onPressed: null,
                  icon: const Icon(Icons.install_mobile),
                  label: Text(l10n.install),
                ),
              );
            }
            return FilledButton.icon(
              onPressed: onInstall,
              icon: const Icon(Icons.install_mobile),
              label: Text(l10n.install),
            );
          },
        ),
      ],
    );
  }
}

class _InstalledDownloadBadge extends StatelessWidget {
  const _InstalledDownloadBadge({required this.entry});

  final DownloadEntry entry;

  @override
  Widget build(BuildContext context) {
    final pkg = entry.packageName;
    if (pkg == null || pkg.isEmpty) {
      return const SizedBox.shrink();
    }

    return Consumer<DeviceState>(
      builder: (context, deviceState, _) {
        final installed = deviceState.findInstalled(pkg);
        if (installed == null) {
          return const SizedBox.shrink();
        }

        final l10n = AppLocalizations.of(context);
        final int installedCode = installed.versionCode.toInt();
        final int? downloadCode = entry.versionCode;

        final (label, icon, tone) = switch (downloadCode) {
          null => (
              l10n.cloudStatusInstalled,
              Icons.check_rounded,
              StatusTone.neutral
            ),
          final code when code > installedCode => (
              l10n.downloadedStatusInstalledOlder,
              Icons.arrow_upward_rounded,
              StatusTone.primary
            ),
          final code when code < installedCode => (
              l10n.downloadedStatusInstalledNewer,
              Icons.arrow_downward_rounded,
              StatusTone.secondary
            ),
          _ => (
              l10n.downloadedStatusInstalled,
              Icons.check_rounded,
              StatusTone.neutral
            ),
        };

        return Padding(
          padding: const EdgeInsets.only(top: 6),
          child: StatusChip(label: label, icon: icon, tone: tone),
        );
      },
    );
  }
}

class _DownloadedNewerBadge extends StatelessWidget {
  const _DownloadedNewerBadge(
      {required this.entry, required this.newestDownloadedForPackage});

  final DownloadEntry entry;
  final int? newestDownloadedForPackage;

  @override
  Widget build(BuildContext context) {
    final pkg = entry.packageName;
    final code = entry.versionCode;
    if (pkg == null || pkg.isEmpty || code == null) {
      return const SizedBox.shrink();
    }

    return Consumer<CloudAppsState>(builder: (context, cloud, _) {
      final int? cloudCode = cloud.newestVersionCodeForPackage(pkg);
      if (cloudCode == null) return const SizedBox.shrink();

      final int downloadedCode = newestDownloadedForPackage ?? code;
      if (cloudCode <= downloadedCode) return const SizedBox.shrink();

      final l10n = AppLocalizations.of(context);

      return Padding(
        padding: const EdgeInsets.only(top: 6),
        child: StatusChip(
          label: l10n.downloadedStatusNewerVersion,
          icon: Icons.arrow_upward_rounded,
          tone: StatusTone.secondary,
          tooltip: l10n.downloadedStatusToolTip,
          onTap: () {
            final appState = context.read<AppState>();
            appState.setDownloadSearchQuery(pkg);
            appState.requestNavigationTo('download');
          },
        ),
      );
    });
  }
}
