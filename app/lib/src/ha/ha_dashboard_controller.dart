import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';

import '../bridge/studio_bridge.dart';
import '../rust/api.dart' as frb;
import '../rust/odl_preview.dart' as frb_odl;
import 'ha_connection_config.dart';
import 'ha_odl_composer_models.dart';
import 'ha_odl_geometry.dart';
import 'ha_rest_client.dart';
import 'ha_yaml_generator.dart';
import 'ha_yaml_importer.dart';

/// Function signature for rendering an ODL scene via `od-bridge` Rust FFI/WASM.
typedef OdlPreviewRendererFn = Future<frb_odl.OdlPreviewResponse> Function(
  frb_odl.OdlPreviewRequest req,
);

/// Mutually exclusive Home Assistant connection lifecycle state.
sealed class HaConnectionStatus {
  const HaConnectionStatus();
}

final class HaDisconnected extends HaConnectionStatus {
  const HaDisconnected();
}

final class HaConnecting extends HaConnectionStatus {
  const HaConnecting();
}

final class HaConnected extends HaConnectionStatus {
  const HaConnected({
    required this.host,
    required this.entityCount,
    required this.deviceCount,
    required this.apiMessage,
  });

  final String host;
  final int entityCount;
  final int deviceCount;
  final String apiMessage;
}

final class HaConnectionFailed extends HaConnectionStatus {
  const HaConnectionFailed({required this.message, this.corsConfigSnippet});

  final String message;
  final String? corsConfigSnippet;
}

/// Mutually exclusive state for 1-tap `opendisplay.drawcustom` send attempts.
sealed class HaSendStatus {
  const HaSendStatus();
}

final class HaSendIdle extends HaSendStatus {
  const HaSendIdle();
}

final class HaSending extends HaSendStatus {
  const HaSending();
}

final class HaSendSucceeded extends HaSendStatus {
  const HaSendSucceeded(this.receipt);

  final HaDrawcustomReceipt receipt;
}

final class HaSendFailed extends HaSendStatus {
  const HaSendFailed({required this.message, this.corsConfigSnippet});

  final String message;
  final String? corsConfigSnippet;
}

Future<frb_odl.OdlPreviewResponse> _defaultRustOdlPreviewRenderer(
  frb_odl.OdlPreviewRequest req,
) async {
  await ensureRustLibInitialized();
  return frb.renderOdlPreviewRgba(req: req);
}

/// Single authoritative controller for the Home Assistant Live Connection,
/// Visual ODL Dashboard Composer, Rust pixel-exact preview, and 1-tap
/// `opendisplay.drawcustom` send / YAML export (`FE-3`).
class HaDashboardController extends ChangeNotifier {
  HaDashboardController({
    HaConnectionStore? store,
    HaRestClient? client,
    OdlPreviewRendererFn? renderPreview,
    HaPanelPreset? initialPreset,
    bool autoLoad = true,
  }) : _store = store ?? StudioHaConnectionStore(),
       _client = client ?? HaRestClient(),
       _ownsClient = client == null,
       _renderPreview = renderPreview ?? _defaultRustOdlPreviewRenderer,
       _preset = initialPreset ?? HaPanelPreset.defaults[1] {
    _elements = HaDashboardTemplate.presets.first.buildElements(
      _preset.width,
      _preset.height,
    );
    _selectedIndex = _elements.isEmpty ? null : 0;
    if (autoLoad) {
      unawaited(initialize());
    }
  }

  final HaConnectionStore _store;
  final HaRestClient _client;
  final bool _ownsClient;
  final OdlPreviewRendererFn _renderPreview;

  bool _disposed = false;
  int _nextElementSeq = 1;
  int _previewGeneration = 0;
  int _connectionEpoch = 0;
  Future<void>? _storeOpQueue;

  Future<void> _runSerializedStoreOp(Future<void> Function() op) {
    final prev = _storeOpQueue;
    final next = prev == null ? Future<void>.sync(op) : prev.then((_) => op());
    late final Future<void> tracked;
    tracked = next.catchError((_) {}).whenComplete(() {
      if (identical(_storeOpQueue, tracked)) {
        _storeOpQueue = null;
      }
    });
    _storeOpQueue = tracked;
    return next;
  }

  HaConnectionConfig? _config;
  HaConnectionStatus _connectionStatus = const HaDisconnected();
  HaSendStatus _sendStatus = const HaSendIdle();

