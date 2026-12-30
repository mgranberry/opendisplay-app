import 'dart:async';

import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';

import '../ble/universal_ble_adapter.dart';
import '../mock/studio_mocks.dart';
import '../shell/studio_capabilities.dart';
import 'foreground_mirror_scheduler.dart';
import 'mirror_dispatcher.dart';
import 'mirror_layout_editor.dart';
import 'mirror_policy_editor.dart';
import 'mirror_preview_cache.dart';
import 'mirror_rules.dart';
import 'notification_mirror_bridge.dart';
import 'widget_layout_composer.dart';
import 'widget_mirror_bridge.dart';

/// Callback contract for querying Android background mirror scheduler status.
typedef BackgroundMirrorStatusQuery = Future<Map<String, Object?>?> Function();

/// Default MethodChannel implementation for background mirror status queries.
Future<Map<String, Object?>?> defaultQueryBackgroundMirrorStatus() async {
  const channel = MethodChannel('org.opendisplay.studio/device_store');
  try {
    final raw = await channel.invokeMethod<Map<Object?, Object?>>(
      'getBackgroundMirrorStatus',
    );
    if (raw == null) return null;
    return {
      for (final entry in raw.entries)
        if (entry.key is String) entry.key as String: entry.value,
    };
  } on MissingPluginException {
    return null;
  } on PlatformException {
    return null;
  }
}

/// Optional foreground mirror feature controller (`OD-147`, `OD-161`).
///
/// Only instantiated when [StudioCapabilities.hasAnyMirrorSource] is `true`.
/// Composes:
/// - [MirrorPolicyEditor] for policy hydration & optimistic-concurrency saves.
/// - [MirrorPreviewCache] for generation/privacy-fenced preview caches.
/// - [ForegroundMirrorScheduler] for serialized foreground delivery timing.
/// - Enabled platform source controllers (`NotificationMirrorController`,
///   `WidgetMirrorController`, `WidgetLayoutStore`) and `MirrorRuleStore`.
class AndroidMirrorFeature extends ChangeNotifier {
  AndroidMirrorFeature({
    required this.capabilities,
    required this.ble,
    required this.mocks,
    required this.resolveDimensions,
    required this.resolveDisplayMetrics,
    required this.onShowSnack,
    NotificationMirrorDriver Function()? createNotificationDriver,
    WidgetMirrorDriver Function()? createWidgetDriver,
    MirrorRuleStore? injectedRuleStore,
    MirrorRuleStore Function()? createRuleStore,
    BackgroundMirrorStatusQuery? queryBackgroundStatus,
    this.enableForegroundScheduler = true,
    this.foregroundWorkSignals,
    DateTime Function()? clock,
  }) : assert(capabilities.hasAnyMirrorSource),
       _queryBackgroundStatus =
           queryBackgroundStatus ?? defaultQueryBackgroundMirrorStatus,
       _clock = clock ?? DateTime.now {
    _ownsRuleStore = injectedRuleStore == null;
    ruleStore =
        injectedRuleStore ?? (createRuleStore?.call() ?? MirrorRuleStore());
    ruleStore.addListener(_onMirrorChanged);

    if (capabilities.notificationMirror) {
      notificationMirror = NotificationMirrorController(
        driver:
            createNotificationDriver?.call() ??
            MethodChannelNotificationMirrorDriver(),
      )..addListener(_onNotificationFeedChanged);
    }
    if (capabilities.widgetMirror) {
      widgetMirror = WidgetMirrorController(
        driver: createWidgetDriver?.call() ?? MethodChannelWidgetMirrorDriver(),
      )..addListener(_onMirrorChanged);
      widgetLayouts = WidgetLayoutStore(mirrorRuleStore: ruleStore)
        ..addListener(_onMirrorChanged);
    }

    _policyEditor = MirrorPolicyEditor(
      ruleStore: ruleStore,
      mocks: mocks,
      onChanged: _safeNotify,
    );

    _previews = MirrorPreviewCache(
      mocks: mocks,
      resolveDimensions: resolveDimensions,
      resolveDisplayMetrics: resolveDisplayMetrics,
      notificationMirror: () => notificationMirror,
      widgetMirror: () => widgetMirror,
      widgetLayouts: () => widgetLayouts,
      resolveActiveBoard: () => activeLayoutBoard(),
      onChanged: _safeNotify,
      onShowSnack: onShowSnack,
    );

    _layoutEditor = MirrorLayoutEditor(
      ble: ble,
      mocks: mocks,
      ruleStore: ruleStore,
      previews: _previews,
      widgetLayouts: () => widgetLayouts,
      resolveDimensions: resolveDimensions,
      onShowSnack: onShowSnack,
      onScheduleMirrorWork: scheduleMirrorWork,
      isDisposed: () => _disposed,
      isMirrorBusy: () => _autoMirrorBusy,
      setMirrorBusy: (v) => _autoMirrorBusy = v,
      clock: _clock,
    );

    _scheduler = ForegroundMirrorScheduler(
      onRunRequested: () async {
        final report = await runDueAutoMirrorRules();
        return report?.nextPendingDelayMs;
      },
      isBusy: () => ble.isScanning || ble.isProbing || ble.isUploading,
      onHideReconcile: () => unawaited(ruleStore.reconcileSchedule()),
      clock: _clock,
    );
  }

