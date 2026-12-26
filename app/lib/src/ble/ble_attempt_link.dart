// ignore_for_file: prefer_initializing_formals
import 'dart:async';

import 'package:flutter/foundation.dart';

import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import 'ble_disconnect_recovery.dart';
import 'universal_ble_adapter.dart';

/// Outcome reported by [BleAttemptLink.close] when tearing down a single BLE
/// attempt (`OD-161` Item 6).
///
/// A transport link can report physical closure, but **cannot** release a Rust
/// target lease or unregister an engine fencing owner — `TransportRunner`
/// switches exhaustively on this sealed outcome to decide when lease release
/// is permitted.
sealed class BleLinkCloseOutcome {
  const BleLinkCloseOutcome();
}

/// Physical BLE link is closed (or never connected) and all subscriptions have
/// been cancelled; `TransportRunner` may release the target lease immediately.
final class BleLinkClosed extends BleLinkCloseOutcome {
  const BleLinkClosed();
}

/// Physical BLE close is not yet confirmed (in-flight connect, timed-out
/// disconnect, or still-connected GATT state). `TransportRunner` MUST keep the
/// target lease held and native owner fencing registered until [recoveryFuture]
/// completes.
final class BleLinkRecoveryPending extends BleLinkCloseOutcome {
  const BleLinkRecoveryPending(this.recoveryFuture);

  final Future<void> recoveryFuture;
}

/// Immutable per-phase GATT timeout budget for a single [BleAttemptLink].
@immutable
class BleAttemptLinkTimeouts {
  const BleAttemptLinkTimeouts({
    required this.connect,
    required this.discover,
    required this.mtu,
    required this.subscribe,
    required this.write,
    required this.disconnect,
    required this.cmdQueueDrain,
  });

  final Duration connect;
  final Duration discover;
  final Duration mtu;
  final Duration subscribe;
  final Duration write;
  final Duration disconnect;
  final Duration cmdQueueDrain;
}

/// Per-attempt BLE link owner (`OD-161` Item 6).
///
/// Encapsulates GATT connection, characteristic discovery, MTU negotiation,
/// notification/TX/progress subscriptions, serialized write chaining,
/// [BleCloseTracker] state, and [BleDisconnectRetrier] physical teardown for
/// exactly one attempt.
///
/// Holds **no** target lease registry, remembered-device persistence, or
/// platform owner-fencing handles — physical closure is reported back to
/// `TransportRunner` via [BleLinkCloseOutcome].
class BleAttemptLink {
  BleAttemptLink({
    required BlePlatformDriver driver,
    required this.bleAddress,
    required this.requestedKey,
    required this.ownerId,
    required this.jobId,
    required this.timeouts,
    required bool Function() isAttemptAlive,
    required void Function() checkAttemptAlive,
    required void Function() onTransferring,
    required void Function(frb_ble.TransferProgressEvent ev) onProgress,
    void Function(String stage, double fraction)? onLinkStage,
  }) : _driver = driver,
       _isAttemptAlive = isAttemptAlive,
       _checkAttemptAlive = checkAttemptAlive,
       _onTransferring = onTransferring,
       _onProgress = onProgress,
       _onLinkStage = onLinkStage;

  final BlePlatformDriver _driver;
  final String bleAddress;
  final String requestedKey;
  final BigInt ownerId;
  final BigInt jobId;
  final BleAttemptLinkTimeouts timeouts;
  final bool Function() _isAttemptAlive;
  final void Function() _checkAttemptAlive;
  final void Function() _onTransferring;
  final void Function(frb_ble.TransferProgressEvent ev) _onProgress;
  final void Function(String stage, double fraction)? _onLinkStage;

  final BleCloseTracker _closeTracker = BleCloseTracker();
  bool _connectAttempted = false;
  bool _closed = false;
  String? _subscribedServiceUuid;
  String? _subscribedCharUuid;
  Future<void>? _connectFuture;
  frb.BleLink? _link;
  StreamSubscription<bool>? _connSub;
  StreamSubscription<Uint8List>? _notifySub;
  StreamSubscription<frb_ble.BleTxCommand>? _txSub;
  StreamSubscription<frb_ble.TransferProgressEvent>? _progressSub;
  Future<void> _writeChain = Future<void>.value();

  bool get connectAttempted => _connectAttempted;

