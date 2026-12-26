import 'package:flutter/widgets.dart';

import 'fleet_controller.dart';
import 'fleet_models.dart';

enum ClaimSheetTab { scanAndClaim, importKeyHex }

/// Mutually exclusive async state for the manual key-import form in
/// [AddAndClaimTagSheet].
sealed class ClaimImportState {
  const ClaimImportState();
}

final class ClaimImportIdle extends ClaimImportState {
  const ClaimImportIdle();
}

final class ClaimImportBusy extends ClaimImportState {
  const ClaimImportBusy();
}

final class ClaimImportSuccess extends ClaimImportState {
  const ClaimImportSuccess(this.message);
  final String message;
}

final class ClaimImportError extends ClaimImportState {
  const ClaimImportError(this.message);
  final String message;
}

/// Single-owner controller for [AddAndClaimTagSheet].
///
/// Owns tab selection, form controllers, and generation-fenced async claim and
/// key-import actions so widget leaves remain stateless.
class ClaimTagSheetController extends ChangeNotifier {
  ClaimTagSheetController({required this.fleet});

  FleetController fleet;

  final TextEditingController hwIdController = TextEditingController();
  final TextEditingController nameController = TextEditingController();
  final TextEditingController keyHexController = TextEditingController();

  ClaimSheetTab _tab = ClaimSheetTab.scanAndClaim;
  ClaimImportState _importState = const ClaimImportIdle();
  int _opGeneration = 0;
  bool _disposed = false;

  ClaimSheetTab get tab => _tab;
  ClaimImportState get importState => _importState;
  bool get isImportBusy => _importState is ClaimImportBusy;

  void syncFleet(FleetController next) {
    fleet = next;
  }

  void selectTab(ClaimSheetTab next) {
    if (_tab == next && _importState is ClaimImportIdle) return;
    _opGeneration++;
    _tab = next;
    _importState = const ClaimImportIdle();
    _notifyIfAlive();
  }

  void prefillCandidate(FleetTagEntry tag) {
    hwIdController.text = tag.hardwareKey;
    nameController.text = tag.displayName;
    _opGeneration++;
    _importState = const ClaimImportIdle();
    _notifyIfAlive();
  }

  Future<void> runClaim(
    FleetTagEntry tag, {
    ValueChanged<FleetTagEntry>? onClaimSucceeded,
  }) async {
    final outcome = await fleet.claimDeviceSec2(
      deviceKey: tag.deviceKey,
      displayName: tag.displayName,
      firmwareVersion: tag.compatibility.firmwareVersion,
      routeKind: tag.lanReachable && !tag.bleReachable
          ? (tag.isThreadLink ? 'thread' : 'lan')
          : 'ble',
    );
    if (_disposed) return;
    if (outcome.outcome == 'claimed') {
      onClaimSucceeded?.call(tag);
    }
  }

  Future<void> runImportKey({
    required List<FleetTagEntry> candidates,
    ValueChanged<FleetTagEntry>? onClaimSucceeded,
  }) async {
    if (_disposed || isImportBusy) return;
    final hwRaw = hwIdController.text.trim();
    if (fleet.canonicalizeTargetId(hwRaw).isEmpty) {
      _importState = const ClaimImportError(
        'Enter a tag Hardware ID or MAC address.',
      );
      _notifyIfAlive();
      return;
    }
    final rawKey = keyHexController.text;
    final keyValidation = fleet.validateKeyInput(rawKey);
    if (keyValidation != null) {
      _importState = ClaimImportError(keyValidation);
      _notifyIfAlive();
      return;
    }

    final gen = ++_opGeneration;
    _importState = const ClaimImportBusy();
    _notifyIfAlive();
    try {
      final nameText = nameController.text.trim();
      final imported = await fleet.importDeviceKeyHex(
        deviceKey: hwRaw,
        keyHex: rawKey,
        displayName: nameText.isEmpty ? null : nameText,
      );
      if (_disposed || gen != _opGeneration) return;
      // Clear plaintext key immediately so it does not linger in controller state.
      keyHexController.clear();
      for (final candidate in candidates) {
        if (candidate.hardwareKey == imported.hardwareKey) {
          onClaimSucceeded?.call(candidate);
          break;
        }
      }
      _importState = ClaimImportSuccess(
        'Key imported into vault for '
        '${imported.displayName ?? imported.hardwareKey} (Slot 0).',
      );
      _notifyIfAlive();
    } catch (e) {
      if (_disposed || gen != _opGeneration) return;
      _importState = ClaimImportError(
        e.toString().replaceFirst('FormatException: ', ''),
      );
      _notifyIfAlive();
    }
  }

  void _notifyIfAlive() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  @override
  void dispose() {
    _disposed = true;
    keyHexController.clear();
    hwIdController.dispose();
    nameController.dispose();
    keyHexController.dispose();
    super.dispose();
  }
}
