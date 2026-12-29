import 'dart:js_interop';
import 'dart:js_interop_unsafe';

import 'web_capabilities.dart';

@JS('globalThis')
external JSObject get _globalThis;

bool _hasProperty(JSObject obj, String name) {
  try {
    final value = obj.getProperty(name.toJS);
    return !value.isUndefinedOrNull;
  } catch (_) {
    return false;
  }
}

JSObject? _getObject(JSObject obj, String name) {
  try {
    final value = obj.getProperty(name.toJS);
    if (value.isUndefinedOrNull) return null;
    return value as JSObject;
  } catch (_) {
    return null;
  }
}

bool _getBool(JSObject obj, String name) {
  try {
    final value = obj.getProperty(name.toJS);
    if (value.isUndefinedOrNull) return false;
    return (value as JSBoolean).toDart;
  } catch (_) {
    return false;
  }
}

WebRuntimeCapabilities probeWebRuntimeCapabilities() {
  final isSecure = _getBool(_globalThis, 'isSecureContext');
  final nav = _getObject(_globalThis, 'navigator');
  final hasBluetooth = nav != null && _hasProperty(nav, 'bluetooth');
  final hasIndexedDb = _hasProperty(_globalThis, 'indexedDB');
  final hasWakeLock = nav != null && _hasProperty(nav, 'wakeLock');

  final WebBluetoothAvailability bt;
  if (!isSecure) {
    bt = WebBluetoothAvailability.insecureContext;
  } else if (hasBluetooth) {
    bt = WebBluetoothAvailability.available;
  } else {
    bt = WebBluetoothAvailability.unsupportedBrowser;
  }

  return WebRuntimeCapabilities(
    bluetooth: bt,
    isSecureContext: isSecure,
    indexedDbAvailable: hasIndexedDb,
    wakeLockAvailable: hasWakeLock,
  );
}

class _JsWakeLockHandle implements WebWakeLockHandle {
  _JsWakeLockHandle(this._sentinel);

  final JSObject _sentinel;
  bool _released = false;

  @override
  bool get isActive => !_released;

  @override
  Future<void> release() async {
    if (_released) return;
    _released = true;
    try {
      final promise = _sentinel.callMethod<JSPromise<JSAny?>?>('release'.toJS);
      if (promise != null) {
        await promise.toDart;
      }
    } catch (_) {
      // Best-effort release; browser may have already released on tab hide.
    }
  }
}

Future<WebWakeLockHandle?> acquireWebScreenWakeLock() async {
  try {
    final nav = _getObject(_globalThis, 'navigator');
    if (nav == null) return null;
    final wakeLock = _getObject(nav, 'wakeLock');
    if (wakeLock == null) return null;
    final promise = wakeLock.callMethod<JSPromise<JSObject>?>(
      'request'.toJS,
      'screen'.toJS,
    );
    if (promise == null) return null;
    final sentinel = await promise.toDart;
    return _JsWakeLockHandle(sentinel);
  } catch (_) {
    return null;
  }
}
