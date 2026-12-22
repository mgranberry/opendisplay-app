// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/fleet/claim_tag_sheet.dart';
import 'package:opendisplay_studio/src/fleet/fleet_bridge.dart';
import 'package:opendisplay_studio/src/fleet/fleet_controller.dart';
import 'package:opendisplay_studio/src/fleet/fleet_models.dart';
import 'package:opendisplay_studio/src/fleet/telemetry_charts.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/screens/display_screen_widgets.dart';
import 'package:opendisplay_studio/src/screens/fleet_screen.dart';
import 'package:opendisplay_studio/src/theme/studio_theme.dart';

/// Deterministic in-memory [FleetVaultBridge] mirroring the Rust `od-bridge`
/// SQLite vault contract with strictly redacted metadata (zero secret bytes).
class _FakeFleetVaultBridge implements FleetVaultBridge {
  int _nextJobId = 1;
  final Set<BigInt> _cancelledJobs = {};
  final Map<String, FleetVaultDevice> _devices = {};
  final Map<String, List<FleetTelemetryPoint>> _telemetry = {};

  /// Optional completer to hold a claim in-flight so widget tests can exercise
  /// mid-flight cancellation cleanly.
  Completer<void>? pendingClaimGate;

  @override
  bool get isAvailable => true;

  @override
  BigInt allocateJobId() => BigInt.from(_nextJobId++);

  @override
  bool cancelJob(BigInt jobId) {
    _cancelledJobs.add(jobId);
    pendingClaimGate?.complete();
    pendingClaimGate = null;
    return true;
  }

  @override
  void releaseJobId(BigInt jobId) {
    _cancelledJobs.remove(jobId);
  }

  void seedDevice(FleetVaultDevice device) {
    _devices[device.hardwareKey] = device;
  }

  @override
  Future<FleetVaultSnapshot> initVault(String storePath) => fetchVaultSummary();

  @override
  Future<FleetVaultSnapshot> fetchVaultSummary() async {
    final list = _devices.values.toList(growable: false);
    var claimed = 0;
    var locked = 0;
    var unclaimed = 0;
    for (final d in list) {
      switch (d.claimState) {
        case FleetClaimState.claimed:
          claimed++;
        case FleetClaimState.locked:
          locked++;
        case FleetClaimState.unclaimed:
          unclaimed++;
      }
    }
    return FleetVaultSnapshot(
      vaultInitialized: true,
      claimedCount: claimed,
      lockedCount: locked,
      unclaimedCount: unclaimed,
      devices: list,
    );
  }

  @override
  Future<FleetVaultDevice?> fetchDeviceVaultSummary(String deviceKey) async {
    return _devices[canonicalizeFleetHardwareKey(deviceKey)];
  }

