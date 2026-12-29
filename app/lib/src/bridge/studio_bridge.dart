import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';

import '../rust/api.dart' as frb;
import '../rust/frb_generated.dart';
import '../widgets/error_formatter.dart';

/// Abstraction over the `flutter_rust_bridge` v2 Rust backend so widget tests
/// can inject deterministic or delayed responses without bypassing the contract.
abstract class StudioBridge {
  Future<void> ensureInitialized();
  List<frb.BridgeDeviceInfo> listScriptedDevices();
  BigInt allocateJobId();
  bool cancelUpload(BigInt jobId);
  Future<frb.PreviewResponse> renderPreviewRgba(frb.PreviewRequest req);
  Stream<frb.UploadProgressEvent> runScriptedUpload(
    frb.ScriptedUploadRequest req,
  );
  Future<frb.UploadSummary> runScriptedUploadOnce(
    frb.ScriptedUploadRequest req,
  );
}

Future<void>? _sharedRustInitFuture;

/// Shared single-flight `RustLib.init` guard so concurrent callers never invoke
/// `RustLib.init()` twice before initialization completes.
Future<void> ensureRustLibInitialized({ExternalLibrary? externalLibrary}) {
  if (RustLib.instance.initialized) {
    return Future<void>.value();
  }
  return _sharedRustInitFuture ??=
      RustLib.init(externalLibrary: externalLibrary).catchError((Object err) {
        _sharedRustInitFuture = null;
        throw err;
      });
}

/// Live `flutter_rust_bridge` v2 implementation backed by `od-bridge`.
class RustStudioBridge implements StudioBridge {
  RustStudioBridge({this.externalLibrary});

  final ExternalLibrary? externalLibrary;

  @override
  Future<void> ensureInitialized() =>
      ensureRustLibInitialized(externalLibrary: externalLibrary);

  @override
  List<frb.BridgeDeviceInfo> listScriptedDevices() => frb.listScriptedDevices();

  @override
  BigInt allocateJobId() => frb.allocateJobId();

  @override
  bool cancelUpload(BigInt jobId) => frb.cancelUpload(jobId: jobId);

  @override
  Future<frb.PreviewResponse> renderPreviewRgba(frb.PreviewRequest req) =>
      frb.renderPreviewRgba(req: req);

  @override
  Stream<frb.UploadProgressEvent> runScriptedUpload(
    frb.ScriptedUploadRequest req,
  ) => frb.runScriptedUpload(req: req);

  @override
  Future<frb.UploadSummary> runScriptedUploadOnce(
    frb.ScriptedUploadRequest req,
  ) => frb.runScriptedUploadOnce(req: req);
}

enum UploadJobState { idle, running, completed, cancelled, error }

/// Coordinates Rust discovery, generation-tagged preview dithering, bounded
/// buffer release, and cancellable upload sessions.
class StudioUploadController extends ChangeNotifier {
  // ignore: prefer_initializing_formals
  StudioUploadController({required StudioBridge bridge}) : _bridge = bridge;

  final StudioBridge _bridge;

  bool _disposed = false;
  bool _initialized = false;
  List<frb.BridgeDeviceInfo> _devices = const [];
  frb.BridgeDeviceInfo? _selectedDevice;

  BigInt _previewGeneration = BigInt.zero;
  bool _previewBusy = false;
  String _algorithm = 'burkes';
  double _exposure = 1.0;
  double _contrast = 1.0;
  double _saturation = 1.0;
  double _toneMapKnee = 0.0;
  bool _autoContrast = false;
  frb.PreviewResponse? _latestPreview;
  Uint8List? _previewRgba;
  Uint8List? _canonicalPixels;
  String? _previewError;

  UploadJobState _jobState = UploadJobState.idle;
  BigInt? _activeJobId;
  frb.UploadProgressEvent? _lastProgress;
  frb.UploadSummary? _lastSummary;
  String? _uploadError;
  StreamSubscription<frb.UploadProgressEvent>? _progressSub;
  Completer<void>? _activeSendCompleter;

  bool get isDisposed => _disposed;
  bool get isInitialized => _initialized;
  List<frb.BridgeDeviceInfo> get devices => _devices;
  frb.BridgeDeviceInfo? get selectedDevice => _selectedDevice;

  BigInt get previewGeneration => _previewGeneration;
  bool get previewBusy => _previewBusy;
  String get algorithm => _algorithm;
  double get exposure => _exposure;
  double get contrast => _contrast;
  double get saturation => _saturation;
  double get toneMapKnee => _toneMapKnee;
  bool get autoContrast => _autoContrast;
  frb.PreviewResponse? get latestPreview => _latestPreview;
  Uint8List? get previewRgba => _previewRgba;
  Uint8List? get canonicalPixels => _canonicalPixels;
  String? get previewError => _previewError;

