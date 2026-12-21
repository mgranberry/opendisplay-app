import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

/// Thin Flutter bridge for Android's `CompanionDeviceManager` (`OD-142`).
///
/// Exposes BLE companion association (`associate` / `disassociate` /
/// `getAssociations`) and OS-managed BLE presence (`getPresentDevices`) without
/// foreground BLE scanning. Gracefully degrades to unsupported on non-Android
/// platforms and JVM/widget tests.
class CompanionDeviceBridge {
  CompanionDeviceBridge._();

  static const MethodChannel _channel = MethodChannel(
    'org.opendisplay.studio/companion_device',
  );

  /// Bumped whenever an association or disassociation settles so cards refresh
  /// their CDM badge immediately.
  static final ValueNotifier<int> revision = ValueNotifier<int>(0);

  static bool get _isAndroid =>
      !kIsWeb && defaultTargetPlatform == TargetPlatform.android;

  static Future<bool> isSupported() async {
    if (!_isAndroid) return false;
    try {
      return await _channel.invokeMethod<bool>('isSupported') ?? false;
    } catch (_) {
      return false;
    }
  }

  static Future<Set<String>> getAssociations() async {
    if (!_isAndroid) return const <String>{};
    try {
      final raw = await _channel.invokeListMethod<String>('getAssociations');
      return raw?.map((e) => e.toUpperCase()).toSet() ?? const <String>{};
    } catch (_) {
      return const <String>{};
    }
  }

  static Future<Set<String>> getPresentDevices() async {
    if (!_isAndroid) return const <String>{};
    try {
      final raw = await _channel.invokeListMethod<String>('getPresentDevices');
      return raw?.map((e) => e.toUpperCase()).toSet() ?? const <String>{};
    } catch (_) {
      return const <String>{};
    }
  }

  static Future<({bool associated, String? address, String? error})> associate({
    String? address,
  }) async {
    if (!_isAndroid) {
      return (associated: false, address: null, error: 'unsupported');
    }
    try {
      final res = await _channel.invokeMapMethod<String, dynamic>('associate', {
        'address': ?address,
      });
      final associated = res?['associated'] == true;
      if (associated) {
        revision.value += 1;
      }
      return (
        associated: associated,
        address: res?['address'] as String?,
        error: res?['error'] as String?,
      );
    } catch (err) {
      return (associated: false, address: null, error: err.toString());
    }
  }

  static Future<bool> disassociate(String address) async {
    if (!_isAndroid) return false;
    try {
      final ok =
          await _channel.invokeMethod<bool>('disassociate', {
            'address': address,
          }) ??
          false;
      if (ok) {
        revision.value += 1;
      }
      return ok;
    } catch (_) {
      return false;
    }
  }
}
