import 'web_capabilities.dart';

WebRuntimeCapabilities probeWebRuntimeCapabilities() =>
    const WebRuntimeCapabilities(
      bluetooth: WebBluetoothAvailability.unsupportedBrowser,
      isSecureContext: false,
      indexedDbAvailable: false,
      wakeLockAvailable: false,
    );

Future<WebWakeLockHandle?> acquireWebScreenWakeLock() async => null;
