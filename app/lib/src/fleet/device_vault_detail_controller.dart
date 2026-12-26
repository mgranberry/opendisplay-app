import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';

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

  final FleetController fleet;
  final FleetTagEntry entry;

  final TextEditingController importHexController = TextEditingController();

  VaultActionState _actionState = const VaultActionIdle();
  bool _showImportBox = false;
  int _opGeneration = 0;
  bool _disposed = false;

  VaultActionState get actionState => _actionState;
  bool get isBusy => _actionState is VaultActionBusy;
  bool get showImportBox => _showImportBox;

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
      _actionState = VaultActionFeedback('Vault action failed: $e');
      _notifyIfAlive();
    }
  }

  Future<bool> copyKeyForHomeAssistant(String hw, int slot) async {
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
      _actionState = VaultActionFeedback('Failed to export key: $e');
      _notifyIfAlive();
      return false;
    }
  }

  Future<void> importKeyForThisTag(
    String hw, {
    ValueChanged<FleetTagEntry>? onClaimSucceeded,
  }) async {
    final validationError = fleet.validateKeyInput(importHexController.text);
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
        keyHex: importHexController.text,
        displayName: entry.displayName,
      );
      importHexController.clear();
      if (_disposed || gen != _opGeneration) return;
      onClaimSucceeded?.call(entry);
      _showImportBox = false;
      _actionState = const VaultActionFeedback(
        'Imported key into vault (Slot 0).',
      );
      _notifyIfAlive();
    } catch (e) {
      if (_disposed || gen != _opGeneration) return;
      _actionState = VaultActionImportError(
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
    importHexController.dispose();
    super.dispose();
  }
}
