// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../battery/battery_soc.dart';
import '../ble/universal_ble_adapter.dart';
import '../fleet/claim_tag_sheet.dart';
import '../fleet/fleet_bridge.dart';
import '../fleet/fleet_controller.dart';
import '../fleet/fleet_models.dart';
import '../fleet/telemetry_charts.dart';
import '../rust/ble.dart' as frb_ble;
import '../theme/studio_theme.dart';
import '../widgets/transfer_progress_card.dart';
import 'display_screen_widgets.dart';

/// Responsive `My Tags` (mobile `< 768 px`) / `My Tag Fleet & Claiming`
/// (desktop `>= 768 px`) view backed by `OD-33` SQLite vault and bounded
/// telemetry history (`OD-50`).
class FleetScreen extends StatefulWidget {
  const FleetScreen({
    super.key,
    required this.ble,
    required this.cardCallbacks,
    required this.searchQuery,
    required this.onSearchChanged,
    required this.showInlineSearch,
    this.fleetController,
  });

  final BleBridgeController ble;
  final DisplayCardViewCallbacks cardCallbacks;
  final String searchQuery;
  final ValueChanged<String> onSearchChanged;
  final bool showInlineSearch;
  final FleetController? fleetController;

  @override
  State<FleetScreen> createState() => _FleetScreenState();
}

class _FleetScreenState extends State<FleetScreen> {
  late final TextEditingController _searchController = TextEditingController(
    text: widget.searchQuery,
  );
  FleetController? _ownedFleet;

  FleetController get _fleet => widget.fleetController ?? _ownedFleet!;

  @override
  void initState() {
    super.initState();
    if (widget.fleetController == null) {
      _ownedFleet = FleetController(
        bridge: RustFleetVaultBridge(liveClaim: widget.ble.claimDeviceSec2),
      );
      unawaited(_ownedFleet!.refresh());
    }
  }

  @override
  void didUpdateWidget(covariant FleetScreen oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (widget.searchQuery != _searchController.text) {
      _searchController.value = TextEditingValue(
        text: widget.searchQuery,
        selection: TextSelection.collapsed(offset: widget.searchQuery.length),
      );
    }
    if (oldWidget.fleetController == null && widget.fleetController != null) {
      _ownedFleet?.dispose();
      _ownedFleet = null;
    } else if (oldWidget.fleetController != null &&
        widget.fleetController == null) {
      _ownedFleet = FleetController(
        bridge: RustFleetVaultBridge(liveClaim: widget.ble.claimDeviceSec2),
      );
      unawaited(_ownedFleet!.refresh());
    }
  }

  @override
  void dispose() {
    _searchController.dispose();
    _ownedFleet?.dispose();
    super.dispose();
  }

