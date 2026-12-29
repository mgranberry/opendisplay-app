import 'dart:async';

/// Minimal cancellable timer handle for [ForegroundMirrorScheduler] so unit
/// tests can drive deterministic fake clocks without real wall-clock timers.
abstract class MirrorTimerHandle {
  bool get isActive;
  void cancel();
}

class _DartMirrorTimer implements MirrorTimerHandle {
  _DartMirrorTimer(Duration delay, void Function() callback)
    : _timer = Timer(delay, callback);

  final Timer _timer;

  @override
  bool get isActive => _timer.isActive;

  @override
  void cancel() => _timer.cancel();
}

typedef MirrorTimerFactory = MirrorTimerHandle Function(
  Duration delay,
  void Function() callback,
);

/// Owns ONLY foreground visibility, one timer, burst debounce (1.2 s with 3 s
/// ceiling), and one outstanding run request (`OD-146`).
///
/// Excludes preview caches, tag selection, policy, and transport.
class ForegroundMirrorScheduler {
  ForegroundMirrorScheduler({
    required this.onRunRequested,
    this.isBusy,
    this.onHideReconcile,
    this.debounceDuration = const Duration(milliseconds: 1200),
    this.debounceCeiling = const Duration(seconds: 3),
    this.busyRetryDelay = const Duration(seconds: 3),
    DateTime Function()? clock,
    MirrorTimerFactory? timerFactory,
  }) : _clock = clock ?? DateTime.now,
       _timerFactory = timerFactory ?? _DartMirrorTimer.new;

  /// Invoked when the timer fires and the foreground app is visible and idle.
  /// Returns the next hard deadline delay in milliseconds (from completion),
  /// or `null` if no further scheduled wake is needed.
  final Future<int?> Function() onRunRequested;

  /// Optional predicate checked right before firing (e.g., BLE scan/upload busy).
  final bool Function()? isBusy;

  /// Invoked when the app transitions to hidden/paused after cancelling the
  /// foreground timer so native Android reconciles any pending work immediately.
  final void Function()? onHideReconcile;

  final Duration debounceDuration;
  final Duration debounceCeiling;
  final Duration busyRetryDelay;
  final DateTime Function() _clock;
  final MirrorTimerFactory _timerFactory;

  MirrorTimerHandle? _timer;
  DateTime? _scheduledFireAt;
  DateTime? _hardDeadlineAt;
  DateTime? _burstCeilingAt;

  bool _visible = true;
  bool _running = false;
  bool _rerunRequested = false;
  Duration? _rerunMinDelay;
  DateTime? _queuedDeadlineAt;
  bool _disposed = false;

  bool get isVisible => _visible;
  bool get isRunning => _running;
  bool get isDisposed => _disposed;
  bool get hasActiveTimer => _timer?.isActive ?? false;
  DateTime? get scheduledFireAt => _scheduledFireAt;

  /// Requests a debounced foreground run (default 1.2 s, capped at 3 s from
  /// the first burst trigger). Never postpones an earlier hard deadline!
  void requestDebounced({Duration? delay}) {
    if (_disposed || !_visible) return;
    final now = _clock();
    final requested = delay ?? debounceDuration;
    if (_running) {
      _rerunRequested = true;
      if (_rerunMinDelay == null || requested < _rerunMinDelay!) {
        _rerunMinDelay = requested;
      }
      return;
    }
    var effectiveDelay = requested;
    if (requested <= debounceCeiling) {
      _burstCeilingAt ??= now.add(debounceCeiling);
      final remToCeiling = _burstCeilingAt!.difference(now);
      if (remToCeiling <= Duration.zero) {
        effectiveDelay = Duration.zero;
      } else if (remToCeiling < effectiveDelay) {
        effectiveDelay = remToCeiling;
      }
    } else {
      _burstCeilingAt = null;
    }
    final desiredAt = now.add(effectiveDelay);
    // A newly requested debounce cannot postpone an earlier hard deadline!
    if (_hardDeadlineAt != null &&
        _scheduledFireAt != null &&
        !_hardDeadlineAt!.isAfter(desiredAt)) {
      return;
    }
    _armTimer(desiredAt, isHardDeadline: false);
  }

