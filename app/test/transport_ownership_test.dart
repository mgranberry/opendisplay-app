import 'dart:async';
import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/rust/fleet.dart' as frb_fleet;
import 'package:opendisplay_studio/src/rust/lan.dart' as frb_lan;

String? _locateDebugBridgeLib() {
  final candidates = [
    '../target/debug/libod_bridge.so',
    'target/debug/libod_bridge.so',
    '../target/debug/libod_bridge.dylib',
    '../target/debug/od_bridge.dll',
  ];
  for (final path in candidates) {
    if (File(path).existsSync()) {
      return File(path).absolute.path;
    }
  }
  return null;
}

/// Deterministic barrier-instrumented BLE platform driver for OD-149
/// characterization and all 8 acceptance traces.
class _BarrierBleDriver implements BlePlatformDriver {
  final _availCtrl = StreamController<BleAdapterStatus>.broadcast();
  final _scanCtrl = StreamController<BlePlatformAdv>.broadcast();
  final _connCtrls = <String, StreamController<bool>>{};
  final _notifyCtrls = <String, StreamController<Uint8List>>{};

  int connectCount = 0;
  int discoverCount = 0;
  int mtuCount = 0;
  int subscribeCount = 0;
  int unsubscribeCount = 0;
  final List<BleConnectionPriorityHint> requestedPriorities = [];
  int disconnectCount = 0;
  int writeCount = 0;

  final Map<String, int> connectsByDevice = {};
  final Map<String, int> disconnectsByDevice = {};
  final Map<String, int> writesByDevice = {};

  final Map<String, Completer<void>> connectEntered = {};
  final Map<String, Completer<void>> connectGate = {};
  final Map<String, Completer<void>> discoverEntered = {};
  final Map<String, Completer<void>> discoverGate = {};
  final Map<String, Completer<void>> mtuEntered = {};
  final Map<String, Completer<void>> mtuGate = {};
  final Map<String, Completer<void>> subscribeEntered = {};
  final Map<String, Completer<void>> subscribeGate = {};
  final Map<String, Completer<void>> writeEntered = {};
  final Map<String, Completer<void>> writeGate = {};
  final Map<String, Completer<void>> disconnectEntered = {};
  final Map<String, Completer<void>> disconnectGate = {};

  bool throwOnUnsubscribe = false;
  bool disconnectOnDiscover = false;

  /// Optional custom write responder (e.g. scripted BLE protocol frames or
  /// dropping final REFRESH_COMPLETE for Trace 7).
  void Function(String deviceKey, Uint8List data, _BarrierBleDriver driver)?
  onWrite;

  @override
  Stream<BleAdapterStatus> get availabilityStream => _availCtrl.stream;

  @override
  Stream<BlePlatformAdv> get scanStream => _scanCtrl.stream;

  @override
  Stream<bool> connectionStream(String deviceKey) =>
      _connCtrls.putIfAbsent(deviceKey, StreamController<bool>.broadcast).stream;

  @override
  Stream<Uint8List> notificationStream(String deviceKey, String charUuid) =>
      _notifyCtrls
          .putIfAbsent(deviceKey, StreamController<Uint8List>.broadcast)
          .stream;

  void emitNotification(String deviceKey, List<int> bytes) {
    _notifyCtrls[deviceKey]?.add(Uint8List.fromList(bytes));
  }

  void emitConnection(String deviceKey, bool connected) {
    _connCtrls[deviceKey]?.add(connected);
  }

  void emitAdv(BlePlatformAdv adv) => _scanCtrl.add(adv);

  @override
  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true}) async =>
      BleAdapterStatus.ready;

  @override
  Future<void> startScan() async {}

  @override
  Future<void> stopScan() async {}

  @override
  Future<void> connect(String deviceKey) async {
    connectCount += 1;
    connectsByDevice[deviceKey] = (connectsByDevice[deviceKey] ?? 0) + 1;
    final entered = connectEntered[deviceKey];
    if (entered != null && !entered.isCompleted) entered.complete();
    final gate = connectGate[deviceKey];
    if (gate != null) {
      await gate.future;
    }
    _connCtrls[deviceKey]?.add(true);
  }

  @override
  Future<BleDiscoveredCharInfo> discoverOpenDisplayChar(
    String deviceKey,
  ) async {
    discoverCount += 1;
    final entered = discoverEntered[deviceKey];
    if (entered != null && !entered.isCompleted) entered.complete();
    if (disconnectOnDiscover) {
      _connCtrls[deviceKey]?.add(false);
    }
    final gate = discoverGate[deviceKey];
    if (gate != null) {
      await gate.future;
    }
    return const BleDiscoveredCharInfo(
      serviceUuid: '00002446-0000-1000-8000-00805f9b34fb',
      characteristicUuid: '00002446-0000-1000-8000-00805f9b34fb',
      write: true,
      writeWithoutResponse: true,
      notify: true,
    );
  }

  @override
  Future<int?> requestMtu(String deviceKey, int mtu) async {
    mtuCount += 1;
    final entered = mtuEntered[deviceKey];
    if (entered != null && !entered.isCompleted) entered.complete();
    final gate = mtuGate[deviceKey];
    if (gate != null) {
      await gate.future;
    }
    return 247;
  }

  @override
  Future<void> requestConnectionPriority(
    String deviceKey,
    BleConnectionPriorityHint priority,
  ) async {
    requestedPriorities.add(priority);
  }

  @override
  Future<void> subscribeNotifications(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) async {
    subscribeCount += 1;
    final entered = subscribeEntered[deviceKey];
    if (entered != null && !entered.isCompleted) entered.complete();
    final gate = subscribeGate[deviceKey];
    if (gate != null) {
      await gate.future;
    }
  }

  @override
  Future<void> unsubscribe(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) async {
    unsubscribeCount += 1;
    if (throwOnUnsubscribe) {
      throw StateError('simulated unsubscribe plugin failure');
    }
  }

  @override
  Future<void> disconnect(String deviceKey) async {
    disconnectCount += 1;
    disconnectsByDevice[deviceKey] = (disconnectsByDevice[deviceKey] ?? 0) + 1;
    final entered = disconnectEntered[deviceKey];
    if (entered != null && !entered.isCompleted) entered.complete();
    final gate = disconnectGate[deviceKey];
    if (gate != null) {
      await gate.future;
    }
    _connCtrls[deviceKey]?.add(false);
  }

  @override
  Future<void> write(
    String deviceKey,
    String serviceUuid,
    String charUuid,
    Uint8List data, {
    required bool withResponse,
  }) async {
    writeCount += 1;
    writesByDevice[deviceKey] = (writesByDevice[deviceKey] ?? 0) + 1;
    final entered = writeEntered[deviceKey];
    if (entered != null && !entered.isCompleted) entered.complete();
    final gate = writeGate[deviceKey];
    if (gate != null) {
      await gate.future;
    }
    onWrite?.call(deviceKey, data, this);
  }

  Future<void> dispose() async {
    await _availCtrl.close();
    await _scanCtrl.close();
    for (final c in _connCtrls.values) {
      await c.close();
    }
    for (final c in _notifyCtrls.values) {
      await c.close();
    }
  }
}

/// Deterministic fake LAN adapter with barriers and counters.
class _BarrierLanAdapter implements LanTransportAdapter {
  int probeCalls = 0;
  int uploadCalls = 0;
  Completer<void>? uploadEntered;
  Completer<void>? uploadGate;
  String nextOutcome = 'completed';

  @override
  Stream<frb_ble.TransferProgressEvent> openProgressStream(BigInt jobId) =>
      const Stream.empty();

