import 'ha_web_origin_stub.dart'
    if (dart.library.js_interop) 'ha_web_origin_web.dart'
    as impl;

/// Returns `window.location.origin` on Web (e.g. `https://studio.example.com`)
/// or `null` on non-Web targets.
String? currentBrowserOrigin() => impl.currentBrowserOrigin();
