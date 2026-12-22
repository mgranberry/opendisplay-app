import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter/widgets.dart';

import 'playlist_models.dart';
import 'playlist_scheduler.dart';
import 'playlist_transport.dart';

/// Minimal cancellable timer handle for [PlaylistRuntime] so tests can drive
/// deterministic clocks without real wall-clock timers (`OD-151`).
abstract class PlaylistTimerHandle {
  bool get isActive;
  void cancel();
}

class _DartPlaylistTimer implements PlaylistTimerHandle {
  _DartPlaylistTimer(Duration delay, void Function() callback)
    : _timer = Timer(delay, callback);

  final Timer _timer;

  @override
  bool get isActive => _timer.isActive;

  @override
  void cancel() => _timer.cancel();
}

typedef PlaylistTimerFactory =
    PlaylistTimerHandle Function(Duration delay, void Function() callback);

/// Studio runtime platforms supported by the portable gallery schedule runner
/// (`OD-151`).
enum StudioRuntimePlatform {
  web,
  ios,
  android,
  macos,
  windows,
  linux;

  /// Resolves the active Flutter runtime platform.
  static StudioRuntimePlatform current() {
    if (kIsWeb) return StudioRuntimePlatform.web;
    return switch (defaultTargetPlatform) {
      TargetPlatform.iOS => StudioRuntimePlatform.ios,
      TargetPlatform.android => StudioRuntimePlatform.android,
      TargetPlatform.macOS => StudioRuntimePlatform.macos,
      TargetPlatform.windows => StudioRuntimePlatform.windows,
      TargetPlatform.linux || TargetPlatform.fuchsia =>
        StudioRuntimePlatform.linux,
    };
  }

  String get displayName => switch (this) {
    StudioRuntimePlatform.web => 'Web',
    StudioRuntimePlatform.ios => 'iOS',
    StudioRuntimePlatform.android => 'Android',
    StudioRuntimePlatform.macos => 'macOS',
    StudioRuntimePlatform.windows => 'Windows',
    StudioRuntimePlatform.linux => 'Linux',
  };

  bool get isDesktop =>
      this == StudioRuntimePlatform.macos ||
      this == StudioRuntimePlatform.windows ||
      this == StudioRuntimePlatform.linux;
}

/// Physical or browser transport adapters available across Studio platforms.
enum PlaylistTransportKind {
  ble,
  webBluetooth,
  threadTcp,
  threadUdp,
  serialUsb,
}

/// Support level of a transport on a specific [StudioRuntimePlatform].
enum TransportSupportState {
  supported,
  foregroundOnly,
  unsupported,
}

/// Verification provenance so physical, simulator, and scripted send results
/// are never conflated (`OD-151`).
enum VerificationEvidenceKind {
  physical,
  simulator,
  scripted,
}

/// Describes whether one transport is supported on a platform and why it may
/// be restricted or unavailable.
@immutable
class PlatformTransportCapability {
  const PlatformTransportCapability({
    required this.kind,
    required this.label,
    required this.support,
    this.limitationReason,
  });

  final PlaylistTransportKind kind;
  final String label;
  final TransportSupportState support;
  final String? limitationReason;

  bool get isUsable => support != TransportSupportState.unsupported;
  bool get isUnsupported => support == TransportSupportState.unsupported;
}

/// Immutable capability card for running gallery schedules on a platform
/// (`OD-151`, `OD-147`).
@immutable
class PlaylistPlatformCapabilities {
  const PlaylistPlatformCapabilities({
    required this.platform,
    required this.androidMirrorAvailable,
    required this.supportsBackgroundScheduling,
    required this.backgroundLimitationSummary,
    required this.transports,
  });