  List<HaEntityState> _entities = const [];
  Map<String, HaEntityState> _entityById = const {};
  List<HaOpenDisplayDevice> _discoveredDevices = const [];
  String _selectedDeviceId = '';

  HaPanelPreset _preset;
  String _background = 'white';
  int _rotate = 0;
  String _dither = 'burkes';
  String _refreshType = 'full';
  final bool _measuredPalette = true;
  bool _dryRun = false;
  bool _snapToGrid = false;
  HaYamlMode _yamlMode = HaYamlMode.actionCall;

  late List<HaOdlElement> _elements;
  int? _selectedIndex;

  ui.Image? _previewImage;
  bool _isRenderingPreview = false;
  String? _previewError;
  Uint8List? _lastPreviewRgba;
  final Map<String, Uint8List> _imagePreviews = {};
  final Set<String> _fetchingPlots = {};

  HaConnectionConfig? get config => _config;
  HaConnectionStatus get connectionStatus => _connectionStatus;
  HaSendStatus get sendStatus => _sendStatus;
  bool get isConnected => _connectionStatus is HaConnected;

  List<HaEntityState> get entities => _entities;
  Map<String, HaEntityState> get entityById => _entityById;
  List<HaOpenDisplayDevice> get discoveredDevices => _discoveredDevices;
  String get selectedDeviceId => _selectedDeviceId;

  HaPanelPreset get preset => _preset;
  int get panelWidth => _preset.width;
  int get panelHeight => _preset.height;
  int get colorSchemeWire => _preset.colorSchemeWire;

  String get background => _background;
  int get rotate => _rotate;
  String get dither => _dither;
  String get refreshType => _refreshType;
  bool get measuredPalette => _measuredPalette;
  bool get dryRun => _dryRun;
  bool get snapToGrid => _snapToGrid;
  HaYamlMode get yamlMode => _yamlMode;

  List<HaOdlElement> get elements => List.unmodifiable(_elements);
  int? get selectedIndex => _selectedIndex;
  HaOdlElement? get selectedElement {
    final idx = _selectedIndex;
    if (idx == null || idx < 0 || idx >= _elements.length) return null;
    return _elements[idx];
  }

  ui.Image? get previewImage => _previewImage;
  bool get isRenderingPreview => _isRenderingPreview;
  String? get previewError => _previewError;
  Uint8List? get lastPreviewRgba => _lastPreviewRgba;

  Uint8List? imagePreviewFor(HaOdlElement el) => _imagePreviews[el.id];
  bool isFetchingPlot(String elementId) => _fetchingPlots.contains(elementId);

  /// Loads any persisted connection config and renders the initial Rust ODL
  /// preview (offline-ready even without a Home Assistant connection).
  Future<void> initialize() async {
    final epoch = _connectionEpoch;
    final loaded = await _store.load();
    if (_disposed || epoch != _connectionEpoch) return;
    if (loaded != null) {
      _config = loaded;
      _selectedDeviceId = loaded.defaultHaDeviceId ?? '';
      _safeNotify();
      if (loaded.isComplete) {
        await connectAndRefresh(loaded, persist: false);
        return;
      }
    }
    await refreshPreview();
  }

  static bool _sameCredential(HaConnectionConfig a, HaConnectionConfig b) {
    return a.baseUrl.trim() == b.baseUrl.trim() && a.token == b.token;
  }

  void _failClosedRevokedCredential() {
    _config = null;
    _entities = const [];
    _entityById = const {};
    _discoveredDevices = const [];
    _connectionStatus = const HaConnectionFailed(
      message:
          'Saved Home Assistant token was forgotten or changed in another tab. '
          'Re-enter your Long-Lived Access Token to reconnect.',
    );
    _safeNotify();
  }

