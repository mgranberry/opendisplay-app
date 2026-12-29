import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';

import '../bridge/studio_bridge.dart';
import '../bridge/web_storage_adapters.dart';
import '../platform/web_indexed_db.dart';
import '../rust/api.dart' as frb;
import '../rust/preview_store.dart' as frb_preview;
import '../screens/display_screen_widgets.dart' show LastSentPreview;
import 'preview_image_cache.dart' show RgbaPreviewDecoder;

typedef ListLastSentPreviewsFn =
    Future<List<frb_preview.LastSentPreviewMeta>> Function();
typedef LoadLastSentPreviewFn =
    Future<frb_preview.LastSentPreviewRecord?> Function(String deviceKey);
typedef SaveLastSentPreviewFn =
    Future<frb_preview.LastSentPreviewMeta> Function(
      frb_preview.SaveLastSentPreviewRequest req,
    );

/// Single authoritative owner for hot persistent last-sent device previews
/// backed by Rust SQLite on native targets and IndexedDB on Web (`OD-202`).
class LastSentPreviewStore extends ChangeNotifier {
  LastSentPreviewStore({
    ListLastSentPreviewsFn? listPreviews,
    LoadLastSentPreviewFn? loadPreview,
    SaveLastSentPreviewFn? savePreview,
    RgbaPreviewDecoder? imageDecoder,
  }) : _listPreviews =
           listPreviews ??
           (kIsWeb ? _webDefaultListPreviews : _defaultListPreviews),
       _loadPreview =
           loadPreview ??
           (kIsWeb ? _webDefaultLoadPreview : _defaultLoadPreview),
       _savePreview =
           savePreview ??
           (kIsWeb ? _webDefaultSavePreview : _defaultSavePreview),
       _decoder = imageDecoder ?? _defaultDecoder;

  /// Creates a [LastSentPreviewStore] explicitly backed by [WebBlobKvStore]
  /// (IndexedDB on Web or [InMemoryWebBlobKvStore] in deterministic tests).
  factory LastSentPreviewStore.forWeb({
    WebBlobKvStore? kvStore,
    RgbaPreviewDecoder? imageDecoder,
  }) {
    final persistence = WebLastSentPreviewPersistence(kvStore: kvStore);
    return LastSentPreviewStore(
      listPreviews: persistence.listPreviews,
      loadPreview: persistence.loadPreview,
      savePreview: persistence.savePreview,
      imageDecoder: imageDecoder,
    );
  }

  static final WebLastSentPreviewPersistence _webPersistence =
      WebLastSentPreviewPersistence();

  static Future<List<frb_preview.LastSentPreviewMeta>>
  _webDefaultListPreviews() => _webPersistence.listPreviews();

  static Future<frb_preview.LastSentPreviewRecord?> _webDefaultLoadPreview(
    String deviceKey,
  ) => _webPersistence.loadPreview(deviceKey);

  static Future<frb_preview.LastSentPreviewMeta> _webDefaultSavePreview(
    frb_preview.SaveLastSentPreviewRequest req,
  ) => _webPersistence.savePreview(req);

  static Future<List<frb_preview.LastSentPreviewMeta>>
  _defaultListPreviews() async {
    await ensureRustLibInitialized();
    return frb.listLastSentPreviews();
  }

  static Future<frb_preview.LastSentPreviewRecord?> _defaultLoadPreview(
    String deviceKey,
  ) async {
    await ensureRustLibInitialized();
    return frb.loadLastSentPreview(deviceKey: deviceKey);
  }

  static Future<frb_preview.LastSentPreviewMeta> _defaultSavePreview(
    frb_preview.SaveLastSentPreviewRequest req,
  ) async {
    await ensureRustLibInitialized();
    return frb.saveLastSentPreview(req: req);
  }

  static void _defaultDecoder(
    Uint8List pixels,
    int width,
    int height,
    void Function(ui.Image image) onDecoded,
  ) {
    ui.decodeImageFromPixels(
      pixels,
      width,
      height,
      ui.PixelFormat.rgba8888,
      onDecoded,
    );
  }

  final ListLastSentPreviewsFn _listPreviews;
  final LoadLastSentPreviewFn _loadPreview;
  final SaveLastSentPreviewFn _savePreview;
  final RgbaPreviewDecoder _decoder;

  final Map<String, LastSentPreview> _previews = {};
  bool _disposed = false;

  static final Map<String, String> _canonicalKeyCache = {};