  /// Canonical capability descriptor for [platform].
  factory PlaylistPlatformCapabilities.forPlatform(
    StudioRuntimePlatform platform, {
    bool? androidMirrorAvailable,
  }) {
    return switch (platform) {
      StudioRuntimePlatform.web => const PlaylistPlatformCapabilities(
        platform: StudioRuntimePlatform.web,
        androidMirrorAvailable: false,
        supportsBackgroundScheduling: false,
        backgroundLimitationSummary:
            'Web browsers suspend background tabs. Playlists advance on local '
            'timers while this tab is active and re-evaluate to one current '
            'slot on resume.',
        transports: [
          PlatformTransportCapability(
            kind: PlaylistTransportKind.webBluetooth,
            label: 'Web Bluetooth',
            support: TransportSupportState.foregroundOnly,
            limitationReason:
                'Requires an active foreground tab and browser Bluetooth permission.',
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.ble,
            label: 'Native BLE',
            support: TransportSupportState.unsupported,
            limitationReason:
                'Native BLE sockets are unavailable in browser sandboxes; use Web Bluetooth.',
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.threadTcp,
            label: 'Thread TCP',
            support: TransportSupportState.unsupported,
            limitationReason:
                'Raw TCP sockets are unavailable in browser sandboxes.',
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.threadUdp,
            label: 'Thread UDP',
            support: TransportSupportState.unsupported,
            limitationReason:
                'Raw UDP sockets are unavailable in browser sandboxes.',
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.serialUsb,
            label: 'USB Serial',
            support: TransportSupportState.unsupported,
            limitationReason:
                'USB Serial gallery transport is not enabled on Web.',
          ),
        ],
      ),
      StudioRuntimePlatform.ios => const PlaylistPlatformCapabilities(
        platform: StudioRuntimePlatform.ios,
        androidMirrorAvailable: false,
        supportsBackgroundScheduling: false,
        backgroundLimitationSummary:
            'iOS suspends app timers in the background. Playlists advance '
            'while OpenDisplay Studio is active in the foreground and skip '
            'missed slots to one current slot on resume.',
        transports: [
          PlatformTransportCapability(
            kind: PlaylistTransportKind.ble,
            label: 'CoreBluetooth BLE',
            support: TransportSupportState.foregroundOnly,
            limitationReason:
                'Scheduled playlist sends run while the app is foregrounded.',
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.threadTcp,
            label: 'Thread TCP',
            support: TransportSupportState.foregroundOnly,
            limitationReason:
                'Local network sockets suspend when iOS backgrounds the app.',
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.threadUdp,
            label: 'Thread UDP',
            support: TransportSupportState.foregroundOnly,
            limitationReason:
                'Local network sockets suspend when iOS backgrounds the app.',
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.serialUsb,
            label: 'USB Serial',
            support: TransportSupportState.unsupported,
            limitationReason:
                'iOS does not expose raw USB serial adapters to Studio.',
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.webBluetooth,
            label: 'Web Bluetooth',
            support: TransportSupportState.unsupported,
            limitationReason: 'Web Bluetooth is only used on Web.',
          ),
        ],
      ),
      StudioRuntimePlatform.android => PlaylistPlatformCapabilities(
        platform: StudioRuntimePlatform.android,
        androidMirrorAvailable: androidMirrorAvailable ?? true,
        supportsBackgroundScheduling: false,
        backgroundLimitationSummary:
            'Android foreground runtime executes playlist timers independently '
            'of notification and widget mirroring. Background execution when '
            'the app is suspended requires native background scheduling.',
        transports: const [
          PlatformTransportCapability(
            kind: PlaylistTransportKind.ble,
            label: 'Android BLE',
            support: TransportSupportState.supported,
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.threadTcp,
            label: 'Thread TCP',
            support: TransportSupportState.supported,
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.threadUdp,
            label: 'Thread UDP',
            support: TransportSupportState.supported,
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.serialUsb,
            label: 'USB Serial',
            support: TransportSupportState.supported,
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.webBluetooth,
            label: 'Web Bluetooth',
            support: TransportSupportState.unsupported,
            limitationReason: 'Use Android BLE instead of Web Bluetooth.',
          ),
        ],
      ),
      StudioRuntimePlatform.macos ||
      StudioRuntimePlatform.windows ||
      StudioRuntimePlatform.linux => PlaylistPlatformCapabilities(
        platform: platform,
        androidMirrorAvailable: false,
        supportsBackgroundScheduling: true,
        backgroundLimitationSummary:
            '${platform.displayName} schedules run while OpenDisplay Studio '
            'is open. System sleep or app exit suspends timers and re-evaluates '
            'to one current slot on wake.',
        transports: const [
          PlatformTransportCapability(
            kind: PlaylistTransportKind.ble,
            label: 'Desktop BLE',
            support: TransportSupportState.supported,
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.threadTcp,
            label: 'Thread TCP',
            support: TransportSupportState.supported,
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.threadUdp,
            label: 'Thread UDP',
            support: TransportSupportState.supported,
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.serialUsb,
            label: 'USB Serial',
            support: TransportSupportState.supported,
          ),
          PlatformTransportCapability(
            kind: PlaylistTransportKind.webBluetooth,
            label: 'Web Bluetooth',
            support: TransportSupportState.unsupported,
            limitationReason: 'Use Desktop BLE instead of Web Bluetooth.',
          ),
        ],
      ),
    };
  }

