import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import '../bridge/studio_bridge.dart';
import '../platform/local_fs.dart';
import '../rust/api.dart' as frb;
import '../widgets/error_formatter.dart';

enum ImageIntakeSource {
  localPicker,
  cloudPicker,
  singleShare,
  multipleShare,
}

enum ImageRetentionMode {
  transient,
  playlist,
}

/// One materialized or failed item from Android Photo Picker or Share sheet.
class IntakeItem {
  const IntakeItem({
    required this.id,
    required this.orderIndex,
    required this.source,
    required this.retention,
    this.mimeType,
    this.cachedPath,
    this.byteLength = 0,
    this.inlineBytes,
    this.errorCode,
    this.errorMessage,
  });

  final String id;
  final int orderIndex;
  final ImageIntakeSource source;
  final ImageRetentionMode retention;
  final String? mimeType;
  final String? cachedPath;
  final int byteLength;
  final Uint8List? inlineBytes;
  final String? errorCode;
  final String? errorMessage;

  bool get isOk =>
      errorCode == null && (inlineBytes != null || cachedPath != null);

  factory IntakeItem.fromMap(Map<Object?, Object?> raw) {
    final sourceStr = raw['source'] as String? ?? 'localPicker';
    final retentionStr = raw['retention'] as String? ?? 'transient';
    return IntakeItem(
      id: raw['id'] as String? ?? '',
      orderIndex: (raw['orderIndex'] as num?)?.toInt() ?? 0,
      source: ImageIntakeSource.values.firstWhere(
        (s) => s.name == sourceStr,
        orElse: () => ImageIntakeSource.localPicker,
      ),
      retention: retentionStr == 'playlist'
          ? ImageRetentionMode.playlist
          : ImageRetentionMode.transient,
      mimeType: raw['mimeType'] as String?,
      cachedPath: raw['cachedPath'] as String?,
      byteLength: (raw['byteLength'] as num?)?.toInt() ?? 0,
      errorCode: raw['errorCode'] as String?,
      errorMessage: raw['errorMessage'] as String?,
    );
  }
}

class ImageIntakeBatch {
  const ImageIntakeBatch({
    required this.source,
    required this.retention,
    required this.items,
  });

  final ImageIntakeSource source;
  final ImageRetentionMode retention;
  final List<IntakeItem> items;

  factory ImageIntakeBatch.fromMap(Map<Object?, Object?> raw) {
    final sourceStr = raw['source'] as String? ?? 'localPicker';
    final retentionStr = raw['retention'] as String? ?? 'transient';
    final rawItems = (raw['items'] as List<Object?>? ?? const []);
    final parsed =
        rawItems
            .whereType<Map<Object?, Object?>>()
            .map(IntakeItem.fromMap)
            .toList(growable: false)
          ..sort((a, b) => a.orderIndex.compareTo(b.orderIndex));
    return ImageIntakeBatch(
      source: ImageIntakeSource.values.firstWhere(
        (s) => s.name == sourceStr,
        orElse: () => ImageIntakeSource.localPicker,
      ),
      retention: retentionStr == 'playlist'
          ? ImageRetentionMode.playlist
          : ImageRetentionMode.transient,
      items: List.unmodifiable(parsed),
    );
  }
}

/// Abstract intake platform driver for Android Photo Picker / Share sheet.
abstract class ImageIntakeDriver {
  Stream<ImageIntakeBatch> get incomingShareStream;
  Future<ImageIntakeBatch?> getInitialSharedBatch();
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  });
  Future<void> clearTransientIntakeCache();
  Future<Uint8List> readItemBytes(IntakeItem item);
}

/// Portable no-op intake driver that touches zero Android platform channels
/// (`OD-147`). Used when `StudioCapabilities.galleryInput` is `false` or on
/// non-Android portable targets; still supports in-memory images via
/// [ImageIntakeController.loadInMemoryImage].
class NoopImageIntakeDriver implements ImageIntakeDriver {
  const NoopImageIntakeDriver();

  @override
  Stream<ImageIntakeBatch> get incomingShareStream => const Stream.empty();

  @override
  Future<ImageIntakeBatch?> getInitialSharedBatch() async => null;

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async => null;

  @override
  Future<void> clearTransientIntakeCache() async {}

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async =>
      item.inlineBytes ?? Uint8List(0);
}

