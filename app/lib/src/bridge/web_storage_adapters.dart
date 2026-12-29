import 'dart:convert';

import '../ble/device_registry_models.dart';
import '../ble/remembered_device_store.dart';
import '../platform/web_indexed_db.dart';
import '../rust/prefs.dart' as frb_prefs;
import '../rust/preview_store.dart' as frb_preview;

/// IndexedDB persistence adapter for per-display last-sent uploaded image
/// previews (`OD-202`).
///
/// Stores metadata JSON and raw RGBA bytes separately in IndexedDB
/// (`last_sent_previews` store) so e-paper previews of uploaded images survive
/// browser reloads without hitting `localStorage`'s 5 MB quota.
class WebLastSentPreviewPersistence {
  WebLastSentPreviewPersistence({
    WebBlobKvStore? kvStore,
    this.storeName = StudioWebObjectStores.lastSentPreviews,
  }) : _kv = kvStore ?? getPlatformWebBlobKvStore();

  static const String _metaPrefix = 'meta:';
  static const String _rgbaPrefix = 'rgba:';

  final WebBlobKvStore _kv;
  final String storeName;

  static String _normalizeKey(String deviceKey) =>
      deviceKey.trim().toLowerCase();

  Future<List<frb_preview.LastSentPreviewMeta>> listPreviews() async {
    final keys = await _kv.listKeys(storeName);
    final out = <frb_preview.LastSentPreviewMeta>[];
    for (final key in keys) {
      if (!key.startsWith(_metaPrefix)) continue;
      final raw = await _kv.getString(storeName, key);
      if (raw == null || raw.isEmpty) continue;
      final meta = _decodeMeta(raw);
      if (meta != null) out.add(meta);
    }
    return out;
  }

  Future<frb_preview.LastSentPreviewRecord?> loadPreview(
    String deviceKey,
  ) async {
    final norm = _normalizeKey(deviceKey);
    final rawMeta = await _kv.getString(storeName, '$_metaPrefix$norm');
    if (rawMeta == null || rawMeta.isEmpty) return null;
    final meta = _decodeMeta(rawMeta);
    if (meta == null) return null;
    final rgba = await _kv.getBytes(storeName, '$_rgbaPrefix$norm');
    if (rgba == null || rgba.isEmpty) return null;
    return frb_preview.LastSentPreviewRecord(
      deviceKey: meta.deviceKey,
      width: meta.width,
      height: meta.height,
      paletteId: meta.paletteId,
      sentAtMs: meta.sentAtMs,
      fingerprintHex: meta.fingerprintHex,
      previewRgba: rgba,
    );
  }

  Future<frb_preview.LastSentPreviewMeta> savePreview(
    frb_preview.SaveLastSentPreviewRequest req,
  ) async {
    final norm = _normalizeKey(req.deviceKey);
    final meta = frb_preview.LastSentPreviewMeta(
      deviceKey: norm,
      width: req.width,
      height: req.height,
      paletteId: req.paletteId,
      sentAtMs: req.sentAtMs,
      fingerprintHex: req.fingerprintHex,
    );
    await _kv.putBytes(storeName, '$_rgbaPrefix$norm', req.previewRgba);
    await _kv.putString(storeName, '$_metaPrefix$norm', _encodeMeta(meta));
    return meta;
  }

  Future<void> deletePreview(String deviceKey) async {
    final norm = _normalizeKey(deviceKey);
    await _kv.delete(storeName, '$_metaPrefix$norm');
    await _kv.delete(storeName, '$_rgbaPrefix$norm');
  }

  static String _encodeMeta(frb_preview.LastSentPreviewMeta meta) =>
      jsonEncode({
        'deviceKey': meta.deviceKey,
        'width': meta.width,
        'height': meta.height,
        'paletteId': meta.paletteId,
        'sentAtMs': meta.sentAtMs.toString(),
        'fingerprintHex': meta.fingerprintHex,
      });

  static frb_preview.LastSentPreviewMeta? _decodeMeta(String raw) {
    try {
      final map = jsonDecode(raw);
      if (map is! Map<String, dynamic>) return null;
      final deviceKey = map['deviceKey'] as String?;
      final width = (map['width'] as num?)?.toInt();
      final height = (map['height'] as num?)?.toInt();
      if (deviceKey == null || width == null || height == null) return null;
      final sentAtStr = map['sentAtMs']?.toString() ?? '0';
      return frb_preview.LastSentPreviewMeta(
        deviceKey: deviceKey,
        width: width,
        height: height,
        paletteId: map['paletteId'] as String? ?? 'default',
        sentAtMs: BigInt.tryParse(sentAtStr) ?? BigInt.zero,
        fingerprintHex: map['fingerprintHex'] as String? ?? '',
      );
    } catch (_) {
      return null;
    }
  }
}