  factory PlaylistPlatformCapabilities.current({bool? androidMirrorAvailable}) =>
      PlaylistPlatformCapabilities.forPlatform(
        StudioRuntimePlatform.current(),
        androidMirrorAvailable: androidMirrorAvailable,
      );

  final StudioRuntimePlatform platform;
  final bool androidMirrorAvailable;
  final bool supportsBackgroundScheduling;
  final String backgroundLimitationSummary;
  final List<PlatformTransportCapability> transports;

  String get platformLabel => platform.displayName;

  List<PlatformTransportCapability> get supportedTransports => List.unmodifiable(
    transports.where((t) => t.isUsable),
  );

  List<PlatformTransportCapability> get unsupportedTransports =>
      List.unmodifiable(transports.where((t) => t.isUnsupported));

  bool get hasBackgroundLimitation => !supportsBackgroundScheduling;

  bool get hasUnsupportedTransports => unsupportedTransports.isNotEmpty;

  bool supportsTransport(PlaylistTransportKind kind) {
    for (final transport in transports) {
      if (transport.kind == kind) return transport.isUsable;
    }
    return false;
  }

  PlatformTransportCapability? transportOf(PlaylistTransportKind kind) {
    for (final transport in transports) {
      if (transport.kind == kind) return transport;
    }
    return null;
  }
}

/// Immutable verification record produced when a send runs through a
/// [PlatformAdapterPlaylistTransport] (`OD-151`).
///
/// Always tags [evidenceKind] so physical, simulator, and scripted results stay
/// strictly distinct.
@immutable
class PlatformSendVerificationRecord {
  const PlatformSendVerificationRecord({
    required this.platform,
    required this.transportKind,
    required this.evidenceKind,
    required this.targetId,
    required this.assetId,
    required this.slotId,
    required this.attemptId,
    required this.outcomeKind,
    required this.recordedAtUtc,
    this.detail,
  });

  final StudioRuntimePlatform platform;
  final PlaylistTransportKind transportKind;
  final VerificationEvidenceKind evidenceKind;
  final String targetId;
  final String assetId;
  final int slotId;
  final int attemptId;
  final TransportOutcomeKind outcomeKind;
  final DateTime recordedAtUtc;
  final String? detail;

  bool get isRefreshCompleted =>
      outcomeKind == TransportOutcomeKind.refreshCompleted;
}

