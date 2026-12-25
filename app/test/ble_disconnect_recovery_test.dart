import 'dart:async';
import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/ble_disconnect_recovery.dart';

void main() {
  test('OD-163: ble_disconnect_recovery imports only pure dart:async', () {
    final source = File('lib/src/ble/ble_disconnect_recovery.dart').readAsStringSync();
    final directives = RegExp(
      r'''^\s*(?:import|export|part)\s+['"]([^'"]+)['"]''',
      multiLine: true,
    ).allMatches(source).map((m) => m.group(1)!).toList();
    expect(
      directives,
      equals(['dart:async']),
      reason: 'BLE recovery must stay isolated from UI, persistence, registry, and FFI bridge layers',
    );
  });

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

  test(
    'BleDisconnectRetrier issues follow-up disconnect when pendingConnect resolves after initialDisconnect without connectionStream(true)',
    () async {
      final t = BleCloseTracker()..onConnectStarted();
      final pendingConnect = Completer<void>();
      var disconnects = 0;

      // Simulate `BleAttemptLink.close()` where initialDisconnect already ran
      // at seq 0 while `connect()` was still in flight.
      final done = const BleDisconnectRetrier().drainUntilClosed(
        tracker: t,
        disconnect: () async {
          disconnects += 1;
          // Driver closes connection on explicit disconnect without ever having
          // emitted `connectionStream(true)`.
          t.onConnectionEvent(false);
        },
        timeout: const Duration(milliseconds: 20),
        pendingConnect: pendingConnect.future,
        initialDisconnect: null,
        initialDisconnectSeq: 0,
      );

      pendingConnect.complete();
      await done.timeout(const Duration(seconds: 1));
      expect(disconnects, 1);
      expect(t.needsClose, isFalse);
    },
  );

  test(
    'OD-161 item 6: BleAttemptLink and LanTransportAdapter cannot release owner leases or mutate registry',
    () {
      for (final path in const [
        'lib/src/ble/ble_attempt_link.dart',
        'lib/src/ble/lan_transport_adapter.dart',
      ]) {
        final stripped = File(path)
            .readAsStringSync()
            .replaceAll(RegExp(r'/\*[\s\S]*?\*/'), '')
            .replaceAll(RegExp(r'//.*'), '');
        for (final forbidden in const [
          'transportReleaseTargetLease',
          'transportTryAcquireTargetLease',
          'transportMarkLeaseRetiring',
          'TransportOwnerFencingChannel',
          'DeviceRegistry',
        ]) {
          expect(
            RegExp('\\b$forbidden\\b').hasMatch(stripped),
            isFalse,
            reason: '$path must not directly reference $forbidden',
          );
        }
      }
    },
  );
}
