// ignore_for_file: prefer_initializing_formals
import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';

import '../ble/universal_ble_adapter.dart';
import '../bridge/studio_bridge.dart';
import '../intake/desktop_quick_input.dart';
import '../intake/image_intake.dart';
import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../rust/odl_preview.dart' as frb_odl;
import '../shell/last_sent_preview_store.dart';
import '../shell/studio_send_dispatcher.dart';
import '../widgets/studio_primitives.dart';

/// MethodChannel name shared with `MainActivity.kt` / `IntentPushQueue.kt`.
const String kAndroidIntentPushChannelName =
    'org.opendisplay.studio/intent_push';

/// Maximum accepted image payload size (`16 MiB`) enforced before device I/O.
const int kAndroidPushMaxImageBytes = 16 * 1024 * 1024;

/// Maximum accepted ODL JSON payload size (`256 KiB` UTF-8) enforced before
/// rendering or device I/O.
const int kAndroidPushMaxOdlJsonBytes = 256 * 1024;

/// Maximum length for an explicit `device_id` target lookup string.
const int kAndroidPushMaxDeviceIdLength = 128;

const Set<String> kAndroidPushSupportedDitherPresets = {
  'burkes',
  'atkinson',
  'floyd_steinberg',
  'stucki',
  'ordered',
};

const Set<String> kAndroidPushSupportedRefreshModes = {
  'full',
  'partial',
  'fast',
};

const Set<String> _kSupportedOdlElementKinds = {
  'text',
  'multiline',
  'rectangle',
  'line',
  'circle',
  'progress_bar',
  'icon',
  'plot',
  'qrcode',
};

typedef AndroidPushOdlRendererFn = Future<frb_odl.OdlPreviewResponse> Function(
  frb_odl.OdlPreviewRequest req,
);

/// Validated Android Intent / Tasker push request (`OD-59`).
sealed class AndroidPushRequest {
  const AndroidPushRequest({
    required this.deviceId,
    required this.refreshMode,
    required this.source,
  });

  final String? deviceId;
  final String refreshMode;
  final String source;
}

/// Validated image push request (`ACTION_PUSH_IMAGE` or Tasker `image`).
final class AndroidPushImageRequest extends AndroidPushRequest {
  const AndroidPushImageRequest({
    required this.imageBytes,
    required super.deviceId,
    required this.ditherPreset,
    required super.refreshMode,
    required super.source,
    this.mimeType,
  });

  final Uint8List imageBytes;
  final String? ditherPreset;
  final String? mimeType;
}

/// Validated ODL JSON push request (`ACTION_PUSH_ODL` or Tasker `odl`).
final class AndroidPushOdlRequest extends AndroidPushRequest {
  const AndroidPushOdlRequest({
    required this.odlJson,
    required this.parsedOdl,
    required super.deviceId,
    required super.refreshMode,
    required super.source,
  });

  final String odlJson;
  final Map<String, Object?> parsedOdl;
}

/// Outcome of pure payload validation (`parseAndroidPushPayload`).
sealed class AndroidPushParseResult {
  const AndroidPushParseResult();
}

final class AndroidPushParseOk extends AndroidPushParseResult {
  const AndroidPushParseOk(this.request);
  final AndroidPushRequest request;
}

final class AndroidPushParseError extends AndroidPushParseResult {
  const AndroidPushParseError({required this.status, required this.error});

  final String status;
  final String error;

  Map<String, Object?> toResponseMap() => {
    'ok': false,
    'status': status,
    'error': error,
  };
}

