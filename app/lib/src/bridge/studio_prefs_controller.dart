import 'dart:async';

import 'package:flutter/foundation.dart';

import '../rust/api.dart' as frb;
import '../rust/prefs.dart' as frb_prefs;
import '../widgets/display_badges.dart';
import '../widgets/error_formatter.dart';
import 'studio_bridge.dart';

typedef LoadAppPrefsFn = Future<frb_prefs.StudioAppPrefs> Function();
typedef SaveAppPrefsFn =
    Future<frb_prefs.StudioAppPrefs> Function(frb_prefs.StudioAppPrefs prefs);

const frb_prefs.StudioAppPrefs kDefaultStudioAppPrefs =
    frb_prefs.StudioAppPrefs(
      temperatureUnit: 'system',
      clockFormat: 'system',
      defaultDitherMethod: 'atkinson',
      defaultDbsPasses: 2,
      defaultTonePreset: 'auto',
      defaultFitMode: 'cover',
      showTelemetryCharts: true,
    );

/// Single authoritative Flutter shim over Rust SQLite `app_prefs`
/// (`getAppPrefs` / `setAppPrefs`).
class StudioPrefsController extends ChangeNotifier {
  StudioPrefsController({
    LoadAppPrefsFn? loadPrefs,
    SaveAppPrefsFn? savePrefs,
    frb_prefs.StudioAppPrefs initialPrefs = kDefaultStudioAppPrefs,
  }) : _loadPrefs = loadPrefs ?? _defaultLoadPrefs,
       _savePrefs = savePrefs ?? _defaultSavePrefs,
       _prefs = initialPrefs {
    setStudioTemperatureUnit(_prefs.temperatureUnit);
    setStudioClockFormat(_prefs.clockFormat);
    setStudioShowTelemetryCharts(_prefs.showTelemetryCharts);
  }

  static Future<frb_prefs.StudioAppPrefs> _defaultLoadPrefs() async {
    await ensureRustLibInitialized();
    return frb.getAppPrefs();
  }

  static Future<frb_prefs.StudioAppPrefs> _defaultSavePrefs(
    frb_prefs.StudioAppPrefs prefs,
  ) async {
    await ensureRustLibInitialized();
    return frb.setAppPrefs(prefs: prefs);
  }

  final LoadAppPrefsFn _loadPrefs;
  final SaveAppPrefsFn _savePrefs;

  frb_prefs.StudioAppPrefs _prefs;
  bool _loaded = false;
  bool _busy = false;
  String? _lastError;
  bool _disposed = false;

  frb_prefs.StudioAppPrefs get prefs => _prefs;
  String get clockFormat => _prefs.clockFormat;
  bool get isLoaded => _loaded;
  bool get isBusy => _busy;
  String? get lastError => _lastError;

  Future<void> load() async {
    if (_disposed) return;
    _busy = true;
    _lastError = null;
    _safeNotify();
    try {
      final loaded = await _loadPrefs();
      if (_disposed) return;
      _prefs = loaded;
      _loaded = true;
      setStudioTemperatureUnit(_prefs.temperatureUnit);
      setStudioClockFormat(_prefs.clockFormat);
      setStudioShowTelemetryCharts(_prefs.showTelemetryCharts);
    } catch (err) {
      if (_disposed) return;
      _lastError = formatStudioError(err, context: 'prefs.load');
    } finally {
      if (!_disposed) {
        _busy = false;
        _safeNotify();
      }
    }
  }

  Future<void> update(frb_prefs.StudioAppPrefs next) async {
    if (_disposed) return;
    final previous = _prefs;
    _prefs = next;
    _lastError = null;
    setStudioTemperatureUnit(_prefs.temperatureUnit);
    setStudioClockFormat(_prefs.clockFormat);
    setStudioShowTelemetryCharts(_prefs.showTelemetryCharts);
    _safeNotify();
    try {
      final persisted = await _savePrefs(next);
      if (_disposed) return;
      _prefs = persisted;
      _loaded = true;
      setStudioTemperatureUnit(_prefs.temperatureUnit);
      setStudioClockFormat(_prefs.clockFormat);
      setStudioShowTelemetryCharts(_prefs.showTelemetryCharts);
      _safeNotify();
    } catch (err) {
      if (_disposed) return;
      _prefs = previous;
      setStudioTemperatureUnit(_prefs.temperatureUnit);
      setStudioClockFormat(_prefs.clockFormat);
      setStudioShowTelemetryCharts(_prefs.showTelemetryCharts);
      _lastError = formatStudioError(err, context: 'prefs.update');
      _safeNotify();
    }
  }