  final StudioCapabilities capabilities;
  final BleBridgeController ble;
  final StudioMockStore mocks;
  final ({int width, int height}) Function() resolveDimensions;
  final DisplayMetricsSpec Function() resolveDisplayMetrics;
  final void Function(String message) onShowSnack;
  final BackgroundMirrorStatusQuery _queryBackgroundStatus;
  final Stream<void>? foregroundWorkSignals;
  final bool enableForegroundScheduler;
  final DateTime Function() _clock;
  StreamSubscription<Object?>? _foregroundWorkSub;
  bool _pendingForegroundWorkSignal = false;

  late final MirrorRuleStore ruleStore;
  late final bool _ownsRuleStore;
  late final MirrorPolicyEditor _policyEditor;
  late final MirrorPreviewCache _previews;
  late final MirrorLayoutEditor _layoutEditor;
  late final ForegroundMirrorScheduler _scheduler;
  NotificationMirrorController? notificationMirror;
  WidgetMirrorController? widgetMirror;
  WidgetLayoutStore? widgetLayouts;

  Map<String, Object?> _bgMirrorStatus = const {};
  String _lastNotifSnapshotSig = '';
  bool _autoMirrorBusy = false;
  bool _isForeground = true;
  bool _disposed = false;
  bool _started = false;

  // Read-only view accessors for screens and tests.
  bool get isDisposed => _disposed;
  bool get hasActiveTimer => _scheduler.hasActiveTimer;
  bool get layoutRefreshing => _previews.layoutRefreshing;
  Map<String, Uint8List> get layoutItemPreviews => _previews.layoutItemPreviews;
  Map<String, Object?> get bgMirrorStatus => Map.unmodifiable(_bgMirrorStatus);
  Uint8List? get lastMirrorPreviewPng => _previews.lastMirrorPreviewPng;
  String? get lastMirrorPreviewLabel => _previews.lastMirrorPreviewLabel;
  String? get lastMirrorPreviewId => _previews.lastMirrorPreviewId;
  int get lastMirrorPreviewWidth => _previews.lastMirrorPreviewWidth;
  int get lastMirrorPreviewHeight => _previews.lastMirrorPreviewHeight;
  bool get lastMirrorPreviewIsNotification =>
      _previews.lastMirrorPreviewIsNotification;
  int get cachedNotifPreviewCount => _previews.cachedNotifPreviewCount;