/// Pure, exhaustive validator for incoming Android Intent and Tasker/Locale
/// plugin payloads (`OD-59`).
///
/// Rejects empty, oversized, or malformed payloads deterministically before any
/// rendering or device I/O occurs.
AndroidPushParseResult parseAndroidPushPayload(
  Map<Object?, Object?> raw, {
  String? methodHint,
}) {
  final rawAction = _stringField(raw, const ['action_type', 'actionType']);
  final resolvedAction = (rawAction ?? methodHint)?.trim().toLowerCase();

  final rawSource = _stringField(raw, const ['source'])?.trim().toLowerCase();
  final source = (rawSource == 'tasker' || rawAction != null)
      ? 'tasker'
      : 'intent';

  final deviceIdResult = _parseDeviceId(raw['device_id'] ?? raw['deviceId']);
  if (deviceIdResult case AndroidPushParseError err) return err;
  final deviceId = (deviceIdResult as _ParsedField<String?>).value;

  final refreshResult = _parseRefreshMode(
    raw['refresh_mode'] ?? raw['refreshMode'],
  );
  if (refreshResult case AndroidPushParseError err) return err;
  final refreshMode = (refreshResult as _ParsedField<String>).value;

  return switch (resolvedAction) {
    'image' || 'pushimage' => _parseImagePayload(
      raw: raw,
      deviceId: deviceId,
      refreshMode: refreshMode,
      source: source,
    ),
    'odl' || 'pushodl' => _parseOdlPayload(
      raw: raw,
      deviceId: deviceId,
      refreshMode: refreshMode,
      source: source,
    ),
    _ => AndroidPushParseError(
      status: 'invalid_action',
      error:
          'Unsupported push action: ${resolvedAction ?? '<missing>'} '
          '(expected "image" or "odl")',
    ),
  };
}

sealed class _FieldOutcome<T> {
  const _FieldOutcome();
}

final class _ParsedField<T> extends _FieldOutcome<T> {
  const _ParsedField(this.value);
  final T value;
}

AndroidPushParseResult _parseImagePayload({
  required Map<Object?, Object?> raw,
  required String? deviceId,
  required String refreshMode,
  required String source,
}) {
  final ditherResult = _parseDitherPreset(
    raw['dither_preset'] ??
        raw['ditherPreset'] ??
        raw['dither_mode'] ??
        raw['ditherMode'],
  );
  if (ditherResult case AndroidPushParseError err) return err;
  final ditherPreset = (ditherResult as _ParsedField<String?>).value;

  final rawBytes = raw['image_bytes'] ?? raw['imageBytes'];
  final Uint8List? bytes = switch (rawBytes) {
    Uint8List b => b,
    List<int> list => Uint8List.fromList(list),
    _ => null,
  };
  if (bytes == null || bytes.isEmpty) {
    return const AndroidPushParseError(
      status: 'empty_image',
      error: 'Image push payload is missing image_bytes',
    );
  }
  if (bytes.length > kAndroidPushMaxImageBytes) {
    return AndroidPushParseError(
      status: 'payload_too_large',
      error: 'Image payload exceeds 16 MiB limit (${bytes.length} bytes)',
    );
  }
  if (!hasSupportedImageMagic(bytes)) {
    return const AndroidPushParseError(
      status: 'invalid_image_format',
      error:
          'Image payload does not match a supported format '
          '(PNG, JPEG, GIF, WebP, BMP)',
    );
  }

  final mimeType = _stringField(raw, const ['mime_type', 'mimeType'])?.trim();
  return AndroidPushParseOk(
    AndroidPushImageRequest(
      imageBytes: bytes,
      deviceId: deviceId,
      ditherPreset: ditherPreset,
      refreshMode: refreshMode,
      source: source,
      mimeType: (mimeType == null || mimeType.isEmpty) ? null : mimeType,
    ),
  );
}