class AndroidImageIntakeDriver implements ImageIntakeDriver {
  AndroidImageIntakeDriver({
    MethodChannel? methodChannel,
    EventChannel? eventChannel,
  }) : _method =
           methodChannel ??
           const MethodChannel('org.opendisplay.studio/image_intake'),
       _events =
           eventChannel ??
           const EventChannel('org.opendisplay.studio/image_intake_events');

  final MethodChannel _method;
  final EventChannel _events;

  @override
  Stream<ImageIntakeBatch> get incomingShareStream => _events
      .receiveBroadcastStream()
      .where((ev) => ev is Map<Object?, Object?>)
      .map((ev) => ImageIntakeBatch.fromMap(ev as Map<Object?, Object?>));

  @override
  Future<ImageIntakeBatch?> getInitialSharedBatch() async {
    try {
      final raw = await _method.invokeMapMethod<Object?, Object?>(
        'getInitialSharedBatch',
      );
      return raw == null ? null : ImageIntakeBatch.fromMap(raw);
    } on MissingPluginException {
      return null;
    }
  }

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async {
    try {
      final raw = await _method.invokeMapMethod<Object?, Object?>(
        'pickVisualMedia',
        {
          'allowMultiple': allowMultiple,
          'maxItems': maxItems,
          'retention': retention.name,
        },
      );
      return raw == null ? null : ImageIntakeBatch.fromMap(raw);
    } on MissingPluginException {
      return null;
    } on PlatformException catch (err) {
      if (err.code == 'picker_busy') return null;
      return ImageIntakeBatch(
        source: allowMultiple
            ? ImageIntakeSource.cloudPicker
            : ImageIntakeSource.localPicker,
        retention: retention,
        items: [
          IntakeItem(
            id: 'picker-error',
            orderIndex: 0,
            source: allowMultiple
                ? ImageIntakeSource.cloudPicker
                : ImageIntakeSource.localPicker,
            retention: retention,
            errorCode: err.code,
            errorMessage: err.message ?? 'Photo picker failed',
          ),
        ],
      );
    }
  }

  @override
  Future<void> clearTransientIntakeCache() async {
    try {
      await _method.invokeMethod<void>('clearTransientIntakeCache');
    } on MissingPluginException {
      // Non-Android platforms or tests do not register the plugin.
    }
  }

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async {
    if (item.inlineBytes != null) return item.inlineBytes!;
    final path = item.cachedPath;
    if (path == null) {
      throw StateError(item.errorMessage ?? 'Image bytes unavailable');
    }
    return readLocalFileBytes(path);
  }
}

/// Manages gallery/share image intake, Rust preview dithering (`renderPreviewEncoded`),
/// multi-image selection order, and transient cache cleanup (`OD-51`).
class ImageIntakeController extends ChangeNotifier {
  ImageIntakeController({
    required ImageIntakeDriver driver,
    // ignore: prefer_initializing_formals
  }) : _driver = driver;

  final ImageIntakeDriver _driver;

  bool _disposed = false;
  bool _initialized = false;
  bool _picking = false;
  bool _hasReceivedBatch = false;
  List<IntakeItem> _items = const [];
  int _selectedIndex = 0;
  Uint8List? _selectedBytes;
  String? _intakeError;

  int _rotationDeg = 0;
  String _fitMode = 'cover';
  String _algorithm = 'dizzy';
  static const double _autoContrastBoost = 1.28;
  bool _autoContrast = true;
  double _exposure = 1.0;
  double? _contrastOverride;
  double _saturation = 1.0;
  double _toneMapKnee = 0.0;
  int _targetWidth = 800;
  int _targetHeight = 480;
  int _targetColorSchemeWire = 0;

  BigInt _previewGeneration = BigInt.zero;
  bool _previewBusy = false;
  frb.PreviewResponse? _preview;
  String? _previewError;

  StreamSubscription<ImageIntakeBatch>? _shareSub;

  List<IntakeItem> get items => _items;
  int get selectedIndex => _selectedIndex;
  IntakeItem? get selectedItem =>
      (_selectedIndex >= 0 && _selectedIndex < _items.length)
      ? _items[_selectedIndex]
      : null;
  Uint8List? get selectedBytes => _selectedBytes;
  String? get intakeError => _intakeError;