  UploadJobState get jobState => _jobState;
  BigInt? get activeJobId => _activeJobId;
  frb.UploadProgressEvent? get lastProgress => _lastProgress;
  frb.UploadSummary? get lastSummary => _lastSummary;
  String? get uploadError => _uploadError;

  Future<void> initialize() async {
    await _bridge.ensureInitialized();
    if (_disposed) return;
    _devices = List.unmodifiable(_bridge.listScriptedDevices());
    if (_devices.isNotEmpty && _selectedDevice == null) {
      _selectedDevice = _devices.first;
    }
    _initialized = true;
    _safeNotify();
    if (_selectedDevice != null) {
      await refreshPreview();
    }
  }

  Future<void> selectDevice(frb.BridgeDeviceInfo device) async {
    if (_disposed) return;
    _selectedDevice = device;
    clearPreview();
    await refreshPreview();
  }

  Future<void> setAlgorithm(String algorithm) async {
    if (_disposed || _algorithm == algorithm) return;
    _algorithm = algorithm;
    await refreshPreview();
  }

  Future<void> setContrast(double contrast, {bool? autoContrast}) async {
    if (_disposed) return;
    _contrast = contrast;
    if (autoContrast != null) {
      _autoContrast = autoContrast;
    }
    await refreshPreview();
  }

  Future<void> setAutoContrast(bool enabled) async {
    if (_disposed || _autoContrast == enabled) return;
    _autoContrast = enabled;
    await refreshPreview();
  }

  Future<void> setExposure(double exposure) async {
    if (_disposed) return;
    _exposure = exposure;
    await refreshPreview();
  }

  Future<void> setSaturation(double saturation) async {
    if (_disposed) return;
    _saturation = saturation;
    await refreshPreview();
  }

  Future<void> setToneMapKnee(double toneMapKnee) async {
    if (_disposed) return;
    _toneMapKnee = toneMapKnee;
    await refreshPreview();
  }

  /// Releases large RGBA and canonical pixel buffers immediately.
  void clearPreview() {
    _previewRgba = null;
    _canonicalPixels = null;
    _latestPreview = null;
    _previewError = null;
    _safeNotify();
  }

  /// Renders a preview in Rust with a monotonic generation token so stale
  /// out-of-order responses are dropped.
  Future<void> refreshPreview() async {
    final device = _selectedDevice;
    if (_disposed || device == null) return;

    final requestGen = _previewGeneration + BigInt.one;
    _previewGeneration = requestGen;
    _previewBusy = true;
    _previewError = null;
    _safeNotify();

    try {
      final rgba = syntheticTestRgba(device.width, device.height);
      final response = await _bridge.renderPreviewRgba(
        frb.PreviewRequest(
          generation: requestGen,
          width: device.width,
          height: device.height,
          rgba: rgba,
          colorSchemeWire: device.colorSchemeWire,
          paletteName: null,
          algorithm: _algorithm,
          contrast: _contrast,
          exposure: _exposure,
          saturation: _saturation,
          autoContrast: _autoContrast,
          toneMapKnee: _toneMapKnee,
        ),
      );
      if (_disposed || response.generation != _previewGeneration) {
        // Drop stale out-of-order preview or post-disposal callback.
        return;
      }
      _latestPreview = response;
      _previewRgba = response.previewRgba;
      _canonicalPixels = response.canonicalPixels;
      _previewBusy = false;
      _safeNotify();
    } catch (err) {
      if (_disposed || requestGen != _previewGeneration) return;
      _previewBusy = false;
      _previewError = formatStudioError(err, context: 'bridge.preview');
      _safeNotify();
    }
  }

  Future<void> send({String refreshMode = 'full', String? fixtureName}) async {
    final device = _selectedDevice;
    if (_disposed || device == null || _jobState == UploadJobState.running) {
      return;
    }

    final jobId = _bridge.allocateJobId();
    _activeJobId = jobId;
    _jobState = UploadJobState.running;
    _lastProgress = null;
    _uploadError = null;
    _safeNotify();

    await _cancelActiveStreamOnly();
    if (_disposed ||
        _activeJobId != jobId ||
        _jobState != UploadJobState.running) {
      return;
    }

    final pixels = _canonicalPixels ?? Uint8List(0);
    final useFixture =
        fixtureName ??
        (pixels.isEmpty && device.id == 'scripted-pipe-24x8'
            ? 'aligned_24x8_zero'
            : pixels.isEmpty && device.id == 'scripted-mono-odd'
            ? 'mono_odd'
            : null);

    final req = frb.ScriptedUploadRequest(
      jobId: jobId,
      deviceId: device.id,
      fixtureName: useFixture,
      width: device.width,
      height: device.height,
      colorSchemeWire: device.colorSchemeWire,
      canonicalPixels: useFixture == null ? pixels : Uint8List(0),
      refreshMode: refreshMode,
    );

    final completer = Completer<void>();
    _activeSendCompleter = completer;
    _progressSub = _bridge
        .runScriptedUpload(req)
        .listen(
          (event) {
            if (_disposed || _activeJobId != jobId) return;
            _lastProgress = event;
            _safeNotify();
          },
          onError: (Object err) {
            if (_disposed || _activeJobId != jobId) {
              if (!completer.isCompleted) completer.complete();
              return;
            }
            _jobState = UploadJobState.error;
            _uploadError = formatStudioError(err, context: 'bridge.send');
            _safeNotify();
            if (!completer.isCompleted) completer.complete();
          },
          onDone: () {
            if (!_disposed &&
                _activeJobId == jobId &&
                _jobState == UploadJobState.running) {
              _jobState = UploadJobState.completed;
              _safeNotify();
            }
            if (!completer.isCompleted) completer.complete();
          },
        );
    await completer.future;
  }