  List<FleetTagEntry> _buildEntries(List<frb_ble.DiscoveredDisplay> tags) {
    final entries = <FleetTagEntry>[];
    final seenHardware = <String>{};

    for (final tag in tags) {
      final hw = canonicalizeFleetHardwareKey(tag.deviceKey);
      seenHardware.add(hw);
      final cfg = widget.ble.cachedConfigFor(tag.deviceKey);
      final vaultDev = _fleet.vaultDeviceFor(hw);
      final telemetry = _resolveTelemetry(tag, hw);
      final isBleClaimed = widget.ble.isClaimed(tag.deviceKey);
      final claimState =
          vaultDev?.claimState ??
          (isBleClaimed ? FleetClaimState.claimed : FleetClaimState.unclaimed);
      final authProtocol = vaultDev?.authProtocol ?? FleetAuthProtocol.none;
      final compat = _resolveCompatibility(cfg, vaultDev);
      final name =
          cfg?.friendlyName ??
          vaultDev?.displayName ??
          tag.localName ??
          tag.deviceKey;
      final panelSubtitle = _formatPanelSubtitle(cfg, compat);
      final isLan = widget.ble.isLanReachable(tag.deviceKey);
      final isHeard = widget.ble.isHeard(tag.deviceKey);

      entries.add(
        FleetTagEntry(
          deviceKey: tag.deviceKey,
          hardwareKey: hw,
          displayName: name,
          panelSubtitle: panelSubtitle,
          connected: isHeard || isLan,
          bleReachable: isHeard,
          lanReachable: isLan,
          isUploading: widget.ble.isUploadingDevice(tag.deviceKey),
          isProbing:
              widget.ble.isProbing &&
              widget.ble.probingDeviceKey == tag.deviceKey,
          claimState: claimState,
          authProtocol: authProtocol,
          compatibility: compat,
          telemetry: telemetry,
          vaultDevice: vaultDev,
          lanEndpoint: widget.ble.reachableLanEndpointFor(tag.deviceKey),
        ),
      );
    }

    // Also surface vault-known devices that haven't advertised yet in this scan
    // so rejected/claimed/locked devices remain identifiable after reconnect.
    for (final vaultDev in _fleet.vault.devices) {
      if (seenHardware.contains(vaultDev.hardwareKey)) continue;
      final telemetry = _fleet.telemetryFor(vaultDev.hardwareKey);
      entries.add(
        FleetTagEntry(
          deviceKey: vaultDev.aliases.isNotEmpty
              ? vaultDev.aliases.first.routeKey
              : vaultDev.hardwareKey,
          hardwareKey: vaultDev.hardwareKey,
          displayName: vaultDev.displayName ?? vaultDev.hardwareKey,
          panelSubtitle: _formatPanelSubtitle(null, vaultDev.compatibility),
          connected: false,
          bleReachable: false,
          lanReachable: false,
          isUploading: false,
          isProbing: false,
          claimState: vaultDev.claimState,
          authProtocol: vaultDev.authProtocol,
          compatibility: vaultDev.compatibility,
          telemetry: telemetry,
          vaultDevice: vaultDev,
        ),
      );
    }

    return entries;
  }

  FleetTelemetryState _resolveTelemetry(
    frb_ble.DiscoveredDisplay tag,
    String hw,
  ) {
    final fromController = _fleet.telemetryFor(hw);
    if (fromController.hasTelemetry) return fromController;
    if (tag.batteryMv == null && tag.temperatureC == null && tag.rssi == null) {
      return fromController;
    }
    final pct = estimateBatteryPercent(batteryMv: tag.batteryMv);
    return FleetTelemetryState(
      hardwareKey: hw,
      latestTimestampMs: _fleet.now.millisecondsSinceEpoch,
      latestBatteryMv: tag.batteryMv,
      latestBatteryPercent: pct,
      latestTemperatureC: tag.temperatureC,
      latestRssi: tag.rssi,
      samples: [
        FleetTelemetryPoint(
          timestampMs: _fleet.now.millisecondsSinceEpoch,
          batteryMv: tag.batteryMv,
          batteryPercent: pct,
          temperatureC: tag.temperatureC,
          rssi: tag.rssi,
        ),
      ],
      freshness: TelemetryFreshness.fresh,
      age: Duration.zero,
    );
  }

  FleetCompatibility _resolveCompatibility(
    frb_ble.ProbedDisplayConfig? cfg,
    FleetVaultDevice? vaultDev,
  ) {
    if (vaultDev != null) {
      return FleetCompatibility(
        firmwareVersion: vaultDev.compatibility.firmwareVersion,
        fw3Sec2Capable: vaultDev.compatibility.fw3Sec2Capable,
        supportsPipe: vaultDev.compatibility.supportsPipe || cfg != null,
        supportsCompression:
            vaultDev.compatibility.supportsCompression || cfg != null,
        supportsPartial:
            vaultDev.compatibility.supportsPartial ||
            cfg?.colorSchemeWire == 0,
        supportsFastRefresh:
            vaultDev.compatibility.supportsFastRefresh ||
            (cfg != null &&
                (cfg.driveModes.length > 1 || cfg.colorSchemeWire == 0)),
        panelWidth: cfg?.panelWidth ?? vaultDev.compatibility.panelWidth,
        panelHeight: cfg?.panelHeight ?? vaultDev.compatibility.panelHeight,
        colorSchemeWire:
            cfg?.colorSchemeWire ?? vaultDev.compatibility.colorSchemeWire,
      );
    }
    if (cfg != null) {
      return FleetCompatibility(
        supportsPipe: true,
        supportsCompression: true,
        supportsPartial: cfg.colorSchemeWire == 0,
        supportsFastRefresh:
            cfg.driveModes.length > 1 || cfg.colorSchemeWire == 0,
        panelWidth: cfg.panelWidth,
        panelHeight: cfg.panelHeight,
        colorSchemeWire: cfg.colorSchemeWire,
      );
    }
    return const FleetCompatibility();
  }