AndroidPushParseResult _parseOdlPayload({
  required Map<Object?, Object?> raw,
  required String? deviceId,
  required String refreshMode,
  required String source,
}) {
  final rawJson = _stringField(raw, const ['odl_json', 'odlJson']);
  if (rawJson == null || rawJson.trim().isEmpty) {
    return const AndroidPushParseError(
      status: 'empty_odl',
      error: 'ODL push payload is missing odl_json',
    );
  }
  final trimmed = rawJson.trim();
  final utf8Len = utf8.encode(trimmed).length;
  if (utf8Len > kAndroidPushMaxOdlJsonBytes) {
    return AndroidPushParseError(
      status: 'payload_too_large',
      error: 'ODL JSON exceeds 256 KiB limit ($utf8Len bytes)',
    );
  }

  final Object? decoded;
  try {
    decoded = jsonDecode(trimmed);
  } on FormatException catch (err) {
    return AndroidPushParseError(
      status: 'invalid_odl_json',
      error: 'Malformed ODL JSON: ${err.message}',
    );
  }
  if (decoded is! Map) {
    return const AndroidPushParseError(
      status: 'invalid_odl_json',
      error: 'ODL JSON root must be a JSON object',
    );
  }

  final map = <String, Object?>{
    for (final entry in decoded.entries) entry.key.toString(): entry.value,
  };
  final elements = map['elements'];
  if (elements is! List || elements.isEmpty) {
    return const AndroidPushParseError(
      status: 'invalid_odl_schema',
      error: 'ODL JSON must include a non-empty "elements" array',
    );
  }
  for (var i = 0; i < elements.length; i++) {
    final el = elements[i];
    if (el is! Map) {
      return AndroidPushParseError(
        status: 'invalid_odl_schema',
        error: 'ODL element at index $i must be a JSON object',
      );
    }
    final kind = (el['type'] ?? el['kind'])?.toString().trim().toLowerCase();
    if (kind == null || !_kSupportedOdlElementKinds.contains(kind)) {
      return AndroidPushParseError(
        status: 'invalid_odl_schema',
        error:
            'Unsupported ODL element type at index $i: ${kind ?? '<missing>'}',
      );
    }
  }

  return AndroidPushParseOk(
    AndroidPushOdlRequest(
      odlJson: trimmed,
      parsedOdl: map,
      deviceId: deviceId,
      refreshMode: refreshMode,
      source: source,
    ),
  );
}

Object _parseDeviceId(Object? raw) {
  if (raw == null) {
    return const AndroidPushParseError(
      status: 'missing_device_id',
      error: 'External push requires an explicit device_id',
    );
  }
  if (raw is! String) {
    return const AndroidPushParseError(
      status: 'invalid_device_id',
      error: 'device_id must be a string',
    );
  }
  final trimmed = raw.trim();
  if (trimmed.isEmpty) {
    return const AndroidPushParseError(
      status: 'missing_device_id',
      error: 'External push requires an explicit device_id',
    );
  }
  if (trimmed.length > kAndroidPushMaxDeviceIdLength) {
    return const AndroidPushParseError(
      status: 'invalid_device_id',
      error: 'device_id exceeds $kAndroidPushMaxDeviceIdLength characters',
    );
  }
  return _ParsedField<String?>(trimmed);
}

Object _parseDitherPreset(Object? raw) {
  if (raw == null) return const _ParsedField<String?>(null);
  if (raw is! String) {
    return const AndroidPushParseError(
      status: 'invalid_dither_preset',
      error: 'dither_preset must be a string',
    );
  }
  final normalized = raw
      .trim()
      .toLowerCase()
      .replaceAll('-', '_')
      .replaceAll(' ', '_');
  if (normalized.isEmpty) return const _ParsedField<String?>(null);
  if (!kAndroidPushSupportedDitherPresets.contains(normalized)) {
    return AndroidPushParseError(
      status: 'invalid_dither_preset',
      error: 'Unsupported dither_preset: $raw',
    );
  }
  return _ParsedField<String?>(normalized);
}

Object _parseRefreshMode(Object? raw) {
  if (raw == null) return const _ParsedField<String>('full');
  if (raw is! String) {
    return const AndroidPushParseError(
      status: 'invalid_refresh_mode',
      error: 'refresh_mode must be a string',
    );
  }
  final normalized = raw.trim().toLowerCase();
  if (normalized.isEmpty) return const _ParsedField<String>('full');
  if (!kAndroidPushSupportedRefreshModes.contains(normalized)) {
    return AndroidPushParseError(
      status: 'invalid_refresh_mode',
      error: 'Unsupported refresh_mode: $raw',
    );
  }
  return _ParsedField<String>(normalized);
}

String? _stringField(Map<Object?, Object?> raw, List<String> keys) {
  for (final k in keys) {
    final v = raw[k];
    if (v is String) return v;
  }
  return null;
}

int? _intOrNull(Object? value) {
  if (value is int) return value;
  if (value is num) return value.round();
  if (value is String) return int.tryParse(value.trim());
  return null;
}

bool? _boolOrNull(Object? value) {
  if (value is bool) return value;
  return null;
}