  @override
  Future<FleetClaimOutcome> claimDeviceSec2({
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    required String routeKind,
    int? sessionTtlMs,
    BigInt? jobId,
    required int nowMs,
  }) async {
    final hw = canonicalizeFleetHardwareKey(deviceKey);
    final existing = _devices[hw];
    final aliases = <FleetRouteAlias>[
      ...?existing?.aliases.where((a) => a.routeKey != deviceKey),
      FleetRouteAlias(
        routeKey: deviceKey,
        routeKind: routeKind,
        lastSeenMs: nowMs,
      ),
    ];

    // Record device identity + alias before checking cancel/lockout.
    final baseDevice = FleetVaultDevice(
      hardwareKey: hw,
      displayName: displayName ?? existing?.displayName,
      firmwareVersion: firmwareVersion ?? existing?.firmwareVersion,
      claimState: existing?.claimState ?? FleetClaimState.unclaimed,
      authProtocol: existing?.authProtocol ?? FleetAuthProtocol.none,
      sessionTtlMs: sessionTtlMs ?? existing?.sessionTtlMs,
      updatedAtMs: nowMs,
      aliases: aliases,
      keySlots: existing?.keySlots ?? const [],
      hasCachedConfig: existing?.hasCachedConfig ?? false,
      configRevision: existing?.configRevision,
      needsRebootAfterWrite: existing?.needsRebootAfterWrite ?? false,
      compatibility: existing?.compatibility ??
          FleetCompatibility(
            firmwareVersion: firmwareVersion,
            fw3Sec2Capable: (firmwareVersion ?? '').startsWith('3.'),
            supportsPipe: true,
            supportsCompression: true,
          ),
    );
    _devices[hw] = baseDevice;

    final gate = pendingClaimGate;
    if (gate != null && !gate.isCompleted) {
      await gate.future;
    }

    if (jobId != null && _cancelledJobs.contains(jobId)) {
      return FleetClaimOutcome(
        hardwareKey: hw,
        outcome: 'cancelled',
        claimState: baseDevice.claimState,
        message: 'Claim cancelled before key provisioning; identity preserved.',
        device: baseDevice,
      );
    }

    if (baseDevice.claimState == FleetClaimState.locked) {
      return FleetClaimOutcome(
        hardwareKey: hw,
        outcome: 'rejected',
        claimState: FleetClaimState.locked,
        message: 'Claim rejected: device is locked out; factory reset required.',
        device: baseDevice,
      );
    }

    final nextGen =
        (baseDevice.keySlots.isEmpty ? 0 : baseDevice.keySlots.first.generation) +
        1;
    final claimedDevice = FleetVaultDevice(
      hardwareKey: hw,
      displayName: baseDevice.displayName,
      firmwareVersion: baseDevice.firmwareVersion,
      claimState: FleetClaimState.claimed,
      authProtocol: FleetAuthProtocol.sec2Ecdh,
      sessionTtlMs: sessionTtlMs,
      updatedAtMs: nowMs,
      aliases: aliases,
      keySlots: [
        FleetVaultSlot(
          slot: 0,
          kind: 'sec2_master',
          generation: nextGen,
          createdAtMs: nowMs,
        ),
      ],
      hasCachedConfig: baseDevice.hasCachedConfig,
      configRevision: baseDevice.configRevision,
      needsRebootAfterWrite: false,
      compatibility: FleetCompatibility(
        firmwareVersion: baseDevice.firmwareVersion,
        fw3Sec2Capable: true,
        supportsPipe: true,
        supportsCompression: true,
        supportsPartial: baseDevice.compatibility.supportsPartial,
        supportsFastRefresh: baseDevice.compatibility.supportsFastRefresh,
        panelWidth: baseDevice.compatibility.panelWidth,
        panelHeight: baseDevice.compatibility.panelHeight,
        colorSchemeWire: baseDevice.compatibility.colorSchemeWire,
      ),
    );
    _devices[hw] = claimedDevice;

    return FleetClaimOutcome(
      hardwareKey: hw,
      outcome: 'claimed',
      claimState: FleetClaimState.claimed,
      keySlot: 0,
      keyGeneration: nextGen,
      message: 'Claimed with FW 3.0 SEC2 (slot 0, gen #$nextGen).',
      device: claimedDevice,
    );
  }

  @override
  Future<FleetClaimOutcome> unclaimDevice({
    required String deviceKey,
    required int nowMs,
  }) async {
    final hw = canonicalizeFleetHardwareKey(deviceKey);
    final existing = _devices[hw];
    final unclaimed = FleetVaultDevice(
      hardwareKey: hw,
      displayName: existing?.displayName,
      firmwareVersion: existing?.firmwareVersion,
      claimState: FleetClaimState.unclaimed,
      authProtocol: FleetAuthProtocol.none,
      updatedAtMs: nowMs,
      aliases: existing?.aliases ?? const [],
      keySlots: const [],
      hasCachedConfig: existing?.hasCachedConfig ?? false,
      configRevision: existing?.configRevision,
      compatibility: existing?.compatibility ?? const FleetCompatibility(),
    );
    _devices[hw] = unclaimed;
    return FleetClaimOutcome(
      hardwareKey: hw,
      outcome: 'unclaimed',
      claimState: FleetClaimState.unclaimed,
      message: 'Device unclaimed and vault keys removed; identity preserved.',
      device: unclaimed,
    );
  }

