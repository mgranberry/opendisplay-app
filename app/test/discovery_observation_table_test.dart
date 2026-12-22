import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/device_registry_models.dart';
import 'package:opendisplay_studio/src/ble/discovery_observation_table.dart';

void main() {
  test(
    'OD-161 item 7: discovery_observation_table is isolated from store and registry commands',
    () {
      final source = File(
        'lib/src/ble/discovery_observation_table.dart',
      ).readAsStringSync();
      final directives = RegExp(
        r'''^\s*(?:import|export|part)\s+['"]([^'"]+)['"]''',
        multiLine: true,
      ).allMatches(source).map((m) => m.group(1)!).toList();
      expect(
        directives,
        equals(['device_registry_models.dart']),
        reason:
            'DiscoveryObservationTable must stay isolated from persistence and registry mutation layers',
      );
      final stripped = source
          .replaceAll(RegExp(r'/\*[\s\S]*?\*/'), '')
          .replaceAll(RegExp(r'//.*'), '');
      for (final forbidden in const [
        'DeviceRegistryStore',
        'ClaimTargetCommand',
        'RenameTargetCommand',
        'commit(',
      ]) {
        expect(
          stripped.contains(forbidden),
          isFalse,
          reason:
              'Discovery observations cannot directly claim, rename, or persist devices ($forbidden)',
        );
      }
    },
  );

  test(
    'OD-161 item 7: resolveTargetFromSnapshot is strictly read-only and respects observation expiry',
    () {
      var now = DateTime.utc(2026, 12, 21, 12, 0, 0);
      final table = DiscoveryObservationTable(
        clock: () => now,
        observationTtl: const Duration(minutes: 5),
      );
      final scanGen = BigInt.from(1);
      table.beginBleScan(scanGen);
      expect(
        table.recordBleObservation(
          scanGeneration: scanGen,
          deviceKey: 'AA:BB:CC:DD:EE:01',
          isRemembered: (_) => false,
          localName: 'Transient Tag',
          rssi: -55,
        ),
        isTrue,
      );
      // Stale scan generation is dropped.
      expect(
        table.recordBleObservation(
          scanGeneration: BigInt.from(99),
          deviceKey: 'AA:BB:CC:DD:EE:02',
          isRemembered: (_) => false,
        ),
        isFalse,
      );
      expect(table.length, 1);

      // Before expiry: transientOnly with reachable BLE route.
      final activeRes = resolveTargetFromSnapshot(
        snapshot: DeviceRegistrySnapshot.empty,
        observations: table,
        keyOrTargetId: 'AA:BB:CC:DD:EE:01',
        now: now.add(const Duration(minutes: 4)),
      );
      expect(activeRes.status, TargetResolutionStatus.transientOnly);
      expect(activeRes.routes.single.reachable, isTrue);

      // Past expiry: resolveTargetFromSnapshot returns missing WITHOUT mutating table!
      final expiredTime = now.add(const Duration(minutes: 6));
      final expiredRes = resolveTargetFromSnapshot(
        snapshot: DeviceRegistrySnapshot.empty,
        observations: table,
        keyOrTargetId: 'AA:BB:CC:DD:EE:01',
        now: expiredTime,
      );
      expect(expiredRes.status, TargetResolutionStatus.missing);
      expect(
        table.length,
        1,
        reason: 'pure resolveTargetFromSnapshot must not mutate observations',
      );

      // Explicit prune removes the expired entry.
      expect(table.pruneExpired(now: expiredTime), 1);
      expect(table.length, 0);
    },
  );

  test(
    'OD-161 item 7: route selection over remembered snapshot + LAN/BLE observations never mutates membership',
    () {
      final now = DateTime.utc(2026, 12, 21, 12, 0, 0);
      final table = DiscoveryObservationTable(clock: () => now);
      final lanGen = table.beginLanDiscovery();
      expect(
        table.recordLanObservation(
          lanGeneration: lanGen,
          deviceKey: 'lan:192.168.1.50:2446',
          endpoint: LanEndpoint.tryParse('192.168.1.50', 2446)!,
          isRemembered: (_) => true,
          hardwareId: 'hw-1',
        ),
        isTrue,
      );

      final snapshot = DeviceRegistrySnapshot(
        revision: 3,
        nextMembershipGeneration: 2,
        targets: [
          RememberedTarget(
            targetId: 'AA:BB:CC:DD:EE:10',
            legacyDeviceKey: 'AA:BB:CC:DD:EE:10',
            membershipGeneration: 1,
            hardwareId: 'hw-1',
            claimed: true,
            verifiedAliases: const ['lan:192.168.1.50:2446'],
            verifiedRoutes: const [
              VerifiedRouteBinding(
                kind: RegistryRouteKind.ble,
                address: 'AA:BB:CC:DD:EE:10',
              ),
            ],
            manualLanEndpoint: LanEndpoint.tryParse('192.168.1.51', 2446)!,
          ),
        ],
      );

      final res = resolveTargetFromSnapshot(
        snapshot: snapshot,
        observations: table,
        keyOrTargetId: 'lan:192.168.1.50:2446',
        now: now,
      );
      expect(res.status, TargetResolutionStatus.resolved);
      expect(res.targetId, 'AA:BB:CC:DD:EE:10');
      expect(res.routes.map((r) => r.kind), [
        RegistryRouteKind.ble,
        RegistryRouteKind.lan,
        RegistryRouteKind.manualLan,
      ]);
      expect(res.routes[0].reachable, isFalse);
      expect(res.routes[1].reachable, isTrue);
      expect(res.routes[1].verified, isTrue);
      expect(snapshot.revision, 3);
      expect(snapshot.targets.length, 1);
    },
  );

  test(
    'normalizeHardwareMac normalizes valid MACs and rejects sentinels or UUIDs',
    () {
      expect(
        normalizeHardwareMac('ble:aa:bb:cc:dd:ee:01'),
        'AA:BB:CC:DD:EE:01',
      );
      expect(
        normalizeHardwareMac('lan:aa:bb:cc:dd:ee:01'),
        'AA:BB:CC:DD:EE:01',
      );
      expect(normalizeHardwareMac('AA:BB:CC:DD:EE:01'), 'AA:BB:CC:DD:EE:01');
      expect(normalizeHardwareMac('00:00:00:00:00:00'), isNull);
      expect(normalizeHardwareMac('192.168.1.50:2446'), isNull);
      expect(
        normalizeHardwareMac('E621E1F8-C36C-495A-93FC-0C247A3E6E5F'),
        isNull,
      );
    },
  );
}
