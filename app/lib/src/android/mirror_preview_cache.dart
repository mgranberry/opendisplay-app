import 'dart:async';
import 'dart:typed_data';

import '../mock/studio_mocks.dart';
import '../widgets/error_formatter.dart';
import 'mirror_dispatcher.dart' show mostRestrictivePrivacy;
import 'mirror_rules.dart';
import 'notification_mirror_bridge.dart';
import 'widget_layout_composer.dart';
import 'widget_mirror_bridge.dart';

/// Single authoritative owner of screen-side notification, widget, and layout
/// preview caches with strict generation, privacy, and disposal fencing
/// (`OD-161`, `OD-147`).
///
/// Zero policy-persistence or scheduler dependencies.
class MirrorPreviewCache {
  MirrorPreviewCache({
    required this.mocks,
    required this.resolveDimensions,
    required this.resolveDisplayMetrics,
    required this.notificationMirror,
    required this.widgetMirror,
    required this.widgetLayouts,
    this.resolveActiveBoard,
    required this.onChanged,
    required this.onShowSnack,
  });

  static const int _maxCachedNotifPreviews = 32;

  final StudioMockStore mocks;
  final ({int width, int height}) Function() resolveDimensions;
  final DisplayMetricsSpec Function() resolveDisplayMetrics;
  final NotificationMirrorController? Function() notificationMirror;
  final WidgetMirrorController? Function() widgetMirror;
  final WidgetLayoutStore? Function() widgetLayouts;
  final WidgetLayoutBoard? Function()? resolveActiveBoard;
  final void Function() onChanged;
  final void Function(String message) onShowSnack;

  final Map<String, Uint8List> _notifCardPreviews = {};
  final Set<String> _notifCardLoading = {};
  int _notifPreviewGeneration = 0;

  final Map<String, Uint8List> _layoutItemPreviews = {};
  final Map<String, int> _layoutItemPreviewGen = {};
  int _layoutPreviewSeq = 0;
  int _layoutCacheGeneration = 0;
  bool _layoutRefreshing = false;
  bool _pendingLayoutRefresh = false;

  Uint8List? _lastMirrorPreviewPng;
  String? _lastMirrorPreviewLabel;
  String? _lastMirrorPreviewId;
  int _lastMirrorPreviewWidth = 0;
  int _lastMirrorPreviewHeight = 0;
  bool _lastMirrorPreviewIsNotification = false;
  int _mirrorPreviewGeneration = 0;
  bool _disposed = false;

  bool get layoutRefreshing => _layoutRefreshing;
  Map<String, Uint8List> get layoutItemPreviews =>
      Map.unmodifiable(_layoutItemPreviews);
  Uint8List? get lastMirrorPreviewPng => _lastMirrorPreviewPng;
  String? get lastMirrorPreviewLabel => _lastMirrorPreviewLabel;
  String? get lastMirrorPreviewId => _lastMirrorPreviewId;
  int get lastMirrorPreviewWidth => _lastMirrorPreviewWidth;
  int get lastMirrorPreviewHeight => _lastMirrorPreviewHeight;
  bool get lastMirrorPreviewIsNotification => _lastMirrorPreviewIsNotification;
  int get cachedNotifPreviewCount => _notifCardPreviews.length;

  void clearMirrorPreview({bool onlyNotification = false}) {
    if (onlyNotification && !_lastMirrorPreviewIsNotification) return;
    _mirrorPreviewGeneration++;
    _lastMirrorPreviewPng = null;
    _lastMirrorPreviewLabel = null;
    _lastMirrorPreviewId = null;
    _lastMirrorPreviewWidth = 0;
    _lastMirrorPreviewHeight = 0;
    _lastMirrorPreviewIsNotification = false;
    _notify();
  }

  void invalidateNotificationPreviews() {
    _notifPreviewGeneration++;
    _notifCardPreviews.clear();
    _notifCardLoading.clear();
    if (_lastMirrorPreviewIsNotification) {
      _mirrorPreviewGeneration++;
      _lastMirrorPreviewPng = null;
      _lastMirrorPreviewLabel = null;
      _lastMirrorPreviewId = null;
      _lastMirrorPreviewWidth = 0;
      _lastMirrorPreviewHeight = 0;
      _lastMirrorPreviewIsNotification = false;
    }
    _notify();
  }