  String _formatPanelSubtitle(
    frb_ble.ProbedDisplayConfig? cfg,
    FleetCompatibility compat,
  ) {
    final diag = cfg?.screenDiagonalTenthsInch ?? 0;
    final diagStr = diag > 0 ? '${(diag / 10).toStringAsFixed(1)}" ' : '';
    final w = cfg?.panelWidth ?? compat.panelWidth;
    final h = cfg?.panelHeight ?? compat.panelHeight;
    final dimStr = (w != null && h != null && w > 0 && h > 0)
        ? ' · $w×$h'
        : '';
    return '$diagStr${compat.colorLabel} tag$dimStr';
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

  Future<void> _openClaimSheet(List<FleetTagEntry> entries) async {
    await showModalBottomSheet<void>(
      context: context,
      isScrollControlled: true,
      backgroundColor: StudioColors.surfaceCard,
      shape: const RoundedRectangleBorder(
        borderRadius: BorderRadius.vertical(
          top: Radius.circular(StudioRadii.sheet),
        ),
      ),
      builder: (_) => AddAndClaimTagSheet(
        fleet: _fleet,
        candidates: entries,
        isScanning: widget.ble.isScanning,
        onScanToggle: () {
          if (widget.ble.isScanning) {
            unawaited(widget.ble.stopScan());
          } else {
            unawaited(
              widget.ble.discoverAndPrefetchConfigs(requestPermissions: true),
            );
          }
        },
        onClaimSucceeded: (tag) => widget.ble.claimTag(tag.deviceKey),
      ),
    );
  }

  Future<void> _openDeviceVaultSheet(FleetTagEntry entry) async {
    await showModalBottomSheet<void>(
      context: context,
      isScrollControlled: true,
      backgroundColor: StudioColors.surfaceCard,
      shape: const RoundedRectangleBorder(
        borderRadius: BorderRadius.vertical(
          top: Radius.circular(StudioRadii.sheet),
        ),
      ),
      builder: (_) => DeviceVaultDetailSheet(
        fleet: _fleet,
        entry: entry,
        onClaimSucceeded: (tag) => widget.ble.claimTag(tag.deviceKey),
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: Listenable.merge([widget.ble, _fleet]),
      builder: (context, _) {
        final ble = widget.ble;
        final query = widget.searchQuery.trim().toLowerCase();
        final allEntries = _buildEntries(ble.visibleTags);
        final filteredEntries = query.isEmpty
            ? allEntries
            : allEntries
                  .where(
                    (e) =>
                        e.displayName.toLowerCase().contains(query) ||
                        e.hardwareKey.toLowerCase().contains(query) ||
                        e.deviceKey.toLowerCase().contains(query),
                  )
                  .toList(growable: false);

        return LayoutBuilder(
          builder: (context, constraints) {
            final isDesktop = constraints.maxWidth >= StudioBreakpoints.desktop;
            if (isDesktop) {
              return _buildDesktopFleet(context, allEntries, filteredEntries);
            }
            return _buildMobileFleet(context, allEntries, filteredEntries);
          },
        );
      },
    );
  }

  Widget _buildMobileFleet(
    BuildContext context,
    List<FleetTagEntry> allEntries,
    List<FleetTagEntry> entries,
  ) {
    final ble = widget.ble;
    return RefreshIndicator(
      color: StudioColors.terracotta,
      onRefresh: () async {
        await Future.wait([
          ble.discoverAndPrefetchConfigs(requestPermissions: true),
          _fleet.refresh(),
        ]);
      },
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
                hintText: 'Search your tags...',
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
          _buildAddClaimCard(allEntries),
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
          Wrap(
            spacing: 8,
            runSpacing: 8,
            children: [
              OutlinedButton.icon(
                onPressed: () => unawaited(_showAddLanDialog()),
                icon: const Icon(Icons.lan_outlined, size: 17),
                label: const Text('Add LAN Display'),
              ),
              OutlinedButton.icon(
                key: const ValueKey('fleet_scan_toggle_button'),
                onPressed: ble.isScanning
                    ? () => unawaited(ble.stopScan())
                    : () => unawaited(
                        ble.discoverAndPrefetchConfigs(
                          requestPermissions: true,
                        ),
                      ),
                icon: Icon(
                  ble.isScanning ? Icons.stop : Icons.radar_rounded,
                  size: 17,
                ),
                label: Text(ble.isScanning ? 'Stop Scan' : 'Scan'),
              ),
            ],
          ),
          const SizedBox(height: 12),
          if (entries.isEmpty)
            EmptyDisplaysCard(
              isScanning: ble.isScanning,
              onScan: () => unawaited(
                ble.discoverAndPrefetchConfigs(requestPermissions: true),
              ),
            )
          else ...[
            for (final entry in entries) ...[
              _FleetTagCard(
                entry: entry,
                ble: ble,
                cardCallbacks: widget.cardCallbacks,
                onOpenTelemetryVault: () =>
                    unawaited(_openDeviceVaultSheet(entry)),
              ),
              const SizedBox(height: 12),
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

  Widget _buildDesktopFleet(
    BuildContext context,
    List<FleetTagEntry> allEntries,
    List<FleetTagEntry> entries,
  ) {
    final ble = widget.ble;
    return Row(
      key: const ValueKey('tags_view'),
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Expanded(
          child: ListView(
            padding: const EdgeInsets.all(20),
            children: [
              Wrap(
                spacing: 12,
                runSpacing: 10,
                crossAxisAlignment: WrapCrossAlignment.center,
                alignment: WrapAlignment.spaceBetween,
                children: [
                  const Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(
                        'My Tag Fleet & Claiming',
                        style: TextStyle(
                          fontSize: 20,
                          fontWeight: FontWeight.w700,
                          color: StudioColors.charcoal,
                        ),
                      ),
                      SizedBox(height: 2),
                      Text(
                        'Live telemetry, FW 3.0 SEC2 claiming, and protected key vault status',
                        style: TextStyle(
                          fontSize: 12.5,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                    ],
                  ),
                  Wrap(
                    spacing: 8,
                    runSpacing: 8,
                    children: [
                      OutlinedButton.icon(
                        onPressed: () => unawaited(_showAddLanDialog()),
                        icon: const Icon(Icons.lan_outlined, size: 17),
                        label: const Text('Add LAN Display'),
                      ),
                      FilledButton.icon(
                        onPressed: () =>
                            unawaited(_openClaimSheet(allEntries)),
                        icon: const Icon(Icons.add_circle_outline, size: 17),
                        label: const Text('Add & Claim New Tag'),
                      ),
                    ],
                  ),
                ],
              ),
              const SizedBox(height: 16),
              DisplayPermissionBanner(
                status: ble.status,
                onRetry: () => unawaited(
                  ble.discoverAndPrefetchConfigs(requestPermissions: true),
                ),
              ),
              if (entries.isEmpty)
                EmptyDisplaysCard(
                  isScanning: ble.isScanning,
                  onScan: () => unawaited(
                    ble.discoverAndPrefetchConfigs(requestPermissions: true),
                  ),
                )
              else
                GridView.builder(
                  shrinkWrap: true,
                  physics: const NeverScrollableScrollPhysics(),
                  gridDelegate: const SliverGridDelegateWithFixedCrossAxisCount(
                    crossAxisCount: 2,
                    crossAxisSpacing: 14,
                    mainAxisSpacing: 14,
                    mainAxisExtent: 256,
                  ),
                  itemCount: entries.length + 1,
                  itemBuilder: (context, idx) {
                    if (idx == entries.length) {
                      return _buildDesktopScanClaimTile(allEntries);
                    }
                    final entry = entries[idx];
                    return _FleetTagCard(
                      entry: entry,
                      ble: ble,
                      cardCallbacks: widget.cardCallbacks,
                      compactGrid: true,
                      onOpenTelemetryVault: () =>
                          unawaited(_openDeviceVaultSheet(entry)),
                    );
                  },
                ),
              const SizedBox(height: 14),
              IgnoredDisplaysSection(
                ignoredTags: ble.ignoredTags,
                onRestore: ble.restoreIgnoredTag,
              ),
            ],
          ),
        ),
        const VerticalDivider(width: 1),
        SizedBox(
          width: 300,
          child: _DesktopFleetSidebar(
            entries: allEntries,
            vault: _fleet.vault,
            isScanning: ble.isScanning,
            onSelectEntry: (e) => unawaited(_openDeviceVaultSheet(e)),
          ),
        ),
      ],
    );
  }

  Widget _buildAddClaimCard(List<FleetTagEntry> allEntries) {
    final ble = widget.ble;
    return Card(
      key: const ValueKey('add_claim_new_tag_card'),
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
        title: const Text(
          'Add & Claim New Tag',
          style: TextStyle(fontWeight: FontWeight.w600),
        ),
        subtitle: Text(
          ble.isScanning
              ? 'Scanning nearby tags (${allEntries.length} known) · Tap to claim'
              : 'Pair a new tag nearby · FW 3.0 SEC2 vault claiming',
          style: const TextStyle(fontSize: 12),
        ),
        trailing: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            ScanningPulseIndicator(active: ble.isScanning),
            const SizedBox(width: 4),
            const Icon(Icons.chevron_right, color: StudioColors.terracotta),
          ],
        ),
        onTap: () => unawaited(_openClaimSheet(allEntries)),
      ),
    );
  }

  Widget _buildDesktopScanClaimTile(List<FleetTagEntry> allEntries) {
    return InkWell(
      borderRadius: BorderRadius.circular(StudioRadii.card),
      onTap: () => unawaited(_openClaimSheet(allEntries)),
      child: Container(
        decoration: BoxDecoration(
          color: StudioColors.terracottaSoft,
          borderRadius: BorderRadius.circular(StudioRadii.card),
          border: Border.all(
            color: StudioColors.terracotta.withValues(alpha: 0.4),
          ),
        ),
        padding: const EdgeInsets.all(20),
        child: const Column(
          mainAxisAlignment: MainAxisAlignment.center,
          children: [
            CircleAvatar(
              radius: 24,
              backgroundColor: StudioColors.terracotta,
              child: Icon(Icons.qr_code_scanner, color: Colors.white, size: 24),
            ),
            SizedBox(height: 12),
            Text(
              'Scan & Claim Tag',
              style: TextStyle(
                fontSize: 15,
                fontWeight: FontWeight.w700,
                color: StudioColors.charcoal,
              ),
            ),
            SizedBox(height: 4),
            Text(
              'Pair a nearby tag with protected FW 3.0 SEC2 keys',
              textAlign: TextAlign.center,
              style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
            ),
          ],
        ),
      ),
    );
  }
}

class _FleetTagCard extends StatelessWidget {
  const _FleetTagCard({
    required this.entry,
    required this.ble,
    required this.cardCallbacks,
    required this.onOpenTelemetryVault,
    this.compactGrid = false,
  });

  final FleetTagEntry entry;
  final BleBridgeController ble;
  final DisplayCardViewCallbacks cardCallbacks;
  final VoidCallback onOpenTelemetryVault;
  final bool compactGrid;

  @override
  Widget build(BuildContext context) {
    final telemetry = entry.telemetry;
    final lastSent = cardCallbacks.lastSentPreviews[entry.deviceKey];
    final batteryLabel = telemetry.latestBatteryPercent != null
        ? '${telemetry.latestBatteryPercent}% Battery'
        : telemetry.latestBatteryMv != null
        ? '${telemetry.latestBatteryMv}mV'
        : 'Battery —';
    final tempLabel = telemetry.latestTemperatureC != null
        ? '${telemetry.latestTemperatureC}°C'
        : null;
    final statusParts = <String>[
      entry.connected ? 'Active' : 'Offline',
      batteryLabel,
      ?tempLabel,
      if (entry.lanReachable)
        entry.lanTransportLabel
      else if (entry.bleReachable)
        'BLE',
    ];

    return Card(
      key: ValueKey('fleet_tag_card_${entry.hardwareKey}'),
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                // Simulated e-paper live display thumbnail
                Container(
                  width: 68,
                  height: 54,
                  decoration: BoxDecoration(
                    color: StudioColors.epaperSubstrate,
                    borderRadius: BorderRadius.circular(8),
                    border: Border.all(color: StudioColors.hairline),
                  ),
                  clipBehavior: Clip.antiAlias,
                  child: lastSent != null
                      ? RawImage(image: lastSent.image, fit: BoxFit.cover)
                      : Center(
                          child: Icon(
                            Icons.photo_outlined,
                            size: 22,
                            color: StudioColors.mutedInk.withValues(alpha: 0.7),
                          ),
                        ),
                ),
                const SizedBox(width: 12),
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Row(
                        children: [
                          Expanded(
                            child: Text(
                              entry.displayName,
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                              style: const TextStyle(
                                fontSize: 15,
                                fontWeight: FontWeight.w700,
                                color: StudioColors.charcoal,
                              ),
                            ),
                          ),
                          _ClaimPill(
                            claimState: entry.claimState,
                            authProtocol: entry.authProtocol,
                          ),
                        ],
                      ),
                      const SizedBox(height: 2),
                      Text(
                        entry.panelSubtitle,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 12,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                      const SizedBox(height: 4),
                      Text(
                        statusParts.join(' · '),
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 12,
                          fontWeight: FontWeight.w500,
                          color: StudioColors.charcoal,
                        ),
                      ),
                      const SizedBox(height: 2),
                      Text(
                        telemetry.isStale
                            ? 'Stale telemetry · ${telemetry.ageLabel}'
                            : 'Updated ${telemetry.ageLabel}',
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: TextStyle(
                          fontSize: 11,
                          fontWeight: telemetry.isStale
                              ? FontWeight.w600
                              : FontWeight.w400,
                          color: telemetry.isStale
                              ? StudioColors.crimsonAccent
                              : StudioColors.mutedInk,
                        ),
                      ),
                    ],
                  ),
                ),
              ],
            ),
            const SizedBox(height: 10),
            // Per-device transport, compatibility & stale telemetry badges
            Wrap(
              spacing: 6,
              runSpacing: 4,
              children: [
                if (entry.lanReachable)
                  _LanTransportBadge(
                    key: ValueKey('transport_badge_${entry.hardwareKey}'),
                    endpoint: entry.lanEndpoint,
                  ),
                if (telemetry.isStale)
                  _TagBadge(
                    key: ValueKey('stale_badge_${entry.hardwareKey}'),
                    label: 'Stale telemetry',
                    color: StudioColors.crimsonAccent,
                  ),
                for (final badge in entry.compatibility.activeBadges)
                  _TagBadge(label: badge, color: StudioColors.terracotta),
                if (entry.vaultDevice != null &&
                    entry.vaultDevice!.keySlots.isNotEmpty)
                  _TagBadge(
                    label:
                        'Vault: ${entry.vaultDevice!.keySlots.length} slot${entry.vaultDevice!.keySlots.length == 1 ? '' : 's'}',
                    color: StudioColors.sageSuccess,
                  ),
              ],
            ),
            if (compactGrid) const Spacer() else const SizedBox(height: 10),
            // Action buttons matching Mockup 3 Screen 3 (`Update`, `Rotate`, `Settings` + `Telemetry & Vault`)
            Wrap(
              spacing: 8,
              runSpacing: 6,
              children: [
                OutlinedButton.icon(
                  onPressed: cardCallbacks.onSendToSelectedTag,
                  style: OutlinedButton.styleFrom(
                    visualDensity: VisualDensity.compact,
                    padding: const EdgeInsets.symmetric(
                      horizontal: 10,
                      vertical: 6,
                    ),
                  ),
                  icon: const Icon(Icons.refresh, size: 15),
                  label: const Text('Update', style: TextStyle(fontSize: 12)),
                ),
                OutlinedButton.icon(
                  onPressed: () =>
                      unawaited(cardCallbacks.intake.rotateClockwise()),
                  style: OutlinedButton.styleFrom(
                    visualDensity: VisualDensity.compact,
                    padding: const EdgeInsets.symmetric(
                      horizontal: 10,
                      vertical: 6,
                    ),
                  ),
                  icon: const Icon(Icons.rotate_right, size: 15),
                  label: const Text('Rotate', style: TextStyle(fontSize: 12)),
                ),
                OutlinedButton.icon(
                  key: ValueKey('telemetry_vault_button_${entry.hardwareKey}'),
                  onPressed: onOpenTelemetryVault,
                  style: OutlinedButton.styleFrom(
                    visualDensity: VisualDensity.compact,
                    padding: const EdgeInsets.symmetric(
                      horizontal: 10,
                      vertical: 6,
                    ),
                  ),
                  icon: const Icon(Icons.settings_outlined, size: 15),
                  label: const Text('Settings', style: TextStyle(fontSize: 12)),
                ),
              ],
            ),
          ],
        ),
      ),
    );
  }
}

