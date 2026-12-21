// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../ble/universal_ble_adapter.dart';
import '../theme/studio_theme.dart';
import '../widgets/transfer_progress_card.dart';
import 'display_screen_widgets.dart';

/// Tag Manager screen — owns its local search controller and has zero Android imports.
class TagsScreen extends StatefulWidget {
  const TagsScreen({
    super.key,
    required this.ble,
    required this.cardCallbacks,
    required this.searchQuery,
    required this.onSearchChanged,
    required this.showInlineSearch,
  });

  final BleBridgeController ble;
  final DisplayCardViewCallbacks cardCallbacks;
  final String searchQuery;
  final ValueChanged<String> onSearchChanged;
  final bool showInlineSearch;

  @override
  State<TagsScreen> createState() => _TagsScreenState();
}

class _TagsScreenState extends State<TagsScreen> {
  late final TextEditingController _searchController = TextEditingController(
    text: widget.searchQuery,
  );

  @override
  void didUpdateWidget(covariant TagsScreen oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (widget.searchQuery != _searchController.text) {
      _searchController.value = TextEditingValue(
        text: widget.searchQuery,
        selection: TextSelection.collapsed(offset: widget.searchQuery.length),
      );
    }
  }

  @override
  void dispose() {
    _searchController.dispose();
    super.dispose();
  }

  Future<void> _showAddLanDialog() async {
    final added = await showDialog<({String host, int port, String? name})>(
      context: context,
      builder: (_) => const AddLanDisplayDialog(),
    );
    if (!mounted || added == null) return;
    widget.ble.addLanEndpoint(
      host: added.host,
      port: added.port,
      name: added.name,
    );
  }

  @override
  Widget build(BuildContext context) {
    final ble = widget.ble;
    final query = widget.searchQuery.trim().toLowerCase();
    final visible = ble.visibleTags;
    final tags = query.isEmpty
        ? visible
        : visible
              .where(
                (t) =>
                    (t.localName ?? '').toLowerCase().contains(query) ||
                    t.deviceKey.toLowerCase().contains(query),
              )
              .toList(growable: false);

    return RefreshIndicator(
      color: StudioColors.terracotta,
      onRefresh: () => ble.discoverAndPrefetchConfigs(requestPermissions: true),
      child: ListView(
        key: const ValueKey('tags_view'),
        physics: const AlwaysScrollableScrollPhysics(),
        padding: const EdgeInsets.all(16),
        children: [
          if (widget.showInlineSearch) ...[
            TextField(
              controller: _searchController,
              onChanged: widget.onSearchChanged,
              decoration: const InputDecoration(
                hintText: 'Search your displays...',
                prefixIcon: Icon(Icons.search, size: 18),
              ),
            ),
            const SizedBox(height: 12),
          ],
          DisplayPermissionBanner(
            status: ble.status,
            onRetry: () => unawaited(
              ble.discoverAndPrefetchConfigs(requestPermissions: true),
            ),
          ),
          Card(
            color: StudioColors.terracottaSoft,
            child: ListTile(
              leading: CircleAvatar(
                backgroundColor: StudioColors.terracotta,
                child: Icon(
                  ble.isScanning ? Icons.bluetooth_searching : Icons.bluetooth,
                  color: Colors.white,
                  size: 20,
                ),
              ),
              title: Text(
                ble.isScanning
                    ? 'Scanning for OpenDisplay Tags...'
                    : 'Add & Claim New Tag',
                style: const TextStyle(fontWeight: FontWeight.w600),
              ),
              subtitle: Text(
                ble.isScanning
                    ? 'Tap to stop BLE scan (${tags.length} found)'
                    : 'Pair or update a nearby tag · Tap to scan',
                style: const TextStyle(fontSize: 12),
              ),
              trailing: ScanningPulseIndicator(active: ble.isScanning),
              onTap: ble.isScanning
                  ? () => unawaited(ble.stopScan())
                  : () => unawaited(
                      ble.discoverAndPrefetchConfigs(requestPermissions: true),
                    ),
            ),
          ),
          if (ble.lastError != null) ...[
            const SizedBox(height: 8),
            Text(
              ble.lastError!,
              style: const TextStyle(
                fontSize: 12,
                color: StudioColors.crimsonAccent,
              ),
            ),
          ],
          const SizedBox(height: 8),
          Align(
            alignment: Alignment.centerLeft,
            child: OutlinedButton.icon(
              onPressed: () => unawaited(_showAddLanDialog()),
              icon: const Icon(Icons.lan_outlined, size: 17),
              label: const Text('Add LAN Display'),
            ),
          ),
          const SizedBox(height: 12),
          if (tags.isEmpty)
            EmptyDisplaysCard(
              isScanning: ble.isScanning,
              onScan: () => unawaited(
                ble.discoverAndPrefetchConfigs(requestPermissions: true),
              ),
            )
          else ...[
            for (final tag in tags) ...[
              widget.cardCallbacks.buildCard(tag),
              const SizedBox(height: 14),
            ],
            BottomScanButton(
              isScanning: ble.isScanning,
              onStartScan: () => unawaited(
                ble.discoverAndPrefetchConfigs(requestPermissions: true),
              ),
              onStopScan: () => unawaited(ble.stopScan()),
            ),
          ],
          IgnoredDisplaysSection(
            ignoredTags: ble.ignoredTags,
            onRestore: ble.restoreIgnoredTag,
          ),
        ],
      ),
    );
  }
}