  /// Subscribe-once startup hydration. Failures in mirror storage do not block
  /// Studio or Tags startup.
  void start() {
    if (_disposed || _started) return;
    _started = true;

    if (_ownsRuleStore) {
      unawaited(
        ruleStore
            .load()
            .then((_) async {
              if (_disposed) return;
              await _policyEditor.loadPersistedPolicy();
              if (widgetLayouts != null) {
                await widgetLayouts!.load();
                if (!_disposed && activeLayoutBoard().items.isNotEmpty) {
                  unawaited(refreshLayoutPreviews());
                }
              }
            })
            .catchError((Object _) {
              // Storage errors never block unrelated Studio screens.
            }),
      );
    } else {
      unawaited(_policyEditor.loadPersistedPolicy().catchError((Object _) {}));
      if (widgetLayouts != null) {
        unawaited(
          widgetLayouts!
              .load()
              .then((_) {
                if (!_disposed && activeLayoutBoard().items.isNotEmpty) {
                  unawaited(refreshLayoutPreviews());
                }
              })
              .catchError((Object _) {}),
        );
      }
    }

    unawaited(refreshBgMirrorStatus());
    if (notificationMirror != null) {
      unawaited(notificationMirror!.initialize());
    }
    if (widgetMirror != null) {
      unawaited(
        widgetMirror!
            .refresh()
            .then((_) => _pruneUnboundWidgetsFromBoards())
            .catchError((Object _) {}),
      );
    }

    if (enableForegroundScheduler) {
      final stream =
          foregroundWorkSignals ??
          const EventChannel('org.opendisplay.studio/mirror_work_events')
              .receiveBroadcastStream();
      try {
        _foregroundWorkSub = stream.listen(
          (_) => _onForegroundWorkAvailable(),
          onError: (_) {},
        );
      } on MissingPluginException {
        // Non-Android / unit test host without platform channel.
      }
    }

    // Let startup BLE discovery & initial notification burst settle first.
    scheduleMirrorWork(const Duration(seconds: 3));
  }

  void _onForegroundWorkAvailable() {
    if (_disposed || !enableForegroundScheduler) return;
    if (_autoMirrorBusy || !_isForeground) {
      _pendingForegroundWorkSignal = true;
      return;
    }
    scheduleMirrorWork(Duration.zero);
  }

  void onMocksChanged() {
    _policyEditor.onMocksChanged();
  }

  void onSelectedTagChanged() {
    if (_disposed) return;
    invalidateNotificationPreviews();
    if (widgetLayouts != null && activeLayoutBoard().items.isNotEmpty) {
      unawaited(refreshLayoutPreviews());
    }
  }

  void onDestinationSelected(StudioDestination dest) {
    if (_disposed) return;
    if ((dest == StudioDestination.widgets ||
            dest == StudioDestination.mirror) &&
        widgetLayouts != null &&
        activeLayoutBoard().items.isNotEmpty) {
      unawaited(refreshLayoutPreviews());
    }
  }

  void onLifecycleChanged(
    AppLifecycleState state, {
    required StudioDestination activeDestination,
  }) {
    if (_disposed) return;
    if (state == AppLifecycleState.paused ||
        state == AppLifecycleState.hidden ||
        state == AppLifecycleState.detached) {
      _isForeground = false;
      _scheduler.onHidden();
    } else if (state == AppLifecycleState.resumed) {
      _isForeground = true;
      _pendingForegroundWorkSignal = false;
      unawaited(ruleStore.load().catchError((Object _) {}));
      if (notificationMirror != null) {
        unawaited(notificationMirror!.refresh());
      }
      if (widgetMirror != null) {
        unawaited(widgetMirror!.refresh());
      }
      unawaited(refreshBgMirrorStatus());
      if (widgetLayouts != null &&
          activeLayoutBoard().items.isNotEmpty &&
          (activeDestination == StudioDestination.widgets ||
              activeDestination == StudioDestination.mirror)) {
        unawaited(refreshLayoutPreviews());
      }
      if (enableForegroundScheduler) {
        _scheduler.onResumed(settleDelay: const Duration(milliseconds: 500));
      }
    }
  }

  MirrorPolicy _currentMirrorPolicy() => MirrorPolicy(
    notificationsEnabled:
        capabilities.notificationMirror &&
        mocks.mirrorNotificationsEnabled &&
        (notificationMirror?.accessEnabled ?? false),
    widgetsEnabled: capabilities.widgetMirror && mocks.widgetMirrorEnabled,
    privacyFilter: mocks.privacyFilter,
  );

