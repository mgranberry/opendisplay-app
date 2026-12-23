import 'package:flutter/foundation.dart';

import '../ble/universal_ble_adapter.dart';
import '../rust/lab.dart' as frb_lab;

/// Default tuning parameters matching `od_dither_lab::LabTuneParams::default()`.
const frb_lab.DitherLabParams kDefaultDitherLabParams = frb_lab.DitherLabParams(
  gamma: 1.0,
  vibrance: 1.0,
  sharpen: 0.0,
  contrast: 1.0,
  autoContrast: false,
  edgeWeight: 0.5,
  dbsPasses: 2,
  mattePx: 0,
);

/// Target display entry for the Dither Lab panel selector.
@immutable
class DitherLabPanelTarget {
  const DitherLabPanelTarget({
    required this.id,
    required this.deviceKey,
    required this.name,
    required this.width,
    required this.height,
    required this.colorSchemeWire,
    this.isOfflineFallback = false,
    this.isReachable = false,
  });

  static const DitherLabPanelTarget offlineSpectra6 = DitherLabPanelTarget(
    id: '__offline_spectra6__',
    deviceKey: null,
    name: 'Spectra 6 (Offline Preview)',
    width: 800,
    height: 480,
    colorSchemeWire: 4,
    isOfflineFallback: true,
    isReachable: false,
  );

  final String id;
  final String? deviceKey;
  final String name;
  final int width;
  final int height;
  final int colorSchemeWire;
  final bool isOfflineFallback;
  final bool isReachable;

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is DitherLabPanelTarget &&
          id == other.id &&
          deviceKey == other.deviceKey &&
          name == other.name &&
          width == other.width &&
          height == other.height &&
          colorSchemeWire == other.colorSchemeWire &&
          isOfflineFallback == other.isOfflineFallback &&
          isReachable == other.isReachable;

  @override
  int get hashCode => Object.hash(
    id,
    deviceKey,
    name,
    width,
    height,
    colorSchemeWire,
    isOfflineFallback,
    isReachable,
  );
}

typedef DitherLabMethodLister =
    Future<List<frb_lab.DitherLabMethodInfo>> Function();
typedef DitherLabRenderer =
    Future<frb_lab.DitherLabRenderResponse> Function(
      frb_lab.DitherLabRenderRequest req,
    );

/// Projects [BleBridgeController.visibleTags] into selectable [DitherLabPanelTarget]s,
/// falling back to [DitherLabPanelTarget.offlineSpectra6] when no panels are visible.
List<DitherLabPanelTarget> buildLabPanelsFromBle(BleBridgeController ble) {
  final built = <DitherLabPanelTarget>[
    for (final tag in ble.visibleTags)
      () {
        final cfg = ble.cachedConfigFor(tag.deviceKey);
        return DitherLabPanelTarget(
          id: tag.deviceKey,
          deviceKey: tag.deviceKey,
          name: cfg?.friendlyName ?? tag.localName ?? tag.deviceKey,
          width: (cfg != null && cfg.panelWidth > 0) ? cfg.panelWidth : 800,
          height: (cfg != null && cfg.panelHeight > 0) ? cfg.panelHeight : 480,
          colorSchemeWire: cfg?.colorSchemeWire ?? 4,
          isReachable:
              ble.isHeard(tag.deviceKey) || ble.isLanReachable(tag.deviceKey),
        );
      }(),
  ];
  if (built.isEmpty) built.add(DitherLabPanelTarget.offlineSpectra6);
  return List.unmodifiable(built);
}

/// Resolves the active [DitherLabPanelTarget] after a registry update.
DitherLabPanelTarget resolveSelectedLabPanel({
  required List<DitherLabPanelTarget> panels,
  required DitherLabPanelTarget previous,
  required String? bleSelectedKey,
}) {
  final matching = panels.where((p) => p.id == previous.id).firstOrNull;
  if (matching != null) return matching;
  if (previous.isOfflineFallback && bleSelectedKey != null) {
    final preferred =
        panels.where((p) => p.deviceKey == bleSelectedKey).firstOrNull;
    if (preferred != null) return preferred;
  }
  return panels.first;
}

/// Builds a [frb_lab.DitherLabRenderRequest] from the selected panel and lab state.
frb_lab.DitherLabRenderRequest buildDitherLabRenderRequest({
  required BigInt generation,
  required DitherLabPanelTarget panel,
  required String methodId,
  required frb_lab.DitherLabParams params,
  BigInt? sourceHandle,
  Uint8List? encodedBytes,
}) => frb_lab.DitherLabRenderRequest(
  generation: generation,
  width: panel.width,
  height: panel.height,
  colorSchemeWire: panel.colorSchemeWire,
  methodId: methodId,
  params: params,
  rotationDeg: 0,
  fitMode: 'cover',
  sourceHandle: sourceHandle,
  encodedBytes: encodedBytes ?? Uint8List(0),
  rgba: Uint8List(0),
);
