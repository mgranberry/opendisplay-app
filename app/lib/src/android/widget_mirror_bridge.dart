import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

/// Metadata for an installed Android home-screen widget provider.
@immutable
class InstalledWidgetProvider {
  const InstalledWidgetProvider({
    required this.provider,
    required this.packageName,
    required this.label,
    required this.minWidth,
    required this.minHeight,
  });

  final String provider;
  final String packageName;
  final String label;
  final int minWidth;
  final int minHeight;

  factory InstalledWidgetProvider.fromMap(Map<Object?, Object?> map) {
    return InstalledWidgetProvider(
      provider: (map['provider'] as String?) ?? '',
      packageName: (map['packageName'] as String?) ?? '',
      label: (map['label'] as String?) ?? 'Widget',
      minWidth: (map['minWidth'] as num?)?.toInt() ?? 0,
      minHeight: (map['minHeight'] as num?)?.toInt() ?? 0,
    );
  }
}

/// Metadata for a widget currently bound to OpenDisplay's `AppWidgetHost`.
@immutable
class BoundAndroidWidget {
  const BoundAndroidWidget({
    required this.appWidgetId,
    required this.label,
    required this.provider,
    required this.packageName,
  });

  final int appWidgetId;
  final String label;
  final String provider;
  final String packageName;

  factory BoundAndroidWidget.fromMap(Map<Object?, Object?> map) {
    return BoundAndroidWidget(
      appWidgetId: (map['appWidgetId'] as num?)?.toInt() ?? -1,
      label: (map['label'] as String?) ?? 'Widget',
      provider: (map['provider'] as String?) ?? '',
      packageName: (map['packageName'] as String?) ?? '',
    );
  }
}

/// Platform abstraction for Android `AppWidgetHost` widget mirroring.
abstract class WidgetMirrorDriver {
  Future<List<InstalledWidgetProvider>> listInstalledWidgets();
  Future<List<BoundAndroidWidget>> getBoundWidgets();
  Future<BoundAndroidWidget?> pickAndBindWidget({String? provider});
  Future<Uint8List?> captureWidgetSnapshot({
    required int appWidgetId,
    required int width,
    required int height,
    double scaleFactor = 1.0,
    double targetDensity = 0.0,
    String themeMode = 'light',
  });
  Future<void> removeWidget(int appWidgetId);
}

class MethodChannelWidgetMirrorDriver implements WidgetMirrorDriver {
  MethodChannelWidgetMirrorDriver({MethodChannel? methodChannel})
    : _methodChannel =
          methodChannel ??
          const MethodChannel('org.opendisplay.studio/widget_mirror');

  final MethodChannel _methodChannel;

  @override
  Future<List<InstalledWidgetProvider>> listInstalledWidgets() async {
    try {
      final raw = await _methodChannel.invokeMethod<List<Object?>>(
        'listInstalledWidgets',
      );
      if (raw == null) return const [];
      return raw
          .whereType<Map<Object?, Object?>>()
          .map(InstalledWidgetProvider.fromMap)
          .toList(growable: false);
    } on MissingPluginException {
      return const [];
    }
  }

  @override
  Future<List<BoundAndroidWidget>> getBoundWidgets() async {
    try {
      final raw = await _methodChannel.invokeMethod<List<Object?>>(
        'getBoundWidgets',
      );
      if (raw == null) return const [];
      return raw
          .whereType<Map<Object?, Object?>>()
          .map(BoundAndroidWidget.fromMap)
          .toList(growable: false);
    } on MissingPluginException {
      return const [];
    } on PlatformException {
      return const [];
    }
  }

  @override
  Future<BoundAndroidWidget?> pickAndBindWidget({String? provider}) async {
    try {
      final raw = await _methodChannel.invokeMethod<Map<Object?, Object?>>(
        'pickAndBindWidget',
        provider == null ? null : {'provider': provider},
      );
      if (raw == null) return null;
      return BoundAndroidWidget.fromMap(raw);
    } on MissingPluginException {
      return null;
    }
  }

  @override
  Future<Uint8List?> captureWidgetSnapshot({
    required int appWidgetId,
    required int width,
    required int height,
    double scaleFactor = 1.0,
    double targetDensity = 0.0,
    String themeMode = 'light',
  }) async {
    try {
      return await _methodChannel.invokeMethod<Uint8List>(
        'captureWidgetSnapshot',
        {
          'appWidgetId': appWidgetId,
          'width': width,
          'height': height,
          'scaleFactor': scaleFactor,
          'targetDensity': targetDensity,
          'themeMode': themeMode,
        },
      );
    } on MissingPluginException {
      return null;
    }
  }

  @override
  Future<void> removeWidget(int appWidgetId) async {
    try {
      await _methodChannel.invokeMethod<bool>('removeWidget', {
        'appWidgetId': appWidgetId,
      });
    } on MissingPluginException {
      // Non-Android / unit test host.
    } on PlatformException {
      // Best-effort cleanup.
    }
  }
}

/// Manages bound Android home-screen widgets and off-screen snapshot capture.
class WidgetMirrorController extends ChangeNotifier {
  WidgetMirrorController({required this.driver});

  final WidgetMirrorDriver driver;
  List<BoundAndroidWidget> _boundWidgets = const [];
  bool _capturing = false;
  bool _disposed = false;
  String? _lastError;

  List<BoundAndroidWidget> get boundWidgets => _boundWidgets;
  bool get isCapturing => _capturing;
  String? get lastError => _lastError;

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  Future<List<InstalledWidgetProvider>> listInstalledWidgets() async {
    _lastError = null;
    try {
      return await driver.listInstalledWidgets();
    } on PlatformException catch (err) {
      _lastError = err.message ?? err.code;
      _safeNotify();
      return const [];
    }
  }

  Future<void> refresh() async {
    final items = await driver.getBoundWidgets();
    if (_disposed) return;
    _boundWidgets = items;
    _safeNotify();
  }

  Future<BoundAndroidWidget?> pickAndBindWidget({String? provider}) async {
    _lastError = null;
    try {
      final added = await driver.pickAndBindWidget(provider: provider);
      if (_disposed) return null;
      if (added != null) {
        await refresh();
      }
      return added;
    } on PlatformException catch (err) {
      _lastError = err.message ?? err.code;
      _safeNotify();
      return null;
    }
  }

  Future<Uint8List?> captureSnapshot({
    required int appWidgetId,
    required int width,
    required int height,
    double scaleFactor = 1.0,
    double targetDensity = 0.0,
    String themeMode = 'light',
  }) async {
    _lastError = null;
    _capturing = true;
    _safeNotify();
    try {
      final png = await driver.captureWidgetSnapshot(
        appWidgetId: appWidgetId,
        width: width,
        height: height,
        scaleFactor: scaleFactor,
        targetDensity: targetDensity,
        themeMode: themeMode,
      );
      if (_disposed) return null;
      return png;
    } on PlatformException catch (err) {
      _lastError = err.message ?? err.code;
      return null;
    } finally {
      _capturing = false;
      _safeNotify();
    }
  }

  Future<void> removeWidget(int appWidgetId) async {
    await driver.removeWidget(appWidgetId);
    if (_disposed) return;
    await refresh();
  }

  @override
  void dispose() {
    _disposed = true;
    super.dispose();
  }
}
