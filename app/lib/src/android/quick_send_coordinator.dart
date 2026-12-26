import 'dart:async';

import '../ble/universal_ble_adapter.dart';
import '../intake/image_intake.dart';
import '../rust/ble.dart' as frb_ble;
import 'quick_send_bridge.dart';

enum _QuickSendAdmission {
  admit,
  busy,
  noDevice,
  uncertainUpload,
  permissionDenied,
}

/// Serialized Android Quick-Send coordinator (`OD-43`, `OD-147`).
///
/// Routes both cold-start pending-intent consumption and live event-stream
/// triggers through a single busy-guarded picker action. Captures target
/// identity and intake generation before opening the picker so mid-pick target
/// changes never silently send to a replacement tag.
class QuickSendCoordinator {
  QuickSendCoordinator({
    required this.driver,
    required this.ble,
    required this.intake,
    required this.onShowSnack,
    required this.onNavigateToStudio,
    required this.onSendToSelectedTag,
  });

  final QuickSendDriver driver;
  final BleBridgeController ble;
  final ImageIntakeController intake;
  final void Function(String message) onShowSnack;
  final void Function() onNavigateToStudio;
  final Future<bool> Function({String trigger}) onSendToSelectedTag;

  StreamSubscription<void>? _sub;
  bool _disposed = false;
  bool _busy = false;
  bool _pendingCheckInFlight = false;
  String? _lastTileTargetName;
  String? _lastTileState;

  bool get isBusy => _busy;

  void start() {
    if (_disposed || _sub != null) return;
    _sub = driver.quickSendEvents.listen((_) {
      if (!_disposed) {
        unawaited(handleTrigger());
      }
    }, onError: (_) {});
    unawaited(checkPending());
    syncTile();
  }

  /// Coalesced check for a pending native Quick-Send launch intent.
  Future<void> checkPending() async {
    if (_disposed || _pendingCheckInFlight) return;
    _pendingCheckInFlight = true;
    try {
      final pending = await driver.consumePendingQuickSend();
      if (pending && !_disposed) {
        await handleTrigger();
      }
    } finally {
      _pendingCheckInFlight = false;
    }
  }

  void syncTile() {
    if (_disposed) return;
    final selected = ble.selectedTag;
    final cfg = ble.selectedTagConfig;
    final targetName =
        cfg?.friendlyName ?? selected?.localName ?? selected?.deviceKey;
    final state = (selected != null && ble.isUploadingDevice(selected.deviceKey))
        ? 'uploading'
        : (selected == null
              ? 'no_device'
              : ((!ble.isLanReachable(selected.deviceKey) &&
                        ble.status == BleAdapterStatus.permissionDenied)
                    ? 'permission_denied'
                    : 'idle'));
    if (targetName == _lastTileTargetName && state == _lastTileState) {
      return;
    }
    _lastTileTargetName = targetName;
    _lastTileState = state;
    unawaited(driver.updateTileState(targetName: targetName, state: state));
  }

  _QuickSendAdmission _checkAdmission(frb_ble.DiscoveredDisplay? selected) {
    if (selected == null) return _QuickSendAdmission.noDevice;
    if (ble.isUploadingDevice(selected.deviceKey)) {
      return _QuickSendAdmission.busy;
    }
    if (ble.hasUncertainUpload(selected.deviceKey)) {
      return _QuickSendAdmission.uncertainUpload;
    }
    if (!ble.isLanReachable(selected.deviceKey) &&
        ble.status == BleAdapterStatus.permissionDenied) {
      return _QuickSendAdmission.permissionDenied;
    }
    return _QuickSendAdmission.admit;
  }

  void _reportRejection(_QuickSendAdmission admission) {
    switch (admission) {
      case _QuickSendAdmission.admit:
        break;
      case _QuickSendAdmission.busy:
        onShowSnack('Transfer already in progress');
        break;
      case _QuickSendAdmission.noDevice:
        onShowSnack('No display selected — scan or choose a display first');
        onNavigateToStudio();
        unawaited(ble.discoverAndPrefetchConfigs(requestPermissions: true));
        break;
      case _QuickSendAdmission.uncertainUpload:
        onShowSnack(
          'Previous send may have completed — confirm in Studio before resending',
        );
        onNavigateToStudio();
        break;
      case _QuickSendAdmission.permissionDenied:
        onShowSnack('Bluetooth permission required for Quick Send');
        onNavigateToStudio();
        break;
    }
  }

  /// Single serialized entry point for both pending intents and live events.
  Future<void> handleTrigger() async {
    if (_disposed) return;
    if (_busy) {
      onShowSnack('Transfer already in progress');
      return;
    }
    // Set busy synchronously before the first await so simultaneous resume +
    // stream triggers cannot open a second picker.
    _busy = true;
    try {
      await ble.loadRememberedDevices();
      if (_disposed) return;

      final capturedTarget = ble.selectedTag;
      final initialAdmission = _checkAdmission(capturedTarget);
      if (initialAdmission != _QuickSendAdmission.admit) {
        _reportRejection(initialAdmission);
        return;
      }

      final capturedTargetKey = capturedTarget!.deviceKey;
      final prevGen = intake.previewGeneration;

      await intake.pickSingle();
      if (_disposed ||
          intake.selectedBytes == null ||
          intake.previewGeneration == prevGen) {
        return;
      }

      final currentTarget = ble.selectedTag;
      if (currentTarget == null ||
          currentTarget.deviceKey != capturedTargetKey) {
        onShowSnack(
          'Selected display changed — confirm target and send from Studio',
        );
        onNavigateToStudio();
        return;
      }

      final postPickAdmission = _checkAdmission(currentTarget);
      if (postPickAdmission != _QuickSendAdmission.admit) {
        _reportRejection(postPickAdmission);
        return;
      }

      onNavigateToStudio();
      await onSendToSelectedTag(trigger: 'quick_send');
    } finally {
      _busy = false;
    }
  }

  void dispose() {
    _disposed = true;
    unawaited(_sub?.cancel());
    _sub = null;
  }
}
