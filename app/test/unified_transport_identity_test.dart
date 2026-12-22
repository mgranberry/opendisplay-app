import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;

void main() {
  test(
    'transient BLE and LAN observations with same hardware MAC fold into one display card and share LAN route',
    () {
      var now = DateTime.utc(2026, 12, 21, 12, 0, 0);
      final registry = DeviceRegistry(
        store: SessionOnlyDeviceStore(),
        clock: () => now,
      );

      final scanGen = BigInt.from(1);
      registry.beginBleScan(scanGen);
      registry.recordBleObservation(
        scanGeneration: scanGen,
        deviceKey: 'AA:BB:CC:DD:EE:42',
        localName: 'Living Room',
        rssi: -52,
        hasMsd: true,
        hardwareId: normalizeHardwareMac('AA:BB:CC:DD:EE:42'),
      );

      final lanGen = registry.beginLanDiscovery();
      registry.recordLanObservation(
        lanGeneration: lanGen,
        deviceKey: 'lan:AA:BB:CC:DD:EE:42',
        endpoint: LanEndpoint.tryParse('192.168.88.50', 2446)!,
        localName: 'Living Room LAN',
        hardwareId: normalizeHardwareMac('AA:BB:CC:DD:EE:42'),
      );

      final projected = registry.projectedTags;
      expect(
        projected.length,
        1,
        reason: 'same hardware MAC across BLE and LAN must appear as one display',
      );
      expect(projected.single.deviceKey, 'AA:BB:CC:DD:EE:42');
      expect(projected.single.localName, 'Living Room');
      expect(projected.single.rssi, -52);
      expect(
        registry.lanEndpointFor('AA:BB:CC:DD:EE:42'),
        LanEndpoint.tryParse('192.168.88.50', 2446),
        reason: 'BLE key should automatically resolve the sibling LAN route',
      );
      expect(registry.isLanDevice('AA:BB:CC:DD:EE:42'), isTrue);
    },
  );

  test(
    'remembered BLE target shares config and preferences with verified LAN alias',
    () async {
      final registry = DeviceRegistry(store: SessionOnlyDeviceStore());
      await registry.load();

      final claimRes = await registry.execute(
        const ClaimTargetCommand(
          deviceKey: 'AA:BB:CC:DD:EE:77',
          hardwareId: 'AA:BB:CC:DD:EE:77',
          observedLocalName: 'Kitchen Display',
        ),
      );
      expect(claimRes.committed, isTrue);

      final cfgRes = await registry.execute(
        ApplyProbeMetadataCommand(
          deviceKey: 'AA:BB:CC:DD:EE:77',
          expectedMembershipGeneration: claimRes.membershipGeneration!,
          config: const frb_ble.BleProbedTagConfig(
            deviceKey: 'AA:BB:CC:DD:EE:77',
            configReadOk: true,
            panelWidth: 800,
            panelHeight: 480,
            colorSchemeWire: 4,
            hasCalibration: true,
            driveModes: [],
            activeWidthMm: 0,
            activeHeightMm: 0,
            screenDiagonalTenthsInch: 73,
            displayCount: 1,
          ),
        ),
      );
      expect(cfgRes.committed, isTrue);

      final aliasRes = await registry.execute(
        RecordVerifiedAliasCommand(
          deviceKey: 'lan:AA:BB:CC:DD:EE:77',
          hardwareId: 'AA:BB:CC:DD:EE:77',
          route: VerifiedRouteBinding(
            kind: RegistryRouteKind.lan,
            address: 'lan:AA:BB:CC:DD:EE:77',
            lanEndpoint: LanEndpoint.tryParse('192.168.88.77', 2446),
          ),
        ),
      );
      expect(aliasRes.committed, isTrue);

      // Resolving either transport key yields the exact same canonical target,
      // shared config, and LAN route.
      final viaBle = registry.resolveTarget('AA:BB:CC:DD:EE:77');
      final viaLan = registry.resolveTarget('lan:AA:BB:CC:DD:EE:77');
      expect(viaBle.status, TargetResolutionStatus.resolved);
      expect(viaLan.status, TargetResolutionStatus.resolved);
      expect(viaBle.targetId, viaLan.targetId);
      expect(viaLan.cachedConfig?.panelWidth, 800);
      expect(viaLan.cachedConfig?.panelHeight, 480);
      expect(viaLan.cachedConfig?.colorSchemeWire, 4);
      expect(
        registry.lanEndpointFor('AA:BB:CC:DD:EE:77'),
        LanEndpoint.tryParse('192.168.88.77', 2446),
      );
    },
  );
}
