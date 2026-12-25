import 'package:flutter/foundation.dart'
    show TargetPlatform, defaultTargetPlatform, kIsWeb;
import 'package:flutter/services.dart';

/// Thin Dart client for the Android `TextureRegistry.SurfaceProducer`
/// (`HardwareBuffer` / `SurfaceTexture`) preview surface channel.
///
/// On non-Android platforms (or unit tests without a platform channel), every
/// method gracefully degrades to `null`/no-op so the Photo Editor falls back
/// to `RawImage`.
class PreviewSurfaceClient {
  const PreviewSurfaceClient();

  static const MethodChannel _channel = MethodChannel(
    'org.opendisplay.studio/preview_surface',
  );

  bool get isSupported =>
      !kIsWeb && defaultTargetPlatform == TargetPlatform.android;

  Future<int?> create({required int width, required int height}) async {
    if (!isSupported) return null;
    try {
      final id = await _channel.invokeMethod<int>('create', {
        'width': width,
        'height': height,
      });
      return id;
    } on MissingPluginException {
      return null;
    } on PlatformException {
      return null;
    }
  }

  Future<bool> resize({
    required int textureId,
    required int width,
    required int height,
  }) async {
    if (!isSupported) return false;
    try {
      final ok = await _channel.invokeMethod<bool>('resize', {
        'textureId': textureId,
        'width': width,
        'height': height,
      });
      return ok ?? false;
    } on MissingPluginException {
      return false;
    } on PlatformException {
      return false;
    }
  }

  Future<void> dispose(int textureId) async {
    if (!isSupported) return;
    try {
      await _channel.invokeMethod<void>('dispose', {'textureId': textureId});
    } on MissingPluginException {
      // Ignore during teardown or headless tests.
    } on PlatformException {
      // Ignore during teardown.
    }
  }
}