/// Converts a validated ODL JSON map into a Rust [frb_odl.OdlPreviewRequest]
/// using the target display's dimensions and color scheme as defaults.
frb_odl.OdlPreviewRequest buildOdlPreviewRequestFromJson(
  Map<String, Object?> odl, {
  required int defaultWidth,
  required int defaultHeight,
  required int defaultColorSchemeWire,
}) {
  final width = (_intOrNull(odl['width']) ?? defaultWidth).clamp(16, 4096);
  final height = (_intOrNull(odl['height']) ?? defaultHeight).clamp(16, 4096);
  final colorSchemeWire =
      _intOrNull(odl['color_scheme'] ?? odl['colorSchemeWire']) ??
      defaultColorSchemeWire;
  final background = (odl['background'] as String?)?.trim();
  final rawElements = odl['elements'] as List;

  final elements = <frb_odl.OdlPreviewElement>[];
  for (final item in rawElements) {
    final el = item as Map;
    final kind = (el['type'] ?? el['kind']).toString().trim().toLowerCase();
    final rawPlotValues = el['values'] ?? el['plot_values'] ?? el['plotValues'];
    Int32List? plotValues;
    if (rawPlotValues is List) {
      final parsed = <int>[];
      for (final p in rawPlotValues) {
        final v = _intOrNull(p);
        if (v != null) parsed.add(v);
      }
      plotValues = Int32List.fromList(parsed);
    }
    elements.add(
      frb_odl.OdlPreviewElement(
        kind: kind,
        x: _intOrNull(el['x']) ?? 0,
        y: _intOrNull(el['y']) ?? 0,
        xEnd: _intOrNull(el['x_end'] ?? el['xEnd']),
        yEnd: _intOrNull(el['y_end'] ?? el['yEnd']),
        text: (el['value'] ?? el['text'] ?? el['data'])?.toString(),
        size: _intOrNull(el['size']),
        color: el['color']?.toString(),
        fill: el['fill']?.toString(),
        outline: el['outline']?.toString(),
        background: el['background']?.toString(),
        anchor: el['anchor']?.toString(),
        strokeWidth: _intOrNull(el['stroke_width'] ?? el['strokeWidth']),
        radius: _intOrNull(el['radius']),
        maxWidth: _intOrNull(el['max_width'] ?? el['maxWidth']),
        lineSpacing: _intOrNull(el['line_spacing'] ?? el['lineSpacing']),
        maxLines: _intOrNull(el['max_lines'] ?? el['maxLines']),
        percent: _intOrNull(el['percent']),
        direction: el['direction']?.toString(),
        showPercentage: _boolOrNull(
          el['show_percentage'] ?? el['showPercentage'],
        ),
        iconName: (el['icon_name'] ?? el['iconName'] ?? el['name'])?.toString(),
        plotValues: plotValues,
        plotStyle: (el['plot_style'] ?? el['plotStyle'])?.toString(),
        showGrid: _boolOrNull(el['show_grid'] ?? el['showGrid']),
      ),
    );
  }

  return frb_odl.OdlPreviewRequest(
    width: width,
    height: height,
    colorSchemeWire: colorSchemeWire,
    background: (background == null || background.isEmpty)
        ? 'white'
        : background,
    elements: elements,
  );
}

Future<frb_odl.OdlPreviewResponse> _defaultRustOdlRenderer(
  frb_odl.OdlPreviewRequest req,
) => frb.renderOdlPreviewRgba(req: req);

/// Bridges Android `MethodChannel('org.opendisplay.studio/intent_push')` calls
/// into the Studio photo and ODL send pipelines (`OD-59`).
///
/// Single owner of intent-push channel registration, serialized dispatch, and
/// clean teardown.
class AndroidIntentPushBridge {
  AndroidIntentPushBridge({
    required BleBridgeController ble,
    required ImageIntakeController intake,
    required LastSentPreviewStore lastSentStore,
    required this.onShowSnack,
    MethodChannel? channel,
    AndroidPushOdlRendererFn? odlRenderer,
    VoidCallback? onShutdownRequested,
  }) : _ble = ble,
       _intake = intake,
       _lastSentStore = lastSentStore,
       _channel = channel ?? const MethodChannel(kAndroidIntentPushChannelName),
       _odlRenderer = odlRenderer,
       _onShutdownRequested = onShutdownRequested;

  /// Optional test hook so full-app widget tests can stub Rust ODL rendering
  /// without loading native FFI libraries.
  @visibleForTesting
  static AndroidPushOdlRendererFn? debugOdlRendererOverride;