class _DesktopFleetSidebar extends StatelessWidget {
  const _DesktopFleetSidebar({
    required this.entries,
    required this.vault,
    required this.isScanning,
    required this.onSelectEntry,
  });

  final List<FleetTagEntry> entries;
  final FleetVaultSnapshot vault;
  final bool isScanning;
  final ValueChanged<FleetTagEntry> onSelectEntry;

  @override
  Widget build(BuildContext context) {
    final bleCount = entries.where((e) => e.bleReachable).length;
    final threadCount = entries.where((e) => e.isThreadLink).length;
    final wifiCount = entries.where((e) => e.isWifiLink).length;
    final legacyLanCount = entries
        .where((e) => e.lanReachable && !e.isThreadLink && !e.isWifiLink)
        .length;
    final uploading = entries.where((e) => e.isUploading || e.isProbing).toList();

    return ColoredBox(
      color: StudioColors.surfaceCard,
      child: ListView(
        padding: const EdgeInsets.all(16),
        children: [
          const Text(
            'Tag Dispatch Queue',
            style: TextStyle(
              fontSize: 13.5,
              fontWeight: FontWeight.w700,
              color: StudioColors.charcoal,
            ),
          ),
          const SizedBox(height: 8),
          if (uploading.isEmpty)
            const Text(
              'Idle · Ready to dispatch to connected tags',
              style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
            )
          else
            for (final item in uploading) ...[
              ListTile(
                dense: true,
                contentPadding: EdgeInsets.zero,
                leading: const SizedBox(
                  width: 16,
                  height: 16,
                  child: CircularProgressIndicator(
                    strokeWidth: 2,
                    color: StudioColors.terracotta,
                  ),
                ),
                title: Text(
                  item.displayName,
                  style: const TextStyle(
                    fontSize: 12.5,
                    fontWeight: FontWeight.w600,
                  ),
                ),
                subtitle: Text(
                  '${item.isUploading ? 'Uploading frame…' : 'Probing config…'}'
                  ' · ${item.lanReachable ? item.lanTransportLabel : 'BLE'}',
                  style: const TextStyle(fontSize: 11.5),
                ),
              ),
            ],
          const Divider(height: 24),
          const Text(
            'BLE / Thread / Wi-Fi / Vault',
            style: TextStyle(
              fontSize: 13.5,
              fontWeight: FontWeight.w700,
              color: StudioColors.charcoal,
            ),
          ),
          const SizedBox(height: 8),
          _SidebarStatusRow(
            icon: Icons.bluetooth,
            label: 'BLE Reachable',
            value: isScanning ? '$bleCount (Scanning)' : '$bleCount',
          ),
          const SizedBox(height: 6),
          _SidebarStatusRow(
            icon: Icons.hub_outlined,
            label: 'Thread',
            value: '$threadCount',
          ),
          const SizedBox(height: 6),
          _SidebarStatusRow(
            icon: Icons.wifi,
            label: 'Wi-Fi',
            value: '$wifiCount',
          ),
          if (legacyLanCount > 0) ...[
            const SizedBox(height: 6),
            _SidebarStatusRow(
              icon: Icons.lan,
              label: 'LAN',
              value: '$legacyLanCount',
            ),
          ],
          const SizedBox(height: 6),
          _SidebarStatusRow(
            icon: Icons.verified_user_outlined,
            label: 'Vault Claimed',
            value: '${vault.claimedCount} (${vault.lockedCount} locked)',
          ),
          const Divider(height: 24),
          const Text(
            'Battery Health',
            style: TextStyle(
              fontSize: 13.5,
              fontWeight: FontWeight.w700,
              color: StudioColors.charcoal,
            ),
          ),
          const SizedBox(height: 10),
          if (entries.isEmpty)
            const Text(
              'No tags discovered yet',
              style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
            )
          else
            for (final entry in entries) ...[
              InkWell(
                borderRadius: BorderRadius.circular(8),
                onTap: () => onSelectEntry(entry),
                child: Padding(
                  padding: const EdgeInsets.symmetric(vertical: 4),
                  child: BatteryHealthBar(
                    label: entry.displayName,
                    batteryPercent: entry.telemetry.latestBatteryPercent,
                    batteryMv: entry.telemetry.latestBatteryMv,
                    isStale: entry.telemetry.isStale,
                  ),
                ),
              ),
              const SizedBox(height: 8),
            ],
        ],
      ),
    );
  }
}