  /// Single serialized foreground scheduler hook (`OD-146`).
  void scheduleMirrorWork(Duration delay) {
    if (_disposed || !enableForegroundScheduler || !_isForeground) return;
    if (delay <= const Duration(seconds: 3)) {
      _scheduler.requestDebounced(delay: delay);
    } else {
      _scheduler.scheduleHardDeadline(delay);
    }
  }

  void stopForegroundMirrorTimers() {
    _scheduler.onHidden();
  }

  void clearMirrorPreview({bool onlyNotification = false}) {
    _previews.clearMirrorPreview(onlyNotification: onlyNotification);
  }

  void invalidateNotificationPreviews() {
    _previews.invalidateNotificationPreviews();
  }

  void invalidateWidgetPreviews() {
    _previews.invalidateWidgetPreviews();
  }

  void setNotificationsEnabled(bool enabled) {
    mocks.setMirrorNotificationsEnabled(enabled);
    if (!enabled) {
      invalidateNotificationPreviews();
    } else {
      _safeNotify();
    }
  }

  void setWidgetsEnabled(bool enabled) {
    mocks.setWidgetMirrorEnabled(enabled);
    if (!enabled) {
      invalidateWidgetPreviews();
    } else {
      _safeNotify();
    }
  }

  void setPrivacyFilter(MirrorPrivacyFilter filter) {
    mocks.setPrivacyFilter(filter);
    invalidateNotificationPreviews();
  }

  void _onMirrorChanged() {
    if (_disposed) return;
    _policyEditor.syncExternalCommitIfIdle();
    final notif = notificationMirror;
    if (notif != null && !notif.accessEnabled) {
      invalidateNotificationPreviews();
    } else {
      _safeNotify();
    }
    if (_isForeground &&
        ruleStore.isLoaded &&
        !_autoMirrorBusy &&
        !ble.isUploading &&
        (mocks.mirrorNotificationsEnabled || mocks.widgetMirrorEnabled) &&
        enableForegroundScheduler) {
      _scheduler.requestDebounced(delay: const Duration(milliseconds: 250));
    }
  }

  void _onNotificationFeedChanged() {
    if (_disposed) return;
    final notif = notificationMirror;
    if (notif == null) return;
    if (!notif.accessEnabled) {
      invalidateNotificationPreviews();
    } else {
      _safeNotify();
    }

    final sig = notif.notifications
        .map(
          (n) => n.contentFingerprint.isNotEmpty
              ? '${n.key}:${n.contentFingerprint}'
              : '${n.key}:${n.title}:${n.text}',
        )
        .join('|');
    if (sig == _lastNotifSnapshotSig) return;
    _lastNotifSnapshotSig = sig;

    final layouts = widgetLayouts;
    if (layouts != null) {
      final board = activeLayoutBoard();
      for (final item in board.items) {
        if (item.kind == LayoutItemKind.notification) {
          unawaited(refreshSingleLayoutItem(item));
        }
      }
    }

    scheduleMirrorWork(const Duration(milliseconds: 1200));
  }

  Future<void> refreshBgMirrorStatus() async {
    try {
      final raw = await _queryBackgroundStatus();
      if (_disposed || raw == null) return;
      _bgMirrorStatus = raw;
      _safeNotify();
    } catch (_) {
      // Ignore on unsupported host.
    }
  }

  Future<void> triggerBackgroundMirrorNow() async {
    if (ble.isUploading || _autoMirrorBusy) {
      onShowSnack('Transfer already in progress');
      return;
    }
    final enabled = ruleStore.rules.where(
      (r) => r.enabled && r.targetDeviceKeys.isNotEmpty,
    );
    if (enabled.isEmpty) {
      onShowSnack('No enabled auto-mirror rules');
      return;
    }
    onShowSnack('Sending enabled mirror rules now…');
    await runDueAutoMirrorRules(force: true);
  }

