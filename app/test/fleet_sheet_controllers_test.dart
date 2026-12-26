import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/fleet/claim_tag_sheet_controller.dart';
import 'package:opendisplay_studio/src/fleet/device_vault_detail_controller.dart';
import 'package:opendisplay_studio/src/fleet/fleet_controller.dart';
import 'package:opendisplay_studio/src/fleet/fleet_models.dart';

class _DelayedImportFleetController extends FleetController {
  Completer<FleetVaultDevice> nextImport = Completer<FleetVaultDevice>();

  @override
  String canonicalizeTargetId(String raw) => raw.trim().toLowerCase();

  @override
  String? validateKeyInput(String raw) =>
      raw.trim().length == 32 ? null : 'Invalid key';

  @override
  Future<FleetVaultDevice> importDeviceKeyHex({
    required String deviceKey,
    required String keyHex,
    String? displayName,
    int slot = 0,
  }) => nextImport.future;
}

FleetTagEntry _entry(String hw, {String name = 'Desk Tag'}) => FleetTagEntry(
  deviceKey: 'ble:$hw',
  hardwareKey: hw,
  displayName: name,
  panelSubtitle: '4.2" B/W',
  bleReachable: true,
  lanReachable: false,
  connected: false,
  isUploading: false,
  isProbing: false,
  claimState: FleetClaimState.unclaimed,
  authProtocol: FleetAuthProtocol.sec2Ecdh,
  compatibility: const FleetCompatibility(),
  telemetry: FleetTelemetryState(hardwareKey: hw),
);

FleetVaultDevice _vaultDevice(String hw) => FleetVaultDevice(
  hardwareKey: hw,
  displayName: 'Desk Tag',
  claimState: FleetClaimState.claimed,
  authProtocol: FleetAuthProtocol.sec2Ecdh,
  compatibility: const FleetCompatibility(),
  keySlots: const <FleetVaultSlot>[],
  aliases: const <FleetRouteAlias>[],
  needsRebootAfterWrite: false,
  updatedAtMs: 0,
);

void main() {
  test(
    'ClaimTagSheetController fences post-dispose and stale-generation import completions',
    () async {
      final fleet = _DelayedImportFleetController();
      final controller = ClaimTagSheetController(fleet: fleet);
      controller.hwIdController.text = 'aa:bb:cc:dd:ee:01';
      controller.keyHexController.text = '00112233445566778899aabbccddeeff';

      var callbacks = 0;
      final inFlight = controller.runImportKey(
        candidates: [_entry('aa:bb:cc:dd:ee:01')],
        onClaimSucceeded: (_) => callbacks++,
      );
      expect(controller.importState, isA<ClaimImportBusy>());

      // Switching tabs bumps generation so the in-flight completion is stale.
      controller.selectTab(ClaimSheetTab.scanAndClaim);
      controller.keyHexController.text = 'new-user-input';
      fleet.nextImport.complete(_vaultDevice('aa:bb:cc:dd:ee:01'));
      await inFlight;

      expect(controller.importState, isA<ClaimImportIdle>());
      expect(controller.keyHexController.text, 'new-user-input');
      expect(callbacks, 0);

      // Post-dispose completion must not throw on TextEditingController.clear().
      fleet.nextImport = Completer<FleetVaultDevice>();
      controller.selectTab(ClaimSheetTab.importKeyHex);
      controller.keyHexController.text = '00112233445566778899aabbccddeeff';
      final disposedImport = controller.runImportKey(
        candidates: [_entry('aa:bb:cc:dd:ee:01')],
        onClaimSucceeded: (_) => callbacks++,
      );
      controller.dispose();
      fleet.nextImport.complete(_vaultDevice('aa:bb:cc:dd:ee:01'));
      await expectLater(disposedImport, completes);
      expect(callbacks, 0);
    },
  );

  test(
    'DeviceVaultDetailController fences post-dispose import and resets on target change',
    () async {
      final fleet = _DelayedImportFleetController();
      final entryA = _entry('aa:bb:cc:dd:ee:01', name: 'Tag A');
      final entryB = _entry('aa:bb:cc:dd:ee:02', name: 'Tag B');
      final controller = DeviceVaultDetailController(
        fleet: fleet,
        entry: entryA,
      );
      controller.toggleImportBox();
      controller.importHexController.text = '00112233445566778899aabbccddeeff';

      var callbacks = 0;
      final inFlight = controller.importKeyForThisTag(
        entryA.hardwareKey,
        onClaimSucceeded: (_) => callbacks++,
      );
      expect(controller.isBusy, isTrue);

      // Switching to a different hardwareKey via syncWidget fences in-flight op.
      controller.syncWidget(fleet: fleet, entry: entryB);
      expect(controller.actionState, isA<VaultActionIdle>());
      expect(controller.showImportBox, isFalse);
      fleet.nextImport.complete(_vaultDevice(entryA.hardwareKey));
      await inFlight;
      expect(controller.actionState, isA<VaultActionIdle>());
      expect(callbacks, 0);

      // Post-dispose completion must not throw.
      fleet.nextImport = Completer<FleetVaultDevice>();
      controller.importHexController.text = '00112233445566778899aabbccddeeff';
      final disposedImport = controller.importKeyForThisTag(
        entryB.hardwareKey,
        onClaimSucceeded: (_) => callbacks++,
      );
      controller.dispose();
      fleet.nextImport.complete(_vaultDevice(entryB.hardwareKey));
      await expectLater(disposedImport, completes);
      expect(callbacks, 0);
    },
  );
}