  @override
  Future<FleetClaimOutcome> rotateDeviceKey({
    required String deviceKey,
    required int slot,
    required int nowMs,
  }) async {
    final hw = canonicalizeFleetHardwareKey(deviceKey);
    final existing = _devices[hw];
    if (existing == null || existing.claimState != FleetClaimState.claimed) {
      return FleetClaimOutcome(
        hardwareKey: hw,
        outcome: 'rejected',
        claimState: existing?.claimState ?? FleetClaimState.unclaimed,
        message: 'Cannot rotate key: device is not claimed.',
        device: existing,
      );
    }
    final nextGen =
        (existing.keySlots.isEmpty ? 0 : existing.keySlots.first.generation) +
        1;
    final rotated = FleetVaultDevice(
      hardwareKey: hw,
      displayName: existing.displayName,
      firmwareVersion: existing.firmwareVersion,
      claimState: FleetClaimState.claimed,
      authProtocol: existing.authProtocol,
      sessionTtlMs: existing.sessionTtlMs,
      updatedAtMs: nowMs,
      aliases: existing.aliases,
      keySlots: [
        FleetVaultSlot(
          slot: slot,
          kind: slot == 2 ? 'sec2_backup' : 'sec2_master',
          generation: nextGen,
          createdAtMs: existing.keySlots.isEmpty
              ? nowMs
              : existing.keySlots.first.createdAtMs,
          rotatedAtMs: nowMs,
        ),
      ],
      hasCachedConfig: existing.hasCachedConfig,
      configRevision: (existing.configRevision ?? 0) + 1,
      needsRebootAfterWrite: true,
      compatibility: existing.compatibility,
    );
    _devices[hw] = rotated;
    return FleetClaimOutcome(
      hardwareKey: hw,
      outcome: 'rotated',
      claimState: FleetClaimState.claimed,
      keySlot: slot,
      keyGeneration: nextGen,
      needsRebootAfterWrite: true,
      message:
          'Rotated key in slot $slot to generation #$nextGen; device reboot required.',
      device: rotated,
    );
  }

  @override
  Future<FleetClaimOutcome> markDeviceLocked({
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    required String routeKind,
    required int nowMs,
  }) async {
    final hw = canonicalizeFleetHardwareKey(deviceKey);
    final existing = _devices[hw];
    final locked = FleetVaultDevice(
      hardwareKey: hw,
      displayName: displayName ?? existing?.displayName,
      firmwareVersion: firmwareVersion ?? existing?.firmwareVersion,
      claimState: FleetClaimState.locked,
      authProtocol: FleetAuthProtocol.sec2Ecdh,
      updatedAtMs: nowMs,
      aliases: [
        ...?existing?.aliases.where((a) => a.routeKey != deviceKey),
        FleetRouteAlias(
          routeKey: deviceKey,
          routeKind: routeKind,
          lastSeenMs: nowMs,
        ),
      ],
      keySlots: existing?.keySlots ?? const [],
      compatibility: existing?.compatibility ??
          FleetCompatibility(
            firmwareVersion: firmwareVersion,
            fw3Sec2Capable: true,
          ),
    );
    _devices[hw] = locked;
    return FleetClaimOutcome(
      hardwareKey: hw,
      outcome: 'locked',
      claimState: FleetClaimState.locked,
      message: 'Device marked locked; identity preserved for reconnect.',
      device: locked,
    );
  }

  @override
  FleetTelemetryState recordTelemetry({
    required String deviceKey,
    required int timestampMs,
    int? batteryMv,
    int capacityEstimatorWire = 0,
    int? temperatureC,
    int? rssi,
    String routeKind = 'ble',
    required DateTime now,
    Duration staleThreshold = kDefaultTelemetryStaleThreshold,
  }) {
    final hw = canonicalizeFleetHardwareKey(deviceKey);
    final pct = batteryMv == null
        ? null
        : (((batteryMv - 3300) / (4200 - 3300)) * 100).round().clamp(0, 100);
    final list = _telemetry.putIfAbsent(hw, () => []);
    list.add(
      FleetTelemetryPoint(
        timestampMs: timestampMs,
        batteryMv: batteryMv,
        batteryPercent: pct,
        temperatureC: temperatureC,
        rssi: rssi,
        routeKind: routeKind,
      ),
    );
    if (list.length > 48) {
      list.removeAt(0);
    }
    return _buildTelemetryState(hw, list, now, staleThreshold);
  }

  @override
  List<FleetTelemetryState> listTelemetrySnapshots({
    required DateTime now,
    Duration staleThreshold = kDefaultTelemetryStaleThreshold,
  }) {
    return _telemetry.entries
        .map((e) => _buildTelemetryState(e.key, e.value, now, staleThreshold))
        .toList(growable: false);
  }