/// Platform-aware [PlaylistTransport] adapter that validates transport support
/// against [PlaylistPlatformCapabilities] and records distinct physical,
/// simulator, or scripted verification evidence (`OD-151`).
class PlatformAdapterPlaylistTransport implements PlaylistTransport {
  PlatformAdapterPlaylistTransport({
    required this.capabilities,
    required this.transportKind,
    required this.evidenceKind,
    required PlaylistTransport delegate,
    required PlaylistClock clock,
  }) : _delegate = delegate, // ignore: prefer_initializing_formals
       _clock = clock; // ignore: prefer_initializing_formals

  final PlaylistPlatformCapabilities capabilities;
  final PlaylistTransportKind transportKind;
  final VerificationEvidenceKind evidenceKind;
  final PlaylistTransport _delegate;
  final PlaylistClock _clock;

  final List<PlatformSendVerificationRecord> _records = [];

  List<PlatformSendVerificationRecord> get verificationRecords =>
      List.unmodifiable(_records);

  List<PlatformSendVerificationRecord> recordsForEvidence(
    VerificationEvidenceKind kind,
  ) => List.unmodifiable(_records.where((r) => r.evidenceKind == kind));

  void clearRecords() => _records.clear();

  @override
  Future<TransportSendOutcome> send(PlaylistSendRequest request) async {
    final cap = capabilities.transportOf(transportKind);
    if (cap == null || cap.isUnsupported) {
      final reason =
          cap?.limitationReason ??
          'Transport ${transportKind.name} is unsupported on '
              '${capabilities.platformLabel}';
      final outcome = TransportSendOutcome.failed(reason);
      _records.add(
        PlatformSendVerificationRecord(
          platform: capabilities.platform,
          transportKind: transportKind,
          evidenceKind: evidenceKind,
          targetId: request.targetProfile.targetId,
          assetId: request.assetId,
          slotId: request.slotId,
          attemptId: request.attemptId,
          outcomeKind: outcome.kind,
          recordedAtUtc: _clock.nowUtc(),
          detail: reason,
        ),
      );
      return outcome;
    }

    final outcome = await _delegate.send(request);
    _records.add(
      PlatformSendVerificationRecord(
        platform: capabilities.platform,
        transportKind: transportKind,
        evidenceKind: evidenceKind,
        targetId: request.targetProfile.targetId,
        assetId: request.assetId,
        slotId: request.slotId,
        attemptId: request.attemptId,
        outcomeKind: outcome.kind,
        recordedAtUtc: _clock.nowUtc(),
        detail: outcome.message,
      ),
    );
    return outcome;
  }

  @override
  void cancel(int attemptId) {
    _delegate.cancel(attemptId);
  }
}

/// Platform lifecycle + independent timer runner for [PlaylistScheduler]
/// (`OD-151`).
///
/// Responsibilities (strictly bounded):
/// - Observe Flutter [AppLifecycleState] transitions via [WidgetsBindingObserver].
/// - Query the earliest `nextDeadlineUtc` across playing periodic lanes in
///   [PlaylistScheduler] and arm one independent [PlaylistTimerHandle].
/// - Re-evaluate [PlaylistScheduler.tick] on foreground resume so missed slots
///   collapse to at most one current slot without catch-up bursts.
/// - Notify UI listeners on playlist edits, manual selection, play/pause/next,
///   Send-now, timer wakes, and resume evaluations.
///
/// Explicitly excluded (owned solely by [PlaylistScheduler]):
/// - shuffle bags, ordered cursors, slot persistence, target state transitions,
///   retry/cooldown policy, and delivery history.
class PlaylistRuntime extends ChangeNotifier with WidgetsBindingObserver {
  PlaylistRuntime({
    required this.scheduler,
    required this.clock,
    required this.capabilities,
    this.adapterTransport,
    PlaylistTimerFactory? timerFactory,
    bool bindWidgetsLifecycle = false,
  }) : _timerFactory = timerFactory ?? _DartPlaylistTimer.new {
    if (bindWidgetsLifecycle) {
      attachWidgetsLifecycle();
    }
    _rearmTimer();
  }