  /// Connects GATT, negotiates MTU, wires notification/TX/progress streams,
  /// and executes [run] against the active Rust [frb.BleLink].
  Future<T> execute<T>(Future<T> Function(frb.BleLink link) run) async {
    var established = false;
    var earlyDisconnected = false;

    void checkAliveOrDisconnected() {
      _checkAttemptAlive();
      if (earlyDisconnected) {
        throw StateError('platform_disconnected');
      }
    }

    _connSub = _driver.connectionStream(bleAddress).listen((connected) {
      _closeTracker.onConnectionEvent(connected);
      if (_closed || !_isAttemptAlive()) {
        return;
      }
      if (connected) {
        established = true;
      } else if (established) {
        final link = _link;
        if (link != null && !link.isDisposed) {
          link.onDisconnected(reason: 'platform_disconnected');
        } else {
          earlyDisconnected = true;
        }
      }
    });

    _connectAttempted = true;
    _closeTracker.onConnectStarted();
    _onLinkStage?.call('connecting', 0.05);
    final connectFuture = _driver.connect(bleAddress);
    _connectFuture = connectFuture;
    connectFuture.then(
      (_) => _closeTracker.onConnectSucceeded(),
      onError: (_) => _closeTracker.onConnectFailed(),
    );
    await connectFuture.timeout(timeouts.connect);
    established = true;
    checkAliveOrDisconnected();
    _onLinkStage?.call('negotiating', 0.12);

    final charInfo = await _driver
        .discoverOpenDisplayChar(bleAddress)
        .timeout(timeouts.discover);
    checkAliveOrDisconnected();

    int? attMtu;
    try {
      attMtu = await _driver.requestMtu(bleAddress, 512).timeout(timeouts.mtu);
    } catch (_) {
      attMtu = null;
    }
    checkAliveOrDisconnected();

    final activeLink = frb.BleLink.create(
      deviceKey: requestedKey,
      write: charInfo.write,
      writeWithoutResponse: charInfo.writeWithoutResponse,
      notify: charInfo.notify,
      attMtu: attMtu,
    );
    activeLink.bindOwnerJob(ownerId: ownerId, jobId: jobId);
    _link = activeLink;

    // Strictly register notification listener BEFORE enabling notifications.
    _notifySub = _driver
        .notificationStream(bleAddress, charInfo.characteristicUuid)
        .listen((data) {
          if (_closed || !_isAttemptAlive() || activeLink.isDisposed) {
            return;
          }
          activeLink.onNotification(data: data);
        });

    await _driver
        .subscribeNotifications(
          bleAddress,
          charInfo.serviceUuid,
          charInfo.characteristicUuid,
        )
        .timeout(timeouts.subscribe);
    _subscribedServiceUuid = charInfo.serviceUuid;
    _subscribedCharUuid = charInfo.characteristicUuid;
    checkAliveOrDisconnected();

    // Race-to-sleep (`OD-154`): request high-performance CI for transfer, then
    // relax to low-power CI as soon as Rust signals `refreshing` (`end_ack`).
    unawaited(
      _driver
          .requestConnectionPriority(
            bleAddress,
            BleConnectionPriorityHint.highPerformance,
          )
          .catchError((_) {}),
    );
    var ciRelaxedForRefresh = false;

    _txSub = activeLink.openTxStream().listen((tx) {
      _writeChain = _writeChain.then((_) async {
        if (_closed ||
            !_isAttemptAlive() ||
            activeLink.isDisposed ||
            frb.isJobCancelled(jobId: jobId)) {
          return;
        }
        try {
          await _driver
              .write(
                bleAddress,
                charInfo.serviceUuid,
                charInfo.characteristicUuid,
                Uint8List.fromList(tx.data),
                withResponse: tx.withResponse,
              )
              .timeout(timeouts.write);
          if (!activeLink.isDisposed && !_closed && _isAttemptAlive()) {
            activeLink.onWriteComplete(writeToken: tx.writeToken);
          }
        } catch (err) {
          if (!activeLink.isDisposed && !_closed && _isAttemptAlive()) {
            activeLink.onWriteComplete(
              writeToken: tx.writeToken,
              error: err.toString(),
            );
          }
        }
      });
    });

    _progressSub = activeLink.openProgressStream().listen((ev) {
      if (_closed || !_isAttemptAlive() || ev.jobId != jobId) {
        return;
      }
      if (ev.stage == 'refreshing' && !ciRelaxedForRefresh) {
        ciRelaxedForRefresh = true;
        unawaited(
          _driver
              .requestConnectionPriority(
                bleAddress,
                BleConnectionPriorityHint.lowPower,
              )
              .catchError((_) {}),
        );
      }
      _onProgress(ev);
    });

    _onTransferring();
    return await run(activeLink);
  }

  /// Signals disconnection to the Rust [frb.BleLink] synchronously outside any
  /// lock so in-flight awaits wake promptly when retirement begins.
  void signalDisconnected(String reason) {
    final link = _link;
    if (link != null && !link.isDisposed) {
      try {
        link.onDisconnected(reason: reason);
      } catch (_) {}
    }
  }

