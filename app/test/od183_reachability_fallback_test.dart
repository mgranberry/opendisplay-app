// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/quick_send_bridge.dart';
import 'package:opendisplay_studio/src/android/quick_send_coordinator.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart'
    show ensureRustLibInitialized;
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/rust/fleet.dart' as frb_fleet;
import 'package:opendisplay_studio/src/rust/lan.dart' as frb_lan;
import 'package:opendisplay_studio/src/widgets/companion_association_controller.dart';
import 'package:opendisplay_studio/src/widgets/display_studio_card.dart';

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

class _FakeBleDriver implements BlePlatformDriver {
  final _availCtrl = StreamController<BleAdapterStatus>.broadcast();
  final _scanCtrl = StreamController<BlePlatformAdv>.broadcast();
  final _connCtrls = <String, StreamController<bool>>{};
  final _notifyCtrls = <String, StreamController<Uint8List>>{};

  int connectCount = 0;
  int stopScanCount = 0;
  final List<String> connectedKeys = [];
  BleAdapterStatus nextStatus = BleAdapterStatus.ready;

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

  @override
  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true}) async =>
      nextStatus;

  @override
  Future<void> startScan() async {}

  @override
  Future<void> stopScan() async {
    stopScanCount += 1;
  }

  @override
  Future<void> connect(String deviceKey) async {
    connectCount += 1;
    connectedKeys.add(deviceKey);
    _connCtrls[deviceKey]?.add(true);
  }

  @override
  Future<void> disconnect(String deviceKey) async {
    _connCtrls[deviceKey]?.add(false);
  }

  @override
  Future<BleDiscoveredCharInfo> discoverOpenDisplayChar(
    String deviceKey,
  ) async => const BleDiscoveredCharInfo(
    serviceUuid: '00002446-0000-1000-8000-00805f9b34fb',
    characteristicUuid: '00002446-0000-1000-8000-00805f9b34fb',
    write: true,
    writeWithoutResponse: true,
    notify: true,
  );

  @override
  Future<int?> requestMtu(String deviceKey, int mtu) async => 247;

  @override
  Future<void> requestConnectionPriority(
    String deviceKey,
    BleConnectionPriorityHint priority,
  ) async {}

  @override
  Future<void> subscribeNotifications(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) async {}

  @override
  Future<void> unsubscribe(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) async {}

  @override
  Future<void> write(
    String deviceKey,
    String serviceUuid,
    String charUuid,
    Uint8List data, {
    required bool withResponse,
  }) async {
    if (data.length < 2) return;
    final op = (data[0] << 8) | data[1];
    void notify(List<int> bytes) {
      Future<void>.microtask(
        () => _notifyCtrls[deviceKey]?.add(Uint8List.fromList(bytes)),
      );
    }

    switch (op) {
      case 0x0046: // CMD_READ_IDENT (minimal valid ident response)
        notify([0x00, 0x46, 0, 0, 0, 0, 0, 0]);
      case 0x0040: // CMD_CONFIG_READ -> NACK so cached dimensions apply immediately
        notify([0xFF, 0x40]);
      case 0x0080: // CMD_PIPE_WRITE_START -> PIPE_READY (v1, win=8, ack_every=1, max_frame=244, flags=0)
        notify([0x00, 0x80, 0x01, 0x08, 0x01, 0xF4, 0x00, 0x00]);
      case 0x0081: // CMD_PIPE_WRITE_DATA -> PIPE_DATA_ACK (highest_seq=seq, mask=1)
        final seq = data.length > 2 ? data[2] : 0;
        notify([0x00, 0x81, seq, 0x01, 0x00, 0x00, 0x00]);
      case 0x0082: // CMD_PIPE_WRITE_END -> END_ACK + REFRESH_SUCCESS
        notify([0x00, 0x82]);
        Future<void>.delayed(
          const Duration(milliseconds: 2),
          () => _notifyCtrls[deviceKey]?.add(Uint8List.fromList([0x00, 0x73])),
        );
      case 0x0070: // CMD_DIRECT_WRITE_START
        notify([0x00, 0x70]);
      case 0x0071: // CMD_DIRECT_WRITE_DATA
        notify([0x00, 0x71]);
      case 0x0072: // CMD_DIRECT_WRITE_END
        notify([0x00, 0x72]);
        Future<void>.delayed(
          const Duration(milliseconds: 2),
          () => _notifyCtrls[deviceKey]?.add(Uint8List.fromList([0x00, 0x73])),
        );
    }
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

class _FakeLanAdapter implements LanTransportAdapter {
  int probeCalls = 0;
  int uploadCalls = 0;
  Object? probeError;
  Object? uploadError;
  Completer<void>? uploadGate;
  final List<String> seenHosts = [];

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
      message: 'not implemented in fake LAN adapter',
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
    seenHosts.add(host);
    if (probeError != null) {
      throw probeError!;
    }
    return frb_ble.ProbedDisplayConfig(
      deviceKey: deviceKey,
      configReadOk: true,
      panelWidth: 296,
      panelHeight: 128,
      colorSchemeWire: 0,
      hasCalibration: false,
      driveModes: const [],
      friendlyName: 'LAN Probed',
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
    seenHosts.add(req.host);
    if (uploadGate != null) {
      await uploadGate!.future;
    }
    if (uploadError != null) {
      throw uploadError!;
    }
    return frb_ble.TransferSessionReport(
      jobId: req.jobId,
      connectionId: BigInt.zero,
      deviceKey: req.deviceKey,
      simulated: false,
      attMtu: null,
      maxWriteValue: 4094,
      maxWriteNrValue: 4094,
      configReadOk: true,
      panelWidth: 296,
      panelHeight: 128,
      colorSchemeWire: 0,
      compressedUpload: false,
      outcome: 'completed',
      writes: BigInt.from(4),
      retransmissions: BigInt.zero,
      rawBytes: BigInt.from(4736),
      encodedBytes: BigInt.from(4736),
      transferUs: BigInt.from(10000),
      refreshUs: BigInt.from(10000),
      e2EUs: BigInt.from(20000),
      error: null,
    );
  }
}

class _FakeIntakeDriver implements ImageIntakeDriver {
  @override
  Stream<ImageIntakeBatch> get incomingShareStream => const Stream.empty();

  @override
  Future<ImageIntakeBatch?> getInitialSharedBatch() async => null;

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async => null;

  @override
  Future<void> clearTransientIntakeCache() async {}

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async => Uint8List(0);
}

class _FakeQuickSendDriver implements QuickSendDriver {
  final _ctrl = StreamController<void>.broadcast();
  final List<({String? targetName, String state})> tileUpdates = [];

  @override
  Stream<void> get quickSendEvents => _ctrl.stream;

  @override
  Future<bool> consumePendingQuickSend() async => false;

  @override
  Future<void> updateTileState({
    required String? targetName,
    required String state,
  }) async {
    tileUpdates.add((targetName: targetName, state: state));
  }

  Future<void> dispose() => _ctrl.close();
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  final libPath = _locateDebugBridgeLib();
  final extLib = libPath == null ? null : ExternalLibrary.open(libPath);

  setUpAll(() async {
    if (extLib != null) {
      await ensureRustLibInitialized(externalLibrary: extLib);
    }
  });

  group('OD-183: HardwareId route merging & reachability', () {
    test(
      'remembered lan:<MAC> resolves live BLE observation by hardwareId and tracks isLanReachable',
      () async {
        var now = DateTime(2026, 12, 22, 12, 0);
        final reg = DeviceRegistry(
          store: SessionOnlyDeviceStore(),
          clock: () => now,
        );
        const mac = 'AA:BB:CC:11:22:33';
        const lanKey = 'lan:$mac';
        final wifiEp = LanEndpoint.tryParse(
          '192.168.1.50',
          2446,
          linkClass: LanLinkClass.wifi,
        )!;

        await reg.execute(
          ClaimTargetCommand(
            deviceKey: lanKey,
            hardwareId: mac,
            manualLanEndpoint: wifiEp,
          ),
        );
        await reg.execute(
          RecordVerifiedAliasCommand(
            deviceKey: lanKey,
            hardwareId: mac,
            route: VerifiedRouteBinding(
              kind: RegistryRouteKind.lan,
              address: lanKey,
              lanEndpoint: wifiEp,
            ),
          ),
        );

        // Persisted LAN route is known (`isLanDevice`), but NOT reachable while unheard.
        expect(reg.isLanDevice(lanKey), isTrue);
        expect(reg.isLanReachable(lanKey), isFalse);
        expect(reg.isHeard(lanKey), isFalse);

        // BLE scan hears the same physical display by hardwareId (Wi-Fi off).
        reg.beginBleScan(BigInt.from(1));
        reg.recordBleObservation(
          scanGeneration: BigInt.from(1),
          deviceKey: mac,
          localName: 'OD-112233',
          rssi: -62,
          hardwareId: mac,
        );

        expect(reg.isHeard(lanKey), isTrue);
        expect(reg.isLanReachable(lanKey), isFalse);

        final res = reg.resolveTarget(lanKey);
        final bleRoute = res.routes
            .where((r) => r.kind == RegistryRouteKind.ble)
            .single;
        final lanRoute = res.routes
            .where((r) => r.kind == RegistryRouteKind.lan)
            .single;
        expect(bleRoute.address, mac);
        expect(bleRoute.reachable, isTrue);
        expect(bleRoute.rssi, -62);
        expect(lanRoute.reachable, isFalse);

        // mDNS hears the LAN route -> isLanReachable becomes true.
        final lanGen = reg.beginLanDiscovery();
        reg.recordLanObservation(
          lanGeneration: lanGen,
          deviceKey: lanKey,
          endpoint: wifiEp,
          hardwareId: mac,
        );
        expect(reg.isLanReachable(lanKey), isTrue);
      },
    );

    test(
      'LanEndpoint.isThreadLink prioritizes net= TXT over IPv6 ULA heuristic',
      () {
        final explicitWifiOnUla = LanEndpoint.tryParse(
          'fd12:3456::1',
          2446,
          linkClass: LanLinkClass.wifi,
        )!;
        expect(explicitWifiOnUla.isThreadLink, isFalse);

        final explicitThreadOnV4 = LanEndpoint.tryParse(
          '192.168.1.99',
          2446,
          linkClass: LanLinkClass.thread,
        )!;
        expect(explicitThreadOnV4.isThreadLink, isTrue);

        final legacyUla = LanEndpoint.tryParse('fd12:3456::1', 2446)!;
        expect(legacyUla.isThreadLink, isTrue);

        final legacyLinkLocal = LanEndpoint.tryParse('[fe80::1234]', 2446)!;
        expect(legacyLinkLocal.isThreadLink, isTrue);

        final legacyV4 = LanEndpoint.tryParse('192.168.1.50', 2446)!;
        expect(legacyV4.isThreadLink, isFalse);
      },
    );
  });

  group('OD-183: Auto route priority & LAN->BLE fallback', () {
    test(
      'auto route priority: Wi-Fi LAN > BLE (>= -75 dBm) > Thread LAN > BLE (< -75 dBm)',
      () async {
        expect(extLib, isNotNull, reason: 'build od-bridge before running');
        var now = DateTime(2026, 12, 22, 12, 0);
        final driver = _FakeBleDriver();
        final lan = _FakeLanAdapter();
        final ctrl = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: extLib,
          registryStore: SessionOnlyDeviceStore(),
          clock: () => now,
          lanAdapter: lan,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        addTearDown(() async {
          ctrl.dispose();
          await driver.dispose();
        });

        const mac = 'AA:BB:CC:44:55:66';
        const lanKey = 'lan:$mac';
        await ctrl.registry.execute(
          const ClaimTargetCommand(deviceKey: mac, hardwareId: mac),
        );

        // Also seed a cached panel config so simulated BLE upload skips unknown-dim probe.
        await ctrl.registry.execute(
          ApplyProbeMetadataCommand(
            deviceKey: mac,
            expectedMembershipGeneration: ctrl.registry.membershipGenerationFor(
              mac,
            ),
            config: const frb_ble.ProbedDisplayConfig(
              deviceKey: mac,
              configReadOk: true,
              panelWidth: 24,
              panelHeight: 8,
              colorSchemeWire: 0,
              hasCalibration: false,
              driveModes: [],
              activeWidthMm: 0,
              activeHeightMm: 0,
              screenDiagonalTenthsInch: 0,
              displayCount: 1,
            ),
          ),
        );

        Future<String> sendAuto() async {
          final report = await ctrl.sendUploadWithRoute(
            deviceKeyOverride: mac,
            routePreference: TransportRoutePreference.auto,
          );
          expect(report?.outcome, 'completed');
          return ctrl.transportRunner.lastUploadTransport;
        }

        // Case 1: Wi-Fi LAN reachable + strong BLE (-55 dBm) -> Wi-Fi LAN wins.
        final wifiEp = LanEndpoint.tryParse(
          '192.168.1.60',
          2446,
          linkClass: LanLinkClass.wifi,
        )!;
        ctrl.registry.beginBleScan(BigInt.from(1));
        ctrl.registry.recordBleObservation(
          scanGeneration: BigInt.from(1),
          deviceKey: mac,
          rssi: -55,
          hardwareId: mac,
        );
        var lanGen = ctrl.registry.beginLanDiscovery();
        ctrl.registry.recordLanObservation(
          lanGeneration: lanGen,
          deviceKey: lanKey,
          endpoint: wifiEp,
          hardwareId: mac,
        );
        expect(await sendAuto(), 'lan');
        expect(lan.uploadCalls, 1);

        // Case 2: Thread LAN (net=thread) + strong BLE (-75 dBm boundary) -> BLE wins.
        final threadEp = LanEndpoint.tryParse(
          'fd12:3456::66',
          2446,
          linkClass: LanLinkClass.thread,
        )!;
        ctrl.registry.recordBleObservation(
          scanGeneration: BigInt.from(1),
          deviceKey: mac,
          rssi: -75,
          hardwareId: mac,
        );
        lanGen = ctrl.registry.beginLanDiscovery();
        ctrl.registry.recordLanObservation(
          lanGeneration: lanGen,
          deviceKey: lanKey,
          endpoint: threadEp,
          hardwareId: mac,
        );
        expect(await sendAuto(), 'ble');
        expect(lan.uploadCalls, 1);

        // Case 3: Thread LAN + weak BLE (-76 dBm) -> Thread LAN wins.
        ctrl.registry.beginBleScan(BigInt.from(2));
        expect(
          ctrl.registry.recordBleObservation(
            scanGeneration: BigInt.from(2),
            deviceKey: mac,
            rssi: -76,
            hardwareId: mac,
          ),
          isTrue,
        );
        expect(await sendAuto(), 'lan');
        expect(lan.uploadCalls, 2);

        // Case 4: Explicit BLE override still picks BLE even when Wi-Fi LAN is live.
        lanGen = ctrl.registry.beginLanDiscovery();
        ctrl.registry.recordLanObservation(
          lanGeneration: lanGen,
          deviceKey: lanKey,
          endpoint: wifiEp,
          hardwareId: mac,
        );
        final forcedBle = await ctrl.sendUploadWithRoute(
          deviceKeyOverride: mac,
          routePreference: TransportRoutePreference.ble,
        );
        expect(forcedBle?.outcome, 'completed');
        expect(ctrl.transportRunner.lastUploadTransport, 'ble');
        expect(lan.uploadCalls, 2);

        // Case 5: Wi-Fi off (LAN expires after TTL) + weak BLE (-88 dBm) -> BLE wins immediately.
        now = now.add(const Duration(minutes: 6));
        ctrl.registry.beginBleScan(BigInt.from(3));
        expect(
          ctrl.registry.recordBleObservation(
            scanGeneration: BigInt.from(3),
            deviceKey: mac,
            rssi: -88,
            hardwareId: mac,
          ),
          isTrue,
        );
        expect(ctrl.isLanReachable(mac), isFalse);
        expect(await sendAuto(), 'ble');
        expect(
          lan.uploadCalls,
          2,
          reason: 'must not attempt unreachable LAN when BLE is heard',
        );
      },
    );

    test(
      'auto falls back cleanly from failed LAN connect to BLE and cools down LAN; strict lan never falls back',
      () async {
        expect(extLib, isNotNull, reason: 'build od-bridge before running');
        var now = DateTime(2026, 12, 22, 12, 0);
        final driver = _FakeBleDriver();
        final lan = _FakeLanAdapter()
          ..uploadError = StateError('LAN connect failed: network unreachable')
          ..probeError = StateError('LAN connect failed: network unreachable');
        final ctrl = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: extLib,
          registryStore: SessionOnlyDeviceStore(),
          clock: () => now,
          lanAdapter: lan,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        addTearDown(() async {
          ctrl.dispose();
          await driver.dispose();
        });

        const mac = 'AA:BB:CC:77:88:99';
        const lanKey = 'lan:$mac';
        final wifiEp = LanEndpoint.tryParse(
          '192.168.1.77',
          2446,
          linkClass: LanLinkClass.wifi,
        )!;
        await ctrl.registry.execute(
          ClaimTargetCommand(
            deviceKey: lanKey,
            hardwareId: mac,
            manualLanEndpoint: wifiEp,
          ),
        );
        await ctrl.registry.execute(
          ApplyProbeMetadataCommand(
            deviceKey: lanKey,
            expectedMembershipGeneration: ctrl.registry.membershipGenerationFor(
              lanKey,
            ),
            config: const frb_ble.ProbedDisplayConfig(
              deviceKey: lanKey,
              configReadOk: true,
              panelWidth: 24,
              panelHeight: 8,
              colorSchemeWire: 0,
              hasCalibration: false,
              driveModes: [],
              activeWidthMm: 0,
              activeHeightMm: 0,
              screenDiagonalTenthsInch: 0,
              displayCount: 1,
            ),
          ),
        );

        // Neither route heard yet: auto tries LAN, connect fails, falls back to BLE!
        final first = await ctrl.sendUploadWithRoute(
          deviceKeyOverride: lanKey,
          routePreference: TransportRoutePreference.auto,
        );
        expect(first?.outcome, 'completed');
        expect(ctrl.transportRunner.lastUploadTransport, 'ble');
        expect(lan.uploadCalls, 1);
        expect(ctrl.transportRunner.isLanEndpointInCooldown(wifiEp), isTrue);

        // Second auto upload within 60 s cooldown skips LAN immediately -> 0 extra LAN calls.
        final second = await ctrl.sendUploadWithRoute(
          deviceKeyOverride: lanKey,
          routePreference: TransportRoutePreference.auto,
        );
        expect(second?.outcome, 'completed');
        expect(ctrl.transportRunner.lastUploadTransport, 'ble');
        expect(lan.uploadCalls, 1);

        // Strict LAN mode never falls back to BLE even when BLE address exists.
        final strictLan = await ctrl.sendUploadWithRoute(
          deviceKeyOverride: lanKey,
          routePreference: TransportRoutePreference.lan,
        );
        expect(strictLan?.outcome, 'error');
        expect(lan.uploadCalls, 2);

        // Clearing cooldown (as on next mDNS discovery) re-enables LAN.
        ctrl.transportRunner.clearLanCooldown(wifiEp);
        expect(ctrl.transportRunner.isLanEndpointInCooldown(wifiEp), isFalse);
      },
    );

    test(
      'LAN upload emits connecting (not uploading) while TCP connect is pending',
      () async {
        expect(extLib, isNotNull, reason: 'build od-bridge before running');
        final driver = _FakeBleDriver();
        final gate = Completer<void>();
        final lan = _FakeLanAdapter()..uploadGate = gate;
        final ctrl = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: extLib,
          registryStore: SessionOnlyDeviceStore(),
          lanAdapter: lan,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        addTearDown(() async {
          if (!gate.isCompleted) gate.complete();
          ctrl.dispose();
          await driver.dispose();
        });

        const mac = 'AA:BB:CC:99:AA:BB';
        final ep = LanEndpoint.tryParse(
          '192.168.1.88',
          2446,
          linkClass: LanLinkClass.wifi,
        )!;
        await ctrl.registry.execute(
          ClaimTargetCommand(
            deviceKey: mac,
            hardwareId: mac,
            manualLanEndpoint: ep,
          ),
        );

        final stages = <String>[];
        ctrl.addListener(() {
          final st = ctrl.progressForDevice(mac)?.stage;
          if (st != null && (stages.isEmpty || stages.last != st)) {
            stages.add(st);
          }
        });

        final future = ctrl.sendUploadWithRoute(
          deviceKeyOverride: mac,
          routePreference: TransportRoutePreference.lan,
        );
        await Future<void>.delayed(const Duration(milliseconds: 20));
        expect(stages, ['connecting']);

        gate.complete();
        final report = await future;
        expect(report?.outcome, 'completed');
      },
    );
  });

  group('OD-183: Always-visible BLE/CDM chip & reachability-aware QuickSend', () {
    test(
      'CompanionAssociationController stays active on dual-route LAN MAC targets and disables IP-only LAN',
      () async {
        final revision = ValueNotifier<int>(0);
        addTearDown(revision.dispose);

        final dualCtrl = CompanionAssociationController(
          deviceKey: 'lan:AA:BB:CC:DD:EE:10',
          isLan: true,
          revisionListenable: revision,
          isSupported: () async => true,
          getAssociations: () async => const {'AA:BB:CC:DD:EE:10'},
          getPresentDevices: () async => const {'AA:BB:CC:DD:EE:10'},
          associate: (_) async {},
          disassociate: (_) async {},
        );
        addTearDown(dualCtrl.dispose);
        await Future<void>.delayed(Duration.zero);
        expect(dualCtrl.state.supported, isTrue);
        expect(dualCtrl.state.associated, isTrue);
        expect(dualCtrl.state.present, isTrue);

        final ipOnlyCtrl = CompanionAssociationController(
          deviceKey: 'lan:192.168.1.50:2446',
          isLan: true,
          revisionListenable: revision,
          isSupported: () async => true,
          getAssociations: () async => const {},
          getPresentDevices: () async => const {},
          associate: (_) async {},
          disassociate: (_) async {},
        );
        addTearDown(ipOnlyCtrl.dispose);
        await Future<void>.delayed(Duration.zero);
        expect(ipOnlyCtrl.state.supported, isFalse);
      },
    );

    testWidgets(
      'DisplayStudioCard renders BLE/CDM chip alongside LAN chip for dual-route devices',
      (tester) async {
        debugDefaultTargetPlatformOverride = TargetPlatform.android;
        const channel = MethodChannel(
          'org.opendisplay.studio/companion_device',
        );
        TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
            .setMockMethodCallHandler(channel, (call) async {
              switch (call.method) {
                case 'isSupported':
                  return true;
                case 'getAssociations':
                  return <String>['AA:BB:CC:DD:EE:20'];
                case 'getPresentDevices':
                  return <String>['AA:BB:CC:DD:EE:20'];
                default:
                  return null;
              }
            });
        addTearDown(() {
          debugDefaultTargetPlatformOverride = null;
          TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
              .setMockMethodCallHandler(channel, null);
        });

        final tag = frb_ble.DiscoveredDisplay(
          deviceKey: 'lan:AA:BB:CC:DD:EE:20',
          scanGeneration: BigInt.one,
          localName: 'Bedroom Frame',
          rssi: -60,
          hasMsd: false,
          batteryMv: null,
          temperatureC: null,
        );

        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: DisplayStudioCard(
                tag: tag,
                isSelected: false,
                isClaimed: true,
                isHeard: true,
                isLan: true,
                isProbing: false,
                isUploadingThis: false,
                anyUploading: false,
                onSelect: () {},
                onClaim: () {},
                onIgnore: () {},
                onPickPhoto: () {},
                onRotate: () {},
                onToggleFitMode: () {},
                onToggleAutoContrast: (_) {},
                onAlgorithmChanged: (_) {},
                onDriveModeChanged: (_) {},
                onPrevPhoto: () {},
                onNextPhoto: () {},
                onSend: () {},
                onCancelUpload: () {},
                onDismissReport: () {},
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();

        expect(find.text('LAN'), findsOneWidget);
        expect(find.byIcon(Icons.lan), findsOneWidget);
        expect(find.text('CDM · Ready'), findsOneWidget);
      },
    );

    testWidgets(
      'DisplayStudioCard surfaces Thread, Wi-Fi, and legacy LAN transport labels',
      (tester) async {
        final origPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.android;
        final messenger =
            TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger;
        messenger.setMockMethodCallHandler(
          const MethodChannel('opendisplay.studio/companion_device'),
          (call) async {
            if (call.method == 'isSupported') return false;
            return null;
          },
        );
        addTearDown(() {
          messenger.setMockMethodCallHandler(
            const MethodChannel('opendisplay.studio/companion_device'),
            null,
          );
          debugDefaultTargetPlatformOverride = origPlatform;
        });

        final tag = frb_ble.DiscoveredDisplay(
          deviceKey: 'lan:AA:BB:CC:DD:EE:44',
          scanGeneration: BigInt.one,
          localName: 'Studio Frame',
          rssi: -60,
          hasMsd: false,
          batteryMv: null,
          temperatureC: null,
        );

        Widget buildCard(LanEndpoint? ep) => MaterialApp(
          home: Scaffold(
            body: DisplayStudioCard(
              tag: tag,
              isSelected: false,
              isClaimed: true,
              isHeard: true,
              isLan: true,
              lanEndpoint: ep,
              isProbing: false,
              isUploadingThis: false,
              anyUploading: false,
              onSelect: () {},
              onClaim: () {},
              onIgnore: () {},
              onPickPhoto: () {},
              onRotate: () {},
              onToggleFitMode: () {},
              onToggleAutoContrast: (_) {},
              onAlgorithmChanged: (_) {},
              onDriveModeChanged: (_) {},
              onPrevPhoto: () {},
              onNextPhoto: () {},
              onSend: () {},
              onCancelUpload: () {},
              onDismissReport: () {},
            ),
          ),
        );

        // 1. Explicit net=thread -> Thread + Icons.hub_outlined
        await tester.pumpWidget(
          buildCard(
            LanEndpoint.tryParse(
              'fd11:22::10',
              2446,
              linkClass: LanLinkClass.thread,
            ),
          ),
        );
        await tester.pumpAndSettle();
        expect(find.text('Thread'), findsOneWidget);
        expect(find.byIcon(Icons.hub_outlined), findsOneWidget);

        // 2. Legacy IPv6 ULA without net= -> Thread fallback
        await tester.pumpWidget(
          buildCard(LanEndpoint.tryParse('fd11:22::11', 2446)),
        );
        await tester.pumpAndSettle();
        expect(find.text('Thread'), findsOneWidget);
        expect(find.byIcon(Icons.hub_outlined), findsOneWidget);

        // 3. Explicit net=wifi -> Wi-Fi + Icons.wifi
        await tester.pumpWidget(
          buildCard(
            LanEndpoint.tryParse(
              '192.168.1.44',
              2446,
              linkClass: LanLinkClass.wifi,
            ),
          ),
        );
        await tester.pumpAndSettle();
        expect(find.text('Wi-Fi'), findsOneWidget);
        expect(find.byIcon(Icons.wifi), findsOneWidget);

        // 4. Legacy/unknown IPv4 without net= -> LAN + Icons.lan
        await tester.pumpWidget(
          buildCard(LanEndpoint.tryParse('192.168.1.44', 2446)),
        );
        await tester.pumpAndSettle();
        expect(find.text('LAN'), findsOneWidget);
        expect(find.byIcon(Icons.lan), findsOneWidget);
      },
    );

    test(
      'QuickSendCoordinator requires BLE permissions when persisted LAN is unreachable (Wi-Fi off)',
      () async {
        expect(extLib, isNotNull, reason: 'build od-bridge before running');
        final driver = _FakeBleDriver()
          ..nextStatus = BleAdapterStatus.permissionDenied;
        final qsDriver = _FakeQuickSendDriver();
        final ble = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: extLib,
          registryStore: SessionOnlyDeviceStore(),
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        final intake = ImageIntakeController(driver: _FakeIntakeDriver());
        final snacks = <String>[];
        final qs = QuickSendCoordinator(
          driver: qsDriver,
          ble: ble,
          intake: intake,
          onShowSnack: snacks.add,
          onNavigateToStudio: () {},
          onSendToSelectedTag: ({String trigger = 'foreground'}) async => true,
        );
        addTearDown(() async {
          qs.dispose();
          intake.dispose();
          ble.dispose();
          await qsDriver.dispose();
          await driver.dispose();
        });

        const mac = 'AA:BB:CC:DD:EE:30';
        const lanKey = 'lan:$mac';
        final ep = LanEndpoint.tryParse(
          '192.168.1.30',
          2446,
          linkClass: LanLinkClass.wifi,
        )!;
        await ble.registry.execute(
          ClaimTargetCommand(
            deviceKey: lanKey,
            hardwareId: mac,
            manualLanEndpoint: ep,
          ),
        );
        ble.selectTag(ble.visibleTags.single);
        await ble.startScan();
        expect(ble.status, BleAdapterStatus.permissionDenied);
        expect(ble.isLanDevice(lanKey), isTrue);
        expect(ble.isLanReachable(lanKey), isFalse);

        // Persisted LAN is unreachable -> QuickSend must report permission_denied!
        qs.syncTile();
        expect(qsDriver.tileUpdates.last.state, 'permission_denied');

        // Once LAN becomes reachable via mDNS, QuickSend transitions back to idle!
        final lanGen = ble.registry.beginLanDiscovery();
        ble.registry.recordLanObservation(
          lanGeneration: lanGen,
          deviceKey: lanKey,
          endpoint: ep,
          hardwareId: mac,
        );
        expect(ble.isLanReachable(lanKey), isTrue);
        qs.syncTile();
        expect(qsDriver.tileUpdates.last.state, 'idle');
      },
    );

    testWidgets(
      'DisplayStudioCard surfaces live available vs unavailable Thread and BLE pills from Rust policy',
      (tester) async {
        final origPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.linux;
        addTearDown(() => debugDefaultTargetPlatformOverride = origPlatform);

        final threadEp = LanEndpoint.tryParse(
          'fd05:e38:f42b:1::40f2',
          2446,
          linkClass: LanLinkClass.thread,
        )!;
        final tag = frb_ble.DiscoveredDisplay(
          deviceKey: 'DF:B0:9C:DF:9D:48',
          localName: 'Office',
          rssi: -64,
          hasMsd: true,
          scanGeneration: BigInt.one,
        );

        // Case 1: Thread unavailable + strong BLE available (e.g. Wi-Fi off).
        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: DisplayStudioCard(
                tag: tag,
                isSelected: false,
                isClaimed: true,
                isHeard: true,
                isLan: false,
                lanEndpoint: threadEp,
                routeAvailability: TransportRouteAvailability(
                  bleConfigured: true,
                  bleAvailable: true,
                  bleRssi: -64,
                  bleStrongSignal: true,
                  lanEndpoint: threadEp,
                  lanAvailable: false,
                  preferredAutoRoute: 'ble',
                ),
                isProbing: false,
                isUploadingThis: false,
                anyUploading: false,
                onSelect: () {},
                onClaim: () {},
                onIgnore: () {},
                onPickPhoto: () {},
                onRotate: () {},
                onToggleFitMode: () {},
                onToggleAutoContrast: (_) {},
                onAlgorithmChanged: (_) {},
                onDriveModeChanged: (_) {},
                onPrevPhoto: () {},
                onNextPhoto: () {},
                onSend: () {},
                onCancelUpload: () {},
                onDismissReport: () {},
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();

        expect(find.text('Thread'), findsOneWidget);
        expect(find.text('BLE'), findsOneWidget);
        expect(
          find.byTooltip('Thread · Unavailable'),
          findsOneWidget,
        );
        expect(
          find.byTooltip('BLE · Available (-64 dBm, strong) · active route'),
          findsOneWidget,
        );

        // Case 2: Thread available + BLE unavailable (e.g. Living Room out of BLE range).
        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: DisplayStudioCard(
                tag: tag,
                isSelected: false,
                isClaimed: true,
                isHeard: true,
                isLan: true,
                lanEndpoint: threadEp,
                routeAvailability: TransportRouteAvailability(
                  bleConfigured: true,
                  bleAvailable: false,
                  lanEndpoint: threadEp,
                  lanAvailable: true,
                  preferredAutoRoute: 'lan',
                ),
                isProbing: false,
                isUploadingThis: false,
                anyUploading: false,
                onSelect: () {},
                onClaim: () {},
                onIgnore: () {},
                onPickPhoto: () {},
                onRotate: () {},
                onToggleFitMode: () {},
                onToggleAutoContrast: (_) {},
                onAlgorithmChanged: (_) {},
                onDriveModeChanged: (_) {},
                onPrevPhoto: () {},
                onNextPhoto: () {},
                onSend: () {},
                onCancelUpload: () {},
                onDismissReport: () {},
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();

        expect(
          find.byTooltip('Thread · Available (active route)'),
          findsOneWidget,
        );
        expect(find.byTooltip('BLE · Unavailable'), findsOneWidget);
      },
    );

    test(
      'CDM presence marks BLE available without active scan and outranks Thread via Rust policy',
      () async {
        final driver = _FakeBleDriver();
        final ble = BleBridgeController(
          driver: driver,
          simulated: true,
          registryStore: SessionOnlyDeviceStore(),
          externalLibrary: extLib,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        addTearDown(() => ble.close());

        const mac = 'DF:B0:9C:DF:9D:48';
        const lanKey = 'lan:$mac';
        final threadEp = LanEndpoint.tryParse(
          'fd05:e38:f42b:1::40f2',
          2446,
          linkClass: LanLinkClass.thread,
        )!;
        await ble.registry.execute(
          ClaimTargetCommand(
            deviceKey: lanKey,
            hardwareId: mac,
            manualLanEndpoint: threadEp,
          ),
        );
        final lanGen = ble.registry.beginLanDiscovery();
        ble.registry.recordLanObservation(
          lanGeneration: lanGen,
          deviceKey: lanKey,
          endpoint: threadEp,
          hardwareId: mac,
        );

        // Before CDM presence or BLE scan: Thread is available, BLE is unavailable.
        final before = ble.routeAvailabilityFor(lanKey);
        expect(before.lanAvailable, isTrue);
        expect(before.bleAvailable, isFalse);
        expect(before.preferredAutoRoute, 'lan');

        // Android CDM reports `onDeviceAppeared` -> BLE becomes available (rssi=null)
        // and outranks Thread under Rust `evaluate_transport_route`.
        expect(ble.registry.updateCompanionPresentMacs({mac}), isTrue);
        final withCdm = ble.routeAvailabilityFor(lanKey);
        expect(withCdm.lanAvailable, isTrue);
        expect(withCdm.bleAvailable, isTrue);
        expect(withCdm.bleRssi, isNull);
        expect(withCdm.preferredAutoRoute, 'ble');

        // CDM disappears -> falls back cleanly to Thread.
        expect(ble.registry.updateCompanionPresentMacs(const <String>{}), isTrue);
        final afterGone = ble.routeAvailabilityFor(lanKey);
        expect(afterGone.bleAvailable, isFalse);
        expect(afterGone.preferredAutoRoute, 'lan');
      },
    );

    test(
      'temporary route preference lives in Rust, expires after 15m, and updates on fallback',
      () async {
        var now = DateTime(2026, 12, 23, 9, 0);
        final driver = _FakeBleDriver();
        final ble = BleBridgeController(
          driver: driver,
          simulated: true,
          registryStore: SessionOnlyDeviceStore(),
          externalLibrary: extLib,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
          clock: () => now,
        );
        addTearDown(() => ble.close());

        const mac = 'AA:BB:CC:DD:EE:99';
        const lanKey = 'lan:$mac';
        final threadEp = LanEndpoint.tryParse(
          'fd05:e38:f42b:1::9999',
          2446,
          linkClass: LanLinkClass.thread,
        )!;
        await ble.registry.execute(
          ClaimTargetCommand(
            deviceKey: lanKey,
            hardwareId: mac,
            manualLanEndpoint: threadEp,
          ),
        );
        final lanGen = ble.registry.beginLanDiscovery();
        ble.registry.recordLanObservation(
          lanGeneration: lanGen,
          deviceKey: lanKey,
          endpoint: threadEp,
          hardwareId: mac,
        );
        ble.registry.beginBleScan(BigInt.one);
        ble.registry.recordBleObservation(
          scanGeneration: BigInt.one,
          deviceKey: mac,
          rssi: -60,
          hardwareId: mac,
        );

        // Auto prefers strong BLE (-60 dBm) over Thread.
        expect(ble.routeAvailabilityFor(lanKey).pinnedRoute, isNull);
        expect(ble.routeAvailabilityFor(lanKey).preferredAutoRoute, 'ble');

        // Tap Thread chip -> temporary preference stored in Rust.
        ble.toggleRoutePreference(lanKey, 'lan');
        expect(ble.routeAvailabilityFor(lanKey).pinnedRoute, 'lan');

        // Advance clock past 15-minute TTL -> automatically expires back to Auto.
        now = now.add(const Duration(minutes: 15));
        expect(ble.routeAvailabilityFor(lanKey).pinnedRoute, isNull);

        // Re-prefer Thread, then tap Thread again -> returns to Auto immediately.
        ble.toggleRoutePreference(lanKey, 'lan');
        expect(ble.routeAvailabilityFor(lanKey).pinnedRoute, 'lan');
        ble.toggleRoutePreference(lanKey, 'lan');
        expect(ble.routeAvailabilityFor(lanKey).pinnedRoute, isNull);
      },
    );

    test(
      'stale auto-discovered LAN route hides LAN badge on BLE-capable devices while manual LAN stays visible',
      () async {
        final now = DateTime.utc(2026, 12, 25, 22, 0);
        final driver = _FakeBleDriver();
        final ble = BleBridgeController(
          driver: driver,
          simulated: true,
          registryStore: SessionOnlyDeviceStore(),
          externalLibrary: extLib,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
          clock: () => now,
        );
        addTearDown(() => ble.close());

        // Device 1: was once discovered via mDNS/Thread (`verifiedRoutes` only,
        // NOT `manualLanEndpoint`), now BLE-only and absent from DNS-SD.
        const staleMac = 'E1:96:E3:FA:E5:EC';
        const staleLanKey = 'lan:$staleMac';
        final oldThreadEp = LanEndpoint.tryParse(
          'fd05:e38:f42b:1::beef',
          2446,
          linkClass: LanLinkClass.thread,
        )!;
        await ble.registry.execute(
          ClaimTargetCommand(
            deviceKey: staleMac,
            hardwareId: staleMac,
          ),
        );
        await ble.registry.execute(
          RecordVerifiedAliasCommand(
            deviceKey: staleLanKey,
            hardwareId: staleMac,
            route: VerifiedRouteBinding(
              kind: RegistryRouteKind.lan,
              address: staleLanKey,
              lanEndpoint: oldThreadEp,
            ),
          ),
        );
        ble.registry.beginBleScan(BigInt.one);
        ble.registry.recordBleObservation(
          scanGeneration: BigInt.one,
          deviceKey: staleMac,
          rssi: -62,
          hardwareId: staleMac,
        );

        final staleAvail = ble.routeAvailabilityFor(staleMac);
        expect(staleAvail.bleConfigured, isTrue);
        expect(staleAvail.bleAvailable, isTrue);
        expect(staleAvail.hasLan, isFalse);
        expect(staleAvail.lanEndpoint, isNull);

        // Device 2: explicit manual LAN endpoint still shows unavailable LAN badge.
        const manualMac = 'AA:BB:CC:DD:EE:02';
        final manualEp = LanEndpoint.tryParse('192.168.88.55', 2446)!;
        await ble.registry.execute(
          ClaimTargetCommand(
            deviceKey: manualMac,
            hardwareId: manualMac,
            manualLanEndpoint: manualEp,
          ),
        );
        final manualAvail = ble.routeAvailabilityFor(manualMac);
        expect(manualAvail.hasLan, isTrue);
        expect(manualAvail.lanAvailable, isFalse);
        expect(manualAvail.lanEndpoint, manualEp);
      },
    );
  });
}