  void invalidateWidgetPreviews() {
    _layoutCacheGeneration++;
    _layoutItemPreviews.clear();
    _layoutItemPreviewGen.clear();
    if (!_lastMirrorPreviewIsNotification) {
      _mirrorPreviewGeneration++;
      _lastMirrorPreviewPng = null;
      _lastMirrorPreviewLabel = null;
      _lastMirrorPreviewId = null;
      _lastMirrorPreviewWidth = 0;
      _lastMirrorPreviewHeight = 0;
    }
    _notify();
  }

  void invalidateLayoutCache() {
    _layoutCacheGeneration++;
  }

  void invalidateRemovedWidget(int appWidgetId) {
    _layoutCacheGeneration++;
    _layoutItemPreviews.removeWhere(
      (key, _) => key.startsWith('w-$appWidgetId-'),
    );
    if (_lastMirrorPreviewId == 'widget-$appWidgetId') {
      clearMirrorPreview();
    } else {
      _mirrorPreviewGeneration++;
    }
  }

  void setComposedLayoutPreview({
    required Uint8List png,
    required String id,
    required int width,
    required int height,
  }) {
    if (_disposed) return;
    _lastMirrorPreviewPng = png;
    _lastMirrorPreviewLabel = 'Composed Layout';
    _lastMirrorPreviewId = id;
    _lastMirrorPreviewWidth = width;
    _lastMirrorPreviewHeight = height;
    _lastMirrorPreviewIsNotification = false;
    _notify();
  }

  String notifPreviewCacheKey(CapturedNotification item) {
    final dims = resolveDimensions();
    final filter = mocks.privacyFilter;
    final rev = item.contentFingerprint.isNotEmpty
        ? item.contentFingerprint
        : '${item.postTimeMs}';
    return '${item.key}:$rev:${filter.name}:${dims.width}x${dims.height}';
  }

  Uint8List? cachedNotifPreview(CapturedNotification item) =>
      _notifCardPreviews[notifPreviewCacheKey(item)];

  void ensureNotifCardPreview(CapturedNotification item) {
    final notif = notificationMirror();
    if (_disposed || notif == null || !notif.accessEnabled) return;
    final cacheKey = notifPreviewCacheKey(item);
    if (_notifCardPreviews.containsKey(cacheKey) ||
        _notifCardLoading.contains(cacheKey)) {
      return;
    }
    final gen = _notifPreviewGeneration;
    final filter = mocks.privacyFilter;
    final dims = resolveDimensions();
    _notifCardLoading.add(cacheKey);
    unawaited(() async {
      try {
        NotificationAssets? assets;
        if (filter == MirrorPrivacyFilter.full &&
            (item.hasVisuals || item.hasLargeIcon)) {
          assets = await notif.getAssets(item.key);
          if (_disposed ||
              gen != _notifPreviewGeneration ||
              !notif.accessEnabled ||
              !mocks.mirrorNotificationsEnabled ||
              mocks.privacyFilter != filter) {
            return;
          }
        }
        final png = await renderNotificationCardPng(
          item,
          width: dims.width,
          height: dims.height,
          privacyFilter: filter,
          assets: assets,
        );
        if (_disposed ||
            gen != _notifPreviewGeneration ||
            !notif.accessEnabled ||
            !mocks.mirrorNotificationsEnabled ||
            mocks.privacyFilter != filter) {
          return;
        }
        if (_notifCardPreviews.length >= _maxCachedNotifPreviews) {
          _notifCardPreviews.remove(_notifCardPreviews.keys.first);
        }
        _notifCardPreviews[cacheKey] = png;
        _notify();
      } catch (_) {
        // Ignore transient render failure for one notification.
      } finally {
        _notifCardLoading.remove(cacheKey);
      }
    }());
  }

