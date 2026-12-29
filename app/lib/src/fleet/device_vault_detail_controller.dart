import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';

import '../widgets/error_formatter.dart';
import 'fleet_controller.dart';
import 'fleet_models.dart';

/// Mutually exclusive async action state for [DeviceVaultDetailSheet].
sealed class VaultActionState {
  const VaultActionState();
}

final class VaultActionIdle extends VaultActionState {
  const VaultActionIdle();
}

final class VaultActionBusy extends VaultActionState {
  const VaultActionBusy();
}

final class VaultActionFeedback extends VaultActionState {
  const VaultActionFeedback(this.message);
  final String message;
}

final class VaultActionImportError extends VaultActionState {
  const VaultActionImportError(this.message);
  final String message;
}

/// Single-owner controller for [DeviceVaultDetailSheet].
///
/// Fences every async vault operation (claim, rotate, unclaim, forget, export,
/// import) with a monotonic [_opGeneration] token and disposal guard so stale
/// completions never overwrite newer UI state.
class DeviceVaultDetailController extends ChangeNotifier {
  DeviceVaultDetailController({required this.fleet, required this.entry});

  FleetController fleet;
  FleetTagEntry entry;

  final TextEditingController importHexController = TextEditingController();

  VaultActionState _actionState = const VaultActionIdle();
  bool _showImportBox = false;
  int _opGeneration = 0;
  bool _disposed = false;

  VaultActionState get actionState => _actionState;
  bool get isBusy => _actionState is VaultActionBusy;
  bool get showImportBox => _showImportBox;

  void syncWidget({
    required FleetController fleet,
    required FleetTagEntry entry,
  }) {
    final targetChanged = entry.hardwareKey != this.entry.hardwareKey;
    this.fleet = fleet;
    this.entry = entry;
    if (targetChanged) {
      _opGeneration++;
      _actionState = const VaultActionIdle();
      _showImportBox = false;
      if (!_disposed) {
        importHexController.clear();
        notifyListeners();
      }
    }
  }

  void toggleImportBox() {
    if (isBusy) return;
    _showImportBox = !_showImportBox;
    if (_actionState is VaultActionImportError) {
      _actionState = const VaultActionIdle();
    }
    _notifyIfAlive();
  }

  Future<void> runVaultAction(
    Future<FleetClaimOutcome> Function() action, {
    ValueChanged<FleetTagEntry>? onClaimSucceeded,
  }) async {
    if (_disposed || isBusy) return;
    final gen = ++_opGeneration;
    _actionState = const VaultActionBusy();
    _notifyIfAlive();
    try {
      final result = await action();
      if (_disposed || gen != _opGeneration) return;
      _actionState = VaultActionFeedback(result.message);
      _notifyIfAlive();
      if (result.outcome == 'claimed') {
        onClaimSucceeded?.call(entry);
      }
    } catch (e) {
      if (_disposed || gen != _opGeneration) return;
      _actionState = VaultActionFeedback(
        'Vault action failed: ${formatStudioError(e, context: 'vault.action')}',
      );
      _notifyIfAlive();
    }
  }

  Future<bool> copyKeyForHomeAssistant(String hw, int slot) async {
    if (_disposed || isBusy) return false;
    final gen = ++_opGeneration;
    _actionState = const VaultActionBusy();
    _notifyIfAlive();
    try {
      final keyHex = await fleet.exportDeviceKeyHex(hw, slot: slot);
      await Clipboard.setData(ClipboardData(text: keyHex));
      if (_disposed || gen != _opGeneration) return false;
      _actionState = const VaultActionFeedback(
        'Device key copied to clipboard for Home Assistant.',
      );
      _notifyIfAlive();
      return true;
    } catch (e) {
      if (_disposed || gen != _opGeneration) return false;
      _actionState = VaultActionFeedback(
        'Failed to export key: ${formatStudioError(e, context: 'vault.exportKey')}',
      );
      _notifyIfAlive();
      return false;
    }
  }

  Future<void> importKeyForThisTag(
    String hw, {
    ValueChanged<FleetTagEntry>? onClaimSucceeded,
  }) async {
    if (_disposed || isBusy) return;
    final rawKey = importHexController.text;
    final validationError = fleet.validateKeyInput(rawKey);
    if (validationError != null) {
      _actionState = VaultActionImportError(validationError);
      _notifyIfAlive();
      return;
    }

    final gen = ++_opGeneration;
    _actionState = const VaultActionBusy();
    _notifyIfAlive();
    try {
      await fleet.importDeviceKeyHex(
        deviceKey: hw,
        keyHex: rawKey,
        displayName: entry.displayName,
      );
      if (_disposed || gen != _opGeneration) return;
      importHexController.clear();
      onClaimSucceeded?.call(entry);
      _showImportBox = false;
      _actionState = const VaultActionFeedback(
        'Imported key into vault (Slot 0).',
      );
      _notifyIfAlive();
    } catch (e) {
      if (_disposed || gen != _opGeneration) return;
      _actionState = VaultActionImportError(
        formatStudioError(e, context: 'vault.importKey'),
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
    importHexController.clear();
    importHexController.dispose();
    super.dispose();
  }
}
