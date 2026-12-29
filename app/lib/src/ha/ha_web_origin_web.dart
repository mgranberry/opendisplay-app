import 'dart:js_interop';
import 'dart:js_interop_unsafe';

@JS('globalThis')
external JSObject get _globalThis;

String? currentBrowserOrigin() {
  try {
    final location = _globalThis.getProperty('location'.toJS);
    if (location.isUndefinedOrNull) return null;
    final origin = (location as JSObject).getProperty('origin'.toJS);
    if (origin.isUndefinedOrNull) return null;
    final value = (origin as JSString).toDart.trim();
    return value.isEmpty || value == 'null' ? null : value;
  } catch (_) {
    return null;
  }
}