  /// Connects to Home Assistant, verifies `/api/`, loads `/api/states`, and
  /// auto-discovers OpenDisplay `device_id`s via `/api/template`.
  ///
  /// When [usingCachedToken] is `true` (e.g. reconnecting from the connection
  /// dialog with a blank token field), verifies against durable storage before
  /// connecting and persists conditionally via
  /// [HaConnectionStore.updateDefaultDeviceIdIfCredentialMatches] so another
  /// tab's "Forget Token" is never resurrected (`FE-3`).
  Future<bool> connectAndRefresh(
    HaConnectionConfig nextConfig, {
    bool persist = true,
    bool usingCachedToken = false,
  }) async {
    if (_disposed) return false;
    final validation = validateHaBaseUrl(nextConfig.baseUrl);
    if (!validation.isValid) {
      _connectionStatus = HaConnectionFailed(
        message: validation.error ?? 'Invalid Home Assistant URL.',
      );
      _safeNotify();
      return false;
    }
    if (nextConfig.token.isEmpty) {
      _connectionStatus = const HaConnectionFailed(
        message: 'Enter a Home Assistant Long-Lived Access Token.',
      );
      _safeNotify();
      return false;
    }

    final epoch = ++_connectionEpoch;
    final normalized = nextConfig.copyWith(baseUrl: validation.normalizedUrl);

    if (usingCachedToken) {
      HaConnectionConfig? persisted;
      await _runSerializedStoreOp(() async {
        if (_disposed || epoch != _connectionEpoch) return;
        persisted = await _store.load();
      });
      if (_disposed || epoch != _connectionEpoch) return false;
      if (persisted == null || !_sameCredential(persisted!, normalized)) {
        _failClosedRevokedCredential();
        return false;
      }
    }

    _config = normalized;
    _connectionStatus = const HaConnecting();
    _safeNotify();

    try {
      final apiMsg = await _client.verifyConnection(normalized);
      if (_disposed || epoch != _connectionEpoch) return false;
      final states = await _client.fetchStates(normalized);
      if (_disposed || epoch != _connectionEpoch) return false;
      List<HaOpenDisplayDevice> devices = const [];
      try {
        devices = await _client.discoverOpenDisplayDevices(normalized);
      } catch (_) {
        // Template discovery is best-effort; manual device_id remains usable.
      }
      if (_disposed || epoch != _connectionEpoch) return false;

      _entities = states;
      _entityById = {for (final s in states) s.entityId: s};
      _discoveredDevices = devices;
      if (_selectedDeviceId.trim().isEmpty && devices.isNotEmpty) {
        _selectedDeviceId = devices.first.deviceId;
      }
      final updatedConfig = normalized.copyWith(
        defaultHaDeviceId: _selectedDeviceId.trim().isEmpty
            ? normalized.defaultHaDeviceId
            : _selectedDeviceId.trim(),
      );
      _config = updatedConfig;
      if (persist) {
        if (usingCachedToken) {
          var outcome = HaMetadataUpdateOutcome.credentialRevokedOrChanged;
          await _runSerializedStoreOp(() async {
            if (_disposed || epoch != _connectionEpoch) return;
            outcome = await _store.updateDefaultDeviceIdIfCredentialMatches(
              expectedCredential: normalized,
              nextDefaultDeviceId: updatedConfig.defaultHaDeviceId,
            );
          });
          if (_disposed || epoch != _connectionEpoch) return false;
          if (outcome == HaMetadataUpdateOutcome.credentialRevokedOrChanged) {
            _failClosedRevokedCredential();
            return false;
          }
        } else {
          await _runSerializedStoreOp(() async {
            if (_disposed || epoch != _connectionEpoch) return;
            await _store.save(updatedConfig);
          });
        }
      }
      if (_disposed || epoch != _connectionEpoch) return false;

      _connectionStatus = HaConnected(
        host: updatedConfig.displayHost,
        entityCount: states.length,
        deviceCount: devices.length,
        apiMessage: apiMsg,
      );
      _safeNotify();
      await refreshPreview();
      await refreshLiveMediaAndPlots();
      return true;
    } on HaClientException catch (err) {
      if (_disposed || epoch != _connectionEpoch) return false;
      _connectionStatus = HaConnectionFailed(
        message: err.message,
        corsConfigSnippet: err.corsConfigSnippet,
      );
      _safeNotify();
      return false;
    } catch (err) {
      if (_disposed || epoch != _connectionEpoch) return false;
      _connectionStatus = HaConnectionFailed(message: err.toString());
      _safeNotify();
      return false;
    }
  }

  /// Refreshes live entity states & discovered devices using the saved config.
  Future<void> refreshFromHomeAssistant() async {
    final cfg = _config;
    if (cfg == null || !cfg.isComplete) return;
    await connectAndRefresh(cfg, persist: false);
  }

