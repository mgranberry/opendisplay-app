import 'dart:async';

import 'package:flutter/foundation.dart';

import '../rust/api.dart' as frb;
import '../rust/prefs.dart' as frb_prefs;
import '../widgets/display_badges.dart';
import 'studio_bridge.dart';

typedef LoadAppPrefsFn = Future<frb_prefs.StudioAppPrefs> Function();
typedef SaveAppPrefsFn =
    Future<frb_prefs.StudioAppPrefs> Function(frb_prefs.StudioAppPrefs prefs);

const frb_prefs.StudioAppPrefs kDefaultStudioAppPrefs =
    frb_prefs.StudioAppPrefs(
      temperatureUnit: 'system',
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
    } catch (err) {
      if (_disposed) return;
      _lastError = err.toString();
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
    _safeNotify();
    try {
      final persisted = await _savePrefs(next);
      if (_disposed) return;
      _prefs = persisted;
      _loaded = true;
      setStudioTemperatureUnit(_prefs.temperatureUnit);
      _safeNotify();
    } catch (err) {
      if (_disposed) return;
      _prefs = previous;
      setStudioTemperatureUnit(_prefs.temperatureUnit);
      _lastError = err.toString();
      _safeNotify();
    }
  }

  Future<void> setTemperatureUnit(String unit) => update(
    frb_prefs.StudioAppPrefs(
      temperatureUnit: unit,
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
      defaultDitherMethod: _prefs.defaultDitherMethod,
      defaultDbsPasses: passes.clamp(0, 20),
      defaultTonePreset: _prefs.defaultTonePreset,
      defaultFitMode: _prefs.defaultFitMode,
      showTelemetryCharts: _prefs.showTelemetryCharts,
    ),
  );

  Future<void> setShowTelemetryCharts(bool show) => update(
    frb_prefs.StudioAppPrefs(
      temperatureUnit: _prefs.temperatureUnit,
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