  Future<MirrorDispatchReport?> runDueAutoMirrorRules({
    bool force = false,
  }) async {
    if (_autoMirrorBusy || _disposed) return null;
    if (!force && (!_policyEditor.isHydrated || !ruleStore.isLoaded)) {
      return null;
    }
    _autoMirrorBusy = true;
    final tempLayouts = widgetLayouts == null
        ? WidgetLayoutStore(mirrorRuleStore: ruleStore)
        : null;
    try {
      if (ruleStore.usesRustEngine) {
        await ruleStore.importNativeDemandInbox();
        if (_disposed) return null;
      }
      final dispatcher = MirrorDispatcher(
        ble: ble,
        ruleStore: ruleStore,
        layoutStore: widgetLayouts ?? tempLayouts!,
        globalPrivacyFilter: mocks.privacyFilter,
        notificationsEnabled:
            capabilities.notificationMirror &&
            mocks.mirrorNotificationsEnabled &&
            (notificationMirror?.accessEnabled ?? false),
        widgetsEnabled: capabilities.widgetMirror && mocks.widgetMirrorEnabled,
        getLivePolicy: _currentMirrorPolicy,
        getCapturedNotifications: () async {
          if (_disposed) return const [];
          final mirror = notificationMirror;
          if (mirror == null) return const [];
          return mirror.fetchLiveNotifications();
        },
        getNotificationAssets: notificationMirror != null
            ? notificationMirror!.getAssets
            : (_) async => null,
        captureWidgetSnapshot: widgetMirror != null
            ? widgetMirror!.captureSnapshot
            : ({
                required int appWidgetId,
                required int width,
                required int height,
                double scaleFactor = 1.0,
                double targetDensity = 0.0,
              }) async => null,
        captureThemedWidgetSnapshot: widgetMirror?.captureSnapshot,
      );
      final report = await dispatcher.dispatchDue(
        force: force,
        trigger: force ? 'manual_mirror_now' : 'auto_mirror',
        shouldContinue: () => !_disposed && _isForeground,
      );
      final nextDelay = report.nextPendingDelayMs;
      if (nextDelay != null && !_disposed && enableForegroundScheduler) {
        _scheduler.scheduleHardDeadline(
          Duration(milliseconds: nextDelay + 250),
        );
      } else if (!_disposed &&
          enableForegroundScheduler &&
          ruleStore.rules.any(
            (r) =>
                r.enabled &&
                (r.kind == MirrorRuleKind.widget ||
                    r.kind == MirrorRuleKind.layout),
          )) {
        _scheduler.scheduleHardDeadline(const Duration(seconds: 60));
      }
      if (force && !_disposed) {
        onShowSnack(
          report.sent > 0
              ? 'Sent ${report.sent} mirror update(s)'
              : 'No matching content to send',
        );
      }
      return report;
    } finally {
      tempLayouts?.dispose();
      _autoMirrorBusy = false;
      if (_pendingForegroundWorkSignal && !_disposed && _isForeground) {
        _pendingForegroundWorkSignal = false;
        scheduleMirrorWork(Duration.zero);
      }
    }
  }

  String notifPreviewCacheKey(CapturedNotification item) =>
      _previews.notifPreviewCacheKey(item);

  Uint8List? cachedNotifPreview(CapturedNotification item) =>
      _previews.cachedNotifPreview(item);

  void ensureNotifCardPreview(CapturedNotification item) {
    _previews.ensureNotifCardPreview(item);
  }

  List<CapturedNotification> dedupedCapturedNotifications() {
    final notif = notificationMirror;
    if (notif == null) return const [];
    final seenPackages = <String>{};
    final out = <CapturedNotification>[];
    for (final n in notif.notifications) {
      if (!seenPackages.add(n.packageName)) continue;
      final best = CapturedNotification.selectBestForPackage(
        notif.notifications,
        n.packageName,
      );
      if (best != null) out.add(best);
    }
    return out;
  }

  Future<Uint8List?> previewCapturedNotification(
    CapturedNotification notification,
  ) => _previews.previewCapturedNotification(notification);

  Future<void> sendCapturedNotification(CapturedNotification notification) =>
      _layoutEditor.sendCapturedNotification(notification);

  Future<void> snapshotAndroidWidget(BoundAndroidWidget bound) =>
      _previews.snapshotAndroidWidget(bound);