  /// Disposes the Rust [frb.BleLink], cancels GATT subscriptions, drains the
  /// write chain, and ensures physical BLE disconnect before reporting closure
  /// via [BleLinkCloseOutcome]. Idempotent if called more than once.
  Future<BleLinkCloseOutcome> close(String reason) async {
    if (_closed) {
      return const BleLinkClosed();
    }
    _closed = true;

    try {
      final link = _link;
      if (link != null && !link.isDisposed) {
        link.dispose();
      }
    } catch (_) {}
    _link = null;

    try {
      unawaited(_txSub?.cancel().catchError((_) {}));
    } catch (_) {}
    _txSub = null;

    try {
      unawaited(_progressSub?.cancel().catchError((_) {}));
    } catch (_) {}
    _progressSub = null;

    try {
      await _notifySub?.cancel();
    } catch (_) {}
    _notifySub = null;

    try {
      await _writeChain.timeout(timeouts.cmdQueueDrain, onTimeout: () {});
    } catch (_) {}

    if (!_connectAttempted) {
      await _cancelConnSub();
      return const BleLinkClosed();
    }

    // Keep `_connSub` alive through disconnect and retain `_connectFuture` so a
    // late connect winning during teardown cannot report premature closure (`B1`).
    // Skip redundant GATT CCCD unsubscribe() on normal completion (`OD-154`) so
    // the tag's radio drops straight to sleep without an extra GATT round-trip.
    // On cancel/abort/error, issue a bounded CCCD 0x0000 unsubscribe BEFORE
    // disconnect() so Rodie peripherals tear down the physical BLE ACL link
    // immediately instead of waiting 5-7s for Android's L2CAP idle timer.
    final subService = _subscribedServiceUuid;
    final subChar = _subscribedCharUuid;
    _subscribedServiceUuid = null;
    _subscribedCharUuid = null;
    final isNormalCompletion =
        reason == 'upload_finished' || reason == 'probe_finished';
    if (!isNormalCompletion && subService != null && subChar != null) {
      try {
        await Future<void>.sync(
          () => _driver.unsubscribe(bleAddress, subService, subChar),
        ).timeout(const Duration(milliseconds: 500));
      } catch (_) {
        // Best-effort: fall through to disconnect().
      }
    }
    var lastDisconnectSeq = _closeTracker.connectSeq;
    // Use Future.sync so synchronous driver exceptions enter the same recovery
    // path as async Future errors instead of stranding the native lease (`B5`).
    var activeDisconnect = Future<void>.sync(
      () => _driver.disconnect(bleAddress),
    );
    var disconnectSettled = false;
    try {
      await activeDisconnect.timeout(timeouts.disconnect);
      disconnectSettled = true;
    } on TimeoutException {
      disconnectSettled = false;
      debugPrint(
        'BLE disconnect timed out ($bleAddress, reason=$reason); '
        'holding lease until disconnect is confirmed',
      );
    } catch (_) {
      disconnectSettled = true;
    }

    // Allow any disconnect event emitted by the just-settled disconnect() call
    // on an async broadcast stream to be delivered before checking whether a
    // late connect still requires a follow-up disconnect (`B1`).
    if (disconnectSettled) {
      await Future<void>.delayed(Duration.zero);
    }

    // If a late connect won while the initial disconnect was in flight, issue
    // one bounded follow-up disconnect inline before deciding whether deferred
    // recovery is still required (`B1`).
    if (disconnectSettled &&
        _closeTracker.connectTerminal &&
        _closeTracker.isConnected &&
        _closeTracker.connectSeq > lastDisconnectSeq) {
      lastDisconnectSeq = _closeTracker.connectSeq;
      activeDisconnect = Future<void>.sync(
        () => _driver.disconnect(bleAddress),
      );
      try {
        await activeDisconnect.timeout(timeouts.disconnect);
        disconnectSettled = true;
        await Future<void>.delayed(Duration.zero);
      } on TimeoutException {
        disconnectSettled = false;
      } catch (_) {
        disconnectSettled = true;
      }
    }

    final needsDeferred =
        !_closeTracker.connectTerminal ||
        !disconnectSettled ||
        _closeTracker.needsClose;
    if (!needsDeferred) {
      await _cancelConnSub();
      return const BleLinkClosed();
    }

    if (disconnectSettled && _closeTracker.needsClose) {
      debugPrint(
        'BLE disconnect returned while still connected ($bleAddress, '
        'reason=$reason); holding lease until disconnect event',
      );
    }

    final recoveryFuture = const BleDisconnectRetrier()
        .drainUntilClosed(
          tracker: _closeTracker,
          disconnect: () => _driver.disconnect(bleAddress),
          timeout: timeouts.disconnect,
          pendingConnect: _connectFuture,
          initialDisconnect: disconnectSettled ? null : activeDisconnect,
          initialDisconnectSeq: lastDisconnectSeq,
        )
        .whenComplete(_cancelConnSub);

    return BleLinkRecoveryPending(recoveryFuture);
  }

  Future<void> _cancelConnSub() async {
    try {
      await _connSub?.cancel();
    } catch (_) {}
    _connSub = null;
  }
}