  Future<Uint8List?> previewCapturedNotification(
    CapturedNotification notification,
  ) async {
    final notif = notificationMirror();
    if (_disposed || notif == null) return null;
    final gen = ++_mirrorPreviewGeneration;
    final notifGen = _notifPreviewGeneration;
    final dims = resolveDimensions();
    final filter = mocks.privacyFilter;
    try {
      NotificationAssets? assets;
      if (filter == MirrorPrivacyFilter.full &&
          (notification.hasVisuals || notification.hasLargeIcon)) {
        assets = await notif.getAssets(notification.key);
        if (_disposed ||
            gen != _mirrorPreviewGeneration ||
            notifGen != _notifPreviewGeneration ||
            !notif.accessEnabled ||
            !mocks.mirrorNotificationsEnabled ||
            mocks.privacyFilter != filter) {
          return null;
        }
      }
      final png = await renderNotificationCardPng(
        notification,
        width: dims.width,
        height: dims.height,
        privacyFilter: filter,
        assets: assets,
      );
      if (_disposed ||
          gen != _mirrorPreviewGeneration ||
          notifGen != _notifPreviewGeneration ||
          !notif.accessEnabled ||
          !mocks.mirrorNotificationsEnabled ||
          mocks.privacyFilter != filter) {
        return null;
      }
      _lastMirrorPreviewPng = png;
      _lastMirrorPreviewLabel = '${notification.appLabel} notification';
      _lastMirrorPreviewId =
          'notif-${notification.key.hashCode}-${notification.postTimeMs}';
      _lastMirrorPreviewWidth = dims.width;
      _lastMirrorPreviewHeight = dims.height;
      _lastMirrorPreviewIsNotification = true;
      _notify();
      onShowSnack('Preview updated for ${notification.appLabel}');
      return png;
    } catch (err) {
      if (_disposed || gen != _mirrorPreviewGeneration) return null;
      onShowSnack(
        'Failed to render notification: ${formatStudioError(err, context: 'mirror.preview')}',
      );
      return null;
    }
  }

  Future<void> snapshotAndroidWidget(BoundAndroidWidget bound) async {
    final wm = widgetMirror();
    if (_disposed || wm == null || !mocks.widgetMirrorEnabled) return;
    final gen = ++_mirrorPreviewGeneration;
    final metrics = resolveDisplayMetrics();
    final png = await wm.captureSnapshot(
      appWidgetId: bound.appWidgetId,
      width: metrics.panelWidth,
      height: metrics.panelHeight,
      targetDensity: metrics.effectiveDensity,
    );
    if (_disposed ||
        gen != _mirrorPreviewGeneration ||
        !mocks.widgetMirrorEnabled) {
      return;
    }
    final stillBound = wm.boundWidgets.any(
      (w) => w.appWidgetId == bound.appWidgetId,
    );
    if (!stillBound) return;
    if (png == null || png.isEmpty) {
      final reason = wm.lastError;
      onShowSnack(
        reason == null
            ? 'Could not snapshot ${bound.label}'
            : 'Snapshot failed: $reason',
      );
      return;
    }
    _lastMirrorPreviewPng = png;
    _lastMirrorPreviewLabel = '${bound.label} snapshot';
    _lastMirrorPreviewId = 'widget-${bound.appWidgetId}';
    _lastMirrorPreviewWidth = metrics.panelWidth;
    _lastMirrorPreviewHeight = metrics.panelHeight;
    _lastMirrorPreviewIsNotification = false;
    _notify();
    onShowSnack('Snapshot updated for ${bound.label}');
  }

