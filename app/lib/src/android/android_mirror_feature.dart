import 'dart:async';

import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';

import '../ble/universal_ble_adapter.dart';
import '../mock/studio_mocks.dart';
import '../shell/studio_capabilities.dart';
import '../widgets/mirror_rule_sheet.dart';
import 'foreground_mirror_scheduler.dart';
import 'mirror_dispatcher.dart';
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

/// Optional foreground mirror feature controller (`OD-147`).
///
/// Only instantiated when [StudioCapabilities.hasAnyMirrorSource] is `true`.
/// Owns:
/// - Only the enabled source controllers (`NotificationMirrorController`,
///   `WidgetMirrorController`, `WidgetLayoutStore`) and `MirrorRuleStore`.
/// - Screen-owned preview caches with generation/privacy/disposal fencing.
/// - Single serialized foreground mirror scheduler hook (ready for `OD-146`).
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
    this._foregroundWorkSignals,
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
        driver:
            createWidgetDriver?.call() ?? MethodChannelWidgetMirrorDriver(),
      )..addListener(_onMirrorChanged);
      widgetLayouts = WidgetLayoutStore(mirrorRuleStore: ruleStore)
        ..addListener(_onMirrorChanged);
    }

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
  final Stream<void>? _foregroundWorkSignals;
  final bool enableForegroundScheduler;
  final DateTime Function() _clock;
  StreamSubscription<Object?>? _foregroundWorkSub;
  bool _pendingForegroundWorkSignal = false;

  late final MirrorRuleStore ruleStore;
  late final bool _ownsRuleStore;
  NotificationMirrorController? notificationMirror;
  WidgetMirrorController? widgetMirror;
  WidgetLayoutStore? widgetLayouts;

  // Bounded screen-owned preview caches with strict generation fencing.
  static const int _maxCachedNotifPreviews = 32;
  final Map<String, Uint8List> _notifCardPreviews = {};
  final Set<String> _notifCardLoading = {};
  int _notifPreviewGeneration = 0;

  final Map<String, Uint8List> _layoutItemPreviews = {};
  final Map<String, int> _layoutItemPreviewGen = {};
  int _layoutPreviewSeq = 0;
  int _layoutCacheGeneration = 0;
  bool _layoutRefreshing = false;

  Uint8List? _lastMirrorPreviewPng;
  String? _lastMirrorPreviewLabel;
  String? _lastMirrorPreviewId;
  int _lastMirrorPreviewWidth = 0;
  int _lastMirrorPreviewHeight = 0;
  bool _lastMirrorPreviewIsNotification = false;
  int _mirrorPreviewGeneration = 0;

  Map<String, Object?> _bgMirrorStatus = const {};
  late final ForegroundMirrorScheduler _scheduler;
  String _lastNotifSnapshotSig = '';
  Map<String, String> _lastNotifSigByPackage = const {};
  bool _autoMirrorBusy = false;
  bool _isForeground = true;
  bool _policyHydrated = false;
  MirrorPolicy? _lastSavedPolicy;
  MirrorPolicy? _pendingPolicySave;
  MirrorPolicy? _queuedPolicySave;
  int _editorPolicyGeneration = 0;
  bool _disposed = false;
  bool _started = false;

  // Read-only view accessors for screens and tests.
  bool get isDisposed => _disposed;
  bool get hasActiveTimer => _scheduler.hasActiveTimer;
  bool get layoutRefreshing => _layoutRefreshing;
  Map<String, Uint8List> get layoutItemPreviews =>
      Map.unmodifiable(_layoutItemPreviews);
  Map<String, Object?> get bgMirrorStatus => Map.unmodifiable(_bgMirrorStatus);
  Uint8List? get lastMirrorPreviewPng => _lastMirrorPreviewPng;
  String? get lastMirrorPreviewLabel => _lastMirrorPreviewLabel;
  String? get lastMirrorPreviewId => _lastMirrorPreviewId;
  int get lastMirrorPreviewWidth => _lastMirrorPreviewWidth;
  int get lastMirrorPreviewHeight => _lastMirrorPreviewHeight;
  bool get lastMirrorPreviewIsNotification => _lastMirrorPreviewIsNotification;
  int get cachedNotifPreviewCount => _notifCardPreviews.length;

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
              await _loadPersistedMirrorPolicy();
              if (widgetLayouts != null) {
                await widgetLayouts!.load();
                if (!_disposed &&
                    widgetLayouts!.defaultBoard.items.isNotEmpty) {
                  unawaited(refreshLayoutPreviews());
                }
              }
            })
            .catchError((Object _) {
              // Storage errors never block unrelated Studio screens.
            }),
      );
    } else if (widgetLayouts != null) {
      unawaited(
        widgetLayouts!
            .load()
            .then((_) {
              if (!_disposed && widgetLayouts!.defaultBoard.items.isNotEmpty) {
                unawaited(refreshLayoutPreviews());
              }
            })
            .catchError((Object _) {}),
      );
    }

    unawaited(refreshBgMirrorStatus());
    if (notificationMirror != null) {
      unawaited(notificationMirror!.initialize());
    }
    if (widgetMirror != null) {
      unawaited(widgetMirror!.refresh());
    }

    if (enableForegroundScheduler) {
      final stream =
          _foregroundWorkSignals ??
          const EventChannel(
            'org.opendisplay.studio/mirror_work_events',
          ).receiveBroadcastStream();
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

  /// Called by parent when `StudioMockStore` changes so privacy/master-switch
  /// changes persist with captured optimistic concurrency and immediately
  /// invalidate sensitive previews (`OD-145` #1a).
  ///
  /// Serializes rapid consecutive edits from the same editor so each save
  /// advances `_editorPolicyGeneration` from its own acknowledged commit rather
  /// than firing two concurrent writes with the same base generation.
  void onMocksChanged() {
    if (_disposed || !_policyHydrated) return;
    final policy = MirrorPolicy(
      notificationsEnabled: mocks.mirrorNotificationsEnabled,
      widgetsEnabled: mocks.widgetMirrorEnabled,
      privacyFilter: mocks.privacyFilter,
      generation: _editorPolicyGeneration,
    );
    final latestTarget =
        _queuedPolicySave ?? _pendingPolicySave ?? _lastSavedPolicy;
    if (policy == latestTarget) return;

    if (_pendingPolicySave != null) {
      // Coalesce rapid follow-up edits until the in-flight save acknowledges
      // its new generation (never reuse the in-flight generation!).
      _queuedPolicySave = policy;
      return;
    }
    _startPolicySave(policy);
  }

  void _startPolicySave(MirrorPolicy policy) {
    _pendingPolicySave = policy;
    final expectedGen = _editorPolicyGeneration;
    unawaited(
      ruleStore
          .savePolicy(
            policy.copyWith(generation: expectedGen),
            expectedPolicyGeneration: expectedGen > 0 ? expectedGen : null,
          )
          .then((_) {
            if (_disposed) return;
            _editorPolicyGeneration = ruleStore.policyGeneration;
            _lastSavedPolicy = policy.copyWith(
              generation: _editorPolicyGeneration,
            );
            _pendingPolicySave = null;
            final next = _queuedPolicySave;
            _queuedPolicySave = null;
            if (next != null && next != _lastSavedPolicy) {
              _startPolicySave(next);
            }
          })
          .catchError((_) async {
            if (_disposed) return;
            _pendingPolicySave = null;
            _queuedPolicySave = null;
            await _loadPersistedMirrorPolicy();
          }),
    );
  }

  void onSelectedTagChanged() {
    if (_disposed) return;
    invalidateNotificationPreviews();
    if (widgetLayouts != null && widgetLayouts!.defaultBoard.items.isNotEmpty) {
      unawaited(refreshLayoutPreviews());
    }
  }

  void onDestinationSelected(StudioDestination dest) {
    if (_disposed) return;
    if ((dest == StudioDestination.widgets ||
            dest == StudioDestination.mirror) &&
        widgetLayouts != null &&
        widgetLayouts!.defaultBoard.items.isNotEmpty) {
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
      unawaited(ruleStore.load().catchError((Object _) {}));
      if (notificationMirror != null) {
        unawaited(notificationMirror!.refresh());
      }
      if (widgetMirror != null) {
        unawaited(widgetMirror!.refresh());
      }
      unawaited(refreshBgMirrorStatus());
      if (widgetLayouts != null &&
          widgetLayouts!.defaultBoard.items.isNotEmpty &&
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

  Future<void> _loadPersistedMirrorPolicy() async {
    final policy = await ruleStore.loadPolicy();
    if (_disposed) return;
    // Hydrate all policy fields silently in one step BEFORE arming _policyHydrated
    // so opening a preconfigured store emits zero policy writes (`OD-145` #1).
    mocks.hydrateMirrorPolicy(
      notificationsEnabled: policy.notificationsEnabled,
      widgetsEnabled: policy.widgetsEnabled,
      privacyFilter: policy.privacyFilter,
      notify: false,
    );
    _lastSavedPolicy = policy;
    _pendingPolicySave = null;
    _queuedPolicySave = null;
    _editorPolicyGeneration = policy.generation > 0
        ? policy.generation
        : ruleStore.policyGeneration;
    _policyHydrated = true;
    _safeNotify();
  }

  void clearMirrorPreview({bool onlyNotification = false}) {
    if (onlyNotification && !_lastMirrorPreviewIsNotification) return;
    _mirrorPreviewGeneration++;
    _lastMirrorPreviewPng = null;
    _lastMirrorPreviewLabel = null;
    _lastMirrorPreviewId = null;
    _lastMirrorPreviewWidth = 0;
    _lastMirrorPreviewHeight = 0;
    _lastMirrorPreviewIsNotification = false;
    _safeNotify();
  }

  /// Invalidates all cached and in-flight notification previews (e.g. on
  /// privacy downgrade, access revocation, or disable).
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
    _safeNotify();
  }

  /// Invalidates all cached and in-flight widget/layout previews when widget
  /// mirroring is disabled (`OD-147`).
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
    _safeNotify();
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
    if (_policyHydrated &&
        _pendingPolicySave == null &&
        ruleStore.usesRustEngine &&
        ruleStore.policyGeneration > 0 &&
        ruleStore.policyGeneration != _editorPolicyGeneration) {
      final committed = ruleStore.currentPolicy;
      mocks.hydrateMirrorPolicy(
        notificationsEnabled: committed.notificationsEnabled,
        widgetsEnabled: committed.widgetsEnabled,
        privacyFilter: committed.privacyFilter,
        notify: false,
      );
      _lastSavedPolicy = committed;
      _editorPolicyGeneration = ruleStore.policyGeneration;
    }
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
      final board = layouts.defaultBoard;
      for (final item in board.items) {
        if (item.kind == LayoutItemKind.notification) {
          unawaited(refreshSingleLayoutItem(item));
        }
      }
    }

    final nowMs = _clock().millisecondsSinceEpoch;
    final nextSigByPackage = <String, String>{};
    for (final n in notif.notifications) {
      final itemSig = n.contentFingerprint.isNotEmpty
          ? '${n.key}:${n.contentFingerprint}'
          : '${n.key}:${n.title}:${n.text}';
      final prev = nextSigByPackage[n.packageName];
      nextSigByPackage[n.packageName] =
          prev == null ? itemSig : '$prev|$itemSig';
    }
    final changedPackages = <String>{};
    for (final entry in nextSigByPackage.entries) {
      if (_lastNotifSigByPackage[entry.key] != entry.value) {
        changedPackages.add(entry.key);
      }
    }
    for (final prevPkg in _lastNotifSigByPackage.keys) {
      if (!nextSigByPackage.containsKey(prevPkg)) {
        changedPackages.add(prevPkg);
      }
    }
    _lastNotifSigByPackage = nextSigByPackage;

    if (!ruleStore.usesRustEngine) {
      for (final rule in ruleStore.rules) {
        if (!rule.enabled || rule.kind != MirrorRuleKind.notification) continue;
        if (!changedPackages.contains(rule.sourceId)) continue;
        final cooling = [
          for (final key in rule.targetDeviceKeys)
            if (rule.remainingCooldownMs(key, nowMs) > 0) key,
        ];
        if (cooling.isNotEmpty) {
          unawaited(ruleStore.markPending(rule.id, cooling));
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
    if (!force && (!_policyHydrated || !ruleStore.isLoaded)) return null;
    _autoMirrorBusy = true;
    final tempLayouts = widgetLayouts == null
        ? WidgetLayoutStore(mirrorRuleStore: ruleStore)
        : null;
    try {
      // Atomically import any durable native notification changes before
      // evaluating due rules (`OD-146`).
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

  String notifPreviewCacheKey(CapturedNotification item) {
    final dims = resolveDimensions();
    final filter = mocks.privacyFilter;
    return '${item.key}:${item.postTimeMs}:${filter.name}:${dims.width}x${dims.height}';
  }

  Uint8List? cachedNotifPreview(CapturedNotification item) =>
      _notifCardPreviews[notifPreviewCacheKey(item)];

  void ensureNotifCardPreview(CapturedNotification item) {
    final notif = notificationMirror;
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
        _safeNotify();
      } catch (_) {
        // Ignore transient render failure for one notification.
      } finally {
        _notifCardLoading.remove(cacheKey);
      }
    }());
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

  Future<void> previewCapturedNotification(
    CapturedNotification notification,
  ) async {
    final notif = notificationMirror;
    if (_disposed || notif == null) return;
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
          return;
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
        return;
      }
      _lastMirrorPreviewPng = png;
      _lastMirrorPreviewLabel = '${notification.appLabel} notification';
      _lastMirrorPreviewId =
          'notif-${notification.key.hashCode}-${notification.postTimeMs}';
      _lastMirrorPreviewWidth = dims.width;
      _lastMirrorPreviewHeight = dims.height;
      _lastMirrorPreviewIsNotification = true;
      _safeNotify();
      onShowSnack('Preview updated for ${notification.appLabel}');
    } catch (err) {
      if (_disposed || gen != _mirrorPreviewGeneration) return;
      onShowSnack('Failed to render notification: $err');
    }
  }

  Future<void> snapshotAndroidWidget(BoundAndroidWidget bound) async {
    final wm = widgetMirror;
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
    // Reject delayed snapshot if the widget was removed while capturing.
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
    _safeNotify();
    onShowSnack('Snapshot updated for ${bound.label}');
  }

  Future<void> removeBoundWidget(int appWidgetId) async {
    final wm = widgetMirror;
    if (_disposed || wm == null) return;
    // Invalidate in-flight and cached previews for this widget immediately.
    _layoutCacheGeneration++;
    _layoutItemPreviews.removeWhere((key, _) => key.startsWith('w-$appWidgetId-'));
    if (_lastMirrorPreviewId == 'widget-$appWidgetId') {
      clearMirrorPreview();
    } else {
      // Bump preview generation so any in-flight snapshot of this widget drops.
      _mirrorPreviewGeneration++;
    }
    await ruleStore.remove(MirrorRule.widgetId(appWidgetId));
    await wm.removeWidget(appWidgetId);
    _safeNotify();
  }

  Future<void> refreshSingleLayoutItem(WidgetLayoutItem item) async {
    if (_disposed) return;
    final gen = ++_layoutPreviewSeq;
    final cacheGen = _layoutCacheGeneration;
    final notifGen = _notifPreviewGeneration;
    _layoutItemPreviewGen[item.id] = gen;
    final metrics = resolveDisplayMetrics();
    final rect = item.pixelRect(metrics.panelWidth, metrics.panelHeight);
    Uint8List? snap;
    if (item.kind == LayoutItemKind.widget) {
      final wm = widgetMirror;
      final wid = int.tryParse(item.sourceId);
      if (wm == null || wid == null || !mocks.widgetMirrorEnabled) return;
      snap = await wm.captureSnapshot(
        appWidgetId: wid,
        width: rect.width,
        height: rect.height,
        scaleFactor: item.scaleFactor,
        targetDensity: metrics.effectiveDensity,
      );
      if (!mocks.widgetMirrorEnabled) return;
    } else {
      final notif = notificationMirror;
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
      }
      snap = await renderNotificationCardPng(
        match,
        width: rect.width,
        height: rect.height,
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
    _safeNotify();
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
        final wm = widgetMirror;
        final wid = int.tryParse(item.sourceId);
        if (wm == null || wid == null || !mocks.widgetMirrorEnabled) continue;
        snap = await wm.captureSnapshot(
          appWidgetId: wid,
          width: rect.width,
          height: rect.height,
          scaleFactor: item.scaleFactor,
          targetDensity: metrics.effectiveDensity,
        );
        if (!mocks.widgetMirrorEnabled) return null;
      } else {
        final notif = notificationMirror;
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
        snap = await renderNotificationCardPng(
          match,
          width: rect.width,
          height: rect.height,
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
    if (updatePreviewCache && !_disposed && cacheGen == _layoutCacheGeneration) {
      _layoutItemPreviews
        ..clear()
        ..addAll(itemPngs);
      _safeNotify();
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
    final layouts = widgetLayouts;
    if (_disposed || layouts == null || _layoutRefreshing) return;
    _layoutRefreshing = true;
    _safeNotify();
    try {
      final dims = resolveDimensions();
      await renderLayoutPng(
        layouts.defaultBoard,
        width: dims.width,
        height: dims.height,
        updatePreviewCache: true,
      );
    } finally {
      _layoutRefreshing = false;
      _safeNotify();
    }
  }

  Future<WidgetLayoutBoard?> saveLayoutBoard(WidgetLayoutBoard board) async {
    final layouts = widgetLayouts;
    if (_disposed || layouts == null) return null;
    _layoutCacheGeneration++;
    try {
      return await layouts.saveBoard(board);
    } catch (_) {
      if (!_disposed) {
        await layouts.load();
      }
      return null;
    }
  }

  Future<void> sendComposedLayout() async {
    final layouts = widgetLayouts;
    if (_disposed || layouts == null) return;
    final dims = resolveDimensions();
    final png = await renderLayoutPng(
      layouts.defaultBoard,
      width: dims.width,
      height: dims.height,
      updatePreviewCache: true,
    );
    if (_disposed || png == null || png.isEmpty) {
      onShowSnack('Could not render layout items');
      return;
    }
    _lastMirrorPreviewPng = png;
    _lastMirrorPreviewLabel = 'Composed Layout';
    _lastMirrorPreviewId = 'layout-${_clock().millisecondsSinceEpoch}';
    _lastMirrorPreviewWidth = dims.width;
    _lastMirrorPreviewHeight = dims.height;
    _lastMirrorPreviewIsNotification = false;
    _safeNotify();
    onShowSnack('Composed layout ready (${dims.width}×${dims.height} px)');
  }

  Future<Uint8List?> renderRulePreviewOnDemand(MirrorRule rule) async {
    final dims = resolveDimensions();
    if (rule.kind == MirrorRuleKind.notification) {
      final notif = notificationMirror;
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
      if (!_disposed && gen == _notifPreviewGeneration && notif.accessEnabled) {
        final cacheKey = notifPreviewCacheKey(match);
        _notifCardPreviews[cacheKey] = png;
        _safeNotify();
      }
      return png;
    }
    if (rule.kind == MirrorRuleKind.widget) {
      final wm = widgetMirror;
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
      final layouts = widgetLayouts;
      final board = layouts?.boardForId(rule.sourceId);
      if (board == null || board.items.isEmpty) return null;
      if (_layoutItemPreviews.isEmpty) {
        await refreshLayoutPreviews();
      }
      if (_layoutItemPreviews.isEmpty) return null;
      return composeLayoutPng(
        board,
        width: dims.width,
        height: dims.height,
        itemPngs: _layoutItemPreviews,
      );
    }
    return null;
  }

  Future<void> toggleNotificationAutoRule(
    CapturedNotification item,
    bool enable,
  ) async {
    final id = MirrorRule.notificationId(item.packageName);
    if (!enable) {
      await ruleStore.setEnabled(id, false);
      return;
    }
    final existing = ruleStore.ruleForId(id);
    final seedTargets = existing != null && existing.targetDeviceKeys.isNotEmpty
        ? existing.targetDeviceKeys
        : (ble.selectedTag != null
              ? [ble.selectedTag!.deviceKey]
              : const <String>[]);
    if (seedTargets.isEmpty) {
      onShowSnack('Select a target e-paper tag first');
      return;
    }
    final rule = (existing ??
            MirrorRule(
              id: id,
              kind: MirrorRuleKind.notification,
              sourceId: item.packageName,
              label: item.appLabel,
              targetDeviceKeys: seedTargets,
              minIntervalSeconds: 60,
              privacyFilter: mocks.privacyFilter,
              autoContrast: false,
            ))
        .copyWith(
          label: item.appLabel,
          targetDeviceKeys: seedTargets,
          enabled: true,
          privacyFilter: mocks.privacyFilter,
        );
    await ruleStore.upsert(rule);
    onShowSnack(
      'Auto-updating ${item.appLabel} → ${rule.targetDeviceKeys.length} tag(s) every ${formatMirrorInterval(rule.minIntervalSeconds)}',
    );
    scheduleMirrorWork(const Duration(milliseconds: 250));
  }

  Future<void> toggleWidgetAutoRule(
    BoundAndroidWidget bound,
    bool enable,
  ) async {
    final id = MirrorRule.widgetId(bound.appWidgetId);
    if (!enable) {
      await ruleStore.setEnabled(id, false);
      return;
    }
    final existing = ruleStore.ruleForId(id);
    final seedTargets = existing != null && existing.targetDeviceKeys.isNotEmpty
        ? existing.targetDeviceKeys
        : (ble.selectedTag != null
              ? [ble.selectedTag!.deviceKey]
              : const <String>[]);
    if (seedTargets.isEmpty) {
      onShowSnack('Select a target e-paper tag first');
      return;
    }
    final rule = (existing ??
            MirrorRule(
              id: id,
              kind: MirrorRuleKind.widget,
              sourceId: bound.appWidgetId.toString(),
              label: bound.label,
              targetDeviceKeys: seedTargets,
              minIntervalSeconds: 300,
              autoContrast: false,
            ))
        .copyWith(
          label: bound.label,
          targetDeviceKeys: seedTargets,
          enabled: true,
        );
    await ruleStore.upsert(rule);
    onShowSnack(
      'Auto-updating ${bound.label} → ${rule.targetDeviceKeys.length} tag(s) every ${formatMirrorInterval(rule.minIntervalSeconds)}',
    );
    scheduleMirrorWork(const Duration(milliseconds: 250));
  }

  Future<void> toggleLayoutAutoRule(bool enable) async {
    final layouts = widgetLayouts;
    if (layouts == null) return;
    final board = layouts.defaultBoard;
    final id = MirrorRule.layoutId(board.id);
    if (!enable) {
      await ruleStore.setEnabled(id, false);
      return;
    }
    final existing = ruleStore.ruleForId(id);
    final seedTargets = existing != null && existing.targetDeviceKeys.isNotEmpty
        ? existing.targetDeviceKeys
        : (ble.selectedTag != null
              ? [ble.selectedTag!.deviceKey]
              : const <String>[]);
    if (seedTargets.isEmpty) {
      onShowSnack('Select a target e-paper tag first');
      return;
    }
    final rule = (existing ??
            MirrorRule(
              id: id,
              kind: MirrorRuleKind.layout,
              sourceId: board.id,
              label: board.name,
              targetDeviceKeys: seedTargets,
              minIntervalSeconds: 300,
              autoContrast: false,
            ))
        .copyWith(
          label: board.name,
          targetDeviceKeys: seedTargets,
          enabled: true,
        );
    await layouts.saveBoard(board);
    await ruleStore.upsert(rule);
    onShowSnack(
      'Auto-updating layout → ${rule.targetDeviceKeys.length} tag(s) every ${formatMirrorInterval(rule.minIntervalSeconds)}',
    );
    scheduleMirrorWork(const Duration(milliseconds: 250));
  }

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