  @override
  Future<frb_fleet.FleetClaimActionResult> claimDeviceSec2({
    required BigInt jobId,
    required String host,
    required int port,
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    required String routeKind,
    BigInt? sessionTtlMs,
    required BigInt nowMs,
  }) async {
    return frb_fleet.FleetClaimActionResult(
      hardwareKey: deviceKey.toLowerCase(),
      outcome: 'error',
      claimState: 'unclaimed',
      needsRebootAfterWrite: false,
      message: 'not implemented in barrier fake',
    );
  }

  @override
  Future<frb_ble.ProbedDisplayConfig> probeTag({
    required BigInt jobId,
    required String host,
    required int port,
    required String deviceKey,
  }) async {
    probeCalls += 1;
    return frb_ble.ProbedDisplayConfig(
      deviceKey: deviceKey,
      configReadOk: true,
      panelWidth: 296,
      panelHeight: 128,
      colorSchemeWire: 0,
      hasCalibration: false,
      driveModes: const [],
      activeWidthMm: 0,
      activeHeightMm: 0,
      screenDiagonalTenthsInch: 0,
      displayCount: 1,
    );
  }

  @override
  Future<frb_ble.TransferSessionReport> runUploadSession({
    required frb_lan.LanUploadRequest req,
  }) async {
    uploadCalls += 1;
    if (uploadEntered != null && !uploadEntered!.isCompleted) {
      uploadEntered!.complete();
    }
    if (uploadGate != null) {
      await uploadGate!.future;
    }
    return frb_ble.TransferSessionReport(
      jobId: req.jobId,
      connectionId: BigInt.one,
      deviceKey: req.deviceKey,
      simulated: true,
      attMtu: null,
      maxWriteValue: 0,
      maxWriteNrValue: 0,
      configReadOk: true,
      panelWidth: 296,
      panelHeight: 128,
      colorSchemeWire: 0,
      compressedUpload: false,
      outcome: nextOutcome,
      writes: BigInt.one,
      retransmissions: BigInt.zero,
      rawBytes: BigInt.from(32),
      encodedBytes: BigInt.from(32),
      transferUs: BigInt.from(1000),
      refreshUs: BigInt.from(1000),
      e2EUs: BigInt.from(2000),
      error: nextOutcome == 'uncertain' ? 'refresh_ack_lost' : null,
    );
  }
}

/// Simulates Android's engine-independent `TransportOwnerFencingRegistry` + JNI
/// bridge calling real Rust `frb.transportRetireOwnerLeases(ownerId:)`.
class _SimulatedAndroidOwnerFencing {
  final Map<int, Set<BigInt>> _ownersByEngine = {};

  TransportOwnerFencingChannel channelForEngine(int engineId) =>
      _EngineFencingChannel(this, engineId);

  void _register(int engineId, BigInt ownerId) {
    _ownersByEngine.putIfAbsent(engineId, () => <BigInt>{}).add(ownerId);
  }

  void _unregister(int engineId, BigInt ownerId) {
    _ownersByEngine[engineId]?.remove(ownerId);
  }

  /// Simulates `MirrorBackgroundService.teardownActiveEngine()` destroying
  /// [engineId] without letting Dart `dispose()` run.
  int destroyEngine(int engineId) {
    final owners = _ownersByEngine.remove(engineId) ?? const <BigInt>{};
    var retired = 0;
    for (final ownerId in owners) {
      retired += frb.transportRetireOwnerLeases(ownerId: ownerId);
    }
    return retired;
  }
}

class _EngineFencingChannel implements TransportOwnerFencingChannel {
  _EngineFencingChannel(this._parent, this._engineId);

  final _SimulatedAndroidOwnerFencing _parent;
  final int _engineId;

  @override
  Future<bool> registerOwner(BigInt ownerId) async {
    _parent._register(_engineId, ownerId);
    return true;
  }

  @override
  Future<void> unregisterOwner(BigInt ownerId) async {
    _parent._unregister(_engineId, ownerId);
  }
}

class _ControlledFencingChannel implements TransportOwnerFencingChannel {
  final Completer<bool> registerGate = Completer<bool>();
  int registerCalls = 0;
  int unregisterCalls = 0;

  @override
  Future<bool> registerOwner(BigInt ownerId) async {
    registerCalls += 1;
    return registerGate.future;
  }

  @override
  Future<void> unregisterOwner(BigInt ownerId) async {
    unregisterCalls += 1;
  }
}

/// Minimal in-memory BLE protocol responder that completes `ReadIdent` +
/// `ReadConfig` + `DirectWriteStart/Data/End` and optionally drops
/// `REFRESH_COMPLETE` (for Trace 7).
void _attachFakeTagResponder(
  _BarrierBleDriver driver, {
  bool dropRefreshComplete = false,
}) {
  // Minimal valid TLV config for a 9x3 mono panel (display record type 0x20).
  driver.onWrite = (deviceKey, data, drv) {
    if (data.length < 2) return;
    final op = (data[0] << 8) | data[1];
    switch (op) {
      case 0x0046: // READ_IDENT
        // 0x0046 + 6 bytes minimal ident payload
        drv.emitNotification(deviceKey, [0x00, 0x46, 1, 2, 3, 4, 5, 6]);
      case 0x0040: // READ_CONFIG (return NACK/unsupported or short payload so fallback/cached dims work)
        drv.emitNotification(deviceKey, [0x00, 0x40, 0x01]);
      case 0x0064: // DIRECT_WRITE_START
        drv.emitNotification(deviceKey, [0x00, 0x64]);
      case 0x0065: // DIRECT_WRITE_DATA
        drv.emitNotification(deviceKey, [0x00, 0x65]);
      case 0x0066: // DIRECT_WRITE_END
        drv.emitNotification(deviceKey, [0x00, 0x66]);
        if (dropRefreshComplete) {
          // Drop the link right after DIRECT_END_ACK before REFRESH_COMPLETE.
          Future<void>.microtask(() => drv.emitConnection(deviceKey, false));
        } else {
          drv.emitNotification(deviceKey, [0x00, 0x68]); // REFRESH_COMPLETE
        }
      case 0x0070: // PIPE_START
        drv.emitNotification(deviceKey, [0x00, 0x70]);
      case 0x0072: // PIPE_END
        drv.emitNotification(deviceKey, [0x00, 0x72]);
        if (dropRefreshComplete) {
          Future<void>.microtask(() => drv.emitConnection(deviceKey, false));
        } else {
          drv.emitNotification(deviceKey, [0x00, 0x68]);
        }
    }
  };
}