/// IndexedDB-backed [DeviceRegistryStore] with CAS revision checking so
/// remembered displays, friendly names, and cached panel configs survive
/// browser reloads (`OD-202`).
class IndexedDbDeviceRegistryStore implements DeviceRegistryStore {
  IndexedDbDeviceRegistryStore({
    WebBlobKvStore? kvStore,
    this.storeName = StudioWebObjectStores.deviceRegistry,
    this.recordKey = 'device_registry_v2',
  }) : _kv = kvStore ?? getPlatformWebBlobKvStore();

  final WebBlobKvStore _kv;
  final String storeName;
  final String recordKey;

  @override
  bool get isSessionOnly => false;

  @override
  Future<DeviceStoreLoadResult> load() async {
    try {
      final raw = await _kv.getString(storeName, recordKey);
      if (raw == null || raw.isEmpty) {
        return const DeviceStoreLoadResult(status: DeviceStoreStatus.absent);
      }
      return DeviceStoreLoadResult(status: DeviceStoreStatus.ok, rawJson: raw);
    } catch (err) {
      return DeviceStoreLoadResult(
        status: DeviceStoreStatus.ioError,
        errorMessage: err.toString(),
      );
    }
  }

  @override
  Future<DeviceStoreCommitResult> commit({
    required int expectedRevision,
    required int nextRevision,
    required String json,
  }) async {
    try {
      final currentRaw = await _kv.getString(storeName, recordKey);
      final currentRev = _extractRevision(currentRaw);
      if (expectedRevision != currentRev) {
        return DeviceStoreCommitResult(
          committed: false,
          status: DeviceStoreStatus.ok,
          conflict: true,
          currentJson: currentRaw,
          errorMessage:
              'Revision mismatch: expected $expectedRevision, current $currentRev',
        );
      }
      await _kv.putString(storeName, recordKey, json);
      return const DeviceStoreCommitResult(
        committed: true,
        status: DeviceStoreStatus.ok,
      );
    } catch (err) {
      return DeviceStoreCommitResult(
        committed: false,
        status: DeviceStoreStatus.ioError,
        errorMessage: err.toString(),
      );
    }
  }

  static int _extractRevision(String? raw) {
    if (raw == null || raw.isEmpty) return 0;
    try {
      final decoded = jsonDecode(raw);
      if (decoded is Map<String, dynamic>) {
        final rev = decoded['revision'];
        if (rev is int && rev >= 0) return rev;
      }
    } catch (_) {}
    return 0;
  }
}

/// IndexedDB-backed persistence for `StudioAppPrefs` on Web Studio (`OD-202`).
class WebStudioPrefsPersistence {
  WebStudioPrefsPersistence({
    WebBlobKvStore? kvStore,
    this.storeName = StudioWebObjectStores.appPrefs,
    this.recordKey = 'studio_app_prefs_v1',
  }) : _kv = kvStore ?? getPlatformWebBlobKvStore();

  final WebBlobKvStore _kv;
  final String storeName;
  final String recordKey;

  static const frb_prefs.StudioAppPrefs defaults = frb_prefs.StudioAppPrefs(
    temperatureUnit: 'system',
    clockFormat: 'system',
    defaultDitherMethod: 'atkinson',
    defaultDbsPasses: 2,
    defaultTonePreset: 'auto',
    defaultFitMode: 'cover',
    showTelemetryCharts: true,
  );

  Future<frb_prefs.StudioAppPrefs> load() async {
    try {
      final raw = await _kv.getString(storeName, recordKey);
      if (raw == null || raw.isEmpty) return defaults;
      final map = jsonDecode(raw);
      if (map is! Map<String, dynamic>) return defaults;
      return frb_prefs.StudioAppPrefs(
        temperatureUnit:
            map['temperatureUnit'] as String? ?? defaults.temperatureUnit,
        clockFormat: map['clockFormat'] as String? ?? defaults.clockFormat,
        defaultDitherMethod:
            map['defaultDitherMethod'] as String? ??
            defaults.defaultDitherMethod,
        defaultDbsPasses:
            (map['defaultDbsPasses'] as num?)?.toInt() ??
            defaults.defaultDbsPasses,
        defaultTonePreset:
            map['defaultTonePreset'] as String? ?? defaults.defaultTonePreset,
        defaultFitMode:
            map['defaultFitMode'] as String? ?? defaults.defaultFitMode,
        showTelemetryCharts:
            map['showTelemetryCharts'] as bool? ?? defaults.showTelemetryCharts,
      );
    } catch (_) {
      return defaults;
    }
  }

  Future<frb_prefs.StudioAppPrefs> save(frb_prefs.StudioAppPrefs prefs) async {
    final encoded = jsonEncode({
      'temperatureUnit': prefs.temperatureUnit,
      'clockFormat': prefs.clockFormat,
      'defaultDitherMethod': prefs.defaultDitherMethod,
      'defaultDbsPasses': prefs.defaultDbsPasses,
      'defaultTonePreset': prefs.defaultTonePreset,
      'defaultFitMode': prefs.defaultFitMode,
      'showTelemetryCharts': prefs.showTelemetryCharts,
    });
    await _kv.putString(storeName, recordKey, encoded);
    return prefs;
  }
}