  FleetTelemetryState _buildTelemetryState(
    String hw,
    List<FleetTelemetryPoint> samples,
    DateTime now,
    Duration staleThreshold,
  ) {
    final latest = samples.isEmpty ? null : samples.last;
    final eval = evaluateTelemetryFreshness(
      latestTimestampMs: latest?.timestampMs,
      now: now,
      staleThreshold: staleThreshold,
    );
    return FleetTelemetryState(
      hardwareKey: hw,
      latestTimestampMs: latest?.timestampMs,
      latestBatteryMv: latest?.batteryMv,
      latestBatteryPercent: latest?.batteryPercent,
      latestTemperatureC: latest?.temperatureC,
      latestRssi: latest?.rssi,
      samples: List.unmodifiable(samples),
      freshness: eval.freshness,
      age: eval.age,
    );
  }
}

Widget _wrapFleetScreen({
  required BleBridgeController ble,
  required FleetController fleet,
  required ImageIntakeController intake,
  bool showInlineSearch = true,
}) {
  final callbacks = DisplayCardViewCallbacks(
    ble: ble,
    intake: intake,
    colorModeWire: 0xFF,
    selectedDriveMode: null,
    decodedBlePreview: null,
    dismissedReportJobIds: const {},
    lastSentPreviews: const {},
    onDriveModeChanged: (_) {},
    onSendToSelectedTag: () {},
    onDismissReport: (_) {},
  );
  return MaterialApp(
    theme: buildStudioTheme(),
    home: Scaffold(
      body: FleetScreen(
        ble: ble,
        cardCallbacks: callbacks,
        searchQuery: '',
        onSearchChanged: (_) {},
        showInlineSearch: showInlineSearch,
        fleetController: fleet,
      ),
    ),
  );
}

