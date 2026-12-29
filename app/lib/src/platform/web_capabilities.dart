import 'web_capabilities_stub.dart'
    if (dart.library.js_interop) 'web_capabilities_web.dart'
    as impl;

/// Runtime Web Bluetooth availability probe result (`OD-202`).
enum WebBluetoothAvailability {
  /// Browser exposes `navigator.bluetooth` inside a secure context (`https://`
  /// or `http://localhost`).
  available,

  /// Current origin is not a secure context (plain `http://` on a non-local
  /// host). Web Bluetooth is blocked by the browser security model.
  insecureContext,

  /// Browser does not expose `navigator.bluetooth` (e.g. Firefox, Safari, or
  /// non-Web VM).
  unsupportedBrowser,
}

/// Snapshot of browser runtime capabilities relevant to OpenDisplay Studio Web.
class WebRuntimeCapabilities {
  const WebRuntimeCapabilities({
    required this.bluetooth,
    required this.isSecureContext,
    required this.indexedDbAvailable,
    required this.wakeLockAvailable,
  });

  final WebBluetoothAvailability bluetooth;
  final bool isSecureContext;
  final bool indexedDbAvailable;
  final bool wakeLockAvailable;

  bool get webBluetoothAvailable =>
      bluetooth == WebBluetoothAvailability.available;

  /// Human-readable guidance when Web Bluetooth is unavailable.
  String get bluetoothLimitationReason => switch (bluetooth) {
    WebBluetoothAvailability.available =>
      'Requires an active foreground tab and a user gesture (Scan / Connect) '
          'to open the browser Bluetooth chooser.',
    WebBluetoothAvailability.insecureContext =>
      'Web Bluetooth requires a secure context (HTTPS or localhost). '
          'Access Studio via HTTPS (e.g. Cloudflare Tunnel) to enable browser BLE.',
    WebBluetoothAvailability.unsupportedBrowser =>
      'Web Bluetooth (OD-45) is not supported in this browser. '
          'Use Chromium, Chrome, Edge, or Android Chrome for browser BLE.',
  };
}

/// Active Screen Wake Lock handle used during Web BLE uploads and OTA updates
/// so mobile/laptop browsers do not suspend mid-transfer.
abstract class WebWakeLockHandle {
  bool get isActive;
  Future<void> release();
}

/// Probes browser capabilities at runtime (`false` / `unsupportedBrowser` on
/// non-Web targets).
WebRuntimeCapabilities probeWebRuntimeCapabilities() =>
    impl.probeWebRuntimeCapabilities();

/// Convenience helper returning `true` iff running on Web in a secure context
/// with `navigator.bluetooth` present.
bool detectWebBluetoothAvailable() =>
    probeWebRuntimeCapabilities().webBluetoothAvailable;

/// Requests a best-effort Screen Wake Lock (`navigator.wakeLock.request('screen')`)
/// during long-running Web BLE transfers or OTA updates. Returns `null` when
/// unsupported or denied.
Future<WebWakeLockHandle?> acquireWebScreenWakeLock() =>
    impl.acquireWebScreenWakeLock();
