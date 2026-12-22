import 'dart:async';
import 'dart:convert';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/device_registry.dart';
import 'package:opendisplay_studio/src/ble/device_registry_models.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;

/// Controllable in-memory store that can pause, reorder, or fail commits
/// deterministically to test two-client races and retryable failures.
class _ControllableDeviceStore implements DeviceRegistryStore {
  _ControllableDeviceStore([this._json]);

  String? _json;
  int commitAttempts = 0;
  int loadCalls = 0;
  DeviceStoreStatus? failNextCommitWith;
  Completer<void>? nextCommitGate;

  String? get rawJson => _json;

  void setRawForTest(String? raw) {
    _json = raw;
  }

  @override
  bool get isSessionOnly => false;

  int _currentRevision() {
    final raw = _json;
    if (raw == null || raw.isEmpty) return 0;
    try {
      final map = jsonDecode(raw) as Map<String, dynamic>;
      final rev = map['revision'];
      if (rev is int && rev >= 0) return rev;
    } catch (_) {}
    return 0;
  }

  @override
  Future<DeviceStoreLoadResult> load() async {
    loadCalls += 1;
    if (_json == null || _json!.isEmpty) {
      return const DeviceStoreLoadResult(status: DeviceStoreStatus.absent);
    }
    return DeviceStoreLoadResult(
      status: DeviceStoreStatus.ok,
      rawJson: _json,
    );
  }

  @override
  Future<DeviceStoreCommitResult> commit({
    required int expectedRevision,
    required int nextRevision,
    required String json,
  }) async {
    commitAttempts += 1;
    final gate = nextCommitGate;
    if (gate != null) {
      nextCommitGate = null;
      await gate.future;
    }
    final forcedFailure = failNextCommitWith;
    if (forcedFailure != null) {
      failNextCommitWith = null;
      return DeviceStoreCommitResult(
        committed: false,
        status: forcedFailure,
        errorMessage: 'Injected failure: ${forcedFailure.name}',
      );
    }
    final currentRev = _currentRevision();
    if (expectedRevision != currentRev) {
      return DeviceStoreCommitResult(
        committed: false,
        status: DeviceStoreStatus.ok,
        conflict: true,
        currentJson: _json,
        errorMessage: 'Expected rev $expectedRevision, actual $currentRev',
      );
    }
    _json = json;
    return const DeviceStoreCommitResult(
      committed: true,
      status: DeviceStoreStatus.ok,
    );
  }
}

frb_ble.ProbedDisplayConfig _sampleConfig(
  String key, {
  int width = 800,
  int height = 480,
  int scheme = 4,
  bool configReadOk = true,
  bool hasCalibration = true,
  String? friendlyName = 'Panel-A',
  String? modelName = 'X4',
  String? manufacturerName = 'OpenDisplay',
  String? deviceLocation = 'Desk',
  int activeWidthMm = 160,
  int activeHeightMm = 96,
  int diagonalTenths = 75,
  int displayCount = 1,
}) {
  return frb_ble.ProbedDisplayConfig(
    deviceKey: key,
    configReadOk: configReadOk,
    panelWidth: width,
    panelHeight: height,
    colorSchemeWire: scheme,
    hasCalibration: hasCalibration,
    driveModes: [
      const frb_ble.DisplayDriveMode(
        modeIndex: 0,
        colorSchemeWire: 4,
        passes: 2,
        supported: true,
        name: 'Spectra6',
      ),
      const frb_ble.DisplayDriveMode(
        modeIndex: 1,
        colorSchemeWire: 0,
        passes: 1,
        supported: false,
        name: 'FastMono',
      ),
    ],
    friendlyName: friendlyName,
    modelName: modelName,
    manufacturerName: manufacturerName,
    deviceLocation: deviceLocation,
    activeWidthMm: activeWidthMm,
    activeHeightMm: activeHeightMm,
    screenDiagonalTenthsInch: diagonalTenths,
    displayCount: displayCount,
  );
}