  /// Schedules a hard deadline (e.g., from Rust's committed `WakeupPlan`).
  /// Never replaces an already-armed earlier fire time with a later one.
  void scheduleHardDeadline(Duration delay) {
    if (_disposed || !_visible) return;
    final now = _clock();
    final clamped = delay.isNegative ? Duration.zero : delay;
    final targetAt = now.add(clamped);
    if (_running) {
      if (_queuedDeadlineAt == null || targetAt.isBefore(_queuedDeadlineAt!)) {
        _queuedDeadlineAt = targetAt;
      }
      return;
    }
    if (_hardDeadlineAt == null || targetAt.isBefore(_hardDeadlineAt!)) {
      _hardDeadlineAt = targetAt;
    }
    if (_scheduledFireAt == null || targetAt.isBefore(_scheduledFireAt!)) {
      _burstCeilingAt = null;
      _armTimer(targetAt, isHardDeadline: true);
    }
  }

  /// Transitions to hidden/paused: cancels the foreground timer and triggers
  /// native reconciliation so unimported or debounced demand survives handoff.
  void onHidden() {
    if (_disposed) return;
    _visible = false;
    _cancelTimer();
    onHideReconcile?.call();
  }

  /// Transitions to resumed: unconditionally reconciles even if the feed
  /// fingerprint did not change while backgrounded.
  void onResumed({Duration settleDelay = const Duration(milliseconds: 500)}) {
    if (_disposed) return;
    _visible = true;
    requestDebounced(delay: settleDelay);
  }

  void _armTimer(DateTime fireAt, {required bool isHardDeadline}) {
    _timer?.cancel();
    _scheduledFireAt = fireAt;
    if (isHardDeadline) {
      _hardDeadlineAt = fireAt;
    }
    final rem = fireAt.difference(_clock());
    final wait = rem.isNegative ? Duration.zero : rem;
    _timer = _timerFactory(wait, _onTimerFired);
  }

  void _cancelTimer() {
    _timer?.cancel();
    _timer = null;
    _scheduledFireAt = null;
    _hardDeadlineAt = null;
    _burstCeilingAt = null;
  }

  void _onTimerFired() {
    _timer = null;
    _scheduledFireAt = null;
    _hardDeadlineAt = null;
    _burstCeilingAt = null;
    if (_disposed || !_visible) return;
    if (_running) {
      _rerunRequested = true;
      return;
    }
    if (isBusy?.call() ?? false) {
      scheduleHardDeadline(busyRetryDelay);
      return;
    }
    unawaited(_executeRun());
  }

  Future<void> _executeRun() async {
    if (_disposed || !_visible || _running) return;
    _running = true;
    _rerunRequested = false;
    _rerunMinDelay = null;
    _queuedDeadlineAt = null;

    int? nextDelayMs;
    try {
      nextDelayMs = await onRunRequested();
    } catch (_) {
      nextDelayMs = null;
    } finally {
      _running = false;
    }
    if (_disposed) return;
    if (!_visible) {
      onHideReconcile?.call();
      return;
    }

    // Reconcile coalesced wake hints + committed deadline from the run.
    if (_rerunRequested) {
      _rerunRequested = false;
      final followUpDelay = _rerunMinDelay;
      _rerunMinDelay = null;
      final queued = _queuedDeadlineAt;
      _queuedDeadlineAt = null;
      if (queued != null) {
        final rem = queued.difference(_clock());
        scheduleHardDeadline(rem.isNegative ? Duration.zero : rem);
      }
      requestDebounced(delay: followUpDelay);
      return;
    }

    final queued = _queuedDeadlineAt;
    _queuedDeadlineAt = null;
    DateTime? soonest;
    if (queued != null) {
      soonest = queued;
    }
    if (nextDelayMs != null) {
      final candidate = _clock().add(
        Duration(milliseconds: nextDelayMs < 0 ? 0 : nextDelayMs),
      );
      if (soonest == null || candidate.isBefore(soonest)) {
        soonest = candidate;
      }
    }
    if (soonest != null) {
      final rem = soonest.difference(_clock());
      scheduleHardDeadline(rem.isNegative ? Duration.zero : rem);
    }
  }

  void dispose() {
    _disposed = true;
    _visible = false;
    _cancelTimer();
  }
}
