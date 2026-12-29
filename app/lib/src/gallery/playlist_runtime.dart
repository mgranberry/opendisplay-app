import 'dart:async';

import 'package:flutter/widgets.dart';

import '../platform/studio_platform_config.dart';
import 'gallery_settings.dart';
import 'playlist_models.dart';
import 'playlist_scheduler.dart';
import 'playlist_transport.dart';

export '../platform/studio_platform_config.dart'
    show
        PlatformTransportCapability,
        PlaylistTransportKind,
        StudioPlatformConfig,
        StudioRuntimePlatform,
        TransportSupportState;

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

typedef PlaylistTimerFactory = PlaylistTimerHandle Function(
  Duration delay,
  void Function() callback,
);

/// Verification provenance so physical, simulator, and scripted send results
/// are never conflated (`OD-151`).
enum VerificationEvidenceKind { physical, simulator, scripted }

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
/// against [StudioPlatformConfig] and records distinct physical,
/// simulator, or scripted verification evidence (`OD-151`).
class PlatformAdapterPlaylistTransport implements PlaylistTransport {
  PlatformAdapterPlaylistTransport({
    required this.capabilities,
    required this.transportKind,
    required this.evidenceKind,
    required PlaylistTransport delegate,
    required PlaylistClock clock,
    PlaylistTransportKind Function(PlaylistSendRequest request)?
    resolveTransportKind,
  }) : _delegate = delegate, // ignore: prefer_initializing_formals
       _clock = clock, // ignore: prefer_initializing_formals
       // ignore: prefer_initializing_formals
       _resolveTransportKind = resolveTransportKind;

  final StudioPlatformConfig capabilities;
  final PlaylistTransportKind transportKind;
  final VerificationEvidenceKind evidenceKind;
  final PlaylistTransport _delegate;
  final PlaylistClock _clock;
  final PlaylistTransportKind Function(PlaylistSendRequest request)?
  _resolveTransportKind;

  final List<PlatformSendVerificationRecord> _records = [];

  List<PlatformSendVerificationRecord> get verificationRecords =>
      List.unmodifiable(_records);

  List<PlatformSendVerificationRecord> recordsForEvidence(
    VerificationEvidenceKind kind,
  ) => List.unmodifiable(_records.where((r) => r.evidenceKind == kind));

  void clearRecords() => _records.clear();

  VerificationEvidenceKind _effectiveEvidence({
    required bool observedSimulatedOrLoopback,
  }) {
    if (capabilities.isSimulator ||
        evidenceKind == VerificationEvidenceKind.simulator) {
      return VerificationEvidenceKind.simulator;
    }
    if (evidenceKind == VerificationEvidenceKind.scripted ||
        observedSimulatedOrLoopback) {
      return VerificationEvidenceKind.scripted;
    }
    return VerificationEvidenceKind.physical;
  }

  @override
  Future<TransportSendOutcome> send(PlaylistSendRequest request) async {
    final preSendKind = _resolveTransportKind?.call(request) ?? transportKind;
    final cap = capabilities.transportOf(preSendKind);
    if (cap == null || cap.isUnsupported) {
      final reason =
          cap?.limitationReason ??
          'Transport ${preSendKind.name} is unsupported on '
              '${capabilities.platformLabel}';
      final outcome = TransportSendOutcome.failed(reason);
      _records.add(
        PlatformSendVerificationRecord(
          platform: capabilities.platform,
          transportKind: preSendKind,
          evidenceKind: _effectiveEvidence(observedSimulatedOrLoopback: false),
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
    final obs = _delegate is PlaylistDelegateSendObservation
        ? (_delegate as PlaylistDelegateSendObservation).takeSendObservation(
            request.attemptId,
          )
        : null;
    final recordedTransportKind = obs?.actualTransport ?? preSendKind;
    final recordedEvidence = _effectiveEvidence(
      observedSimulatedOrLoopback: obs?.simulatedOrLoopback ?? false,
    );
    _records.add(
      PlatformSendVerificationRecord(
        platform: capabilities.platform,
        transportKind: recordedTransportKind,
        evidenceKind: recordedEvidence,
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
  final StudioPlatformConfig capabilities;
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

  /// Registers or updates [profile] in [scheduler] and notifies UI listeners
  /// when display metadata or capabilities changed.
  bool registerTargetProfile(TargetDisplayProfile profile) {
    if (_disposed) return false;
    final changed = scheduler.registerTargetProfile(profile);
    if (changed) {
      notifyListeners();
    }
    return changed;
  }

  /// Synchronizes a batch of [TargetDisplayProfile]s and notifies listeners
  /// once if any display was added or updated.
  bool syncTargetProfiles(Iterable<TargetDisplayProfile> profiles) {
    if (_disposed) return false;
    var changed = false;
    for (final profile in profiles) {
      if (scheduler.registerTargetProfile(profile)) {
        changed = true;
      }
    }
    if (changed) {
      notifyListeners();
    }
    return changed;
  }

  void removeAsset(String playlistId, String assetId) {
    if (_disposed) return;
    scheduler.removeAsset(playlistId, assetId);
    _rearmTimer();
    notifyListeners();
  }

  void reorderAsset(String playlistId, int oldIndex, int newIndex) {
    if (_disposed) return;
    scheduler.reorderAsset(playlistId, oldIndex, newIndex);
    notifyListeners();
  }

  /// Reloads persisted playlists and lanes from [scheduler]'s state store
  /// (e.g. after rebinding to Android's durable `filesDir`).
  void reloadFromStore() {
    if (_disposed) return;
    scheduler.restore();
    _rearmTimer();
    notifyListeners();
  }

  /// Persists the current scheduler snapshot immediately.
  void persistNow() {
    if (_disposed) return;
    scheduler.persistNow();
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