void main() {
  group('OD-50 FleetController & Telemetry Stale Detection', () {
    test('detects fresh vs stale telemetry at exact threshold boundary', () {
      var currentTime = DateTime.utc(2026, 12, 22, 12, 0, 0);
      final bridge = _FakeFleetVaultBridge();
      final controller = FleetController(
        bridge: bridge,
        clock: () => currentTime,
        staleThreshold: const Duration(minutes: 15),
      );
      addTearDown(controller.dispose);

      controller.recordTelemetry(
        deviceKey: 'ble:AA:BB:CC:DD:EE:01',
        batteryMv: 4050,
        temperatureC: 23,
        rssi: -58,
      );

      // 14m 59s later -> still fresh.
      currentTime = currentTime.add(const Duration(minutes: 14, seconds: 59));
      final fresh = controller.telemetryFor('lan:aa:bb:cc:dd:ee:01');
      expect(fresh.freshness, TelemetryFreshness.fresh);
      expect(fresh.isStale, isFalse);
      expect(fresh.latestTemperatureC, 23);

      // 15m 00s later -> stale!
      currentTime = currentTime.add(const Duration(seconds: 1));
      final stale = controller.telemetryFor('ble:AA:BB:CC:DD:EE:01');
      expect(stale.freshness, TelemetryFreshness.stale);
      expect(stale.isStale, isTrue);
      expect(stale.ageLabel, '15m ago');
    });

    test(
      'claim success, key rotation, unclaim, and zero secret key exposure',
      () async {
        var now = DateTime.utc(2026, 12, 22, 12, 0, 0);
        final bridge = _FakeFleetVaultBridge();
        final controller = FleetController(
          bridge: bridge,
          clock: () => now,
        );
        addTearDown(controller.dispose);

        final claimed = await controller.claimDeviceSec2(
          deviceKey: 'ble:AA:BB:CC:DD:EE:10',
          displayName: 'Living Room Desk',
          firmwareVersion: '3.0.4',
        );
        expect(claimed.outcome, 'claimed');
        expect(claimed.claimState, FleetClaimState.claimed);
        expect(claimed.keySlot, 0);
        expect(claimed.keyGeneration, 1);

        final dev = controller.vaultDeviceFor('lan:aa:bb:cc:dd:ee:10');
        expect(dev, isNotNull);
        expect(dev!.hardwareKey, 'aa:bb:cc:dd:ee:10');
        expect(dev.authProtocol, FleetAuthProtocol.sec2Ecdh);
        expect(dev.keySlots, hasLength(1));
        expect(dev.keySlots.first.kind, 'sec2_master');
        expect(dev.keySlots.first.generation, 1);

        // Rotate key -> gen #2 + needsRebootAfterWrite.
        now = now.add(const Duration(minutes: 2));
        final rotated = await controller.rotateDeviceKey('aa:bb:cc:dd:ee:10');
        expect(rotated.outcome, 'rotated');
        expect(rotated.keyGeneration, 2);
        expect(rotated.needsRebootAfterWrite, isTrue);
        expect(
          controller.vaultDeviceFor('aa:bb:cc:dd:ee:10')!.needsRebootAfterWrite,
          isTrue,
        );

        // Unclaim removes keys while preserving canonical identity + display name.
        now = now.add(const Duration(minutes: 2));
        final unclaimed = await controller.unclaimDevice('aa:bb:cc:dd:ee:10');
        expect(unclaimed.outcome, 'unclaimed');
        expect(unclaimed.claimState, FleetClaimState.unclaimed);
        final afterUnclaim = controller.vaultDeviceFor('aa:bb:cc:dd:ee:10')!;
        expect(afterUnclaim.displayName, 'Living Room Desk');
        expect(afterUnclaim.keySlots, isEmpty);
        expect(afterUnclaim.aliases, isNotEmpty);
      },
    );

    test(
      'rejected claim on locked device preserves canonical identity across reconnect',
      () async {
        final now = DateTime.utc(2026, 12, 22, 12, 0, 0);
        final bridge = _FakeFleetVaultBridge();
        final controller = FleetController(
          bridge: bridge,
          clock: () => now,
        );
        addTearDown(controller.dispose);

        await controller.markDeviceLocked(
          deviceKey: 'lan:AA:BB:CC:DD:EE:77',
          displayName: 'Entryway Key Tag',
          firmwareVersion: '3.0.1',
          routeKind: 'lan',
        );

        // Reconnect over BLE alias -> claim is rejected, identity preserved.
        final rejected = await controller.claimDeviceSec2(
          deviceKey: 'ble:aa:bb:cc:dd:ee:77',
          routeKind: 'ble',
        );
        expect(rejected.outcome, 'rejected');
        expect(rejected.claimState, FleetClaimState.locked);
        expect(rejected.hardwareKey, 'aa:bb:cc:dd:ee:77');
        expect(controller.claimFlow.phase, FleetClaimPhase.rejected);
        expect(controller.claimFlow.canonicalHardwareKey, 'aa:bb:cc:dd:ee:77');

        final preserved = controller.vaultDeviceFor('ble:AA:BB:CC:DD:EE:77')!;
        expect(preserved.displayName, 'Entryway Key Tag');
        expect(preserved.aliases.length, 2);
      },
    );
  });

  group('OD-50 FleetScreen Widget Tests', () {
    testWidgets(
      'mobile view renders telemetry, stale badge, compatibility, and redacted vault detail sheet',
      (tester) async {
        tester.view.physicalSize = const Size(390, 844);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(() {
          tester.view.resetPhysicalSize();
          tester.view.resetDevicePixelRatio();
        });

        var clock = DateTime.utc(2026, 12, 22, 12, 30, 0);
        final bridge = _FakeFleetVaultBridge();
        bridge.seedDevice(
          FleetVaultDevice(
            hardwareKey: 'aa:bb:cc:dd:ee:01',
            displayName: 'Living Room Desk',
            firmwareVersion: '3.0.4',
            claimState: FleetClaimState.claimed,
            authProtocol: FleetAuthProtocol.sec2Ecdh,
            updatedAtMs: clock.millisecondsSinceEpoch,
            aliases: [
              FleetRouteAlias(
                routeKey: 'ble:AA:BB:CC:DD:EE:01',
                routeKind: 'ble',
                lastSeenMs: clock.millisecondsSinceEpoch,
              ),
            ],
            keySlots: [
              FleetVaultSlot(
                slot: 0,
                kind: 'sec2_master',
                generation: 1,
                createdAtMs: clock.millisecondsSinceEpoch,
              ),
            ],
            compatibility: const FleetCompatibility(
              firmwareVersion: '3.0.4',
              fw3Sec2Capable: true,
              supportsPipe: true,
              supportsCompression: true,
              supportsPartial: true,
              panelWidth: 400,
              panelHeight: 300,
              colorSchemeWire: 1,
            ),
          ),
        );

        final fleet = FleetController(bridge: bridge, clock: () => clock);
        final ble = BleBridgeController(driver: UniversalBlePlatformDriver());
        final intake = ImageIntakeController(
          driver: AndroidImageIntakeDriver(),
        );
        addTearDown(() {
          fleet.dispose();
          ble.dispose();
          intake.dispose();
        });

        await fleet.refresh();
        // Record 2 telemetry samples 40m and 25m ago -> stale (> 15m).
        fleet.recordTelemetry(
          deviceKey: 'ble:AA:BB:CC:DD:EE:01',
          timestampMs: clock
              .subtract(const Duration(minutes: 40))
              .millisecondsSinceEpoch,
          batteryMv: 4100,
          temperatureC: 22,
        );
        fleet.recordTelemetry(
          deviceKey: 'ble:AA:BB:CC:DD:EE:01',
          timestampMs: clock
              .subtract(const Duration(minutes: 25))
              .millisecondsSinceEpoch,
          batteryMv: 4020,
          temperatureC: 24,
        );

        await tester.pumpWidget(
          _wrapFleetScreen(ble: ble, fleet: fleet, intake: intake),
        );
        await tester.pumpAndSettle();

        expect(find.byKey(const ValueKey('tags_view')), findsOneWidget);
        expect(find.text('Add & Claim New Tag'), findsOneWidget);
        expect(find.text('Living Room Desk'), findsOneWidget);
        expect(find.text('FW 3.0.4 · SEC2'), findsOneWidget);
        expect(
          find.byKey(const ValueKey('stale_badge_aa:bb:cc:dd:ee:01')),
          findsOneWidget,
        );

        // Open Telemetry & Protected Key Vault detail sheet.
        await tester.tap(
          find.byKey(
            const ValueKey('telemetry_vault_button_aa:bb:cc:dd:ee:01'),
          ),
        );
        await tester.pumpAndSettle();

        expect(find.byType(DeviceTelemetryChartsPanel), findsOneWidget);
        expect(
          find.byKey(const ValueKey('stale_telemetry_banner_aa:bb:cc:dd:ee:01')),
          findsOneWidget,
        );
        expect(find.text('Protected Key Vault (Redacted)'), findsOneWidget);
        expect(find.text('Primary (Slot 0) · SEC2 Master'), findsOneWidget);
        expect(find.text('Gen #1 · Redacted'), findsOneWidget);

        // Rotate key from UI -> Gen #2 + reboot notice.
        await tester.scrollUntilVisible(
          find.byKey(const ValueKey('vault_rotate_button_aa:bb:cc:dd:ee:01')),
          200,
          scrollable: find.byType(Scrollable).last,
        );
        await tester.tap(
          find.byKey(const ValueKey('vault_rotate_button_aa:bb:cc:dd:ee:01')),
        );
        await tester.pumpAndSettle();
        expect(find.text('Gen #2 · Redacted'), findsOneWidget);
        expect(
          find.text('Reboot required after key rotation or config write.'),
          findsOneWidget,
        );
      },
    );

    testWidgets(
      'Add & Claim flow handles mid-flight cancellation and rejected claim with identity preserved',
      (tester) async {
        tester.view.physicalSize = const Size(390, 844);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(() {
          tester.view.resetPhysicalSize();
          tester.view.resetDevicePixelRatio();
        });

        final clock = DateTime.utc(2026, 12, 22, 12, 0, 0);
        final bridge = _FakeFleetVaultBridge();
        bridge.seedDevice(
          FleetVaultDevice(
            hardwareKey: 'aa:bb:cc:dd:ee:22',
            displayName: 'Kitchen Fridge Tag',
            firmwareVersion: '3.0.2',
            claimState: FleetClaimState.unclaimed,
            authProtocol: FleetAuthProtocol.none,
            updatedAtMs: clock.millisecondsSinceEpoch,
            compatibility: const FleetCompatibility(
              firmwareVersion: '3.0.2',
              fw3Sec2Capable: true,
            ),
          ),
        );
        bridge.seedDevice(
          FleetVaultDevice(
            hardwareKey: 'aa:bb:cc:dd:ee:33',
            displayName: 'Locked Porch Tag',
            firmwareVersion: '3.0.1',
            claimState: FleetClaimState.locked,
            authProtocol: FleetAuthProtocol.sec2Ecdh,
            updatedAtMs: clock.millisecondsSinceEpoch,
            compatibility: const FleetCompatibility(
              firmwareVersion: '3.0.1',
              fw3Sec2Capable: true,
            ),
          ),
        );

        final fleet = FleetController(bridge: bridge, clock: () => clock);
        final ble = BleBridgeController(driver: UniversalBlePlatformDriver());
        final intake = ImageIntakeController(
          driver: AndroidImageIntakeDriver(),
        );
        addTearDown(() {
          fleet.dispose();
          ble.dispose();
          intake.dispose();
        });
        await fleet.refresh();

        await tester.pumpWidget(
          _wrapFleetScreen(ble: ble, fleet: fleet, intake: intake),
        );
        await tester.pumpAndSettle();

        // Open Add & Claim New Tag sheet.
        await tester.tap(find.byKey(const ValueKey('add_claim_new_tag_card')));
        await tester.pumpAndSettle();
        expect(find.byType(AddAndClaimTagSheet), findsOneWidget);

        // 1) Start claiming Kitchen Fridge Tag, then cancel mid-flight.
        bridge.pendingClaimGate = Completer<void>();
        await tester.tap(
          find.byKey(const ValueKey('claim_action_aa:bb:cc:dd:ee:22')),
        );
        await tester.pump();
        expect(find.byKey(const ValueKey('cancel_claim_button')), findsOneWidget);

        await tester.tap(find.byKey(const ValueKey('cancel_claim_button')));
        await tester.pumpAndSettle();
        expect(find.text('Claim Cancelled'), findsOneWidget);
        expect(
          find.text('Device ID preserved: aa:bb:cc:dd:ee:22'),
          findsOneWidget,
        );
        expect(
          fleet.vaultDeviceFor('aa:bb:cc:dd:ee:22')!.claimState,
          FleetClaimState.unclaimed,
        );
        expect(fleet.vaultDeviceFor('aa:bb:cc:dd:ee:22')!.keySlots, isEmpty);

        // 2) Attempt claiming Locked Porch Tag -> rejected, identity preserved.
        await tester.tap(
          find.byKey(const ValueKey('claim_action_aa:bb:cc:dd:ee:33')),
        );
        await tester.pumpAndSettle();
        expect(find.text('Claim Rejected'), findsOneWidget);
        expect(
          find.text('Device ID preserved: aa:bb:cc:dd:ee:33'),
          findsOneWidget,
        );
        expect(
          fleet.vaultDeviceFor('aa:bb:cc:dd:ee:33')!.displayName,
          'Locked Porch Tag',
        );
      },
    );

    testWidgets(
      'desktop (>= 768 px) renders 2-column My Tag Fleet & Claiming grid with dispatch queue & battery health bars',
      (tester) async {
        tester.view.physicalSize = const Size(1280, 820);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(() {
          tester.view.resetPhysicalSize();
          tester.view.resetDevicePixelRatio();
        });

        final clock = DateTime.utc(2026, 12, 22, 12, 0, 0);
        final bridge = _FakeFleetVaultBridge();
        bridge.seedDevice(
          FleetVaultDevice(
            hardwareKey: 'aa:bb:cc:dd:ee:44',
            displayName: 'Living Room Desk',
            firmwareVersion: '3.0.4',
            claimState: FleetClaimState.claimed,
            authProtocol: FleetAuthProtocol.sec2Ecdh,
            updatedAtMs: clock.millisecondsSinceEpoch,
            compatibility: const FleetCompatibility(
              firmwareVersion: '3.0.4',
              fw3Sec2Capable: true,
              panelWidth: 400,
              panelHeight: 300,
              colorSchemeWire: 1,
            ),
          ),
        );

        final fleet = FleetController(bridge: bridge, clock: () => clock);
        final ble = BleBridgeController(driver: UniversalBlePlatformDriver());
        final intake = ImageIntakeController(
          driver: AndroidImageIntakeDriver(),
        );
        addTearDown(() {
          fleet.dispose();
          ble.dispose();
          intake.dispose();
        });
        await fleet.refresh();
        fleet.recordTelemetry(
          deviceKey: 'ble:AA:BB:CC:DD:EE:44',
          batteryMv: 4100,
          temperatureC: 21,
        );

        await tester.pumpWidget(
          _wrapFleetScreen(
            ble: ble,
            fleet: fleet,
            intake: intake,
            showInlineSearch: false,
          ),
        );
        await tester.pumpAndSettle();

        expect(find.text('My Tag Fleet & Claiming'), findsOneWidget);
        expect(find.text('Scan & Claim Tag'), findsOneWidget);
        expect(find.text('Tag Dispatch Queue'), findsOneWidget);
        expect(find.text('Battery Health'), findsOneWidget);
        expect(find.byType(BatteryHealthBar), findsOneWidget);
      },
    );
  });
}
