// ignore_for_file: prefer_initializing_formals
import 'dart:async';

import 'package:flutter/foundation.dart';

import '../android/companion_device_bridge.dart';

/// Immutable snapshot of Android CompanionDeviceManager association state for
/// one BLE display target (`OD-161` Item 10).
@immutable
class CompanionAssociationState {
  const CompanionAssociationState({
    this.supported = false,
    this.associated = false,
    this.present = false,
    this.busy = false,
  });

  final bool supported;
  final bool associated;
  final bool present;
  final bool busy;
}

/// Owns CompanionDeviceManager revision subscription, async state refresh,
/// association toggling, and generation-fenced disposal outside
/// `_DisplayStudioCardState` (`OD-161` Item 10).
class CompanionAssociationController extends ChangeNotifier {
  CompanionAssociationController({
    required String deviceKey,
    required bool isLan,
    Future<bool> Function()? isSupported,
    Future<Set<String>> Function()? getAssociations,
    Future<Set<String>> Function()? getPresentDevices,
    Future<void> Function(String mac)? associate,
    Future<void> Function(String mac)? disassociate,
    Listenable? revisionListenable,
  }) : _deviceKey = deviceKey,
       _isLan = isLan,
       _isSupported = isSupported ?? CompanionDeviceBridge.isSupported,
       _getAssociations =
           getAssociations ?? CompanionDeviceBridge.getAssociations,
       _getPresentDevices =
           getPresentDevices ?? CompanionDeviceBridge.getPresentDevices,
       _associate =
           associate ??
           ((mac) => CompanionDeviceBridge.associate(address: mac)),
       _disassociate = disassociate ?? CompanionDeviceBridge.disassociate,
       _revisionListenable =
           revisionListenable ?? CompanionDeviceBridge.revision {
    _revisionListenable.addListener(_onRevision);
    unawaited(refresh());
  }

  final Future<bool> Function() _isSupported;
  final Future<Set<String>> Function() _getAssociations;
  final Future<Set<String>> Function() _getPresentDevices;
  final Future<void> Function(String mac) _associate;
  final Future<void> Function(String mac) _disassociate;
  final Listenable _revisionListenable;

  String _deviceKey;
  bool _isLan;
  int _generation = 0;
  bool _disposed = false;
  CompanionAssociationState _state = const CompanionAssociationState();

  CompanionAssociationState get state => _state;

  String get _normalizedBleMac => _deviceKey
      .replaceFirst(RegExp(r'^ble:', caseSensitive: false), '')
      .toUpperCase();

  void updateTarget({required String deviceKey, required bool isLan}) {
    if (_disposed) return;
    if (_deviceKey == deviceKey && _isLan == isLan) return;
    _deviceKey = deviceKey;
    _isLan = isLan;
    _generation += 1;
    if (isLan) {
      _state = const CompanionAssociationState();
      notifyListeners();
      return;
    }
    unawaited(refresh());
  }

  void _onRevision() {
    unawaited(refresh());
  }

  Future<void> refresh() async {
    if (_disposed || _isLan) return;
    final gen = ++_generation;
    final mac = _normalizedBleMac;
    final supported = await _isSupported();
    if (_disposed || gen != _generation || !supported) return;
    final assoc = await _getAssociations();
    if (_disposed || gen != _generation) return;
    final present = await _getPresentDevices();
    if (_disposed || gen != _generation) return;
    _state = CompanionAssociationState(
      supported: true,
      associated: assoc.contains(mac),
      present: present.contains(mac),
      busy: _state.busy,
    );
    notifyListeners();
  }

  Future<void> toggle() async {
    if (_disposed || _state.busy || !_state.supported || _isLan) return;
    final mac = _normalizedBleMac;
    final wasAssociated = _state.associated;
    _state = CompanionAssociationState(
      supported: _state.supported,
      associated: _state.associated,
      present: _state.present,
      busy: true,
    );
    notifyListeners();
    try {
      if (wasAssociated) {
        await _disassociate(mac);
      } else {
        await _associate(mac);
      }
      await refresh();
    } finally {
      if (!_disposed) {
        _state = CompanionAssociationState(
          supported: _state.supported,
          associated: _state.associated,
          present: _state.present,
          busy: false,
        );
        notifyListeners();
      }
    }
  }

  @override
  void dispose() {
    if (_disposed) return;
    _disposed = true;
    _generation += 1;
    _revisionListenable.removeListener(_onRevision);
    super.dispose();
  }
}