  static String canonicalKey(String raw) {
    final cached = _canonicalKeyCache[raw];
    if (cached != null) return cached;
    String resolved;
    try {
      resolved = frb.canonicalizePhysicalTargetId(raw: raw);
    } catch (_) {
      resolved = raw.trim().toLowerCase();
    }
    if (_canonicalKeyCache.length > 256) {
      _canonicalKeyCache.clear();
    }
    _canonicalKeyCache[raw] = resolved;
    return resolved;
  }

  Map<String, LastSentPreview> get previews => Map.unmodifiable(_previews);

  LastSentPreview? previewFor(String deviceKey) =>
      _previews[deviceKey] ?? _previews[canonicalKey(deviceKey)];

  /// Loads all persisted hot last-sent previews from Rust SQLite on startup.
  Future<void> loadAll() async {
    if (_disposed) return;
    try {
      final metas = await _listPreviews();
      if (_disposed) return;
      for (final meta in metas) {
        if (_disposed) return;
        await loadDevice(meta.deviceKey);
      }
    } catch (_) {
      // Non-fatal: vault may not be initialized yet in isolated widget tests.
    }
  }

  /// Loads one device's persisted preview from Rust SQLite into the warm cache.
  Future<void> loadDevice(String deviceKey) async {
    if (_disposed) return;
    try {
      final rec = await _loadPreview(deviceKey);
      if (_disposed || rec == null || rec.previewRgba.isEmpty) return;
      if (rec.width <= 0 || rec.height <= 0) return;
      final expectedLen = rec.width * rec.height * 4;
      if (rec.previewRgba.length < expectedLen) return;
      final image = await _decodeRgba(
        rec.previewRgba,
        rec.width,
        rec.height,
      );
      if (_disposed || image == null) {
        image?.dispose();
        return;
      }
      _install(
        deviceKey,
        LastSentPreview(
          image: image,
          width: rec.width,
          height: rec.height,
          colorSchemeWire: 0,
          algorithm: 'saved',
          paletteId: rec.paletteId,
        ),
      );
    } catch (_) {
      // Non-fatal: ignore unreadable/stale preview rows.
    }
  }

  /// Updates the in-memory warm cache immediately and persists the raw RGBA +
  /// metadata to Rust SQLite via `saveLastSentPreview`.
  Future<void> recordSent({
    required String deviceKey,
    required int width,
    required int height,
    required int colorSchemeWire,
    required String algorithm,
    required String paletteId,
    required String fingerprintHex,
    Uint8List? previewRgba,
    ui.Image? decodedImage,
    int? sentAtMs,
  }) async {
    if (_disposed) {
      decodedImage?.dispose();
      return;
    }

    ui.Image? image = decodedImage;
    if (image == null &&
        previewRgba != null &&
        previewRgba.isNotEmpty &&
        width > 0 &&
        height > 0 &&
        previewRgba.length >= width * height * 4) {
      image = await _decodeRgba(previewRgba, width, height);
    }
    if (_disposed) {
      image?.dispose();
      return;
    }
    if (image != null) {
      _install(
        deviceKey,
        LastSentPreview(
          image: image,
          width: width,
          height: height,
          colorSchemeWire: colorSchemeWire,
          algorithm: algorithm,
          paletteId: paletteId,
        ),
      );
    }

    if (previewRgba != null &&
        previewRgba.isNotEmpty &&
        width > 0 &&
        height > 0) {
      try {
        await _savePreview(
          frb_preview.SaveLastSentPreviewRequest(
            deviceKey: deviceKey,
            width: width,
            height: height,
            paletteId: paletteId,
            sentAtMs: BigInt.from(
              sentAtMs ?? DateTime.now().millisecondsSinceEpoch,
            ),
            fingerprintHex: fingerprintHex,
            previewRgba: previewRgba,
          ),
        );
      } catch (_) {
        // Non-fatal in isolated tests where Rust SQLite vault is not mounted.
      }
    }
  }

  void _install(String deviceKey, LastSentPreview entry) {
    final key = canonicalKey(deviceKey);
    final prev = _previews.remove(key);
    prev?.image.dispose();
    _previews[key] = entry;
    if (!_disposed) notifyListeners();
  }

  Future<ui.Image?> _decodeRgba(Uint8List rgba, int width, int height) {
    final completer = Completer<ui.Image?>();
    try {
      _decoder(rgba, width, height, (img) {
        if (!completer.isCompleted) {
          completer.complete(img);
        } else {
          img.dispose();
        }
      });
    } catch (_) {
      if (!completer.isCompleted) completer.complete(null);
    }
    return completer.future;
  }

  @override
  void dispose() {
    _disposed = true;
    for (final entry in _previews.values) {
      entry.image.dispose();
    }
    _previews.clear();
    super.dispose();
  }
}