  /// Clears stored credentials and returns to offline authoring mode.
  Future<void> disconnectAndForget() async {
    // Synchronously bump epoch and clear in-memory credentials before awaiting
    // storage so any in-flight connectAndRefresh() or setSelectedDeviceId()
    // cannot resurrect or re-persist the forgotten token.
    _connectionEpoch += 1;
    _config = null;
    _entities = const [];
    _entityById = const {};
    _discoveredDevices = const [];
    _connectionStatus = const HaDisconnected();
    _sendStatus = const HaSendIdle();
    _safeNotify();
    await _runSerializedStoreOp(() => _store.clear());
    if (_disposed) return;
    await refreshPreview();
  }

  void setSelectedDeviceId(String deviceId) {
    final trimmed = deviceId.trim();
    if (_selectedDeviceId == trimmed) return;
    _selectedDeviceId = trimmed;
    final cfg = _config;
    if (cfg != null && cfg.isComplete) {
      final epoch = _connectionEpoch;
      final updated = cfg.copyWith(
        defaultHaDeviceId: trimmed.isEmpty ? null : trimmed,
        clearDefaultDeviceId: trimmed.isEmpty,
      );
      _config = updated;
      unawaited(
        _runSerializedStoreOp(() async {
          if (_disposed || epoch != _connectionEpoch) return;
          final outcome = await _store.updateDefaultDeviceIdIfCredentialMatches(
            expectedCredential: cfg,
            nextDefaultDeviceId: trimmed.isEmpty ? null : trimmed,
          );
          if (_disposed || epoch != _connectionEpoch) return;
          if (outcome == HaMetadataUpdateOutcome.credentialRevokedOrChanged) {
            // Another tab forgot or rotated the stored credential; drop the
            // stale local credential instead of resurrecting it (`FE-3`).
            _connectionEpoch += 1;
            _config = null;
            _entities = const [];
            _entityById = const {};
            _discoveredDevices = const [];
            _connectionStatus = const HaDisconnected();
            _sendStatus = const HaSendIdle();
            _safeNotify();
          }
        }),
      );
    }
    _safeNotify();
  }

  void selectPanelPreset(HaPanelPreset next) {
    if (_preset.id == next.id &&
        _preset.width == next.width &&
        _preset.height == next.height &&
        _preset.colorSchemeWire == next.colorSchemeWire) {
      return;
    }
    _preset = next;
    _safeNotify();
    unawaited(refreshPreview());
  }

  void applyTemplate(HaDashboardTemplate template) {
    _elements = template.buildElements(_preset.width, _preset.height);
    _selectedIndex = _elements.isEmpty ? null : 0;
    _safeNotify();
    unawaited(refreshPreview());
  }

  void setBackground(String value) {
    if (_background == value) return;
    _background = value;
    _safeNotify();
    unawaited(refreshPreview());
  }

  void setRotate(int deg) {
    if (_rotate == deg) return;
    _rotate = deg;
    _safeNotify();
  }

  void setDither(String value) {
    if (_dither == value) return;
    _dither = value;
    _safeNotify();
  }

  void setRefreshType(String value) {
    if (_refreshType == value) return;
    _refreshType = value;
    _safeNotify();
  }

  void setDryRun(bool value) {
    if (_dryRun == value) return;
    _dryRun = value;
    _safeNotify();
  }

  void setSnapToGrid(bool value) {
    if (_snapToGrid == value) return;
    _snapToGrid = value;
    _safeNotify();
  }

  void setYamlMode(HaYamlMode mode) {
    if (_yamlMode == mode) return;
    _yamlMode = mode;
    _safeNotify();
  }

  void selectElement(int? index) {
    if (index != null && (index < 0 || index >= _elements.length)) return;
    if (_selectedIndex == index) return;
    _selectedIndex = index;
    _safeNotify();
  }

