import 'dart:typed_data';

import '../platform/web_capabilities.dart';
import 'web_firmware_picker_stub.dart'
    if (dart.library.js_interop) 'web_firmware_picker_web.dart'
    as impl;

/// Firmware bundle format recognized during Web BLE OTA file intake (`OD-202`).
enum WebFirmwareFileKind {
  /// Raw binary firmware image (`.bin`, e.g. Rodie Unified Compressed BLE OTA
  /// or MCUboot slot image).
  bin,

  /// Zip firmware bundle (`.zip`, e.g. nRF52 / MCUmgr DFU package).
  zip,

  /// Unrecognized extension; must be rejected fail-closed before GATT OTA.
  unsupported,
}

/// Firmware image selected via the browser file picker for Web BLE OTA.
class WebPickedFirmwareFile {
  const WebPickedFirmwareFile({
    required this.name,
    required this.bytes,
    required this.kind,
  });

  final String name;
  final Uint8List bytes;
  final WebFirmwareFileKind kind;

  bool get isSupportedFormat =>
      kind != WebFirmwareFileKind.unsupported && bytes.isNotEmpty;

  static WebFirmwareFileKind classifyName(String fileName) {
    final lower = fileName.trim().toLowerCase();
    if (lower.endsWith('.bin')) return WebFirmwareFileKind.bin;
    if (lower.endsWith('.zip')) return WebFirmwareFileKind.zip;
    return WebFirmwareFileKind.unsupported;
  }
}

/// Picks a `.bin` or `.zip` firmware image via the browser `<input type="file">`
/// under a user gesture. Returns `null` if cancelled or on non-Web platforms.
Future<WebPickedFirmwareFile?> pickWebFirmwareFile() =>
    impl.pickWebFirmwareFile();

/// Runs [action] while holding a best-effort browser Screen Wake Lock so phones
/// and laptops do not sleep mid-Web-BLE OTA or image upload.
Future<T> runWithWebWakeLock<T>(Future<T> Function() action) async {
  final lock = await acquireWebScreenWakeLock();
  try {
    return await action();
  } finally {
    await lock?.release();
  }
}