class _SidebarStatusRow extends StatelessWidget {
  const _SidebarStatusRow({
    required this.icon,
    required this.label,
    required this.value,
  });

  final IconData icon;
  final String label;
  final String value;

  @override
  Widget build(BuildContext context) {
    return Row(
      children: [
        Icon(icon, size: 16, color: StudioColors.terracotta),
        const SizedBox(width: 8),
        Expanded(
          child: Text(
            label,
            style: const TextStyle(fontSize: 12, color: StudioColors.charcoal),
          ),
        ),
        Text(
          value,
          style: const TextStyle(
            fontSize: 12,
            fontWeight: FontWeight.w600,
            color: StudioColors.mutedInk,
          ),
        ),
      ],
    );
  }
}

class _ClaimPill extends StatelessWidget {
  const _ClaimPill({required this.claimState, required this.authProtocol});

  final FleetClaimState claimState;
  final FleetAuthProtocol authProtocol;

  @override
  Widget build(BuildContext context) {
    final color = switch (claimState) {
      FleetClaimState.claimed => StudioColors.sageSuccess,
      FleetClaimState.locked => StudioColors.crimsonAccent,
      FleetClaimState.unclaimed => StudioColors.mutedInk,
    };
    final label =
        claimState == FleetClaimState.claimed &&
            authProtocol == FleetAuthProtocol.sec2Ecdh
        ? 'SEC2 Claimed'
        : claimState.label;
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 3),
      decoration: BoxDecoration(
        color: color.withValues(alpha: 0.12),
        borderRadius: BorderRadius.circular(StudioRadii.pill),
      ),
      child: Text(
        label,
        style: TextStyle(
          fontSize: 10.5,
          fontWeight: FontWeight.w600,
          color: color,
        ),
      ),
    );
  }
}