  void addElement(HaOdlElementType type) {
    final seq = _nextElementSeq++;
    final cx = (_preset.width * 0.1).round().clamp(8, _preset.width - 24);
    final cy = ((_elements.length * 26) + 16).clamp(
      8,
      (_preset.height - 32).clamp(8, _preset.height),
    );
    final el = switch (type) {
      HaOdlElementType.text => HaOdlElement(
        id: 'el_$seq',
        type: type,
        x: cx,
        y: cy,
        text: 'Living Room',
        size: 24,
        color: 'black',
      ),
      HaOdlElementType.multiline => HaOdlElement(
        id: 'el_$seq',
        type: type,
        x: cx,
        y: cy,
        text: 'Line 1\nLine 2',
        size: 16,
        color: 'black',
      ),
      HaOdlElementType.icon => HaOdlElement(
        id: 'el_$seq',
        type: type,
        x: cx,
        y: cy,
        iconName: 'mdi:weather-sunny',
        size: 32,
        color: 'accent',
      ),
      HaOdlElementType.progressBar => HaOdlElement(
        id: 'el_$seq',
        type: type,
        x: cx,
        y: cy,
        xEnd: (cx + 160).clamp(cx + 40, _preset.width - 8),
        yEnd: (cy + 20).clamp(cy + 12, _preset.height - 8),
        percent: 68,
        fill: 'accent',
        outline: 'black',
      ),
      HaOdlElementType.dlimg => HaOdlElement(
        id: 'el_$seq',
        type: type,
        x: cx,
        y: cy,
        xEnd: (cx + 180).clamp(cx + 48, _preset.width - 8),
        yEnd: (cy + 120).clamp(cy + 48, _preset.height - 8),
        resizeMethod: 'contain',
      ),
      HaOdlElementType.plot => HaOdlElement(
        id: 'el_$seq',
        type: type,
        x: cx,
        y: cy,
        xEnd: (_preset.width - 16).clamp(cx + 80, _preset.width),
        yEnd: (_preset.height - 16).clamp(cy + 50, _preset.height),
        color: '#C82829',
      ),
      HaOdlElementType.rectangle => HaOdlElement(
        id: 'el_$seq',
        type: type,
        x: cx,
        y: cy,
        xEnd: (cx + 96).clamp(cx + 24, _preset.width - 8),
        yEnd: (cy + 40).clamp(cy + 20, _preset.height - 8),
        fill: 'white',
        outline: 'black',
      ),
      HaOdlElementType.circle => HaOdlElement(
        id: 'el_$seq',
        type: type,
        x: cx + 24,
        y: cy + 24,
        radius: 18,
        fill: 'accent',
        outline: 'black',
      ),
      HaOdlElementType.line => HaOdlElement(
        id: 'el_$seq',
        type: type,
        x: 16,
        y: cy,
        xEnd: (_preset.width - 16).clamp(40, _preset.width),
        yEnd: cy,
        color: 'black',
      ),
      HaOdlElementType.qrcode => HaOdlElement(
        id: 'el_$seq',
        type: type,
        x: cx,
        y: cy,
        size: 64,
        qrData: 'https://opendisplay.org',
      ),
    };
    _elements = [..._elements, el];
    _selectedIndex = _elements.length - 1;
    _safeNotify();
    unawaited(refreshPreview());
  }

  /// Smart 1-tap element creation from a real Home Assistant entity.
  void addElementForEntity(HaEntityState entity) {
    final seq = _nextElementSeq++;
    final cx = (_preset.width * 0.06).round().clamp(8, _preset.width - 24);
    final cy = ((_elements.length * 30) + 14).clamp(
      8,
      (_preset.height - 32).clamp(8, _preset.height),
    );
    final domain = entity.domain;
    final hasPic =
        domain == 'camera' ||
        domain == 'image' ||
        (entity.attributeValue('entity_picture') is String &&
            (domain == 'person' || domain == 'media_player'));
    final HaOdlElement el;
    if (hasPic) {
      el = HaOdlElement(
        id: 'el_$seq',
        type: HaOdlElementType.dlimg,
        x: cx,
        y: cy,
        xEnd: (cx + 200).clamp(cx + 64, _preset.width - 8),
        yEnd: (cy + 140).clamp(cy + 64, _preset.height - 8),
        entityId: entity.entityId,
        resizeMethod: 'contain',
      );
    } else if (domain == 'calendar') {
      el = HaOdlElement(
        id: 'el_$seq',
        type: HaOdlElementType.multiline,
        x: cx,
        y: cy,
        entityId: entity.entityId,
        entityAttribute: 'message',
        fallbackPreviewValue: entity.state,
        size: 18,
        color: 'black',
      );
    } else {
      final unit = entity.unitOfMeasurement;
      el = HaOdlElement(
        id: 'el_$seq',
        type: HaOdlElementType.text,
        x: cx,
        y: cy,
        entityId: entity.entityId,
        prefix: '${entity.friendlyName}: ',
        suffix: unit ?? '',
        fallbackPreviewValue: entity.state,
        size: 22,
        color: 'black',
      );
    }
    _elements = [..._elements, el];
    _selectedIndex = _elements.length - 1;
    _safeNotify();
    unawaited(refreshPreview());
    if (el.type == HaOdlElementType.dlimg) {
      unawaited(refreshImagePreviewForElement(el));
    }
  }

