import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/ble_disconnect_recovery.dart';

void main() {
  test('BleCloseTracker enforces explicit connect/close sequence invariants', () {
    final t = BleCloseTracker();
    expect(t.needsClose, isFalse);
    expect(t.connectTerminal, isTrue);

    // Stale `false` before any connect succeeds or `true` is observed does not
    // pre-mark `closeObserved`.
    t.onConnectionEvent(false);
    expect(t.closeObserved, isFalse);
    expect(t.needsClose, isFalse);

    t.onConnectStarted();
    expect(t.connectTerminal, isFalse);

    t.onConnectSucceeded();
    expect(t.connectTerminal, isTrue);
    expect(t.connectSucceeded, isTrue);
    expect(t.needsClose, isTrue);

    t.onConnectionEvent(true);
    expect(t.connectSeq, 1);
    expect(t.needsClose, isTrue);

    t.onConnectionEvent(false);
    expect(t.closeObserved, isTrue);
    expect(t.needsClose, isFalse);

    // Late reconnect re-opens needsClose and increments connectSeq.
    t.onConnectionEvent(true);
    expect(t.connectSeq, 2);
    expect(t.closeObserved, isFalse);
    expect(t.needsClose, isTrue);
  });

  test('BleCloseTracker onConnectFailed settles terminal without requiring close', () {
    final t = BleCloseTracker();
    t.onConnectStarted();
    expect(t.connectTerminal, isFalse);
    t.onConnectFailed();
    expect(t.connectTerminal, isTrue);
    expect(t.connectSucceeded, isFalse);
    expect(t.needsClose, isFalse);
  });

  test('BleDisconnectRetrier recovers from hung initial disconnect on early true', () async {
    final t = BleCloseTracker()..onConnectSucceeded();
    // Simulate early `true` arriving before drainUntilClosed starts.
    t.onConnectionEvent(true);
    var disconnects = 0;
    final done = const BleDisconnectRetrier().drainUntilClosed(
      tracker: t,
      disconnect: () async {
        disconnects += 1;
      },
      timeout: const Duration(milliseconds: 10),
      pendingConnect: null,
      initialDisconnect: Completer<void>().future, // permanently hung
      initialDisconnectSeq: 0,
    );

    await Future<void>.delayed(const Duration(milliseconds: 20));
    expect(disconnects, 1);
    expect(t.needsClose, isTrue);

    t.onConnectionEvent(false);
    await done;
    expect(t.needsClose, isFalse);
  });
}