void main() {
  group('OD-148 Codec characterization and migration', () {
    test(
      'losslessly imports legacy v1 payload with all config fields, drive modes, LAN endpoint, custom extras, and null vs zero',
      () {
        final legacyJson = jsonEncode({
          'claimed': ['AA:BB:CC:DD:EE:01', 'lan:192.168.1.50:2446'],
          'ignored': ['AA:BB:CC:DD:EE:02'],
          'customRootTag': 'keep-me',
          'devices': [
            {
              'deviceKey': 'AA:BB:CC:DD:EE:01',
              'localName': 'Desk-Tag',
              'hasMsd': true,
              'batteryMv': 0, // explicit zero must stay 0, not null
              'temperatureC': null, // unknown must stay null, not 0
              'customDeviceField': 42,
              'config': {
                'configReadOk': true,
                'panelWidth': 800,
                'panelHeight': 480,
                'colorSchemeWire': 4,
                'hasCalibration': true,
                'friendlyName': 'Spectra 7.3',
                'modelName': 'OD-X4',
                'manufacturerName': 'OpenDisplay',
                'deviceLocation': 'Office',
                'activeWidthMm': 160,
                'activeHeightMm': 96,
                'screenDiagonalTenthsInch': 73,
                'displayCount': 2,
                'customConfigNote': 'preserve',
                'driveModes': [
                  {
                    'modeIndex': 0,
                    'colorSchemeWire': 4,
                    'passes': 2,
                    'supported': true,
                    'name': 'FullColor',
                  },
                  {
                    'modeIndex': 2,
                    'colorSchemeWire': 0,
                    'passes': 1,
                    'supported': false,
                    'name': 'MonoDraft',
                  },
                ],
              },
            },
            {
              'deviceKey': 'lan:192.168.1.50:2446',
              'localName': 'Wall-LAN',
              'hasMsd': false,
              'lanHost': '192.168.1.50',
              'lanPort': 2446,
            },
            {
              'deviceKey': 'AA:BB:CC:DD:EE:02',
              'localName': 'Neighbor-Tag',
              'hasMsd': false,
            },
          ],
        });

        final decoded = DeviceRegistryCodec.decode(legacyJson);
        expect(decoded.status, DeviceStoreStatus.ok);
        expect(decoded.wasLegacySchema, isTrue);
        final snap = decoded.snapshot!;
        expect(snap.extraRootFields['customRootTag'], 'keep-me');
        expect(snap.targets.length, 3);

        final d1 = snap.targets.firstWhere(
          (t) => t.legacyDeviceKey == 'AA:BB:CC:DD:EE:01',
        );
        expect(d1.claimed, isTrue);
        expect(d1.ignored, isFalse);
        expect(d1.batteryMv, 0);
        expect(d1.temperatureC, isNull);
        expect(d1.extraFields['customDeviceField'], 42);
        expect(d1.configExtraFields['customConfigNote'], 'preserve');
        expect(d1.cachedConfig?.panelWidth, 800);
        expect(d1.cachedConfig?.panelHeight, 480);
        expect(d1.cachedConfig?.colorSchemeWire, 4);
        expect(d1.cachedConfig?.hasCalibration, isTrue);
        expect(d1.cachedConfig?.friendlyName, 'Spectra 7.3');
        expect(d1.cachedConfig?.modelName, 'OD-X4');
        expect(d1.cachedConfig?.manufacturerName, 'OpenDisplay');
        expect(d1.cachedConfig?.deviceLocation, 'Office');
        expect(d1.cachedConfig?.activeWidthMm, 160);
        expect(d1.cachedConfig?.activeHeightMm, 96);
        expect(d1.cachedConfig?.screenDiagonalTenthsInch, 73);
        expect(d1.cachedConfig?.displayCount, 2);
        expect(d1.cachedConfig?.driveModes.length, 2);
        expect(d1.cachedConfig?.driveModes[1].supported, isFalse);

        final lan = snap.targets.firstWhere(
          (t) => t.legacyDeviceKey == 'lan:192.168.1.50:2446',
        );
        expect(lan.manualLanEndpoint?.host, '192.168.1.50');
        expect(lan.manualLanEndpoint?.port, 2446);

        // Round-trip through v2 JSON preserves every field.
        final encodedV2 = DeviceRegistryCodec.encode(
          DeviceRegistrySnapshot(
            revision: 1,
            nextMembershipGeneration: snap.nextMembershipGeneration,
            targets: snap.targets,
            extraRootFields: snap.extraRootFields,
          ),
        );
        final roundTripped = DeviceRegistryCodec.decode(encodedV2);
        expect(roundTripped.status, DeviceStoreStatus.ok);
        expect(roundTripped.wasLegacySchema, isFalse);
        expect(roundTripped.snapshot!.revision, 1);
        expect(roundTripped.snapshot!.extraRootFields['customRootTag'], 'keep-me');
        final d1rt = roundTripped.snapshot!.targets.firstWhere(
          (t) => t.legacyDeviceKey == 'AA:BB:CC:DD:EE:01',
        );
        expect(d1rt.batteryMv, 0);
        expect(d1rt.temperatureC, isNull);
        expect(d1rt.extraFields['customDeviceField'], 42);
        expect(d1rt.configExtraFields['customConfigNote'], 'preserve');
        expect(d1rt.cachedConfig?.driveModes.length, 2);
      },
    );

    test(
      'forgetting last tag commits empty v2 state and does not re-import legacy data; legacy save rejected after cutover',
      () async {
        final legacyStore = MemoryRememberedDeviceStore(
          jsonEncode({
            'claimed': ['AA:BB:CC:DD:EE:10'],
            'ignored': <String>[],
            'devices': [
              {'deviceKey': 'AA:BB:CC:DD:EE:10', 'localName': 'Only-Tag'},
            ],
          }),
        );
        final reg1 = DeviceRegistry(store: legacyStore);
        await reg1.load();
        expect(reg1.isRemembered('AA:BB:CC:DD:EE:10'), isTrue);

        final forgot = await reg1.execute(
          const ForgetTargetCommand(deviceKey: 'AA:BB:CC:DD:EE:10'),
        );
        expect(forgot.committed, isTrue);
        expect(forgot.revision, 1);

        // Legacy v1 whole-list save must be rejected after v2 cutover.
        await expectLater(
          () => legacyStore.saveJson(
            jsonEncode({
              'claimed': ['AA:BB:CC:DD:EE:10'],
              'ignored': <String>[],
              'devices': [
                {'deviceKey': 'AA:BB:CC:DD:EE:10', 'localName': 'Stale'},
              ],
            }),
          ),
          throwsStateError,
        );

        // Restarting loads the committed empty v2 state.
        final reg2 = DeviceRegistry(store: legacyStore);
        await reg2.load();
        expect(reg2.revision, 1);
        expect(reg2.projectedTags, isEmpty);
        expect(reg2.isRemembered('AA:BB:CC:DD:EE:10'), isFalse);
      },
    );
  });

  group('OD-148 Two-client races at revision 8 (ignore, rename, forget, re-add, unrelated B)', () {
    String seedRev8Json() {
      return DeviceRegistryCodec.encode(
        DeviceRegistrySnapshot(
          revision: 8,
          nextMembershipGeneration: 3,
          targets: [
            const RememberedTarget(
              targetId: 'AA:BB:CC:DD:EE:A1',
              legacyDeviceKey: 'AA:BB:CC:DD:EE:A1',
              membershipGeneration: 1,
              profileRevision: 1,
              bindingRevision: 1,
              claimed: true,
              observedLocalName: 'Tag-A',
            ),
            const RememberedTarget(
              targetId: 'AA:BB:CC:DD:EE:B2',
              legacyDeviceKey: 'AA:BB:CC:DD:EE:B2',
              membershipGeneration: 2,
              profileRevision: 1,
              bindingRevision: 1,
              claimed: true,
              observedLocalName: 'Tag-B',
            ),
          ],
        ),
      );
    }

    test('ignore A in Studio while stale headless probe for A finishes -> ignore survives restart', () async {
      final store = _ControllableDeviceStore(seedRev8Json());
      final studio = DeviceRegistry(store: store);
      final headless = DeviceRegistry(store: store, readOnlyMembership: true);
      await Future.wait([studio.load(), headless.load()]);
      expect(studio.revision, 8);
      expect(headless.revision, 8);

      final genA = headless.membershipGenerationFor('AA:BB:CC:DD:EE:A1');
      expect(genA, 1);

      // Studio ignores A (commits rev 9).
      final ignoreRes = await studio.execute(
        const IgnoreTargetCommand(deviceKey: 'AA:BB:CC:DD:EE:A1'),
      );
      expect(ignoreRes.committed, isTrue);
      expect(ignoreRes.revision, 9);

      // Headless probe started at rev 8 finishes later: CAS reloads rev 9,
      // merges only profile metadata, and MUST preserve ignored=true.
      final probeRes = await headless.execute(
        ApplyProbeMetadataCommand(
          deviceKey: 'AA:BB:CC:DD:EE:A1',
          expectedMembershipGeneration: genA,
          config: _sampleConfig('AA:BB:CC:DD:EE:A1'),
        ),
      );
      expect(probeRes.committed, isTrue);
      expect(probeRes.revision, 10);

      // Assert persisted JSON independently of rendered lists.
      final persisted = DeviceRegistryCodec.decode(store.rawJson).snapshot!;
      final persistedA = persisted.targets.firstWhere(
        (t) => t.legacyDeviceKey == 'AA:BB:CC:DD:EE:A1',
      );
      expect(persistedA.ignored, isTrue);
      expect(persistedA.claimed, isFalse);
      expect(persistedA.cachedConfig?.panelWidth, 800);

      // Restart both clients.
      final studio2 = DeviceRegistry(store: store);
      final headless2 = DeviceRegistry(store: store, readOnlyMembership: true);
      await Future.wait([studio2.load(), headless2.load()]);
      expect(studio2.isIgnored('AA:BB:CC:DD:EE:A1'), isTrue);
      expect(headless2.isIgnored('AA:BB:CC:DD:EE:A1'), isTrue);
    });

    test('rename A in Studio while stale headless probe finishes -> rename survives restart', () async {
      final store = _ControllableDeviceStore(seedRev8Json());
      final studio = DeviceRegistry(store: store);
      final headless = DeviceRegistry(store: store, readOnlyMembership: true);
      await Future.wait([studio.load(), headless.load()]);

      final genA = headless.membershipGenerationFor('AA:BB:CC:DD:EE:A1');
      final renameRes = await studio.execute(
        const RenameTargetCommand(
          deviceKey: 'AA:BB:CC:DD:EE:A1',
          label: 'Kitchen Board',
        ),
      );
      expect(renameRes.committed, isTrue);

      final probeRes = await headless.execute(
        ApplyProbeMetadataCommand(
          deviceKey: 'AA:BB:CC:DD:EE:A1',
          expectedMembershipGeneration: genA,
          config: _sampleConfig('AA:BB:CC:DD:EE:A1', friendlyName: 'Factory-Name'),
        ),
      );
      expect(probeRes.committed, isTrue);

      final restarted = DeviceRegistry(store: store);
      await restarted.load();
      expect(restarted.userLabelFor('AA:BB:CC:DD:EE:A1'), 'Kitchen Board');
      expect(
        restarted.findProjectedTag('AA:BB:CC:DD:EE:A1')?.localName,
        'Kitchen Board',
      );
      expect(restarted.cachedConfigFor('AA:BB:CC:DD:EE:A1')?.panelWidth, 800);
    });

    test('forget A in Studio while stale headless probe finishes -> probe cannot revive A', () async {
      final store = _ControllableDeviceStore(seedRev8Json());
      final studio = DeviceRegistry(store: store);
      final headless = DeviceRegistry(store: store, readOnlyMembership: true);
      await Future.wait([studio.load(), headless.load()]);

      final genA = headless.membershipGenerationFor('AA:BB:CC:DD:EE:A1');
      final forgetRes = await studio.execute(
        const ForgetTargetCommand(deviceKey: 'AA:BB:CC:DD:EE:A1'),
      );
      expect(forgetRes.committed, isTrue);
      expect(forgetRes.revision, 9);

      // Delayed probe from headless must be rejected and NEVER revive A.
      final probeRes = await headless.execute(
        ApplyProbeMetadataCommand(
          deviceKey: 'AA:BB:CC:DD:EE:A1',
          expectedMembershipGeneration: genA,
          config: _sampleConfig('AA:BB:CC:DD:EE:A1'),
        ),
      );
      expect(probeRes.committed, isFalse);
      expect(probeRes.rejectedReason, 'not_remembered');

      final persisted = DeviceRegistryCodec.decode(store.rawJson).snapshot!;
      expect(
        persisted.targets.any((t) => t.legacyDeviceKey == 'AA:BB:CC:DD:EE:A1'),
        isFalse,
      );
      expect(persisted.revision, 9);
    });

    test('forget and re-add A before old probe returns -> new membershipGeneration rejects old metadata', () async {
      final store = _ControllableDeviceStore(seedRev8Json());
      final studio = DeviceRegistry(store: store);
      final headless = DeviceRegistry(store: store, readOnlyMembership: true);
      await Future.wait([studio.load(), headless.load()]);

      final oldGenA = headless.membershipGenerationFor('AA:BB:CC:DD:EE:A1');
      expect(oldGenA, 1);

      await studio.execute(
        const ForgetTargetCommand(deviceKey: 'AA:BB:CC:DD:EE:A1'),
      );
      final reAdd = await studio.execute(
        const ClaimTargetCommand(deviceKey: 'AA:BB:CC:DD:EE:A1'),
      );
      expect(reAdd.committed, isTrue);
      expect(reAdd.membershipGeneration, greaterThan(oldGenA));

      // Stale probe carrying oldGenA must be rejected!
      final staleProbe = await headless.execute(
        ApplyProbeMetadataCommand(
          deviceKey: 'AA:BB:CC:DD:EE:A1',
          expectedMembershipGeneration: oldGenA,
          config: _sampleConfig('AA:BB:CC:DD:EE:A1', width: 400, height: 300),
        ),
      );
      expect(staleProbe.committed, isFalse);
      expect(staleProbe.rejectedReason, 'stale_membership_generation');

      final persisted = DeviceRegistryCodec.decode(store.rawJson).snapshot!;
      final a = persisted.targets.firstWhere(
        (t) => t.legacyDeviceKey == 'AA:BB:CC:DD:EE:A1',
      );
      expect(a.cachedConfig, isNull);
      expect(a.membershipGeneration, reAdd.membershipGeneration);
    });

    test('unrelated update to B while A probe completes -> both B and A survive', () async {
      final store = _ControllableDeviceStore(seedRev8Json());
      final studio = DeviceRegistry(store: store);
      final headless = DeviceRegistry(store: store, readOnlyMembership: true);
      await Future.wait([studio.load(), headless.load()]);

      // Update B in Studio.
      final resB = await studio.execute(
        ApplyProbeMetadataCommand(
          deviceKey: 'AA:BB:CC:DD:EE:B2',
          expectedMembershipGeneration: 2,
          config: _sampleConfig('AA:BB:CC:DD:EE:B2', width: 296, height: 128),
        ),
      );
      expect(resB.committed, isTrue);

      // Complete A probe from headless (started at rev 8).
      final resA = await headless.execute(
        ApplyProbeMetadataCommand(
          deviceKey: 'AA:BB:CC:DD:EE:A1',
          expectedMembershipGeneration: 1,
          config: _sampleConfig('AA:BB:CC:DD:EE:A1', width: 800, height: 480),
        ),
      );
      expect(resA.committed, isTrue);

      final restarted = DeviceRegistry(store: store);
      await restarted.load();
      expect(restarted.cachedConfigFor('AA:BB:CC:DD:EE:A1')?.panelWidth, 800);
      expect(restarted.cachedConfigFor('AA:BB:CC:DD:EE:B2')?.panelWidth, 296);
    });

    test('headless readOnlyMembership rejects membership mutations', () async {
      final store = _ControllableDeviceStore(seedRev8Json());
      final headless = DeviceRegistry(store: store, readOnlyMembership: true);
      await headless.load();

      final res = await headless.execute(
        const ForgetTargetCommand(deviceKey: 'AA:BB:CC:DD:EE:A1'),
      );
      expect(res.committed, isFalse);
      expect(res.error?.code, RegistryErrorCode.readOnly);
      expect(headless.isRemembered('AA:BB:CC:DD:EE:A1'), isTrue);
    });
  });

  group('OD-148 Identity, verified aliases, and defensive merging', () {
    test('equal display names never merge; verified hardware alias merges two routes for A without affecting B', () async {
      final store = _ControllableDeviceStore();
      final reg = DeviceRegistry(store: store);
      await reg.load();

      await reg.execute(
        const ClaimTargetCommand(
          deviceKey: 'ble:AA:11',
          observedLocalName: 'Office Tag',
        ),
      );
      await reg.execute(
        const ClaimTargetCommand(
          deviceKey: 'ble:BB:22',
          observedLocalName: 'Office Tag',
        ),
      );
      // Equal display names must stay two distinct targets.
      expect(reg.snapshot.targets.length, 2);

      // Verify hardware identity on A and attach a second LAN route for A.
      final lanEp = LanEndpoint.tryParse('192.168.1.44', 2446)!;
      await reg.execute(
        const RecordVerifiedAliasCommand(
          deviceKey: 'ble:AA:11',
          hardwareId: 'mac:aa:11:22:33:44:55',
          route: VerifiedRouteBinding(
            kind: RegistryRouteKind.ble,
            address: 'ble:AA:11',
          ),
        ),
      );
      await reg.execute(
        RecordVerifiedAliasCommand(
          deviceKey: 'lan:192.168.1.44:2446',
          hardwareId: 'mac:aa:11:22:33:44:55',
          route: VerifiedRouteBinding(
            kind: RegistryRouteKind.lan,
            address: 'lan:192.168.1.44:2446',
            lanEndpoint: lanEp,
          ),
        ),
      );

      // Still 2 targets; both routes resolve to A; B is untouched.
      expect(reg.snapshot.targets.length, 2);
      final resBle = reg.resolveTarget('ble:AA:11');
      final resLan = reg.resolveTarget('lan:192.168.1.44:2446');
      expect(resBle.status, TargetResolutionStatus.resolved);
      expect(resLan.status, TargetResolutionStatus.resolved);
      expect(resBle.targetId, resLan.targetId);
      expect(resBle.routes.length, 2);
      expect(
        resBle.routes.map((r) => r.kind),
        containsAll([RegistryRouteKind.ble, RegistryRouteKind.lan]),
      );

      final resB = reg.resolveTarget('ble:BB:22');
      expect(resB.status, TargetResolutionStatus.resolved);
      expect(resB.targetId, isNot(resBle.targetId));
    });

    test('conflicting user preferences on alias merge preserve both records and block automatic delivery', () async {
      final store = _ControllableDeviceStore();
      final reg = DeviceRegistry(store: store);
      await reg.load();

      await reg.execute(const ClaimTargetCommand(deviceKey: 'ble:AA:11'));
      await reg.execute(
        const RenameTargetCommand(deviceKey: 'ble:AA:11', label: 'Desk'),
      );
      await reg.execute(
        const RecordVerifiedAliasCommand(
          deviceKey: 'ble:AA:11',
          hardwareId: 'ident:same-hw',
        ),
      );

      await reg.execute(
        const IgnoreTargetCommand(deviceKey: 'lan:10.0.0.5:2446'),
      );
      await reg.execute(
        const RenameTargetCommand(
          deviceKey: 'lan:10.0.0.5:2446',
          label: 'Kitchen',
        ),
      );

      // Verified hardware link between two targets with conflicting preferences.
      await reg.execute(
        const RecordVerifiedAliasCommand(
          deviceKey: 'lan:10.0.0.5:2446',
          hardwareId: 'ident:same-hw',
        ),
      );

      // Both records preserved, both flagged conflicted, automatic delivery blocked.
      expect(reg.snapshot.targets.length, 2);
      final resA = reg.resolveTarget('ble:AA:11');
      final resB = reg.resolveTarget('lan:10.0.0.5:2446');
      expect(resA.status, TargetResolutionStatus.conflicted);
      expect(resA.isDeliverable, isFalse);
      expect(resB.status, TargetResolutionStatus.conflicted);
      expect(resB.isDeliverable, isFalse);
    });
  });

  group('OD-148 Observations, scan generation fencing, and TTL expiry', () {
    test('late callbacks from prior scan generation are dropped; transient ads cause zero durable writes', () async {
      var now = DateTime.utc(2026, 1, 1, 12, 0, 0);
      final store = _ControllableDeviceStore();
      final reg = DeviceRegistry(
        store: store,
        clock: () => now,
        observationTtl: const Duration(minutes: 2),
      );
      await reg.load();

      // Remember A.
      await reg.execute(
        const ClaimTargetCommand(deviceKey: 'ble:A', observedLocalName: 'A'),
      );
      final commitsAfterClaim = store.commitAttempts;

      // Scan 1 sees A.
      reg.beginBleScan(BigInt.one);
      expect(
        reg.recordBleObservation(
          scanGeneration: BigInt.one,
          deviceKey: 'ble:A',
          rssi: -50,
        ),
        isTrue,
      );
      expect(reg.isHeard('ble:A'), isTrue);

      // Scan 2 sees B; A is no longer heard in scan 2.
      reg.beginBleScan(BigInt.two);
      expect(reg.isHeard('ble:A'), isFalse);
      expect(
        reg.recordBleObservation(
          scanGeneration: BigInt.two,
          deviceKey: 'ble:B',
          localName: 'B',
          rssi: -60,
        ),
        isTrue,
      );

      // Delayed scan 1 callback for A and C must be dropped!
      expect(
        reg.recordBleObservation(
          scanGeneration: BigInt.one,
          deviceKey: 'ble:A',
          rssi: -40,
        ),
        isFalse,
      );
      expect(
        reg.recordBleObservation(
          scanGeneration: BigInt.one,
          deviceKey: 'ble:C',
          localName: 'Late-C',
        ),
        isFalse,
      );
      expect(reg.isHeard('ble:A'), isFalse);
      expect(reg.isHeard('ble:B'), isTrue);
      expect(reg.findProjectedTag('ble:C'), isNull);

      // Zero durable writes from observations!
      expect(store.commitAttempts, commitsAfterClaim);

      // Advance fake clock past TTL: transient B expires, remembered A remains selectable.
      now = now.add(const Duration(minutes: 3));
      expect(reg.findProjectedTag('ble:B'), isNull);
      expect(reg.findProjectedTag('ble:A'), isNotNull);
      expect(reg.resolveTarget('ble:A').status, TargetResolutionStatus.resolved);
      expect(reg.resolveTarget('ble:A').routes, isEmpty);
    });
  });

  group('OD-148 Failure handling, corruption preservation, session-only store, and rule resolution', () {
    test('failed save leaves persisted revision unchanged and identical retry reaches storage', () async {
      final store = _ControllableDeviceStore();
      final reg = DeviceRegistry(store: store);
      await reg.load();

      store.failNextCommitWith = DeviceStoreStatus.ioError;
      final firstAttempt = await reg.execute(
        const ClaimTargetCommand(deviceKey: 'ble:RETRY'),
      );
      expect(firstAttempt.committed, isFalse);
      expect(firstAttempt.error?.code, RegistryErrorCode.ioFailure);
      expect(firstAttempt.error?.retryable, isTrue);
      expect(reg.revision, 0);
      expect(reg.isRemembered('ble:RETRY'), isFalse);
      expect(store.rawJson, isNull);

      // Identical retry must reach storage and succeed!
      final retry = await reg.execute(
        const ClaimTargetCommand(deviceKey: 'ble:RETRY'),
      );
      expect(retry.committed, isTrue);
      expect(retry.revision, 1);
      expect(reg.isRemembered('ble:RETRY'), isTrue);
      expect(store.commitAttempts, 2);
    });

    test('corrupted JSON and unsupported future schema preserve original bytes and block writes', () async {
      const corruptRaw = '{not valid json!!!';
      final corruptStore = _ControllableDeviceStore(corruptRaw);
      final reg1 = DeviceRegistry(store: corruptStore);
      await reg1.load();
      expect(reg1.status, DeviceStoreStatus.corrupted);
      expect(reg1.storageMode, RegistryStorageMode.repairRequired);

      final writeBlocked = await reg1.execute(
        const ClaimTargetCommand(deviceKey: 'ble:NEW'),
      );
      expect(writeBlocked.committed, isFalse);
      expect(writeBlocked.error?.code, RegistryErrorCode.corruptedData);
      expect(corruptStore.rawJson, corruptRaw);

      final futureRaw = jsonEncode({
        'schemaVersion': 99,
        'revision': 5,
        'nextMembershipGeneration': 2,
        'targets': <Object>[],
      });
      final futureStore = _ControllableDeviceStore(futureRaw);
      final reg2 = DeviceRegistry(store: futureStore);
      await reg2.load();
      expect(reg2.status, DeviceStoreStatus.unsupportedSchema);
      expect(reg2.storageMode, RegistryStorageMode.repairRequired);

      final futureWrite = await reg2.execute(
        const ClaimTargetCommand(deviceKey: 'ble:NEW'),
      );
      expect(futureWrite.committed, isFalse);
      expect(futureWrite.error?.code, RegistryErrorCode.unsupportedSchema);
      expect(futureStore.rawJson, futureRaw);
    });

    test('session-only store advertises sessionOnly mode; manual LAN preference does not claim online; rule key never falls back', () async {
      final sessionStore = SessionOnlyDeviceStore();
      final reg = DeviceRegistry(store: sessionStore);
      await reg.load();
      expect(reg.storageMode, RegistryStorageMode.sessionOnly);

      final ep = LanEndpoint.tryParse('192.168.1.99', 2446)!;
      final res = await reg.execute(
        SetManualLanEndpointCommand(endpoint: ep, name: 'Studio Wall'),
      );
      expect(res.committed, isTrue);
      expect(reg.storageMode, RegistryStorageMode.sessionOnly);
      expect(reg.isLanDevice('lan:192.168.1.99:2446'), isTrue);
      // Manual LAN endpoint is a preference and MUST NOT claim the tag is heard/online.
      expect(reg.isHeard('lan:192.168.1.99:2446'), isFalse);

      // Existing mirror rule referencing an absent/forgotten key must return missing,
      // never falling back to the first visible device.
      final missingRes = reg.resolveTarget('AA:BB:CC:DD:EE:OLD');
      expect(missingRes.status, TargetResolutionStatus.missing);
      expect(missingRes.isDeliverable, isFalse);
      expect(missingRes.targetId, isNull);
    });

    test('S1: delayed reload returning stale absent, stale nonempty, or stale error cannot overwrite a committed mutation', () async {
      for (final scenario in ['absent', 'nonempty', 'error']) {
        final store = _DelayedReloadDeviceStore(
          initialJson: scenario == 'nonempty'
              ? DeviceRegistryCodec.encode(
                  DeviceRegistrySnapshot(
                    schemaVersion: DeviceRegistryCodec.currentSchemaVersion,
                    revision: 0,
                    nextMembershipGeneration: 1,
                    targets: const [],
                  ),
                )
              : null,
          overrideResultOnSecondLoad: scenario == 'error'
              ? const DeviceStoreLoadResult(
                  status: DeviceStoreStatus.ioError,
                  errorMessage: 'transient read failure',
                )
              : null,
        );
        final reg = DeviceRegistry(store: store);
        await reg.load();

        final reloadFuture = reg.reload();
        await store.secondLoadEntered.future;

        final mutation = await reg.execute(
          const ClaimTargetCommand(deviceKey: 'ble:RETRY'),
        );
        expect(mutation.committed, isTrue, reason: 'scenario=$scenario');
        expect(reg.revision, 1, reason: 'scenario=$scenario');

        store.secondLoadGate.complete();
        await reloadFuture;

        expect(reg.revision, 1, reason: 'scenario=$scenario');
        expect(reg.status, DeviceStoreStatus.ok, reason: 'scenario=$scenario');
        expect(
          reg.resolveTarget('ble:RETRY').isDeliverable,
          isTrue,
          reason: 'scenario=$scenario',
        );
      }

      // A fresh reload after the mutation sees a genuinely removed store.
      final removedStore = _ControllableDeviceStore();
      final reg = DeviceRegistry(store: removedStore);
      await reg.load();
      await reg.execute(const ClaimTargetCommand(deviceKey: 'ble:CLEAR'));
      expect(reg.revision, 1);
      removedStore.setRawForTest(null);
      await reg.reload();
      expect(reg.revision, 0);
      expect(reg.status, DeviceStoreStatus.absent);
    });

    test('S1: load() and reload() share epoch-fenced single-flight tracking and CAS conflict bumps epoch', () async {
      // 1. Concurrent reload() after load() shares the same in-flight load when
      //    no mutation occurred; finishing load() clears the slot safely.
      final sharedStore = _DelayedFirstLoadDeviceStore();
      final reg1 = DeviceRegistry(store: sharedStore);
      final initialLoad = reg1.load();
      final concurrentReload = reg1.reload();
      expect(sharedStore.loadCalls, 1);
      sharedStore.firstLoadGate.complete();
      await Future.wait([initialLoad, concurrentReload]);
      expect(reg1.isLoaded, isTrue);

      // 2. A stale reload() cannot overwrite a newer snapshot adopted on CAS conflict.
      final seedStore = _ControllableDeviceStore();
      final writer = DeviceRegistry(store: seedStore);
      await writer.load();
      await writer.execute(const ClaimTargetCommand(deviceKey: 'ble:CONFLICT'));
      final seed = seedStore.rawJson!;
      await writer.execute(const ForgetTargetCommand(deviceKey: 'ble:CONFLICT'));
      final rev2Json = seedStore.rawJson!;

      final conflictStore = _DelayedReloadDeviceStore(initialJson: seed);
      final reg2 = DeviceRegistry(store: conflictStore);
      await reg2.load();
      expect(reg2.revision, 1);

      // Start an in-flight reload that will return the stale rev-1 snapshot.
      final staleReload = reg2.reload();
      await conflictStore.secondLoadEntered.future;

      // Another engine commits rev 2 (forgetting t-1) behind our back.
      conflictStore.setRawForTest(rev2Json);

      // Local mutation hits CAS conflict, adopts rev 2 (forgotten), and is rejected.
      final res = await reg2.execute(
        const RenameTargetCommand(deviceKey: 'ble:CONFLICT', label: 'Stale'),
      );
      expect(res.committed, isFalse);
      expect(reg2.revision, 2);

      // Stale rev-1 reload arrives afterwards and must be discarded.
      conflictStore.secondLoadGate.complete();
      await staleReload;
      expect(reg2.revision, 2);
      expect(reg2.isRemembered('ble:CONFLICT'), isFalse);
    });
  });
}

class _DelayedFirstLoadDeviceStore extends _ControllableDeviceStore {
  final Completer<void> firstLoadGate = Completer<void>();

  @override
  Future<DeviceStoreLoadResult> load() async {
    final saved = await super.load();
    if (loadCalls == 1) {
      await firstLoadGate.future;
    }
    return saved;
  }
}

class _DelayedReloadDeviceStore extends _ControllableDeviceStore {
  _DelayedReloadDeviceStore({
    String? initialJson,
    this.overrideResultOnSecondLoad,
  }) : super(initialJson);

  final DeviceStoreLoadResult? overrideResultOnSecondLoad;
  final Completer<void> secondLoadEntered = Completer<void>();
  final Completer<void> secondLoadGate = Completer<void>();

  @override
  Future<DeviceStoreLoadResult> load() async {
    final saved = await super.load();
    if (loadCalls == 2) {
      if (!secondLoadEntered.isCompleted) {
        secondLoadEntered.complete();
      }
      await secondLoadGate.future;
      return overrideResultOnSecondLoad ?? saved;
    }
    return saved;
  }
}