  void clearElements() {
    _elements = const [];
    _selectedIndex = null;
    _imagePreviews.clear();
    _safeNotify();
    unawaited(refreshPreview());
  }

  /// Fetches live HA history for all bound `plot` elements and live image bytes
  /// for all `dlimg` elements on the canvas.
  Future<void> refreshLiveMediaAndPlots() async {
    final snapshot = List<HaOdlElement>.of(_elements);
    for (final el in snapshot) {
      if (_disposed) return;
      if (el.type == HaOdlElementType.plot && el.hasEntityBinding) {
        await refreshPlotHistoryForElement(el.id);
      } else if (el.type == HaOdlElementType.dlimg) {
        await refreshImagePreviewForElement(el);
      }
    }
  }

  /// Fetches real HA `/api/history/period` samples for the plot element [elementId].
  Future<void> refreshPlotHistoryForElement(String elementId) async {
    final cfg = _config;
    if (_disposed || cfg == null || !cfg.isComplete) return;
    final idx = _elements.indexWhere((e) => e.id == elementId);
    if (idx < 0) return;
    final el = _elements[idx];
    if (el.type != HaOdlElementType.plot || !el.hasEntityBinding) return;
    final entityId = el.entityId!.trim();
    if (!_entityById.containsKey(entityId)) return;
    final durationSec = el.plotDurationSec;
    final epoch = _connectionEpoch;
    _fetchingPlots.add(elementId);
    _safeNotify();
    try {
      final samples = await _client.fetchEntityHistory(
        cfg,
        entityId,
        durationSec: durationSec,
      );
      if (_disposed || epoch != _connectionEpoch) return;
      final curIdx = _elements.indexWhere((e) => e.id == elementId);
      if (curIdx < 0) return;
      final cur = _elements[curIdx];
      if (cur.entityId?.trim() != entityId ||
          cur.plotDurationSec != durationSec) {
        return;
      }
      final next = List<HaOdlElement>.from(_elements);
      next[curIdx] = cur.copyWith(plotPreviewValues: samples);
      _elements = next;
      _safeNotify();
      await refreshPreview();
    } finally {
      _fetchingPlots.remove(elementId);
      if (!_disposed) _safeNotify();
    }
  }

  /// Fetches live image bytes for a `dlimg` element (from HA camera/image
  /// proxy or direct URL) so it renders directly on the WYSIWYG canvas.
  Future<void> refreshImagePreviewForElement(HaOdlElement el) async {
    final cfg = _config;
    if (_disposed || cfg == null || !cfg.isComplete) return;
    final url = el.resolveImageUrl(_entityById);
    if (url.isEmpty) {
      if (_imagePreviews.remove(el.id) != null) _safeNotify();
      return;
    }
    final epoch = _connectionEpoch;
    final bytes = await _client.fetchImageBytes(cfg, url);
    if (_disposed || epoch != _connectionEpoch) return;
    if (bytes != null && bytes.isNotEmpty) {
      _imagePreviews[el.id] = bytes;
    } else {
      _imagePreviews.remove(el.id);
    }
    _safeNotify();
  }

  void updateSelectedElement(HaOdlElement updated) {
    final idx = _selectedIndex;
    if (idx == null || idx < 0 || idx >= _elements.length) return;
    final prev = _elements[idx];
    final next = List<HaOdlElement>.from(_elements);
    next[idx] = updated;
    _elements = next;
    _safeNotify();
    unawaited(refreshPreview());
    if (updated.type == HaOdlElementType.plot &&
        updated.hasEntityBinding &&
        (prev.entityId != updated.entityId ||
            prev.plotDurationSec != updated.plotDurationSec)) {
      unawaited(refreshPlotHistoryForElement(updated.id));
    }
    if (updated.type == HaOdlElementType.dlimg &&
        (prev.entityId != updated.entityId ||
            prev.imageUrl != updated.imageUrl)) {
      unawaited(refreshImagePreviewForElement(updated));
    }
  }