void main() {
  final libPath = _locateDebugBridgeLib();

  group('OD-149 transport ownership acceptance traces', () {
    test(
      'Trace 1: same-turn cancel and independent cancel at every setup await leak zero writes, leases, or job IDs',
      () async {
        final driver = _BarrierBleDriver();
        final store = MemoryRememberedDeviceStore();
        final controller = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath!),
          registryStore: store,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        await controller.bind();
        const key = 'AA:BB:CC:DD:01:01';
        await controller.registry.execute(
          const ClaimTargetCommand(deviceKey: key),
        );
        controller.selectTargetById(key, autoProbe: false);

        // 1a) Same-turn cancel triggered synchronously on first notifyListeners().
        var cancelledInListener = false;
        void sameTurnListener() {
          if (!cancelledInListener && controller.isUploadingDevice(key)) {
            cancelledInListener = true;
            unawaited(controller.cancelUpload(deviceKey: key));
          }
        }

        controller.addListener(sameTurnListener);
        final rSameTurn = await controller.sendTestPattern(
          deviceKeyOverride: key,
        );
        controller.removeListener(sameTurnListener);
        expect(rSameTurn?.outcome, 'cancelled');
        expect(driver.connectCount, 0);
        expect(driver.disconnectCount, 0);
        expect(driver.writeCount, 0);
        expect(frb.transportActiveLeaseCount(), 0);

        // 1b) Cancel independently at each setup await: connect, discover, mtu, subscribe.
        final stages = ['connect', 'discover', 'mtu', 'subscribe'];
        for (final stage in stages) {
          driver.connectEntered.clear();
          driver.connectGate.clear();
          driver.discoverEntered.clear();
          driver.discoverGate.clear();
          driver.mtuEntered.clear();
          driver.mtuGate.clear();
          driver.subscribeEntered.clear();
          driver.subscribeGate.clear();

          final entered = Completer<void>();
          final gate = Completer<void>();
          switch (stage) {
            case 'connect':
              driver.connectEntered[key] = entered;
              driver.connectGate[key] = gate;
            case 'discover':
              driver.discoverEntered[key] = entered;
              driver.discoverGate[key] = gate;
            case 'mtu':
              driver.mtuEntered[key] = entered;
              driver.mtuGate[key] = gate;
            case 'subscribe':
              driver.subscribeEntered[key] = entered;
              driver.subscribeGate[key] = gate;
          }

          final prevDisconnects = driver.disconnectCount;
          final uploadFuture = controller.sendTestPattern(
            deviceKeyOverride: key,
          );
          await entered.future;

          final cancelFuture = controller.cancelUpload(deviceKey: key);
          gate.complete();
          await cancelFuture;
          final report = await uploadFuture;

          expect(report?.outcome, 'cancelled', reason: 'stage=$stage');
          expect(driver.writeCount, 0, reason: 'no writes after cancel at $stage');
          expect(
            driver.disconnectCount,
            greaterThan(prevDisconnects),
            reason: 'disconnect must run once connect was attempted ($stage)',
          );
          expect(frb.transportActiveLeaseCount(), 0, reason: 'stage=$stage');
          if (report != null && report.jobId > BigInt.zero) {
            expect(
              frb.isJobCancelled(jobId: report.jobId),
              isFalse,
              reason: 'job ID marker must be released ($stage)',
            );
          }
        }

        await controller.close();
        controller.dispose();
        await driver.dispose();
      },
    );

    test(
      'Trace 2: Engine A BLE vs Engine B forced LAN on shared verified target while Engine C progresses; forced-route error never silently falls back',
      () async {
        final sharedStore = MemoryRememberedDeviceStore();
        final driverA = _BarrierBleDriver();
        final driverB = _BarrierBleDriver();
        final driverC = _BarrierBleDriver();
        final lanA = _BarrierLanAdapter();
        final lanB = _BarrierLanAdapter();
        final lanC = _BarrierLanAdapter();

        final engineA = BleBridgeController(
          driver: driverA,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath!),
          registryStore: sharedStore,
          lanAdapter: lanA,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        final engineB = BleBridgeController(
          driver: driverB,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath),
          registryStore: sharedStore,
          lanAdapter: lanB,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        final engineC = BleBridgeController(
          driver: driverC,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath),
          registryStore: sharedStore,
          lanAdapter: lanC,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );

        await Future.wait([engineA.bind(), engineB.bind(), engineC.bind()]);

        // Configure a shared verified target with BOTH BLE and LAN routes in OD-148.
        const bleKey = 'AA:BB:CC:DD:02:01';
        const lanKey = 'lan:192.168.1.50:2446';
        const otherLanKey = 'lan:192.168.1.99:2446';

        await engineA.registry.execute(
          const ClaimTargetCommand(deviceKey: bleKey),
        );
        await engineA.registry.execute(
          RecordVerifiedAliasCommand(
            deviceKey: bleKey,
            hardwareId: 'hw:shared-0201',
            route: VerifiedRouteBinding(
              kind: RegistryRouteKind.ble,
              address: bleKey,
            ),
          ),
        );
        await engineA.registry.execute(
          RecordVerifiedAliasCommand(
            deviceKey: bleKey,
            hardwareId: 'hw:shared-0201',
            route: VerifiedRouteBinding(
              kind: RegistryRouteKind.lan,
              address: lanKey,
              lanEndpoint: LanEndpoint.tryParse('192.168.1.50', 2446),
            ),
          ),
        );
        await engineA.registry.execute(
          SetManualLanEndpointCommand(
            endpoint: LanEndpoint.tryParse('192.168.1.99', 2446)!,
          ),
        );
        await engineB.reloadRememberedDevices();
        await engineC.reloadRememberedDevices();

        // Pause Engine A on BLE connect for the shared target.
        final connectEntered = Completer<void>();
        final connectGate = Completer<void>();
        driverA.connectEntered[bleKey] = connectEntered;
        driverA.connectGate[bleKey] = connectGate;

        final futureA = engineA.sendUploadWithRoute(
          deviceKeyOverride: bleKey,
          routePreference: TransportRoutePreference.ble,
        );
        await connectEntered.future;

        // Engine B requests forced LAN on the SAME verified target (via its LAN alias).
        final reportB = await engineB.sendUploadWithRoute(
          deviceKeyOverride: lanKey,
          routePreference: TransportRoutePreference.lan,
        );
        expect(reportB?.outcome, 'busy');
        expect(lanB.uploadCalls, 0, reason: 'contention must have zero LAN I/O');
        expect(driverB.connectCount, 0);

        // Engine C uploads to an independent target without waiting on Engine A.
        final reportC = await engineC.sendUploadWithRoute(
          deviceKeyOverride: otherLanKey,
          routePreference: TransportRoutePreference.lan,
        );
        expect(reportC?.outcome, 'completed');
        expect(lanC.uploadCalls, 1);

        // Forced-route error: requesting forced LAN on a BLE-only tag fails explicitly
        // with 'route_unavailable' and zero BLE connects (no silent route change).
        const bleOnlyKey = 'AA:BB:CC:DD:02:99';
        await engineB.registry.execute(
          const ClaimTargetCommand(deviceKey: bleOnlyKey),
        );
        final forcedErr = await engineB.sendUploadWithRoute(
          deviceKeyOverride: bleOnlyKey,
          routePreference: TransportRoutePreference.lan,
        );
        expect(forcedErr?.outcome, 'route_unavailable');
        expect(driverB.connectCount, 0);
        expect(lanB.uploadCalls, 0);

        // Finish Engine A cleanly.
        final cancelA = engineA.cancelUpload(deviceKey: bleKey);
        connectGate.complete();
        await cancelA;
        final reportA = await futureA;
        expect(reportA?.outcome, 'cancelled');
        expect(frb.transportActiveLeaseCount(), 0);

        await Future.wait([engineA.close(), engineB.close(), engineC.close()]);
        engineA.dispose();
        engineB.dispose();
        engineC.dispose();
        await Future.wait([
          driverA.dispose(),
          driverB.dispose(),
          driverC.dispose(),
        ]);
      },
    );

    test(
      'Trace 3: disconnect during discovery, then stale notification and write ack after reconnect cannot affect successor',
      () async {
        final driver = _BarrierBleDriver();
        final controller = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath!),
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        await controller.bind();
        const key = 'AA:BB:CC:DD:03:01';
        await controller.registry.execute(
          const ClaimTargetCommand(deviceKey: key),
        );

        // Attempt 1 disconnects during discoverOpenDisplayChar.
        driver.disconnectOnDiscover = true;
        final r1 = await controller.sendTestPattern(deviceKeyOverride: key);
        expect(r1?.outcome, 'error');
        expect(r1?.error, contains('Lost connection to the display'));
        expect(frb.transportActiveLeaseCount(), 0);

        // Attempt 2 connects cleanly on a new generation; pause at first write
        // and inject stale notifications before write completes.
        driver.disconnectOnDiscover = false;
        final writeEntered = Completer<void>();
        final writeGate = Completer<void>();
        driver.writeEntered[key] = writeEntered;
        driver.writeGate[key] = writeGate;

        // Also verify Rust BleLink directly rejects unknown/old write tokens
        // (OD-141 per-link token fencing).
        final isolatedLink = frb.BleLink.create(
          deviceKey: key,
          write: true,
          writeWithoutResponse: true,
          notify: true,
          attMtu: 247,
        );
        expect(
          isolatedLink.onWriteComplete(writeToken: BigInt.from(999999)),
          isFalse,
        );
        isolatedLink.dispose();

        final f2 = controller.sendTestPattern(deviceKeyOverride: key);
        await writeEntered.future;

        // Cancel Attempt 2 cleanly; once retiring, late notifications must be ignored.
        final cancel2 = controller.cancelUpload(deviceKey: key);
        driver.emitNotification(key, [0x00, 0x46, 0, 0, 0, 0, 0, 0]);
        writeGate.complete();
        await cancel2;
        final r2 = await f2;
        expect(r2?.outcome, 'cancelled');
        expect(frb.transportActiveLeaseCount(), 0);

        await controller.close();
        controller.dispose();
        await driver.dispose();
      },
    );

    test(
      'Trace 4: pause A disconnect, request B (blocked while retiring), deliver A retirement twice, then B connects untouched',
      () async {
        final sharedStore = MemoryRememberedDeviceStore();
        final driverA = _BarrierBleDriver();
        final driverB = _BarrierBleDriver();
        final engineA = BleBridgeController(
          driver: driverA,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath!),
          registryStore: sharedStore,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        final engineB = BleBridgeController(
          driver: driverB,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath),
          registryStore: sharedStore,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        await Future.wait([engineA.bind(), engineB.bind()]);

        const key = 'AA:BB:CC:DD:04:01';
        await engineA.registry.execute(
          const ClaimTargetCommand(deviceKey: key),
        );
        await engineB.reloadRememberedDevices();

        final connectEnteredA = Completer<void>();
        final connectGateA = Completer<void>();
        final disconnectEnteredA = Completer<void>();
        final disconnectGateA = Completer<void>();
        driverA.connectEntered[key] = connectEnteredA;
        driverA.connectGate[key] = connectGateA;
        driverA.disconnectEntered[key] = disconnectEnteredA;
        driverA.disconnectGate[key] = disconnectGateA;

        final futureA = engineA.sendTestPattern(deviceKeyOverride: key);
        await connectEnteredA.future;

        // Trigger A's retirement (and deliver a duplicate retireAll simultaneously).
        final retire1 = engineA.cancelUpload(deviceKey: key);
        final retire2 = engineA.retireAll('duplicate_retire');
        connectGateA.complete();
        await disconnectEnteredA.future;

        // While A's disconnect is STILL paused, B must be blocked (lease held!).
        expect(frb.transportIsTargetLeased(canonicalTargetId: key), isTrue);
        final reportBWhileRetiring = await engineB.sendTestPattern(
          deviceKeyOverride: key,
        );
        expect(reportBWhileRetiring?.outcome, 'busy');
        expect(driverB.connectCount, 0);

        // Resume A's disconnect; both retire futures settle with exactly 1 disconnect.
        disconnectGateA.complete();
        await Future.wait([retire1, retire2]);
        await futureA;
        expect(driverA.disconnectCount, 1);
        expect(frb.transportIsTargetLeased(canonicalTargetId: key), isFalse);

        // Now B connects; disposing A again must NEVER disconnect B.
        final connectEnteredB = Completer<void>();
        final connectGateB = Completer<void>();
        driverB.connectEntered[key] = connectEnteredB;
        driverB.connectGate[key] = connectGateB;

        final futureB = engineB.sendTestPattern(deviceKeyOverride: key);
        await connectEnteredB.future;
        expect(driverB.connectCount, 1);

        // Dispose A after B has acquired the target: A must not touch B's lease or connection.
        engineA.dispose();
        await Future<void>.delayed(const Duration(milliseconds: 20));
        expect(frb.transportIsTargetLeased(canonicalTargetId: key), isTrue);
        expect(driverB.disconnectCount, 0);

        final cancelB = engineB.cancelUpload(deviceKey: key);
        connectGateB.complete();
        await cancelB;
        await futureB;
        expect(frb.transportActiveLeaseCount(), 0);

        await engineB.close();
        engineB.dispose();
        await Future.wait([driverA.dispose(), driverB.dispose()]);
      },
    );

    test(
      'Trace 5: throw during unsubscribe, listener churn during callback, and disconnect delayed past timeout keeps target recovering until closed',
      () async {
        final driver = _BarrierBleDriver();
        driver.throwOnUnsubscribe = true;
        final controller = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath!),
          disconnectTimeoutOverride: const Duration(milliseconds: 40),
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        await controller.bind();
        const key = 'AA:BB:CC:DD:05:01';
        await controller.registry.execute(
          const ClaimTargetCommand(deviceKey: key),
        );

        // Pause at write so we have subscribed + connected, and pause disconnect past 40ms timeout.
        final writeEntered = Completer<void>();
        final writeGate = Completer<void>();
        final disconnectEntered = Completer<void>();
        final disconnectGate = Completer<void>();
        driver.writeEntered[key] = writeEntered;
        driver.writeGate[key] = writeGate;
        driver.disconnectEntered[key] = disconnectEntered;
        driver.disconnectGate[key] = disconnectGate;

        // Listener that removes itself during callback (verifies no lock inversion).
        late VoidCallback selfRemoving;
        selfRemoving = () {
          controller.removeListener(selfRemoving);
        };
        controller.addListener(selfRemoving);

        final f1 = controller.sendTestPattern(deviceKeyOverride: key);
        await writeEntered.future;

        final cancel1 = controller.cancelUpload(deviceKey: key);
        writeGate.complete();
        await disconnectEntered.future;

        // Wait for disconnect timeout to fire while disconnectGate is still paused.
        await cancel1;
        await f1;

        // On explicit mid-upload cancel, teardown issues a bounded CCCD 0x0000
        // unsubscribe() before disconnect() so Rodie peripherals tear down the
        // BLE ACL link immediately instead of waiting 5-7s for Android L2CAP
        // idle timeout (and swallows unsubscribe throws cleanly).
        expect(driver.unsubscribeCount, 1);
        expect(driver.disconnectCount, 1);
        expect(
          driver.requestedPriorities,
          contains(BleConnectionPriorityHint.highPerformance),
        );

        // Reuse MUST wait for proof of closure: target is recovering and lease is STILL held!
        expect(controller.isTargetRecovering(key), isTrue);
        expect(frb.transportIsTargetLeased(canonicalTargetId: key), isTrue);
        final blocked = await controller.sendTestPattern(
          deviceKeyOverride: key,
        );
        expect(blocked?.outcome, 'busy');
        expect(blocked?.error, 'target_recovering');
        expect(driver.connectCount, 1);

        // Once the delayed disconnect finally completes, target recovers without process restart.
        disconnectGate.complete();
        await Future<void>.delayed(const Duration(milliseconds: 20));
        expect(controller.isTargetRecovering(key), isFalse);
        expect(frb.transportIsTargetLeased(canonicalTargetId: key), isFalse);

        // Subsequent reconnect succeeds.
        driver.writeEntered.clear();
        driver.writeGate.clear();
        driver.disconnectEntered.clear();
        driver.disconnectGate.clear();
        final reconnectEntered = Completer<void>();
        final reconnectGate = Completer<void>();
        driver.connectEntered[key] = reconnectEntered;
        driver.connectGate[key] = reconnectGate;

        final f2 = controller.sendTestPattern(deviceKeyOverride: key);
        await reconnectEntered.future;
        expect(driver.connectCount, 2);
        final cancel2 = controller.cancelUpload(deviceKey: key);
        reconnectGate.complete();
        await cancel2;
        await f2;
        expect(frb.transportActiveLeaseCount(), 0);

        await controller.close();
        controller.dispose();
        await driver.dispose();
      },
    );

    test(
      'Trace 6: forced destruction of headless engine during connect and during transfer frees target for surviving engine without cross-engine loss',
      () async {
        final fencing = _SimulatedAndroidOwnerFencing();
        final sharedStore = MemoryRememberedDeviceStore();
        final driverFg = _BarrierBleDriver();
        final driverBg = _BarrierBleDriver();

        final fgEngine = BleBridgeController(
          driver: driverFg,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath!),
          registryStore: sharedStore,
          ownerFencingChannel: fencing.channelForEngine(1),
        );
        final bgEngine = BleBridgeController(
          driver: driverBg,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath),
          registryStore: sharedStore,
          readOnlyMembership: true,
          ownerFencingChannel: fencing.channelForEngine(2),
        );
        await Future.wait([fgEngine.bind(), bgEngine.bind()]);

        const sharedKey = 'AA:BB:CC:DD:06:01';
        const fgOnlyKey = 'AA:BB:CC:DD:06:02';
        await fgEngine.registry.execute(
          const ClaimTargetCommand(deviceKey: sharedKey),
        );
        await fgEngine.registry.execute(
          const ClaimTargetCommand(deviceKey: fgOnlyKey),
        );
        await bgEngine.reloadRememberedDevices();

        // Keep an unrelated upload active on fgEngine to prove no cross-engine loss.
        final fgOtherEntered = Completer<void>();
        final fgOtherGate = Completer<void>();
        driverFg.connectEntered[fgOnlyKey] = fgOtherEntered;
        driverFg.connectGate[fgOnlyKey] = fgOtherGate;
        final fgOtherFuture = fgEngine.sendTestPattern(
          deviceKeyOverride: fgOnlyKey,
        );
        await fgOtherEntered.future;

        // 6a) Headless engine pauses during CONNECT; destroy it via Android fencing hook!
        final bgConnectEntered = Completer<void>();
        final bgConnectGate = Completer<void>();
        driverBg.connectEntered[sharedKey] = bgConnectEntered;
        driverBg.connectGate[sharedKey] = bgConnectGate;

        final bgFuture1 = bgEngine.sendTestPattern(
          deviceKeyOverride: sharedKey,
        );
        await bgConnectEntered.future;
        expect(frb.transportIsTargetLeased(canonicalTargetId: sharedKey), isTrue);

        // Simulate watchdog destroying headless engine (without Dart dispose() completing).
        final retired1 = fencing.destroyEngine(2);
        expect(retired1, 1);
        expect(
          frb.transportIsTargetLeased(canonicalTargetId: sharedKey),
          isFalse,
        );
        // Foreground engine's unrelated lease is completely intact!
        expect(
          frb.transportIsTargetLeased(canonicalTargetId: fgOnlyKey),
          isTrue,
        );

        // Surviving foreground engine immediately acquires sharedKey!
        final fgSharedEntered = Completer<void>();
        final fgSharedGate = Completer<void>();
        driverFg.connectEntered[sharedKey] = fgSharedEntered;
        driverFg.connectGate[sharedKey] = fgSharedGate;
        final fgSharedFuture = fgEngine.sendTestPattern(
          deviceKeyOverride: sharedKey,
        );
        await fgSharedEntered.future;
        expect(driverFg.connectsByDevice[sharedKey], 1);

        // Unblock dead bgEngine connect so its test future settles without touching fgEngine!
        bgConnectGate.complete();
        await bgFuture1;
        expect(
          frb.transportIsTargetLeased(canonicalTargetId: sharedKey),
          isTrue,
          reason: 'dead headless cleanup must not release surviving engine lease',
        );

        final cancelFgShared = fgEngine.cancelUpload(deviceKey: sharedKey);
        fgSharedGate.complete();
        await cancelFgShared;
        await fgSharedFuture;

        // 6b) Fresh headless engine #3 pauses during TRANSFER; destroy it!
        final driverBg2 = _BarrierBleDriver();
        final bgEngine2 = BleBridgeController(
          driver: driverBg2,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath),
          registryStore: sharedStore,
          readOnlyMembership: true,
          ownerFencingChannel: fencing.channelForEngine(3),
        );
        await bgEngine2.bind();
        await bgEngine2.reloadRememberedDevices();

        final bgWriteEntered = Completer<void>();
        final bgWriteGate = Completer<void>();
        driverBg2.writeEntered[sharedKey] = bgWriteEntered;
        driverBg2.writeGate[sharedKey] = bgWriteGate;

        final bgFuture2 = bgEngine2.sendTestPattern(
          deviceKeyOverride: sharedKey,
        );
        await bgWriteEntered.future;
        expect(frb.transportIsTargetLeased(canonicalTargetId: sharedKey), isTrue);

        // Destroy headless engine #3 during transfer.
        final retired2 = fencing.destroyEngine(3);
        expect(retired2, 1);
        expect(
          frb.transportIsTargetLeased(canonicalTargetId: sharedKey),
          isFalse,
        );
        // Foreground engine's unrelated lease is STILL intact!
        expect(
          frb.transportIsTargetLeased(canonicalTargetId: fgOnlyKey),
          isTrue,
        );

        bgWriteGate.complete();
        await bgFuture2;

        // Clean up foreground engine.
        final cancelFgOther = fgEngine.cancelUpload(deviceKey: fgOnlyKey);
        fgOtherGate.complete();
        await cancelFgOther;
        await fgOtherFuture;
        expect(frb.transportActiveLeaseCount(), 0);

        await Future.wait([fgEngine.close(), bgEngine.close(), bgEngine2.close()]);
        fgEngine.dispose();
        bgEngine.dispose();
        bgEngine2.dispose();
        await Future.wait([
          driverFg.dispose(),
          driverBg.dispose(),
          driverBg2.dispose(),
        ]);
      },
    );

    test(
      'Trace 7: losing final refresh acknowledgement reports uncertain once and preserves acknowledgement flow without blind replay',
      () async {
        final driver = _BarrierBleDriver();
        final lanAdapter = _BarrierLanAdapter()..nextOutcome = 'uncertain';
        final controller = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath!),
          lanAdapter: lanAdapter,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        await controller.bind();
        await controller.registry.execute(
          SetManualLanEndpointCommand(
            endpoint: LanEndpoint.tryParse('192.168.1.77', 2446)!,
          ),
        );
        const lanKey = 'lan:192.168.1.77:2446';

        final report = await controller.sendTestPattern(
          deviceKeyOverride: lanKey,
        );
        expect(report?.outcome, 'uncertain');
        expect(lanAdapter.uploadCalls, 1, reason: 'no blind replay on uncertain');
        expect(controller.hasUncertainUpload(lanKey), isTrue);
        expect(controller.reportForDevice(lanKey)?.outcome, 'uncertain');
        expect(frb.transportActiveLeaseCount(), 0);

        controller.acknowledgeUncertainUpload(lanKey);
        expect(controller.hasUncertainUpload(lanKey), isFalse);

        // Also verify BLE responder helper is wired cleanly.
        _attachFakeTagResponder(driver, dropRefreshComplete: true);

        await controller.close();
        controller.dispose();
        await driver.dispose();
      },
    );

    test(
      'Trace 8: remote rendezvous holds zero physical lease during wait, allows local sends, and re-validates binding on contact',
      () async {
        final driver = _BarrierBleDriver();
        final lanAdapter = _BarrierLanAdapter();
        final controller = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath!),
          lanAdapter: lanAdapter,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        await controller.bind();
        await controller.registry.execute(
          SetManualLanEndpointCommand(
            endpoint: LanEndpoint.tryParse('192.168.1.88', 2446)!,
          ),
        );
        const key = 'lan:192.168.1.88:2446';

        // 8a) Wait for peer while local operation runs; mutate profile during wait.
        final peerGate = Completer<bool>();
        final rendezvousFuture = controller.sendAfterRendezvous(
          deviceKeyOverride: key,
          waitForPeer: () => peerGate.future,
        );

        // Zero physical lease held during rendezvous!
        expect(frb.transportActiveLeaseCount(), 0);
        expect(frb.transportIsTargetLeased(canonicalTargetId: key), isFalse);

        // A local upload on the SAME target completes cleanly while rendezvous waits.
        final localReport = await controller.sendTestPattern(
          deviceKeyOverride: key,
        );
        expect(localReport?.outcome, 'completed');
        expect(lanAdapter.uploadCalls, 1);

        // Mutate profile revision in OD-148 registry before peer connects.
        final memGen = controller.registry.membershipGenerationFor(key);
        await controller.registry.execute(
          ApplyProbeMetadataCommand(
            deviceKey: key,
            expectedMembershipGeneration: memGen,
            config: frb_ble.ProbedDisplayConfig(
              deviceKey: key,
              configReadOk: true,
              panelWidth: 400,
              panelHeight: 300,
              colorSchemeWire: 0,
              hasCalibration: false,
              driveModes: const [],
              activeWidthMm: 0,
              activeHeightMm: 0,
              screenDiagonalTenthsInch: 0,
              displayCount: 1,
            ),
          ),
        );

        // Peer connects -> re-validation detects binding/profile change, blocks upload!
        peerGate.complete(true);
        final staleReport = await rendezvousFuture;
        expect(staleReport?.outcome, 'binding_changed');
        expect(lanAdapter.uploadCalls, 1, reason: 'stale render must not send');
        expect(frb.transportActiveLeaseCount(), 0);

        // 8b) Unchanged binding after rendezvous admits and completes cleanly.
        final peerGate2 = Completer<bool>();
        final rendezvousFuture2 = controller.sendAfterRendezvous(
          deviceKeyOverride: key,
          waitForPeer: () => peerGate2.future,
        );
        expect(frb.transportActiveLeaseCount(), 0);
        peerGate2.complete(true);
        final okReport = await rendezvousFuture2;
        expect(okReport?.outcome, 'completed');
        expect(lanAdapter.uploadCalls, 2);
        expect(frb.transportActiveLeaseCount(), 0);

        await controller.close();
        controller.dispose();
        await driver.dispose();
      },
    );

    test(
      'BLE disconnect is always called after probe and upload completion or failure',
      () async {
        final driver = _BarrierBleDriver();
        final controller = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath!),
          registryStore: MemoryRememberedDeviceStore(),
          ownerFencingChannel: _SimulatedAndroidOwnerFencing().channelForEngine(
            99,
          ),
        );
        await controller.bind();

        const key = 'AA:BB:CC:DD:09:01';
        await controller.registry.execute(
          const ClaimTargetCommand(deviceKey: key),
        );

        // 1) Probe fails after connect (no peripheral response -> disconnect still runs).
        final writeErr = Completer<void>()
          ..completeError(StateError('simulated_gatt_write_failure'));
        writeErr.future.ignore();
        driver.writeGate[key] = writeErr;
        await controller.probeTagByKey(key, force: true);
        expect(driver.connectCount, 1);
        expect(driver.disconnectCount, 1);
        expect(frb.transportActiveLeaseCount(), 0);

        // 2) Upload fails after connect -> disconnect still runs.
        final failedReport = await controller.sendTestPattern(
          deviceKeyOverride: key,
        );
        expect(failedReport?.outcome, isNot('completed'));
        expect(driver.connectCount, 2);
        expect(driver.disconnectCount, 2);
        expect(frb.transportActiveLeaseCount(), 0);

        // 3) Connect itself throws -> disconnect STILL runs to clean up Android BluetoothGatt.
        final connectErr = Completer<void>()
          ..completeError(StateError('gatt_status_133'));
        connectErr.future.ignore();
        driver.connectGate[key] = connectErr;
        final connectErrReport = await controller.sendTestPattern(
          deviceKeyOverride: key,
        );
        expect(connectErrReport?.outcome, 'error');
        expect(driver.connectCount, 3);
        expect(driver.disconnectCount, 3);
        expect(frb.transportActiveLeaseCount(), 0);

        await controller.close();
        controller.dispose();
        await driver.dispose();
      },
    );

    test(
      'B1: normally completing disconnect while still connected holds lease until disconnect event',
      () async {
        final driver = _BarrierBleDriver();
        final controller = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath!),
          registryStore: MemoryRememberedDeviceStore(),
          ownerFencingChannel: _SimulatedAndroidOwnerFencing().channelForEngine(
            101,
          ),
        );
        await controller.bind();

        const keyA = 'AA:BB:CC:DD:11:01';
        const keyB = 'AA:BB:CC:DD:11:02';
        await controller.registry.execute(
          const ClaimTargetCommand(deviceKey: keyA),
        );
        await controller.registry.execute(
          const ClaimTargetCommand(deviceKey: keyB),
        );

        // Make disconnect() resolve normally WITHOUT emitting connectionStream(false).
        final origDisconnectGate = Completer<void>()..complete();
        driver.disconnectGate[keyA] = origDisconnectGate;
        // Override disconnect behavior via a thin wrapper driver below:
        final staleDriver = _SilentDisconnectBleDriver(
          delegate: driver,
          silentDevices: {keyA},
        );
        final c2 = BleBridgeController(
          driver: staleDriver,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath),
          registryStore: MemoryRememberedDeviceStore(),
          ownerFencingChannel: _SimulatedAndroidOwnerFencing().channelForEngine(
            102,
          ),
        );
        await c2.bind();
        await c2.registry.execute(const ClaimTargetCommand(deviceKey: keyA));
        await c2.registry.execute(const ClaimTargetCommand(deviceKey: keyB));

        final writeErr = Completer<void>()
          ..completeError(StateError('fail_after_connect'));
        writeErr.future.ignore();
        driver.writeGate[keyA] = writeErr;

        final repA = await c2.sendTestPattern(deviceKeyOverride: keyA);
        expect(repA?.outcome, 'error');
        expect(driver.disconnectsByDevice[keyA], 1);
        // Lease MUST still be held because connectionStream never emitted false!
        expect(frb.transportIsTargetLeased(canonicalTargetId: keyA), isTrue);

        // Retry on keyA must report busy/target_recovering.
        final repBusy = await c2.sendTestPattern(deviceKeyOverride: keyA);
        expect(repBusy?.outcome, 'busy');
        expect(repBusy?.error, 'target_recovering');

        // Different target keyB still progresses normally!
        final writeErrB = Completer<void>()
          ..completeError(StateError('fail_b'));
        writeErrB.future.ignore();
        driver.writeGate[keyB] = writeErrB;
        final repB = await c2.sendTestPattern(deviceKeyOverride: keyB);
        expect(repB?.outcome, 'error');
        expect(frb.transportIsTargetLeased(canonicalTargetId: keyB), isFalse);

        // Now deliver the explicit disconnected event for keyA -> releases lease once.
        driver.emitConnection(keyA, false);
        await Future<void>.delayed(Duration.zero);
        await Future<void>.delayed(Duration.zero);
        expect(frb.transportIsTargetLeased(canonicalTargetId: keyA), isFalse);
        expect(frb.transportActiveLeaseCount(), 0);
        // Native release count: 1 for keyB + 1 for keyA = 2 total.
        expect(c2.transportRunner.debugLeaseReleaseCalls, 2);

        await c2.close();
        c2.dispose();
        await controller.close();
        controller.dispose();
        await driver.dispose();
      },
    );

    test(
      'B1b: late connect winning during teardown triggers follow-up disconnect and holds lease until confirmed false',
      () async {
        final driver = _BarrierBleDriver();
        final staleDriver = _SilentDisconnectBleDriver(
          delegate: driver,
          silentDevices: const {'AA:BB:CC:DD:11:03'},
        );
        final controller = BleBridgeController(
          driver: staleDriver,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath!),
          registryStore: MemoryRememberedDeviceStore(),
          ownerFencingChannel: _SimulatedAndroidOwnerFencing().channelForEngine(
            103,
          ),
          disconnectTimeoutOverride: const Duration(milliseconds: 30),
        );
        await controller.bind();

        const keyA = 'AA:BB:CC:DD:11:03';
        const keyB = 'AA:BB:CC:DD:11:04';
        await controller.registry.execute(
          const ClaimTargetCommand(deviceKey: keyA),
        );
        await controller.registry.execute(
          const ClaimTargetCommand(deviceKey: keyB),
        );

        // Hold connect open so cancel fires BEFORE connect completes, and emit
        // a stale false followed by a late true after the first disconnect returns.
        final connectEntered = Completer<void>();
        final connectGate = Completer<void>();
        driver.connectEntered[keyA] = connectEntered;
        driver.connectGate[keyA] = connectGate;

        final uploadFuture = controller.sendTestPattern(
          deviceKeyOverride: keyA,
        );
        await connectEntered.future;
        final cancelFuture = controller.cancelUpload(deviceKey: keyA);
        await Future<void>.delayed(Duration.zero);

        // Stale false arrives while connect is still in flight.
        driver.emitConnection(keyA, false);
        await Future<void>.delayed(Duration.zero);
        expect(frb.transportIsTargetLeased(canonicalTargetId: keyA), isTrue);

        // Late connect now succeeds and emits true AFTER initial disconnect call!
        connectGate.complete();
        await cancelFuture;
        await uploadFuture;
        expect(frb.transportIsTargetLeased(canonicalTargetId: keyA), isTrue);
        await Future<void>.delayed(Duration.zero);
        // Follow-up disconnect must have been issued for the late connection.
        expect(driver.disconnectsByDevice[keyA], greaterThanOrEqualTo(2));

        // Unrelated target keyB still progresses cleanly.
        final writeErrB = Completer<void>()
          ..completeError(StateError('fail_b'));
        writeErrB.future.ignore();
        driver.writeGate[keyB] = writeErrB;
        final repB = await controller.sendTestPattern(deviceKeyOverride: keyB);
        expect(repB?.outcome, 'error');
        expect(frb.transportIsTargetLeased(canonicalTargetId: keyB), isFalse);

        // Explicit disconnect (twice) releases lease cleanly and idempotently.
        driver.emitConnection(keyA, false);
        driver.emitConnection(keyA, false);
        await Future<void>.delayed(Duration.zero);
        await Future<void>.delayed(Duration.zero);
        expect(frb.transportIsTargetLeased(canonicalTargetId: keyA), isFalse);
        expect(frb.transportActiveLeaseCount(), 0);
        // Native release count: 1 for keyB + exactly 1 for keyA despite duplicate false.
        expect(controller.transportRunner.debugLeaseReleaseCalls, 2);

        await controller.close();
        controller.dispose();
        await driver.dispose();
      },
    );

    test(
      'B1c: late true before initial disconnect returns, hung disconnect unblocked by OS false, and close() preserves owner fencing until recovery drains',
      () async {
        // Part 1: Late connect completes and emits true WHILE initial silent disconnect
        // is still in flight (before disconnect returns), triggering follow-up disconnect.
        final driver1 = _BarrierBleDriver();
        final disconnectGate1 = Completer<void>();
        var disconnectCalls1 = 0;
        final slowSilentDriver = _GatedSilentDisconnectBleDriver(
          delegate: driver1,
          onDisconnect: (key) async {
            disconnectCalls1 += 1;
            if (disconnectCalls1 == 1) {
              await disconnectGate1.future;
            }
          },
        );
        final c1 = BleBridgeController(
          driver: slowSilentDriver,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath!),
          registryStore: MemoryRememberedDeviceStore(),
          ownerFencingChannel: _SimulatedAndroidOwnerFencing().channelForEngine(
            104,
          ),
          disconnectTimeoutOverride: const Duration(milliseconds: 200),
        );
        await c1.bind();
        const key1 = 'AA:BB:CC:DD:11:05';
        await c1.registry.execute(const ClaimTargetCommand(deviceKey: key1));

        final connectEntered1 = Completer<void>();
        final connectGate1 = Completer<void>();
        driver1.connectEntered[key1] = connectEntered1;
        driver1.connectGate[key1] = connectGate1;

        final up1 = c1.sendTestPattern(deviceKeyOverride: key1);
        await connectEntered1.future;
        final cancel1 = c1.cancelUpload(deviceKey: key1);
        await Future<void>.delayed(Duration.zero);
        expect(disconnectCalls1, 1);

        // Connect completes and emits true BEFORE initial disconnect returns!
        connectGate1.complete();
        await Future<void>.delayed(Duration.zero);
        disconnectGate1.complete();
        await cancel1;
        await up1;
        expect(disconnectCalls1, 2);
        expect(frb.transportIsTargetLeased(canonicalTargetId: key1), isTrue);
        expect(c1.transportRunner.debugLeaseReleaseCalls, 0);

        driver1.emitConnection(key1, false);
        await Future<void>.delayed(Duration.zero);
        await Future<void>.delayed(Duration.zero);
        expect(frb.transportIsTargetLeased(canonicalTargetId: key1), isFalse);
        expect(c1.transportRunner.debugLeaseReleaseCalls, 1);
        await c1.close();
        c1.dispose();
        await driver1.dispose();

        // Part 1b (B1d): Early `true` arriving BEFORE the initial disconnect timeout
        // expires on a never-completing first disconnect must still trigger the
        // corrective second disconnect and release the lease exactly once on `false`.
        final driverEarly = _BarrierBleDriver();
        var disconnectCallsEarly = 0;
        final hungFirstDriver = _GatedSilentDisconnectBleDriver(
          delegate: driverEarly,
          onDisconnect: (key) async {
            disconnectCallsEarly += 1;
            if (disconnectCallsEarly == 1) {
              await Completer<void>().future; // never completes
            }
          },
        );
        final cEarly = BleBridgeController(
          driver: hungFirstDriver,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath),
          registryStore: MemoryRememberedDeviceStore(),
          ownerFencingChannel: _SimulatedAndroidOwnerFencing().channelForEngine(
            106,
          ),
          disconnectTimeoutOverride: const Duration(milliseconds: 10),
        );
        await cEarly.bind();
        const keyEarly = 'AA:BB:CC:DD:11:08';
        await cEarly.registry.execute(
          const ClaimTargetCommand(deviceKey: keyEarly),
        );
        final connectEnteredEarly = Completer<void>();
        final connectGateEarly = Completer<void>();
        driverEarly.connectEntered[keyEarly] = connectEnteredEarly;
        driverEarly.connectGate[keyEarly] = connectGateEarly;

        final upEarly = cEarly.sendTestPattern(deviceKeyOverride: keyEarly);
        await connectEnteredEarly.future;
        final cancelEarly = cEarly.cancelUpload(deviceKey: keyEarly);
        // Emit `true` at ~1 ms, before the 10 ms initial disconnect timeout.
        await Future<void>.delayed(const Duration(milliseconds: 1));
        connectGateEarly.complete();
        await cancelEarly;
        await upEarly;
        await Future<void>.delayed(const Duration(milliseconds: 25));
        expect(disconnectCallsEarly, 2);
        expect(frb.transportIsTargetLeased(canonicalTargetId: keyEarly), isTrue);
        expect(cEarly.transportRunner.debugLeaseReleaseCalls, 0);

        driverEarly.emitConnection(keyEarly, false);
        await Future<void>.delayed(Duration.zero);
        await Future<void>.delayed(Duration.zero);
        expect(
          frb.transportIsTargetLeased(canonicalTargetId: keyEarly),
          isFalse,
        );
        expect(cEarly.transportRunner.debugLeaseReleaseCalls, 1);
        await cEarly.close();
        cEarly.dispose();
        await driverEarly.dispose();

        // Part 2: Hung plugin disconnect() future unblocks as soon as OS delivers false,
        // AND close() while still recovering keeps ownerId registered so destroyEngine()
        // sweeps the Rust lease instead of orphaning it.
        final fencing = _SimulatedAndroidOwnerFencing();
        final driver2 = _BarrierBleDriver();
        final c2 = BleBridgeController(
          driver: driver2,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath),
          registryStore: MemoryRememberedDeviceStore(),
          ownerFencingChannel: fencing.channelForEngine(105),
          disconnectTimeoutOverride: const Duration(milliseconds: 25),
        );
        await c2.bind();
        const key2 = 'AA:BB:CC:DD:11:06';
        const key3 = 'AA:BB:CC:DD:11:07';
        await c2.registry.execute(const ClaimTargetCommand(deviceKey: key2));
        await c2.registry.execute(const ClaimTargetCommand(deviceKey: key3));

        // key2: disconnectGate never completes, but OS emits false -> recovers promptly!
        final writeErr2 = Completer<void>()
          ..completeError(StateError('fail_2'));
        writeErr2.future.ignore();
        driver2.writeGate[key2] = writeErr2;
        driver2.disconnectGate[key2] = Completer<void>(); // permanently hung

        final rep2 = await c2.sendTestPattern(deviceKeyOverride: key2);
        expect(rep2?.outcome, 'error');
        expect(frb.transportIsTargetLeased(canonicalTargetId: key2), isTrue);

        driver2.emitConnection(key2, false);
        await Future<void>.delayed(Duration.zero);
        await Future<void>.delayed(Duration.zero);
        expect(frb.transportIsTargetLeased(canonicalTargetId: key2), isFalse);
        expect(c2.transportRunner.debugLeaseReleaseCalls, 1);

        // key3: close() runs while key3's disconnect is STILL hung (recovering);
        // ownerId must stay registered so native destroyEngine(105) sweeps key3!
        final writeErr3 = Completer<void>()
          ..completeError(StateError('fail_3'));
        writeErr3.future.ignore();
        driver2.writeGate[key3] = writeErr3;
        driver2.disconnectGate[key3] = Completer<void>(); // permanently hung

        final rep3 = await c2.sendTestPattern(deviceKeyOverride: key3);
        expect(rep3?.outcome, 'error');
        expect(frb.transportIsTargetLeased(canonicalTargetId: key3), isTrue);

        await c2.close(reason: 'background_run_finished');
        expect(frb.transportIsTargetLeased(canonicalTargetId: key3), isTrue);

        final swept = fencing.destroyEngine(105);
        expect(swept, 1);
        expect(frb.transportIsTargetLeased(canonicalTargetId: key3), isFalse);
        expect(frb.transportActiveLeaseCount(), 0);

        c2.dispose();
        await driver2.dispose();
      },
    );

    test(
      'B2: delayed owner registration shares one bind future and rejects admission on false',
      () async {
        final driver = _BarrierBleDriver();
        final fencing = _ControlledFencingChannel();
        final controller = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: ExternalLibrary.open(libPath!),
          registryStore: MemoryRememberedDeviceStore(),
          ownerFencingChannel: fencing,
        );

        final bind1 = controller.bind();
        final bind2 = controller.bind();
        await Future<void>.delayed(Duration.zero);

        expect(fencing.registerCalls, 1);
        expect(controller.transportRunner.isBound, isFalse);
        expect(frb.transportActiveLeaseCount(), 0);

        fencing.registerGate.complete(false);
        await expectLater(bind1, throwsStateError);
        await expectLater(bind2, throwsStateError);
        expect(controller.transportRunner.isBound, isFalse);
        expect(frb.transportActiveLeaseCount(), 0);

        await controller.close();
        controller.dispose();
        await driver.dispose();
      },
    );
  });
}