  Future<void> setTemperatureUnit(String unit) => update(
    frb_prefs.StudioAppPrefs(
      temperatureUnit: unit,
      clockFormat: _prefs.clockFormat,
      defaultDitherMethod: _prefs.defaultDitherMethod,
      defaultDbsPasses: _prefs.defaultDbsPasses,
      defaultTonePreset: _prefs.defaultTonePreset,
      defaultFitMode: _prefs.defaultFitMode,
      showTelemetryCharts: _prefs.showTelemetryCharts,
    ),
  );

  Future<void> setClockFormat(String format) => update(
    frb_prefs.StudioAppPrefs(
      temperatureUnit: _prefs.temperatureUnit,
      clockFormat: format,
      defaultDitherMethod: _prefs.defaultDitherMethod,
      defaultDbsPasses: _prefs.defaultDbsPasses,
      defaultTonePreset: _prefs.defaultTonePreset,
      defaultFitMode: _prefs.defaultFitMode,
      showTelemetryCharts: _prefs.showTelemetryCharts,
    ),
  );

  Future<void> setDefaultDitherMethod(String method) => update(
    frb_prefs.StudioAppPrefs(
      temperatureUnit: _prefs.temperatureUnit,
      clockFormat: _prefs.clockFormat,
      defaultDitherMethod: method,
      defaultDbsPasses: _prefs.defaultDbsPasses,
      defaultTonePreset: _prefs.defaultTonePreset,
      defaultFitMode: _prefs.defaultFitMode,
      showTelemetryCharts: _prefs.showTelemetryCharts,
    ),
  );

  Future<void> setDefaultDbsPasses(int passes) => update(
    frb_prefs.StudioAppPrefs(
      temperatureUnit: _prefs.temperatureUnit,
      clockFormat: _prefs.clockFormat,
      defaultDitherMethod: _prefs.defaultDitherMethod,
      defaultDbsPasses: passes.clamp(0, 20),
      defaultTonePreset: _prefs.defaultTonePreset,
      defaultFitMode: _prefs.defaultFitMode,
      showTelemetryCharts: _prefs.showTelemetryCharts,
    ),
  );

  Future<void> setDefaultTonePreset(String preset) => update(
    frb_prefs.StudioAppPrefs(
      temperatureUnit: _prefs.temperatureUnit,
      clockFormat: _prefs.clockFormat,
      defaultDitherMethod: _prefs.defaultDitherMethod,
      defaultDbsPasses: _prefs.defaultDbsPasses,
      defaultTonePreset: preset,
      defaultFitMode: _prefs.defaultFitMode,
      showTelemetryCharts: _prefs.showTelemetryCharts,
    ),
  );

  Future<void> setDefaultFitMode(String fitMode) => update(
    frb_prefs.StudioAppPrefs(
      temperatureUnit: _prefs.temperatureUnit,
      clockFormat: _prefs.clockFormat,
      defaultDitherMethod: _prefs.defaultDitherMethod,
      defaultDbsPasses: _prefs.defaultDbsPasses,
      defaultTonePreset: _prefs.defaultTonePreset,
      defaultFitMode: fitMode,
      showTelemetryCharts: _prefs.showTelemetryCharts,
    ),
  );

  Future<void> setShowTelemetryCharts(bool show) => update(
    frb_prefs.StudioAppPrefs(
      temperatureUnit: _prefs.temperatureUnit,
      clockFormat: _prefs.clockFormat,
      defaultDitherMethod: _prefs.defaultDitherMethod,
      defaultDbsPasses: _prefs.defaultDbsPasses,
      defaultTonePreset: _prefs.defaultTonePreset,
      defaultFitMode: _prefs.defaultFitMode,
      showTelemetryCharts: show,
    ),
  );

  void _safeNotify() {
    if (!_disposed) notifyListeners();
  }

  @override
  void dispose() {
    _disposed = true;
    super.dispose();
  }
}