  Future<void> removeBoundWidget(int appWidgetId) async {
    final wm = widgetMirror;
    if (_disposed || wm == null) return;
    _previews.invalidateRemovedWidget(appWidgetId);
    final layouts = widgetLayouts;
    if (layouts != null) {
      final idStr = appWidgetId.toString();
      for (final board in layouts.boards) {
        final hasTarget = board.items.any(
          (it) => it.kind == LayoutItemKind.widget && it.sourceId == idStr,
        );
        if (hasTarget) {
          final cleaned = board.copyWith(
            items: board.items
                .where(
                  (it) =>
                      !(it.kind == LayoutItemKind.widget &&
                          it.sourceId == idStr),
                )
                .toList(growable: false),
          );
          await _layoutEditor.saveLayoutBoard(cleaned);
        }
      }
    }
    await ruleStore.remove(MirrorRule.widgetId(appWidgetId));
    await wm.removeWidget(appWidgetId);
    _safeNotify();
    if (!_disposed &&
        widgetLayouts != null &&
        activeLayoutBoard().items.isNotEmpty) {
      unawaited(refreshLayoutPreviews());
    }
  }

  /// Removes any orphaned widget tiles whose Android `appWidgetId` is no
  /// longer bound (e.g. widgets deleted earlier or uninstalled apps), then
  /// refreshes layout previews if anything changed.
  Future<void> _pruneUnboundWidgetsFromBoards() async {
    final wm = widgetMirror;
    final layouts = widgetLayouts;
    if (_disposed || wm == null || layouts == null || !layouts.isLoaded) return;
    final validIds = wm.boundWidgets
        .map((w) => w.appWidgetId.toString())
        .toSet();
    var prunedAny = false;
    for (final board in layouts.boards) {
      final hasOrphan = board.items.any(
        (it) =>
            it.kind == LayoutItemKind.widget && !validIds.contains(it.sourceId),
      );
      if (hasOrphan) {
        final cleaned = board.copyWith(
          items: board.items
              .where(
                (it) =>
                    it.kind != LayoutItemKind.widget ||
                    validIds.contains(it.sourceId),
              )
              .toList(growable: false),
        );
        await _layoutEditor.saveLayoutBoard(cleaned);
        prunedAny = true;
      }
    }
    if (prunedAny && !_disposed && activeLayoutBoard().items.isNotEmpty) {
      unawaited(refreshLayoutPreviews());
    }
  }

  Future<void> refreshSingleLayoutItem(WidgetLayoutItem item) =>
      _previews.refreshSingleLayoutItem(item);

  Future<Uint8List?> renderLayoutPng(
    WidgetLayoutBoard board, {
    required int width,
    required int height,
    bool updatePreviewCache = false,
  }) => _previews.renderLayoutPng(
    board,
    width: width,
    height: height,
    updatePreviewCache: updatePreviewCache,
  );

  Future<void> refreshLayoutPreviews() => _previews.refreshLayoutPreviews();

  String? _activeLayoutDeviceKey;

  /// Active target display key for the multi-display Widget Dashboard (`OD-189`).
  String? get activeLayoutDeviceKey =>
      _activeLayoutDeviceKey ?? ble.selectedTag?.deviceKey;

  void setActiveLayoutDeviceKey(String? deviceKey) {
    if (_activeLayoutDeviceKey == deviceKey) return;
    _activeLayoutDeviceKey = deviceKey;
    _previews.invalidateLayoutCache();
    _safeNotify();
    if (widgetLayouts != null && activeLayoutBoard().items.isNotEmpty) {
      unawaited(_previews.refreshLayoutPreviews());
    }
  }

  /// Resolves pixel/physical metrics for [deviceKey] from cached BLE config,
  /// falling back to [resolveDisplayMetrics].
  DisplayMetricsSpec resolveMetricsForDevice(String? deviceKey) {
    if (deviceKey != null) {
      final cfg = ble.cachedConfigFor(deviceKey);
      if (cfg != null && cfg.panelWidth > 0 && cfg.panelHeight > 0) {
        return DisplayMetricsSpec(
          panelWidth: cfg.panelWidth,
          panelHeight: cfg.panelHeight,
          activeWidthMm: cfg.activeWidthMm,
          activeHeightMm: cfg.activeHeightMm,
          screenDiagonalTenthsInch: cfg.screenDiagonalTenthsInch,
        );
      }
    }
    return resolveDisplayMetrics();
  }

