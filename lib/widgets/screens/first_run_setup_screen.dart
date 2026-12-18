import 'dart:io';

import 'package:flutter/material.dart';

import '../../src/bindings/bindings.dart';
import '../../src/storage_channel.dart';
import '../common/page_scaffold.dart';

/// First-run setup wizard.
///
/// Shows the platform defaults for the download and backup folders (on
/// Android these are real filesystem paths inside the app-specific external
/// storage directory) and offers an optional SAF folder picker for each.
/// A picked folder is only accepted when the picker returns an absolute,
/// existing filesystem path; `content://` URIs are rejected with a warning
/// because the Rust side uses `std::fs` and cannot read them.
class FirstRunSetupWizard extends StatefulWidget {
  const FirstRunSetupWizard({
    super.key,
    required this.settings,
    required this.onComplete,
  });

  final Settings settings;
  final void Function(Settings settings) onComplete;

  @override
  State<FirstRunSetupWizard> createState() => _FirstRunSetupWizardState();
}

class _FirstRunSetupWizardState extends State<FirstRunSetupWizard> {
  late String _downloadsLocation;
  late String _backupsLocation;
  String? _warning;
  bool _picking = false;

  @override
  void initState() {
    super.initState();
    _downloadsLocation = widget.settings.downloadsLocation;
    _backupsLocation = widget.settings.backupsLocation;
  }

  Future<void> _chooseAnotherFolder({required bool isDownloads}) async {
    if (_picking) return;
    setState(() {
      _picking = true;
      _warning = null;
    });

    final picked = Platform.isAndroid
        ? await StorageChannel.pickDirectory()
        : null;

    if (!mounted) return;
    setState(() {
      _picking = false;
      if (picked == null || picked.isEmpty) {
        return;
      }
      if (!StorageChannel.isUsableFilesystemDirectory(picked)) {
        _warning = StorageChannel.isContentUri(picked)
            ? 'The selected folder is a content:// URI, which the app cannot '
                'read. Keeping the default folder.'
            : 'The selected folder is not a readable filesystem path. '
                'Keeping the default folder.';
        return;
      }
      if (isDownloads) {
        _downloadsLocation = picked;
      } else {
        _backupsLocation = picked;
      }
    });
  }

  void _finish() {
    final updated = widget.settings.copyWith(
      downloadsLocation: _downloadsLocation,
      backupsLocation: _backupsLocation,
      setupCompleted: true,
    );
    widget.onComplete(updated);
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return PageScaffold(
      title: 'Set up YAAS',
      maxWidth: 640,
      body: ListView(
        padding: const EdgeInsets.fromLTRB(
          PageLayout.horizontalPadding,
          8,
          PageLayout.horizontalPadding,
          24,
        ),
        children: [
          Text(
            'Choose where YAAS stores downloaded apps and backups. '
            'The defaults below already work on this device; you can change '
            'them later in Settings.',
            style: theme.textTheme.bodyMedium,
          ),
          const SizedBox(height: 16),
          _FolderCard(
            title: 'Downloads folder',
            path: _downloadsLocation,
            onChoose: _picking
                ? null
                : () => _chooseAnotherFolder(isDownloads: true),
          ),
          const SizedBox(height: 12),
          _FolderCard(
            title: 'Backups folder',
            path: _backupsLocation,
            onChoose: _picking
                ? null
                : () => _chooseAnotherFolder(isDownloads: false),
          ),
          if (_warning != null) ...[
            const SizedBox(height: 12),
            Card(
              color: theme.colorScheme.errorContainer,
              child: Padding(
                padding: const EdgeInsets.all(12),
                child: Row(
                  children: [
                    Icon(
                      Icons.warning_amber_rounded,
                      color: theme.colorScheme.onErrorContainer,
                    ),
                    const SizedBox(width: 12),
                    Expanded(
                      child: Text(
                        _warning!,
                        style: theme.textTheme.bodySmall?.copyWith(
                          color: theme.colorScheme.onErrorContainer,
                        ),
                      ),
                    ),
                  ],
                ),
              ),
            ),
          ],
          const SizedBox(height: 24),
          Align(
            alignment: Alignment.centerRight,
            child: FilledButton(
              onPressed: _picking ? null : _finish,
              child: const Text('Continue'),
            ),
          ),
        ],
      ),
    );
  }
}

class _FolderCard extends StatelessWidget {
  const _FolderCard({
    required this.title,
    required this.path,
    required this.onChoose,
  });

  final String title;
  final String path;
  final VoidCallback? onChoose;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Card(
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Text(title, style: theme.textTheme.titleMedium),
            const SizedBox(height: 8),
            SelectableText(
              path.isEmpty ? 'Not set' : path,
              style: theme.textTheme.bodySmall?.copyWith(
                fontFamily: 'monospace',
              ),
            ),
            const SizedBox(height: 12),
            OutlinedButton.icon(
              onPressed: onChoose,
              icon: const Icon(Icons.folder_open),
              label: const Text('Choose another folder'),
            ),
          ],
        ),
      ),
    );
  }
}