  final PlaylistScheduler scheduler;
  final PlaylistClock clock;
  final PlaylistPlatformCapabilities capabilities;
  final PlatformAdapterPlaylistTransport? adapterTransport;
  final PlaylistTimerFactory _timerFactory;

  AppLifecycleState _lifecycleState = AppLifecycleState.resumed;
  PlaylistTimerHandle? _activeTimer;
  DateTime? _armedDeadlineUtc;
  bool _evaluating = false;
  bool _recheckRequested = false;
  bool _boundToWidgetsBinding = false;
  bool _disposed = false;
  int _timerWakeCount = 0;

  AppLifecycleState get lifecycleState => _lifecycleState;
  bool get isForegroundActive => _lifecycleState == AppLifecycleState.resumed;
  bool get hasActiveTimer => _activeTimer?.isActive ?? false;
  DateTime? get armedDeadlineUtc => _armedDeadlineUtc;
  bool get isDisposed => _disposed;
  bool get isBoundToWidgetsLifecycle => _boundToWidgetsBinding;
  int get timerWakeCount => _timerWakeCount;

  List<PlatformSendVerificationRecord> get verificationRecords =>
      adapterTransport?.verificationRecords ?? const [];

  /// Registers this runtime with [WidgetsBinding.instance] to receive
  /// [didChangeAppLifecycleState] callbacks.
  void attachWidgetsLifecycle() {
    if (_disposed || _boundToWidgetsBinding) return;
    WidgetsBinding.instance.addObserver(this);
    _boundToWidgetsBinding = true;
  }

  /// Unregisters this runtime from [WidgetsBinding.instance].
  void detachWidgetsLifecycle() {
    if (!_boundToWidgetsBinding) return;
    WidgetsBinding.instance.removeObserver(this);
    _boundToWidgetsBinding = false;
  }

  /// Computes the earliest scheduled deadline across all playing periodic lanes
  /// without inspecting or mutating shuffle, target, or cooldown state.
  DateTime? computeEarliestDeadlineUtc() {
    DateTime? earliest;
    for (final lane in scheduler.lanes.values) {
      if (lane.status != PlaylistRunState.playing) continue;
      final playlist = scheduler.playlistOf(lane.playlistId);
      if (playlist == null ||
          playlist.playbackMode == PlaylistPlaybackMode.manual) {
        continue;
      }
      final deadline = lane.nextDeadlineUtc;
      if (deadline == null) continue;
      if (earliest == null || deadline.isBefore(earliest)) {
        earliest = deadline;
      }
    }
    return earliest;
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    unawaited(handleLifecycleState(state));
  }

  /// Handles an explicit app lifecycle transition.
  ///
  /// When leaving [AppLifecycleState.resumed], cancels the local foreground
  /// timer so suspended platforms (Web, iOS, Android foreground) do not drift.
  /// On returning to [AppLifecycleState.resumed], immediately re-evaluates
  /// [PlaylistScheduler.tick] and re-arms the earliest next deadline.
  Future<void> handleLifecycleState(AppLifecycleState state) async {
    if (_disposed) return;
    final previous = _lifecycleState;
    _lifecycleState = state;

    if (state == AppLifecycleState.resumed) {
      await evaluateNow();
      return;
    }

    if (previous == AppLifecycleState.resumed || _activeTimer != null) {
      _cancelTimer();
      notifyListeners();
    }
  }

  /// Evaluates [PlaylistScheduler.tick] immediately and re-arms the timer for
  /// the earliest remaining deadline.
  Future<void> evaluateNow() async {
    if (_disposed) return;
    if (_evaluating) {
      _recheckRequested = true;
      return;
    }

    _evaluating = true;
    try {
      do {
        _recheckRequested = false;
        await scheduler.tick();
      } while (_recheckRequested && !_disposed);
    } finally {
      _evaluating = false;
    }

    if (_disposed) return;
    _rearmTimer();
    notifyListeners();
  }

