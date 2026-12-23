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
import '../widgets/display_badges.dart';
import '../widgets/transfer_progress_card.dart';
import 'display_screen_widgets.dart';

part 'fleet_screen_layouts.dart';
part 'fleet_tag_card.dart';
part 'fleet_sidebar.dart';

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
    this.onSendPhotoToDisplay,
  });

  final BleBridgeController ble;
  final DisplayCardViewCallbacks cardCallbacks;
  final String searchQuery;
  final ValueChanged<String> onSearchChanged;
  final bool showInlineSearch;
  final FleetController? fleetController;
  final ValueChanged<String>? onSendPhotoToDisplay;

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
    widget.ble.addListener(_onBleChanged);
    if (widget.fleetController == null) {
      _ownedFleet = FleetController(
        bridge: RustFleetVaultBridge(liveClaim: widget.ble.claimDeviceSec2),
      );
      unawaited(_ownedFleet!.refresh());
    }
  }

  void _onBleChanged() {
    if (!mounted) return;
    if (!_fleet.isLoading) {
      unawaited(_fleet.refresh());
    }
    setState(() {});
  }

  @override
  void didUpdateWidget(covariant FleetScreen oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.ble != widget.ble) {
      oldWidget.ble.removeListener(_onBleChanged);
      widget.ble.addListener(_onBleChanged);
    }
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
    widget.ble.removeListener(_onBleChanged);
    _searchController.dispose();
    _ownedFleet?.dispose();
    super.dispose();
  }

  List<FleetTagEntry> _buildEntries(List<frb_ble.DiscoveredDisplay> tags) {
    final entries = <FleetTagEntry>[];
    final seenHardware = <String>{};

    for (final tag in tags) {
      final hw = _fleet.canonicalizeTargetId(tag.deviceKey);
      seenHardware.add(hw);
      final cfg = widget.ble.cachedConfigFor(tag.deviceKey);
      final vaultDev = _fleet.vaultDeviceFor(hw);
      final telemetry = _resolveTelemetry(tag, hw, cfg);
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
    frb_ble.ProbedDisplayConfig? cfg,
  ) {
    final fromController = _fleet.telemetryFor(hw);
    if (fromController.hasTelemetry) return fromController;
    if (tag.batteryMv == null && tag.temperatureC == null && tag.rssi == null) {
      return fromController;
    }
    final pct = estimateBatteryPercent(
      batteryMv: tag.batteryMv,
      capacityEstimatorWire: cfg?.capacityEstimatorWire ?? 0,
    );
    return FleetTelemetryState(
      hardwareKey: hw,
      latestTimestampMs: null,
      latestBatteryMv: tag.batteryMv,
      latestBatteryPercent: pct,
      latestTemperatureC: tag.temperatureC,
      latestRssi: tag.rssi,
      samples: const [],
      freshness: TelemetryFreshness.missing,
      age: null,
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
        onSendPhoto: widget.onSendPhotoToDisplay != null
            ? () => widget.onSendPhotoToDisplay!(entry.deviceKey)
            : null,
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

}