  Future<void> refreshSingleLayoutItem(WidgetLayoutItem item) async {
    if (_disposed) return;
    final gen = ++_layoutPreviewSeq;
    final cacheGen = _layoutCacheGeneration;
    final notifGen = _notifPreviewGeneration;
    _layoutItemPreviewGen[item.id] = gen;
    final baseMetrics = resolveDisplayMetrics();
    final activeBoard = resolveActiveBoard?.call();
    final metrics = activeBoard != null
        ? baseMetrics.rotated(activeBoard.rotationDeg)
        : baseMetrics;
    final rect = item.pixelRect(metrics.panelWidth, metrics.panelHeight);
    Uint8List? snap;
    if (item.kind == LayoutItemKind.widget) {
      final wm = widgetMirror();
      final wid = int.tryParse(item.sourceId);
      if (wm == null || wid == null || !mocks.widgetMirrorEnabled) return;
      snap = await wm.captureSnapshot(
        appWidgetId: wid,
        width: rect.width,
        height: rect.height,
        scaleFactor: item.scaleFactor,
        targetDensity: metrics.effectiveDensity,
        themeMode: item.themeMode.name,
      );
      if (!mocks.widgetMirrorEnabled) return;
    } else {
      final notif = notificationMirror();
      if (notif == null || !notif.accessEnabled) return;
      final match = CapturedNotification.selectBestForPackage(
        notif.notifications,
        item.sourceId,
      );
      if (match == null) return;
      final effectivePrivacy = mostRestrictivePrivacy(
        mocks.privacyFilter,
        item.privacyFilter,
      );
      NotificationAssets? assets;
      if (effectivePrivacy == MirrorPrivacyFilter.full &&
          (match.hasVisuals || match.hasLargeIcon)) {
        assets = await notif.getAssets(match.key);
        if (_disposed ||
            cacheGen != _layoutCacheGeneration ||
            notifGen != _notifPreviewGeneration) {
          return;
        }
      }
      snap = await renderNotificationPiecePng(
        match,
        width: rect.width,
        height: rect.height,
        pieceKind: item.pieceKind,
        textSlice: item.textSlice,
        privacyFilter: effectivePrivacy,
        assets: assets,
      );
    }
    if (_disposed || snap == null || snap.isEmpty) return;
    if (_layoutItemPreviewGen[item.id] != gen ||
        cacheGen != _layoutCacheGeneration) {
      return;
    }
    if (item.kind == LayoutItemKind.notification &&
        notifGen != _notifPreviewGeneration) {
      return;
    }
    _layoutItemPreviews[item.id] = snap;
    _notify();
  }

  Future<Uint8List?> renderLayoutPng(
    WidgetLayoutBoard board, {
    required int width,
    required int height,
    bool updatePreviewCache = false,
  }) async {
    if (_disposed || board.items.isEmpty) return null;
    final cacheGen = _layoutCacheGeneration;
    final notifGen = _notifPreviewGeneration;
    final metrics = resolveDisplayMetrics();
    final itemPngs = <String, Uint8List>{};
    for (final item in board.items) {
      final rect = item.pixelRect(width, height);
      Uint8List? snap;
      if (item.kind == LayoutItemKind.widget) {
        final wm = widgetMirror();
        final wid = int.tryParse(item.sourceId);
        if (wm == null || wid == null || !mocks.widgetMirrorEnabled) continue;
        snap = await wm.captureSnapshot(
          appWidgetId: wid,
          width: rect.width,
          height: rect.height,
          scaleFactor: item.scaleFactor,
          targetDensity: metrics.effectiveDensity,
          themeMode: item.themeMode.name,
        );
        if (!mocks.widgetMirrorEnabled) return null;
      } else {
        final notif = notificationMirror();
        if (notif == null || !notif.accessEnabled) continue;
        final match = CapturedNotification.selectBestForPackage(
          notif.notifications,
          item.sourceId,
        );
        if (match == null) continue;
        final effectivePrivacy = mostRestrictivePrivacy(
          mocks.privacyFilter,
          item.privacyFilter,
        );
        NotificationAssets? assets;
        if (effectivePrivacy == MirrorPrivacyFilter.full &&
            (match.hasVisuals || match.hasLargeIcon)) {
          assets = await notif.getAssets(match.key);
        }
        snap = await renderNotificationPiecePng(
          match,
          width: rect.width,
          height: rect.height,
          pieceKind: item.pieceKind,
          textSlice: item.textSlice,
          privacyFilter: effectivePrivacy,
          assets: assets,
        );
      }
      if (_disposed || cacheGen != _layoutCacheGeneration) return null;
      if (item.kind == LayoutItemKind.notification &&
          notifGen != _notifPreviewGeneration) {
        return null;
      }
      if (snap != null && snap.isNotEmpty) {
        itemPngs[item.id] = snap;
      }
    }
    if (updatePreviewCache &&
        !_disposed &&
        cacheGen == _layoutCacheGeneration) {
      _layoutItemPreviews
        ..clear()
        ..addAll(itemPngs);
      _notify();
    }
    if (itemPngs.isEmpty) return null;
    return composeLayoutPng(
      board,
      width: width,
      height: height,
      itemPngs: itemPngs,
    );
  }

