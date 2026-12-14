import 'package:flutter/services.dart';

/// Modular platform channel contract for Android-only services
/// (`NotificationListenerService`, `AIDL`, and native BLE GATT hooks).
///
/// Protocol framing and dithering never cross this channel; they stay in Rust.
class AndroidServicesChannel {
  AndroidServicesChannel({
    MethodChannel? methodChannel,
    EventChannel? eventChannel,
  }) : _method =
           methodChannel ??
           const MethodChannel('org.opendisplay.studio/android_services'),
       _events =
           eventChannel ??
           const EventChannel('org.opendisplay.studio/android_events');

  final MethodChannel _method;
  final EventChannel _events;

  Future<bool> isNotificationListenerEnabled() async {
    try {
      final result = await _method.invokeMethod<bool>(
        'isNotificationListenerEnabled',
      );
      return result ?? false;
    } on MissingPluginException {
      return false;
    }
  }

  Future<void> openNotificationListenerSettings() async {
    try {
      await _method.invokeMethod<void>('openNotificationListenerSettings');
    } on MissingPluginException {
      // Non-Android targets or widget tests do not register the plugin.
    }
  }

  Future<List<String>> discoverNativeBleDevices() async {
    try {
      final list = await _method.invokeListMethod<String>(
        'discoverNativeBleDevices',
      );
      return list ?? const [];
    } on MissingPluginException {
      return const [];
    }
  }

  Stream<dynamic> nativeEvents() => _events.receiveBroadcastStream();
}