  /// Translates element at [index] by `(dx, dy)` panel pixels, respecting
  /// panel bounds and [snapToGrid].
  void moveElement(int index, {required int dx, required int dy}) {
    if (index < 0 || index >= _elements.length) return;
    final current = _elements[index];
    final moved = HaOdlElementGeometry.move(
      current,
      dx: dx,
      dy: dy,
      panelWidth: _preset.width,
      panelHeight: _preset.height,
      snapToGrid: _snapToGrid,
    );
    if (moved.x == current.x &&
        moved.y == current.y &&
        moved.xEnd == current.xEnd &&
        moved.yEnd == current.yEnd) {
      return;
    }
    final next = List<HaOdlElement>.from(_elements);
    next[index] = moved;
    _elements = next;
    _selectedIndex = index;
    _safeNotify();
    unawaited(refreshPreview());
  }

  /// Resizes element at [index] by `(dx, dy)` panel pixels from its
  /// bottom-right handle, respecting panel bounds and [snapToGrid].
  void resizeElement(int index, {required int dx, required int dy}) {
    if (index < 0 || index >= _elements.length) return;
    final current = _elements[index];
    final resized = HaOdlElementGeometry.resize(
      current,
      dx: dx,
      dy: dy,
      panelWidth: _preset.width,
      panelHeight: _preset.height,
      snapToGrid: _snapToGrid,
    );
    if (resized.xEnd == current.xEnd &&
        resized.yEnd == current.yEnd &&
        resized.size == current.size &&
        resized.radius == current.radius) {
      return;
    }
    final next = List<HaOdlElement>.from(_elements);
    next[index] = resized;
    _elements = next;
    _selectedIndex = index;
    _safeNotify();
    unawaited(refreshPreview());
  }

  /// Applies a 1-tap snap/alignment action to the currently selected element.
  void alignSelectedElement(HaElementAlignment alignment) {
    final idx = _selectedIndex;
    if (idx == null || idx < 0 || idx >= _elements.length) return;
    final current = _elements[idx];
    final aligned = HaOdlElementGeometry.align(
      current,
      alignment: alignment,
      liveStates: _entityById,
      panelWidth: _preset.width,
      panelHeight: _preset.height,
    );
    updateSelectedElement(aligned);
  }

  /// Loads a validated [HaImportedDashboard] parsed from HA YAML / ODL JSON
  /// straight into the live editable element list & Rust ODL preview.
  void applyImportedDashboard(HaImportedDashboard imported) {
    _elements = List<HaOdlElement>.from(imported.elements);
    _selectedIndex = _elements.isEmpty ? null : 0;
    if (imported.background != null && imported.background!.trim().isNotEmpty) {
      _background = imported.background!.trim();
    }
    if (imported.rotate != null) {
      _rotate = imported.rotate!;
    }
    if (imported.dither != null && imported.dither!.trim().isNotEmpty) {
      _dither = imported.dither!.trim();
    }
    if (imported.refreshType != null &&
        imported.refreshType!.trim().isNotEmpty) {
      _refreshType = imported.refreshType!.trim();
    }
    if (imported.deviceId != null && imported.deviceId!.trim().isNotEmpty) {
      _selectedDeviceId = imported.deviceId!.trim();
    }
    _safeNotify();
    unawaited(refreshPreview());
    unawaited(refreshLiveMediaAndPlots());
  }

  void removeSelectedElement() {
    final idx = _selectedIndex;
    if (idx == null || idx < 0 || idx >= _elements.length) return;
    final next = List<HaOdlElement>.from(_elements)..removeAt(idx);
    _elements = next;
    if (next.isEmpty) {
      _selectedIndex = null;
    } else {
      _selectedIndex = idx.clamp(0, next.length - 1);
    }
    _safeNotify();
    unawaited(refreshPreview());
  }

  /// Binds a live Home Assistant entity to the currently selected element,
  /// automatically populating suffix/unit when appropriate.
  void bindEntityToSelected(HaEntityState entity) {
    final current = selectedElement;
    if (current == null) return;
    final unit = entity.unitOfMeasurement;
    final updated = current.copyWith(
      entityId: entity.entityId,
      clearEntityAttribute: true,
      suffix:
          (current.type == HaOdlElementType.text ||
                  current.type == HaOdlElementType.multiline) &&
              unit != null
          ? unit
          : current.suffix,
      fallbackPreviewValue: entity.state,
    );
    updateSelectedElement(updated);
  }