  // ---------------------------------------------------------------------------
  // Forwarding controls: delegate policy to PlaylistScheduler, then re-arm.
  // ---------------------------------------------------------------------------

  void registerPlaylist(PlaylistDefinition playlist) {
    if (_disposed) return;
    scheduler.registerPlaylist(playlist);
    _rearmTimer();
    notifyListeners();
  }

  void updatePlaylist(PlaylistDefinition updated) {
    if (_disposed) return;
    scheduler.updatePlaylist(updated);
    _rearmTimer();
    notifyListeners();
  }

  void removePlaylist(String playlistId) {
    if (_disposed) return;
    scheduler.removePlaylist(playlistId);
    _rearmTimer();
    notifyListeners();
  }

  void selectAsset(String playlistId, String assetId, {String? targetId}) {
    if (_disposed) return;
    scheduler.selectAsset(playlistId, assetId, targetId: targetId);
    notifyListeners();
  }

  Future<void> play(
    String playlistId, {
    String? targetId,
    bool triggerImmediately = false,
  }) async {
    if (_disposed) return;
    await scheduler.play(
      playlistId,
      targetId: targetId,
      triggerImmediately: triggerImmediately,
    );
    if (_disposed) return;
    _rearmTimer();
    notifyListeners();
  }

  void pause(String playlistId, {String? targetId}) {
    if (_disposed) return;
    scheduler.pause(playlistId, targetId: targetId);
    _rearmTimer();
    notifyListeners();
  }

  void cancelActiveSend(String playlistId, {String? targetId}) {
    if (_disposed) return;
    scheduler.cancelActiveSend(playlistId, targetId: targetId);
    _rearmTimer();
    notifyListeners();
  }

  Future<void> next(
    String playlistId, {
    String? targetId,
    bool? resetSchedule,
  }) async {
    if (_disposed) return;
    await scheduler.next(
      playlistId,
      targetId: targetId,
      resetSchedule: resetSchedule,
    );
    if (_disposed) return;
    _rearmTimer();
    notifyListeners();
  }

  Future<void> sendNow(
    String playlistId, {
    String? assetId,
    String? targetId,
    bool? resetSchedule,
  }) async {
    if (_disposed) return;
    await scheduler.sendNow(
      playlistId,
      assetId: assetId,
      targetId: targetId,
      resetSchedule: resetSchedule,
    );
    if (_disposed) return;
    _rearmTimer();
    notifyListeners();
  }

  Future<void> retryPending({String? playlistId, String? targetId}) async {
    if (_disposed) return;
    await scheduler.retryPending(playlistId: playlistId, targetId: targetId);
    if (_disposed) return;
    _rearmTimer();
    notifyListeners();
  }

  // ---------------------------------------------------------------------------
  // Independent timer management (zero shuffle/target/cooldown logic)
  // ---------------------------------------------------------------------------

  void _rearmTimer() {
    _cancelTimer();
    if (_disposed || !isForegroundActive) return;

    final earliest = computeEarliestDeadlineUtc();
    if (earliest == null) return;

    final remaining = earliest.difference(clock.nowUtc());
    final wait = remaining.isNegative ? Duration.zero : remaining;
    _armedDeadlineUtc = earliest;
    _activeTimer = _timerFactory(wait, _onTimerFired);
  }

  void _cancelTimer() {
    _activeTimer?.cancel();
    _activeTimer = null;
    _armedDeadlineUtc = null;
  }

  void _onTimerFired() {
    _activeTimer = null;
    _armedDeadlineUtc = null;
    if (_disposed || !isForegroundActive) return;
    _timerWakeCount++;
    unawaited(evaluateNow());
  }

  @override
  void dispose() {
    _disposed = true;
    detachWidgetsLifecycle();
    _cancelTimer();
    super.dispose();
  }
}