  int get rotationDeg => _rotationDeg;
  String get fitMode => _fitMode;
  String get algorithm => _algorithm;
  double get exposure => _exposure;
  double get contrast =>
      _contrastOverride ?? (_autoContrast ? _autoContrastBoost : 1.0);
  double get saturation => _saturation;
  double get toneMapKnee => _toneMapKnee;
  bool get autoContrast => _autoContrast;
  int get targetWidth => _targetWidth;
  int get targetHeight => _targetHeight;
  int get targetColorSchemeWire => _targetColorSchemeWire;
  bool get previewBusy => _previewBusy;
  frb.PreviewResponse? get preview => _preview;
  String? get previewError => _previewError;
  BigInt get previewGeneration => _previewGeneration;

  Future<void> initialize() async {
    if (_disposed || _initialized) return;
    _initialized = true;
    _shareSub = _driver.incomingShareStream.listen(
      (batch) => unawaited(_applyBatch(batch)),
      onError: (_) {},
    );
    final initial = await _driver.getInitialSharedBatch();
    if (!_disposed && initial != null) {
      await _applyBatch(initial);
    } else if (!_disposed && !_hasReceivedBatch && _items.isEmpty) {
      await _driver.clearTransientIntakeCache();
    }
  }

  void setDisplayTarget({
    required int width,
    required int height,
    required int colorSchemeWire,
  }) {
    if (_disposed || width <= 0 || height <= 0) return;
    if (_targetWidth == width &&
        _targetHeight == height &&
        _targetColorSchemeWire == colorSchemeWire) {
      return;
    }
    _targetWidth = width;
    _targetHeight = height;
    _targetColorSchemeWire = colorSchemeWire;
    if (_selectedBytes != null) {
      unawaited(_refreshPreview());
    }
  }