  /// Renders the current ODL scene with live HA entity values substituted via
  /// Rust `od-bridge::render_odl_preview_rgba` (`od-imaging::odl::OdlScene`).
  Future<void> refreshPreview() async {
    if (_disposed) return;
    final gen = ++_previewGeneration;
    _isRenderingPreview = true;
    _previewError = null;
    _safeNotify();

    try {
      final request = frb_odl.OdlPreviewRequest(
        width: _preset.width,
        height: _preset.height,
        colorSchemeWire: _preset.colorSchemeWire,
        background: _background,
        elements: [
          for (final el in _elements) el.toRustPreviewElement(_entityById),
        ],
      );
      final resp = await _renderPreview(request);
      if (_disposed || gen != _previewGeneration) return;

      _lastPreviewRgba = resp.rgba;
      final decoded = await _decodeRgbaImage(
        resp.rgba,
        resp.width,
        resp.height,
      );
      if (_disposed || gen != _previewGeneration) {
        decoded.dispose();
        return;
      }
      final previous = _previewImage;
      _previewImage = decoded;
      previous?.dispose();
      _isRenderingPreview = false;
      _previewError = null;
      _safeNotify();
    } catch (err) {
      if (_disposed || gen != _previewGeneration) return;
      _isRenderingPreview = false;
      _previewError = err.toString();
      _safeNotify();
    }
  }

  static Future<ui.Image> _decodeRgbaImage(
    Uint8List rgba,
    int width,
    int height,
  ) {
    final completer = Completer<ui.Image>();
    ui.decodeImageFromPixels(
      rgba,
      width,
      height,
      ui.PixelFormat.rgba8888,
      completer.complete,
    );
    return completer.future;
  }

  /// Generates clean, properly quoted Home Assistant `opendisplay.drawcustom`
  /// YAML for the current dashboard.
  String generateYaml({HaYamlMode? mode}) {
    return HaDrawcustomYamlGenerator.generate(
      elements: _elements,
      deviceId: _selectedDeviceId,
      mode: mode ?? _yamlMode,
      background: _background,
      rotate: _rotate,
      dither: _dither,
      refreshType: _refreshType,
      measuredPalette: _measuredPalette,
    );
  }

  /// 1-tap `POST /api/services/opendisplay/drawcustom?return_response`.
  Future<HaDrawcustomReceipt?> sendViaHomeAssistant() async {
    final cfg = _config;
    if (cfg == null || !cfg.isComplete) {
      _sendStatus = const HaSendFailed(
        message: 'Connect Home Assistant first to send directly.',
      );
      _safeNotify();
      return null;
    }
    final targetId = _selectedDeviceId.trim();
    if (targetId.isEmpty) {
      _sendStatus = const HaSendFailed(
        message: 'Select or enter a Home Assistant device_id first.',
      );
      _safeNotify();
      return null;
    }

    final epoch = _connectionEpoch;
    _sendStatus = const HaSending();
    _safeNotify();

    try {
      final payload = [for (final el in _elements) el.toHaDrawcustomMap()];
      final receipt = await _client.callDrawcustom(
        cfg,
        deviceIds: [targetId],
        payload: payload,
        background: _background,
        rotate: _rotate,
        dither: _dither,
        refreshType: _refreshType,
        measuredPalette: _measuredPalette,
        dryRun: _dryRun,
      );
      if (_disposed || epoch != _connectionEpoch) return null;
      _sendStatus = HaSendSucceeded(receipt);
      _safeNotify();
      return receipt;
    } on HaClientException catch (err) {
      if (_disposed || epoch != _connectionEpoch) return null;
      _sendStatus = HaSendFailed(
        message: err.message,
        corsConfigSnippet: err.corsConfigSnippet,
      );
      _safeNotify();
      return null;
    } catch (err) {
      if (_disposed || epoch != _connectionEpoch) return null;
      _sendStatus = HaSendFailed(message: err.toString());
      _safeNotify();
      return null;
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
    _connectionEpoch += 1;
    _previewImage?.dispose();
    _previewImage = null;
    if (_ownsClient) {
      _client.close();
    }
    super.dispose();
  }
}