  final BleBridgeController _ble;
  final ImageIntakeController _intake;
  final LastSentPreviewStore _lastSentStore;
  final void Function(String message) onShowSnack;
  final MethodChannel _channel;
  final AndroidPushOdlRendererFn? _odlRenderer;
  final VoidCallback? _onShutdownRequested;

  bool _started = false;
  bool _disposed = false;
  bool _cancelling = false;
  Future<void> _serial = Future<void>.value();

  bool get isDisposed => _disposed;

  void start() {
    if (_disposed || _started) return;
    _started = true;
    _channel.setMethodCallHandler(_onMethodCall);
    unawaited(_notifyReady());
  }

  Future<void> _notifyReady() async {
    try {
      await _channel.invokeMethod<bool>('ready');
    } on MissingPluginException {
      // Non-Android host or widget test without native side.
    } on PlatformException {
      // Best-effort cold-start drain handshake.
    }
  }

  Future<Object?> _onMethodCall(MethodCall call) {
    if (_disposed) {
      return Future<Map<String, Object?>>.value({
        'ok': false,
        'status': 'disposed',
        'error': 'Intent push bridge is disposed',
      });
    }
    if (call.method == 'shutdown') {
      _onShutdownRequested?.call();
      return Future<bool>.value(true);
    }
    if (call.method == 'cancelAndShutdown') {
      return _cancelInFlightAndShutdown();
    }
    if (_cancelling) {
      return Future<Map<String, Object?>>.value({
        'ok': false,
        'status': 'cancelled',
        'error': 'Intent push bridge is shutting down',
      });
    }
    final methodHint = switch (call.method) {
      'pushImage' => 'image',
      'pushOdl' => 'odl',
      'fireSetting' => null,
      _ => throw MissingPluginException(
        'Unsupported intent_push method: ${call.method}',
      ),
    };

    final args = call.arguments;
    if (args is! Map<Object?, Object?>) {
      return Future<Map<String, Object?>>.value({
        'ok': false,
        'status': 'invalid_arguments',
        'error': 'Intent push payload must be a map',
      });
    }

    final parsed = parseAndroidPushPayload(args, methodHint: methodHint);
    if (parsed case AndroidPushParseError err) {
      return Future<Map<String, Object?>>.value(err.toResponseMap());
    }
    final request = (parsed as AndroidPushParseOk).request;
    return _enqueueSerialized(() => dispatchRequest(request));
  }

  Future<bool> _cancelInFlightAndShutdown() async {
    _cancelling = true;
    try {
      await _ble.cancelUpload();
    } catch (_) {
      // Best-effort cancellation before headless ble.close() runs.
    }
    _onShutdownRequested?.call();
    return true;
  }

  Future<Map<String, Object?>> _enqueueSerialized(
    Future<Map<String, Object?>> Function() task,
  ) {
    final completer = Completer<Map<String, Object?>>();
    _serial = _serial.then((_) async {
      if (_disposed) {
        completer.complete({
          'ok': false,
          'status': 'disposed',
          'error': 'Intent push bridge is disposed',
        });
        return;
      }
      try {
        completer.complete(await task());
      } catch (err) {
        completer.complete({
          'ok': false,
          'status': 'internal_error',
          'error': err.toString(),
        });
      }
    });
    return completer.future;
  }

  /// Routes a pre-validated [AndroidPushRequest] into the Studio send pipeline.
  Future<Map<String, Object?>> dispatchRequest(
    AndroidPushRequest request,
  ) async {
    if (_disposed) {
      return {
        'ok': false,
        'status': 'disposed',
        'error': 'Intent push bridge is disposed',
      };
    }

    final target = await _resolveTargetDisplay(request.deviceId);
    if (_disposed) {
      return {
        'ok': false,
        'status': 'disposed',
        'error': 'Intent push bridge is disposed',
      };
    }
    if (target == null) {
      final hasExplicitId = request.deviceId != null;
      return {
        'ok': false,
        'status': hasExplicitId ? 'device_not_found' : 'no_target_display',
        'error': hasExplicitId
            ? 'Display "${request.deviceId}" was not found'
            : 'No target display selected',
      };
    }

    final key = target.deviceKey;
    if (_ble.isUploadingDevice(key)) {
      return {
        'ok': false,
        'status': 'device_busy',
        'error': 'Transfer already in progress for $key',
      };
    }
    if (_ble.hasUncertainUpload(key)) {
      return {
        'ok': false,
        'status': 'uncertain_upload',
        'error':
            'Previous send to $key may have completed — confirm before resending',
      };
    }

    return switch (request) {
      AndroidPushImageRequest img => _dispatchImage(target, img),
      AndroidPushOdlRequest odl => _dispatchOdl(target, odl),
    };
  }