class _LanTransportBadge extends StatelessWidget {
  const _LanTransportBadge({super.key, required this.endpoint});

  final LanEndpoint? endpoint;

  @override
  Widget build(BuildContext context) {
    final (IconData icon, String label) = switch (endpoint) {
      final e? when e.isThreadLink => (Icons.hub_outlined, 'Thread'),
      final e? when e.linkClass == LanLinkClass.wifi => (Icons.wifi, 'Wi-Fi'),
      _ => (Icons.lan, 'LAN'),
    };
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2.5),
      decoration: BoxDecoration(
        color: StudioColors.pillSurface,
        borderRadius: BorderRadius.circular(StudioRadii.pill),
        border: Border.all(color: StudioColors.hairline),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Icon(icon, size: 11, color: StudioColors.charcoal),
          const SizedBox(width: 3),
          Text(
            label,
            style: const TextStyle(
              fontSize: 10.5,
              fontWeight: FontWeight.w700,
              color: StudioColors.charcoal,
            ),
          ),
        ],
      ),
    );
  }
}

class _TagBadge extends StatelessWidget {
  const _TagBadge({super.key, required this.label, required this.color});

  final String label;
  final Color color;

  @override
  Widget build(BuildContext context) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 2.5),
      decoration: BoxDecoration(
        color: color.withValues(alpha: 0.1),
        borderRadius: BorderRadius.circular(6),
        border: Border.all(color: color.withValues(alpha: 0.3)),
      ),
      child: Text(
        label,
        style: TextStyle(
          fontSize: 10.5,
          fontWeight: FontWeight.w600,
          color: color,
        ),
      ),
    );
  }
}
