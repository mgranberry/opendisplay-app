import 'dart:async';

/// Pure connection/disconnection state tracker for a single BLE attempt (`B1`).
///
/// Tracks ONLY connection sequence and closure invariants — zero I/O, zero
/// timers, and zero knowledge of leases, jobs, or routes.
class BleCloseTracker {
  bool connectTerminal = true;
  bool connectSucceeded = false;
  bool connectionObserved = false;
  bool isConnected = false;
  bool closeObserved = false;
  int connectSeq = 0;
  Completer<void>? disconnectConfirmed;
  Completer<void>? teardownWake;

  /// True while a live connection or a successful `connect()` has not yet been
  /// closed by a correlated `false` connection event (`B1`).
  bool get needsClose => isConnected || (connectSucceeded && !closeObserved);

  /// Records a platform `connectionStream` event (`true` = connected,
  /// `false` = disconnected) and wakes any active teardown waiters.
  void onConnectionEvent(bool connected) {
    if (connected) {
      connectionObserved = true;
      isConnected = true;
      closeObserved = false;
      connectSeq += 1;
      final waiter = disconnectConfirmed;
      if (waiter == null || waiter.isCompleted) {
        disconnectConfirmed = Completer<void>();
      }
    } else {
      isConnected = false;
      if (connectionObserved || connectSucceeded) {
        closeObserved = true;
      }
      final waiter = disconnectConfirmed;
      if (waiter != null && !waiter.isCompleted) {
        waiter.complete();
      }
    }
    final wake = teardownWake;
    if (wake != null && !wake.isCompleted) {
      wake.complete();
    }
  }

  /// Arms a fresh `teardownWake` completer and returns its future.
  Future<void> armWake() {
    final wake = Completer<void>();
    teardownWake = wake;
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
      } catch (_) {}
      tracker.connectTerminal = true;
      await Future<void>.delayed(Duration.zero);
    }
    // Only wait for a hung initial disconnect if no transition already
    // superseded it while awaiting the disconnect timeout (`B1`).
    if (initialDisconnect != null &&
        tracker.needsClose &&
        tracker.connectSeq <= lastDisconnectSeq) {
      try {
        await Future.any<void>([initialDisconnect, tracker.armWake()]);
      } catch (_) {}
    }
    while (tracker.needsClose) {
      if (tracker.connectSeq > lastDisconnectSeq) {
        lastDisconnectSeq = tracker.connectSeq;
        final wakeFuture = tracker.armWake();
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
      await tracker.armWake();
    }
  }
}