  Future<frb_ble.DiscoveredDisplay?> _resolveTargetDisplay(
    String? deviceId,
  ) async {
    var match = _findVisibleTarget(deviceId);
    if (match != null) return match;
    await _ble.loadRememberedDevices();
    if (_disposed) return null;
    return _findVisibleTarget(deviceId);
  }

  frb_ble.DiscoveredDisplay? _findVisibleTarget(String? deviceId) {
    if (deviceId == null || deviceId.trim().isEmpty) return null;
    final needle = deviceId.trim().toLowerCase();
    for (final tag in _ble.visibleTags) {
      if (tag.deviceKey == deviceId) return tag;
    }
    for (final tag in _ble.visibleTags) {
      if (tag.deviceKey.toLowerCase() == needle) return tag;
      final localName = tag.localName?.trim().toLowerCase();
      if (localName != null && localName == needle) return tag;
      final displayName = _ble
          .displayNameForKey(tag.deviceKey)
          .trim()
          .toLowerCase();
      if (displayName == needle) return tag;
    }
    return null;
  }

  Future<Map<String, Object?>> _dispatchImage(
    frb_ble.DiscoveredDisplay target,
    AndroidPushImageRequest request,
  ) async {
    final algorithm = request.ditherPreset ?? _intake.algorithm;
    final trigger = request.source == 'tasker'
        ? 'tasker_plugin'
        : 'android_intent';
    final report = await _ble.sendUploadWithRoute(
      deviceKeyOverride: target.deviceKey,
      refreshMode: request.refreshMode,
      algorithm: algorithm,
      encodedImage: request.imageBytes,
      rotationDeg: _intake.rotationDeg,
      fitMode: _intake.fitMode,
      contrast: _intake.contrast,
      exposure: _intake.exposure,
      saturation: _intake.saturation,
      toneMapKnee: _intake.toneMapKnee,
      autoContrast: _intake.autoContrast,
      trigger: trigger,
      routePreference: TransportRoutePreference.auto,
    );
    return _finalizeReport(
      target: target,
      report: report,
      algorithm: algorithm,
      label: 'image',
    );
  }

  Future<Map<String, Object?>> _dispatchOdl(
    frb_ble.DiscoveredDisplay target,
    AndroidPushOdlRequest request,
  ) async {
    final cfg = _ble.cachedConfigFor(target.deviceKey);
    final fallbackTarget = resolveStudioBleTarget(_ble);
    final width = (cfg != null && cfg.panelWidth > 0)
        ? cfg.panelWidth
        : (fallbackTarget?.width ?? 800);
    final height = (cfg != null && cfg.panelHeight > 0)
        ? cfg.panelHeight
        : (fallbackTarget?.height ?? 480);
    final colorSchemeWire =
        cfg?.colorSchemeWire ?? fallbackTarget?.colorSchemeWire ?? 0;

    final previewReq = buildOdlPreviewRequestFromJson(
      request.parsedOdl,
      defaultWidth: width,
      defaultHeight: height,
      defaultColorSchemeWire: colorSchemeWire,
    );

    final renderer =
        _odlRenderer ?? debugOdlRendererOverride ?? _defaultRustOdlRenderer;
    final frb_odl.OdlPreviewResponse rendered;
    try {
      rendered = await renderer(previewReq);
    } catch (err) {
      return {
        'ok': false,
        'status': 'odl_render_failed',
        'error': err.toString(),
      };
    }
    if (_disposed) {
      return {
        'ok': false,
        'status': 'disposed',
        'error': 'Intent push bridge is disposed',
      };
    }

    final trigger = request.source == 'tasker'
        ? 'tasker_plugin'
        : 'android_intent';
    final report = await _ble.sendUploadWithRoute(
      deviceKeyOverride: target.deviceKey,
      refreshMode: request.refreshMode,
      algorithm: 'burkes',
      colorSchemeWire: previewReq.colorSchemeWire,
      rgba: rendered.rgba,
      rgbaWidth: rendered.width,
      rgbaHeight: rendered.height,
      trigger: trigger,
      routePreference: TransportRoutePreference.auto,
    );
    return _finalizeReport(
      target: target,
      report: report,
      algorithm: 'burkes',
      label: 'ODL layout',
      previewRgba: rendered.rgba,
      previewWidth: rendered.width,
      previewHeight: rendered.height,
      previewColorSchemeWire: previewReq.colorSchemeWire,
    );
  }

