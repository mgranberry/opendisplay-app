import 'dart:async';

/// Pure connection/disconnection state tracker for a single BLE attempt (`B1`, `OD-160`).
///
/// Tracks ONLY connection sequence and closure invariants — zero I/O, zero
/// timers, and zero knowledge of leases, jobs, or routes. All state mutations
/// flow through explicit transition methods; fields are library-private.
class BleCloseTracker {
  bool _connectTerminal = true;
  bool _connectSucceeded = false;
  bool _connectionObserved = false;
  bool _countedConnectSuccessWithoutEvent = false;
  bool _isConnected = false;
  bool _closeObserved = false;
  int _connectSeq = 0;
  Completer<void>? _teardownWake;

  bool get connectTerminal => _connectTerminal;
  bool get connectSucceeded => _connectSucceeded;
  bool get connectionObserved => _connectionObserved;
  bool get isConnected => _isConnected;
  bool get closeObserved => _closeObserved;
  int get connectSeq => _connectSeq;

  /// True while a live connection or a successful `connect()` has not yet been
  /// closed by a correlated `false` connection event (`B1`).
  bool get needsClose => _isConnected || (_connectSucceeded && !_closeObserved);

  /// Records that a platform `connect()` call has started and is in flight.
  void onConnectStarted() {
    _connectTerminal = false;
  }

  /// Records that the in-flight `connect()` future resolved successfully.
  ///
  /// If the platform driver has not emitted a separate `connectionStream(true)`
  /// event yet (`!_connectionObserved`), advances `_connectSeq` so a teardown
  /// loop whose `initialDisconnect` settled before `connect()` finished issues
  /// a follow-up `disconnect()` instead of hanging on `_armWake()`.
  void onConnectSucceeded() {
    _connectTerminal = true;
    _connectSucceeded = true;
    if (!_closeObserved &&
        !_connectionObserved &&
        !_countedConnectSuccessWithoutEvent) {
      _connectSeq += 1;
      _countedConnectSuccessWithoutEvent = true;
    }
    _wake();
  }

  /// Records that the in-flight `connect()` future failed or settled without connecting.
  void onConnectFailed() {
    _connectTerminal = true;
    _wake();
  }

  /// Records a platform `connectionStream` event (`true` = connected,
  /// `false` = disconnected) and wakes any active teardown waiters.
  void onConnectionEvent(bool connected) {
    if (connected) {
      _connectionObserved = true;
      _isConnected = true;
      _closeObserved = false;
      if (_countedConnectSuccessWithoutEvent) {
        _countedConnectSuccessWithoutEvent = false;
      } else {
        _connectSeq += 1;
      }
    } else {
      _isConnected = false;
      _countedConnectSuccessWithoutEvent = false;
      if (_connectionObserved || _connectSucceeded) {
        _closeObserved = true;
      }
    }
    _wake();
  }

  void _wake() {
    final wake = _teardownWake;
    if (wake != null && !wake.isCompleted) {
      wake.complete();
    }
  }

  /// Arms a fresh library-private wake completer and returns its future.
  Future<void> _armWake() {
    final wake = Completer<void>();
    _teardownWake = wake;
    return wake.future;
  }
}

/// Narrow async retry loop that drains a [`BleCloseTracker`] until the link is
/// confirmed closed (`B1`). Knows nothing about leases, jobs, or engine owners.
class BleDisconnectRetrier {
  const BleDisconnectRetrier();

  Future<void> drainUntilClosed({
    required BleCloseTracker tracker,
    required Future<void> Function() disconnect,
    required Duration timeout,
    required Future<void>? pendingConnect,
    required Future<void>? initialDisconnect,
    required int initialDisconnectSeq,
  }) async {
    var lastDisconnectSeq = initialDisconnectSeq;
    if (pendingConnect != null && !tracker.connectTerminal) {
      try {
        await pendingConnect;
        tracker.onConnectSucceeded();
      } catch (_) {
        tracker.onConnectFailed();
      }
      await Future<void>.delayed(Duration.zero);
    }
    // Only wait for a hung initial disconnect if no transition already
    // superseded it while awaiting the disconnect timeout (`B1`).
    if (initialDisconnect != null &&
        tracker.needsClose &&
        tracker.connectSeq <= lastDisconnectSeq) {
      try {
        await Future.any<void>([initialDisconnect, tracker._armWake()]);
      } catch (_) {}
    }
    while (tracker.needsClose) {
      if (tracker.connectSeq > lastDisconnectSeq) {
        lastDisconnectSeq = tracker.connectSeq;
        final wakeFuture = tracker._armWake();
        final retryDisconnect = Future<void>.sync(disconnect);
        try {
          await retryDisconnect.timeout(timeout);
        } catch (_) {}
        if (!tracker.needsClose || tracker.connectSeq > lastDisconnectSeq) {
          continue;
        }
        await wakeFuture;
        continue;
      }
      await tracker._armWake();
    }
  }
}