  /// Single-call upload variant returning the full Rust [`frb.UploadSummary`].
  Future<frb.UploadSummary?> sendOnce({
    String refreshMode = 'full',
    String? fixtureName,
  }) async {
    final device = _selectedDevice;
    if (_disposed || device == null || _jobState == UploadJobState.running) {
      return null;
    }

    final jobId = _bridge.allocateJobId();
    _activeJobId = jobId;
    _jobState = UploadJobState.running;
    _uploadError = null;
    _safeNotify();

    await _cancelActiveStreamOnly();
    if (_disposed ||
        _activeJobId != jobId ||
        _jobState != UploadJobState.running) {
      return null;
    }

    final pixels = _canonicalPixels ?? Uint8List(0);
    final useFixture =
        fixtureName ??
        (pixels.isEmpty && device.id == 'scripted-pipe-24x8'
            ? 'aligned_24x8_zero'
            : pixels.isEmpty && device.id == 'scripted-mono-odd'
            ? 'mono_odd'
            : null);

    final req = frb.ScriptedUploadRequest(
      jobId: jobId,
      deviceId: device.id,
      fixtureName: useFixture,
      width: device.width,
      height: device.height,
      colorSchemeWire: device.colorSchemeWire,
      canonicalPixels: useFixture == null ? pixels : Uint8List(0),
      refreshMode: refreshMode,
    );

    try {
      final summary = await _bridge.runScriptedUploadOnce(req);
      if (_disposed || _activeJobId != jobId) return null;
      _lastSummary = summary;
      _jobState = switch (summary.outcome) {
        'completed' => UploadJobState.completed,
        'cancelled' => UploadJobState.cancelled,
        _ => UploadJobState.error,
      };
      _uploadError = summary.error;
      _safeNotify();
      return summary;
    } catch (err) {
      if (_disposed || _activeJobId != jobId) return null;
      _jobState = UploadJobState.error;
      _uploadError = formatStudioError(err, context: 'bridge.sendOnce');
      _safeNotify();
      return null;
    }
  }

  Future<void> cancel() async {
    if (_disposed) return;
    final jobId = _activeJobId;
    if (jobId != null) {
      _bridge.cancelUpload(jobId);
    }
    await _cancelActiveStreamOnly();
    if (_disposed ||
        _activeJobId != jobId ||
        _jobState != UploadJobState.running) {
      return;
    }
    _jobState = UploadJobState.cancelled;
    _safeNotify();
  }

  Future<void> resend({String refreshMode = 'full', String? fixtureName}) {
    return send(refreshMode: refreshMode, fixtureName: fixtureName);
  }

  Future<void> _cancelActiveStreamOnly() async {
    final sub = _progressSub;
    _progressSub = null;
    if (sub != null) {
      await sub.cancel();
    }
    final completer = _activeSendCompleter;
    _activeSendCompleter = null;
    if (completer != null && !completer.isCompleted) {
      completer.complete();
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
    final jobId = _activeJobId;
    if (jobId != null && _jobState == UploadJobState.running) {
      _bridge.cancelUpload(jobId);
    }
    _progressSub?.cancel();
    _progressSub = null;
    final completer = _activeSendCompleter;
    _activeSendCompleter = null;
    if (completer != null && !completer.isCompleted) {
      completer.complete();
    }
    _previewRgba = null;
    _canonicalPixels = null;
    _latestPreview = null;
    super.dispose();
  }
}

/// Deterministic RGBA8888 gradient + warm accent test buffer for A1/Studio previews.
Uint8List syntheticTestRgba(int width, int height) {
  final total = width * height;
  final out = Uint8List(total * 4);
  for (var y = 0; y < height; y++) {
    for (var x = 0; x < width; x++) {
      final idx = (y * width + x) * 4;
      final luma = width > 1 ? ((x * 255) ~/ (width - 1)) : 128;
      final accent = ((x + y) % 4 == 0) ? 20 : 0;
      out[idx] = (luma - accent).clamp(0, 255);
      out[idx + 1] = (luma - accent ~/ 2).clamp(0, 255);
      out[idx + 2] = luma.clamp(0, 255);
      out[idx + 3] = 255;
    }
  }
  return out;
}