class _SilentDisconnectBleDriver implements BlePlatformDriver {
  _SilentDisconnectBleDriver({
    required this.delegate,
    required this.silentDevices,
  });

  final _BarrierBleDriver delegate;
  final Set<String> silentDevices;

  @override
  Stream<BleAdapterStatus> get availabilityStream => delegate.availabilityStream;
  @override
  Stream<BlePlatformAdv> get scanStream => delegate.scanStream;
  @override
  Stream<bool> connectionStream(String deviceKey) =>
      delegate.connectionStream(deviceKey);
  @override
  Stream<Uint8List> notificationStream(String deviceKey, String charUuid) =>
      delegate.notificationStream(deviceKey, charUuid);
  @override
  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true}) =>
      delegate.ensureReady(requestPermissions: requestPermissions);
  @override
  Future<void> startScan() => delegate.startScan();
  @override
  Future<void> stopScan() => delegate.stopScan();
  @override
  Future<void> connect(String deviceKey) => delegate.connect(deviceKey);
  @override
  Future<void> disconnect(String deviceKey) async {
    if (silentDevices.contains(deviceKey)) {
      delegate.disconnectCount += 1;
      delegate.disconnectsByDevice[deviceKey] =
          (delegate.disconnectsByDevice[deviceKey] ?? 0) + 1;
      return;
    }
    return delegate.disconnect(deviceKey);
  }
  @override
  Future<BleDiscoveredCharInfo> discoverOpenDisplayChar(String deviceKey) =>
      delegate.discoverOpenDisplayChar(deviceKey);
  @override
  Future<int?> requestMtu(String deviceKey, int mtu) =>
      delegate.requestMtu(deviceKey, mtu);
  @override
  Future<void> requestConnectionPriority(
    String deviceKey,
    BleConnectionPriorityHint priority,
  ) => delegate.requestConnectionPriority(deviceKey, priority);
  @override
  Future<void> subscribeNotifications(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) => delegate.subscribeNotifications(deviceKey, serviceUuid, charUuid);
  @override
  Future<void> unsubscribe(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) => delegate.unsubscribe(deviceKey, serviceUuid, charUuid);
  @override
  Future<void> write(
    String deviceKey,
    String serviceUuid,
    String charUuid,
    Uint8List data, {
    required bool withResponse,
  }) => delegate.write(
    deviceKey,
    serviceUuid,
    charUuid,
    data,
    withResponse: withResponse,
  );
}

class _GatedSilentDisconnectBleDriver extends _SilentDisconnectBleDriver {
  _GatedSilentDisconnectBleDriver({
    required super.delegate,
    required this.onDisconnect,
  }) : super(silentDevices: const {});

  final Future<void> Function(String deviceKey) onDisconnect;

  @override
  Future<void> disconnect(String deviceKey) => onDisconnect(deviceKey);
}