  Future<Map<String, Object?>> _finalizeReport({
    required frb_ble.DiscoveredDisplay target,
    required frb_ble.TransferSessionReport? report,
    required String algorithm,
    required String label,
    Uint8List? previewRgba,
    int? previewWidth,
    int? previewHeight,
    int? previewColorSchemeWire,
  }) async {
    if (_disposed) {
      return {
        'ok': false,
        'status': 'disposed',
        'error': 'Intent push bridge is disposed',
      };
    }
    if (report != null && report.outcome == 'completed') {
      final w =
          previewWidth ?? (report.panelWidth > 0 ? report.panelWidth : 800);
      final h =
          previewHeight ?? (report.panelHeight > 0 ? report.panelHeight : 480);
      final cs = previewColorSchemeWire ?? report.colorSchemeWire;
      await _lastSentStore.recordSent(
        deviceKey: target.deviceKey,
        width: w,
        height: h,
        colorSchemeWire: cs,
        algorithm: algorithm,
        paletteId: colorSchemeLabel(cs),
        fingerprintHex: '',
        previewRgba: previewRgba,
      );
      if (!_disposed) {
        onShowSnack(
          'Sent $label to ${_ble.displayNameForKey(target.deviceKey)}',
        );
      }
      return {'ok': true, 'status': 'sent'};
    }
    return {
      'ok': false,
      'status': report?.outcome ?? 'send_failed',
      'error': report?.error ?? 'Failed to send $label to ${target.deviceKey}',
    };
  }

  void dispose() {
    if (_disposed) return;
    _disposed = true;
    if (_started) {
      _channel.setMethodCallHandler(null);
    }
  }
}

/// Top-level headless Flutter entrypoint invoked by Android's
/// `IntentPushBackgroundService` when an external Intent or Tasker `FIRE_SETTING`
/// arrives while Studio UI is closed (`OD-59`).
///
/// Reuses [AndroidIntentPushBridge] + `BleBridgeController` with read-only
/// device membership so background pushes execute without opening `MainActivity`.
@pragma('vm:entry-point')
Future<void> runHeadlessAndroidIntentPush() async {
  WidgetsFlutterBinding.ensureInitialized();
  const channel = MethodChannel(kAndroidIntentPushChannelName);
  final shutdown = Completer<void>();

  try {
    await ensureRustLibInitialized();
    final ble = BleBridgeController(
      driver: UniversalBlePlatformDriver(),
      readOnlyMembership: true,
    );
    final intake = ImageIntakeController(driver: const NoopImageIntakeDriver());
    final lastSentStore = LastSentPreviewStore();
    final bridge = AndroidIntentPushBridge(
      ble: ble,
      intake: intake,
      lastSentStore: lastSentStore,
      onShowSnack: (_) {},
      channel: channel,
      onShutdownRequested: () {
        if (!shutdown.isCompleted) shutdown.complete();
      },
    );

    try {
      await ble.loadRememberedDevices();
      await ble.bind();
      bridge.start();
      await shutdown.future;
    } finally {
      bridge.dispose();
      await ble.close(reason: 'headless_intent_push_finished');
      ble.dispose();
      intake.dispose();
      lastSentStore.dispose();
    }
  } catch (err) {
    debugPrint('[intent_push_headless] error: $err');
  } finally {
    try {
      await channel.invokeMethod<bool>('finishHeadlessRun');
    } catch (_) {
      // Service may already be shutting down on safety timeout.
    }
  }
}