  /// Returns the per-display [WidgetLayoutBoard] for [activeLayoutDeviceKey],
  /// or [WidgetLayoutStore.defaultBoard] when no displays are known yet.
  WidgetLayoutBoard activeLayoutBoard() {
    final layouts = widgetLayouts;
    if (layouts == null) {
      return WidgetLayoutBoard(
        id: WidgetLayoutBoard.defaultId,
        name: 'Dashboard Layout',
        items: const [],
      );
    }
    final key = activeLayoutDeviceKey;
    if (key == null || key.isEmpty) {
      return layouts.defaultBoard;
    }
    final cfg = ble.cachedConfigFor(key);
    final metrics = resolveMetricsForDevice(key);
    return layouts.boardForDevice(
      key,
      name: ble.displayNameForKey(key),
      width: metrics.panelWidth,
      height: metrics.panelHeight,
      colorScheme: cfg?.colorSchemeWire,
    );
  }

  /// Copies the current active board onto [targetDeviceKey], proportionally
  /// snapping coordinates to the target display's launcher grid.
  Future<WidgetLayoutBoard?> copyActiveLayoutToDevice(
    String targetDeviceKey,
  ) async {
    final source = activeLayoutBoard();
    final cfg = ble.cachedConfigFor(targetDeviceKey);
    final metrics = resolveMetricsForDevice(targetDeviceKey);
    final remapped = source.remapForDisplay(
      targetDeviceKey: targetDeviceKey,
      targetName: ble.displayNameForKey(targetDeviceKey),
      targetWidth: metrics.panelWidth,
      targetHeight: metrics.panelHeight,
      targetColorScheme: cfg?.colorSchemeWire,
    );
    final saved = await saveLayoutBoard(remapped);
    setActiveLayoutDeviceKey(targetDeviceKey);
    onShowSnack('Copied ${remapped.items.length} item(s) to ${remapped.name}');
    return saved;
  }

  Future<WidgetLayoutBoard?> saveLayoutBoard(WidgetLayoutBoard board) =>
      _layoutEditor.saveLayoutBoard(board);

  Future<void> sendComposedLayout({WidgetLayoutBoard? board}) =>
      _layoutEditor.sendComposedLayout(board: board ?? activeLayoutBoard());

  Future<Uint8List?> renderRulePreviewOnDemand(MirrorRule rule) =>
      _previews.renderRulePreviewOnDemand(rule);

  Future<void> toggleNotificationAutoRule(
    CapturedNotification item,
    bool enable,
  ) => _layoutEditor.toggleNotificationAutoRule(item, enable);

  Future<void> toggleWidgetAutoRule(BoundAndroidWidget bound, bool enable) =>
      _layoutEditor.toggleWidgetAutoRule(bound, enable);

  Future<void> toggleLayoutAutoRule(bool enable, {WidgetLayoutBoard? board}) =>
      _layoutEditor.toggleLayoutAutoRule(
        enable,
        board: board ?? activeLayoutBoard(),
      );

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  @override
  void dispose() {
    _disposed = true;
    _foregroundWorkSub?.cancel();
    _foregroundWorkSub = null;
    _scheduler.dispose();
    _policyEditor.dispose();
    _previews.dispose();
    notificationMirror?.removeListener(_onNotificationFeedChanged);
    notificationMirror?.dispose();
    widgetMirror?.removeListener(_onMirrorChanged);
    widgetMirror?.dispose();
    ruleStore.removeListener(_onMirrorChanged);
    if (_ownsRuleStore) {
      ruleStore.dispose();
    }
    widgetLayouts?.removeListener(_onMirrorChanged);
    widgetLayouts?.dispose();
    super.dispose();
  }
}