  Future<void> refreshLayoutPreviews() async {
    final layouts = widgetLayouts();
    if (_disposed || layouts == null) return;
    if (_layoutRefreshing) {
      _pendingLayoutRefresh = true;
      return;
    }
    _layoutRefreshing = true;
    _notify();
    try {
      do {
        _pendingLayoutRefresh = false;
        final board = resolveActiveBoard?.call() ?? layouts.defaultBoard;
        final dims = resolveDimensions();
        final canvasDims = board.canvasDimensions(
          board.targetWidth ?? dims.width,
          board.targetHeight ?? dims.height,
        );
        await renderLayoutPng(
          board,
          width: canvasDims.width,
          height: canvasDims.height,
          updatePreviewCache: true,
        );
      } while (!_disposed && _pendingLayoutRefresh);
    } finally {
      _layoutRefreshing = false;
      _pendingLayoutRefresh = false;
      _notify();
    }
  }

  Future<Uint8List?> renderRulePreviewOnDemand(MirrorRule rule) async {
    final dims = resolveDimensions();
    if (rule.kind == MirrorRuleKind.notification) {
      final notif = notificationMirror();
      if (notif == null) return null;
      var match = CapturedNotification.selectBestForPackage(
        notif.notifications,
        rule.sourceId,
      );
      if (match == null && notif.accessEnabled) {
        await notif.refresh();
        if (_disposed) return null;
        match = CapturedNotification.selectBestForPackage(
          notif.notifications,
          rule.sourceId,
        );
      }
      if (match == null) return null;
      final filter = mostRestrictivePrivacy(
        mocks.privacyFilter,
        rule.privacyFilter,
      );
      final gen = _notifPreviewGeneration;
      NotificationAssets? assets;
      if (filter == MirrorPrivacyFilter.full &&
          (match.hasVisuals || match.hasLargeIcon)) {
        assets = await notif.getAssets(match.key);
      }
      final png = await renderNotificationCardPng(
        match,
        width: dims.width,
        height: dims.height,
        privacyFilter: filter,
        assets: assets,
      );
      if (!_disposed &&
          gen == _notifPreviewGeneration &&
          notif.accessEnabled &&
          mocks.mirrorNotificationsEnabled &&
          filter == mocks.privacyFilter &&
          resolveDimensions() == dims) {
        final cacheKey = notifPreviewCacheKey(match);
        if (!_notifCardPreviews.containsKey(cacheKey) &&
            _notifCardPreviews.length >= _maxCachedNotifPreviews) {
          _notifCardPreviews.remove(_notifCardPreviews.keys.first);
        }
        _notifCardPreviews[cacheKey] = png;
        _notify();
      }
      return png;
    }
    if (rule.kind == MirrorRuleKind.widget) {
      final wm = widgetMirror();
      final wid = int.tryParse(rule.sourceId);
      if (wm == null || wid == null) return null;
      final metrics = resolveDisplayMetrics();
      return wm.captureSnapshot(
        appWidgetId: wid,
        width: dims.width,
        height: dims.height,
        targetDensity: metrics.effectiveDensity,
      );
    }
    if (rule.kind == MirrorRuleKind.layout) {
      final layouts = widgetLayouts();
      final board = layouts?.boardForId(rule.sourceId);
      if (board == null || board.items.isEmpty) return null;
      return renderLayoutPng(
        board,
        width: board.targetWidth ?? dims.width,
        height: board.targetHeight ?? dims.height,
      );
    }
    return null;
  }

  void _notify() {
    if (!_disposed) {
      onChanged();
    }
  }

  void dispose() {
    _disposed = true;
    _notifPreviewGeneration++;
    _layoutCacheGeneration++;
    _mirrorPreviewGeneration++;
    _notifCardPreviews.clear();
    _notifCardLoading.clear();
    _layoutItemPreviews.clear();
    _layoutItemPreviewGen.clear();
    _lastMirrorPreviewPng = null;
    _lastMirrorPreviewLabel = null;
    _lastMirrorPreviewId = null;
  }
}