  Future<void> pickSingle({
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async {
    if (_disposed || _picking) return;
    _picking = true;
    try {
      final batch = await _driver.pickVisualMedia(
        allowMultiple: false,
        retention: retention,
      );
      if (!_disposed && batch != null) {
        await _applyBatch(batch);
      }
    } finally {
      _picking = false;
    }
  }

  Future<List<IntakeItem>?> pickMultiple({
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async {
    if (_disposed || _picking) return null;
    _picking = true;
    try {
      final batch = await _driver.pickVisualMedia(
        allowMultiple: true,
        maxItems: maxItems,
        retention: retention,
      );
      if (_disposed || batch == null) return null;
      await _applyBatch(batch);
      return batch.items;
    } finally {
      _picking = false;
    }
  }

  Future<void> selectIndex(int index) async {
    if (_disposed || index < 0 || index >= _items.length) return;
    _selectedIndex = index;
    await _loadSelectedItemAndPreview();
  }

  Future<void> rotateClockwise() async {
    _rotationDeg = (_rotationDeg + 90) % 360;
    await _refreshPreview();
  }

  Future<void> setFitMode(String fitMode) async {
    if (_fitMode == fitMode) return;
    _fitMode = fitMode;
    await _refreshPreview();
  }

  Future<void> setAlgorithm(String algorithm) async {
    if (_algorithm == algorithm) return;
    _algorithm = algorithm;
    await _refreshPreview();
  }

  Future<void> setAutoContrast(bool enabled) async {
    if (_autoContrast == enabled) return;
    _autoContrast = enabled;
    _contrastOverride = null;
    await _refreshPreview();
  }

  Future<void> setToneAdjustments({
    double? exposure,
    double? contrast,
    double? saturation,
    double? toneMapKnee,
    String? algorithm,
    bool? autoContrast,
  }) async {
    var changed = false;
    if (exposure != null && exposure != _exposure) {
      _exposure = exposure;
      changed = true;
    }
    if (contrast != null && contrast != this.contrast) {
      _contrastOverride = contrast;
      changed = true;
    }
    if (saturation != null && saturation != _saturation) {
      _saturation = saturation;
      changed = true;
    }
    if (toneMapKnee != null && toneMapKnee != _toneMapKnee) {
      _toneMapKnee = toneMapKnee;
      changed = true;
    }
    if (algorithm != null && algorithm != _algorithm) {
      _algorithm = algorithm;
      changed = true;
    }
    if (autoContrast != null && autoContrast != _autoContrast) {
      _autoContrast = autoContrast;
      changed = true;
    }
    if (!changed) return;
    await _refreshPreview();
  }

  void _invalidatePreviewState() {
    _previewGeneration = _previewGeneration + BigInt.one;
    _previewBusy = false;
    _preview = null;
    _previewError = null;
  }

  Future<void> clear() async {
    _invalidatePreviewState();
    _items = const [];
    _selectedIndex = 0;
    _selectedBytes = null;
    _intakeError = null;
    _safeNotify();
    await _driver.clearTransientIntakeCache();
  }

  /// Loads PNG/JPEG bytes directly from memory (e.g., notification card or
  /// Android `AppWidgetHost` snapshot) and triggers the Rust preview pipeline.
  Future<void> loadInMemoryImage(
    Uint8List bytes, {
    required String id,
    String mimeType = 'image/png',
  }) async {
    if (_disposed) return;
    _invalidatePreviewState();
    _hasReceivedBatch = true;
    _items = [
      IntakeItem(
        id: id,
        orderIndex: 0,
        source: ImageIntakeSource.localPicker,
        retention: ImageRetentionMode.transient,
        mimeType: mimeType,
        cachedPath: null,
        byteLength: bytes.length,
        inlineBytes: bytes,
        errorCode: null,
        errorMessage: null,
      ),
    ];
    _selectedIndex = 0;
    _selectedBytes = bytes;
    _intakeError = null;
    _safeNotify();
    await _refreshPreview();
  }

  Future<void> _applyBatch(ImageIntakeBatch batch) async {
    if (_disposed) return;
    _hasReceivedBatch = true;
    _items = batch.items;
    _selectedIndex = 0;
    _intakeError = null;
    if (_items.isEmpty) {
      _invalidatePreviewState();
      _selectedBytes = null;
      _safeNotify();
      return;
    }
    await _loadSelectedItemAndPreview();
  }

  Future<void> _loadSelectedItemAndPreview() async {
    final item = selectedItem;
    if (_disposed || item == null) return;
    if (!item.isOk) {
      _invalidatePreviewState();
      _selectedBytes = null;
      _intakeError =
          '${item.errorCode ?? "intake_error"}: ${item.errorMessage ?? "Unable to load image"}';
      _safeNotify();
      return;
    }
    try {
      final bytes = await _driver.readItemBytes(item);
      if (_disposed || selectedItem?.id != item.id) return;
      _selectedBytes = bytes;
      _intakeError = null;
      await _refreshPreview();
    } catch (err) {
      if (_disposed) return;
      _invalidatePreviewState();
      _selectedBytes = null;
      _intakeError =
          'Failed to load image: ${formatStudioError(err, context: 'intake.materialize')}';
      _safeNotify();
    }
  }

  Future<void> _refreshPreview() async {
    final bytes = _selectedBytes;
    if (_disposed || bytes == null) {
      _safeNotify();
      return;
    }
    final gen = _previewGeneration + BigInt.one;
    _previewGeneration = gen;
    _previewBusy = true;
    _previewError = null;
    _safeNotify();

    try {
      await ensureRustLibInitialized();
      final res = await frb.renderPreviewEncoded(
        req: frb.EncodedPreviewRequest(
          generation: gen,
          width: _targetWidth,
          height: _targetHeight,
          bytes: bytes,
          colorSchemeWire: _targetColorSchemeWire,
          paletteName: null,
          algorithm: _algorithm,
          rotationDeg: _rotationDeg,
          fitMode: _fitMode,
          contrast: contrast,
          exposure: _exposure,
          saturation: _saturation,
          autoContrast: _autoContrast,
          toneMapKnee: _toneMapKnee,
        ),
      );
      if (_disposed || res.generation != _previewGeneration) return;
      _preview = res;
      _previewBusy = false;
      _safeNotify();
    } catch (err) {
      if (_disposed || gen != _previewGeneration) return;
      _previewBusy = false;
      _previewError = formatStudioError(err, context: 'intake.preview');
      _safeNotify();
    }
  }

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  @override
  void dispose() {
    _disposed = true;
    unawaited(_shareSub?.cancel());
    _shareSub = null;
    _selectedBytes = null;
    _preview = null;
    unawaited(_driver.clearTransientIntakeCache());
    super.dispose();
  }
}
