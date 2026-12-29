import 'dart:async';

import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../ble/universal_ble_adapter.dart';
import '../fleet/fleet_bridge.dart';
import '../fleet/fleet_controller.dart';
import '../intake/image_intake.dart';
import '../shell/last_sent_preview_store.dart';
import 'prefs_and_locale_provider.dart';

/// Single Riverpod SSOT for [BleBridgeController].
final bleBridgeControllerProvider = Provider<BleBridgeController>((ref) {
  final controller = BleBridgeController(driver: UniversalBlePlatformDriver());
  ref.onDispose(controller.dispose);
  return watchExternalChangeNotifier(ref, controller);
});

/// Single Riverpod SSOT for [FleetController] — eliminates per-screen shadow
/// `_ownedFleet` instances and manual `didUpdateWidget` listener rebinding.
/// Uses `.select((b) => b)` so `ble.notifyListeners()` scan/telemetry ticks do
/// not tear down and recreate [FleetController].
final fleetControllerProvider = Provider<FleetController>((ref) {
  final ble = ref.watch(bleBridgeControllerProvider.select((b) => b));
  final controller = FleetController(
    bridge: RustFleetVaultBridge(liveClaim: ble.claimDeviceSec2),
  );
  ref.onDispose(controller.dispose);
  unawaited(controller.refresh());
  return watchExternalChangeNotifier(ref, controller);
}, dependencies: [bleBridgeControllerProvider]);

/// Single Riverpod SSOT for [ImageIntakeController].
final imageIntakeControllerProvider = Provider<ImageIntakeController>((ref) {
  final controller = ImageIntakeController(
    driver: const NoopImageIntakeDriver(),
  );
  ref.onDispose(controller.dispose);
  return watchExternalChangeNotifier(ref, controller);
});

/// Single Riverpod SSOT for [LastSentPreviewStore].
final lastSentPreviewStoreProvider = Provider<LastSentPreviewStore>((ref) {
  final store = LastSentPreviewStore();
  ref.onDispose(store.dispose);
  return watchExternalChangeNotifier(ref, store);
});

/// Tracks dismissed transfer-report job IDs per device key so widgets do not
/// need prop-drilled dismissal maps.
class DismissedReportJobIdsNotifier extends StateNotifier<Map<String, int>> {
  DismissedReportJobIdsNotifier([super.initial = const {}]);

  void dismiss(String deviceKey, int jobId) {
    if (state[deviceKey] == jobId) return;
    state = {...state, deviceKey: jobId};
  }

  void clear(String deviceKey) {
    if (!state.containsKey(deviceKey)) return;
    final next = Map<String, int>.from(state)..remove(deviceKey);
    state = next;
  }

  void reset() {
    if (state.isEmpty) return;
    state = const {};
  }
}

final dismissedReportJobIdsProvider =
    StateNotifierProvider<DismissedReportJobIdsNotifier, Map<String, int>>((
      ref,
    ) {
      return DismissedReportJobIdsNotifier();
    });
