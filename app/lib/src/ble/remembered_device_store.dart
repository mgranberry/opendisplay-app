import 'package:flutter/services.dart';

/// Persistence contract for remembered BLE displays, Claim/Ignore state,
/// and cached panel configs across app restarts.
abstract class RememberedDeviceStore {
  Future<String?> loadJson();
  Future<void> saveJson(String json);
}

/// Android SharedPreferences-backed store over a Flutter MethodChannel.
class MethodChannelRememberedDeviceStore implements RememberedDeviceStore {
  MethodChannelRememberedDeviceStore({
    MethodChannel? channel,
  }) : _channel = channel ?? const MethodChannel(_channelName);

  static const String _channelName = 'org.opendisplay.studio/device_store';
  final MethodChannel _channel;

  @override
  Future<String?> loadJson() async {
    try {
      return await _channel.invokeMethod<String>('load');
    } on MissingPluginException {
      return null;
    } on PlatformException {
      return null;
    }
  }

  @override
  Future<void> saveJson(String json) async {
    try {
      await _channel.invokeMethod<bool>('save', {'json': json});
    } on MissingPluginException {
      // Non-Android / unit test host without platform channel.
    } on PlatformException {
      // Best-effort persistence.
    }
  }
}

/// In-memory [RememberedDeviceStore] for deterministic unit & widget tests.
class MemoryRememberedDeviceStore implements RememberedDeviceStore {
  MemoryRememberedDeviceStore([this._json]);

  String? _json;

  String? get rawJson => _json;

  @override
  Future<String?> loadJson() async => _json;

  @override
  Future<void> saveJson(String json) async {
    _json = json;
  }
}
