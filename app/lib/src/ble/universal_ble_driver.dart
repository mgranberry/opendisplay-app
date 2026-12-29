part of 'universal_ble_adapter.dart';

enum BleAdapterStatus {
  ready,
  poweredOff,
  permissionDenied,
  unsupported,
  scanning,
  error,
}

/// Platform-normalized GATT characteristic metadata passed from `BlePlatformDriver`
/// into Rust `bleOnGattReady`.
class BleDiscoveredCharInfo {
  const BleDiscoveredCharInfo({
    required this.serviceUuid,
    required this.characteristicUuid,
    required this.write,
    required this.writeWithoutResponse,
    required this.notify,
  });

  final String serviceUuid;
  final String characteristicUuid;
  final bool write;
  final bool writeWithoutResponse;
  final bool notify;
}

/// Raw advertisement normalized once from the platform scanner (`universal_ble` or test fake).
class BlePlatformAdv {
  const BlePlatformAdv({
    required this.deviceKey,
    this.localName,
    this.serviceUuids16 = const [],
    this.manufacturerEntries = const [],
    this.rssi,
  });

  final String deviceKey;
  final String? localName;
  final List<int> serviceUuids16;
  final List<frb_ble.BleMsdEntry> manufacturerEntries;
  final int? rssi;
}

/// BLE connection interval / priority hint passed to the OS GATT stack (`OD-154`).
enum BleConnectionPriorityHint { balanced, highPerformance, lowPower }

/// Abstract platform BLE driver so `OD-31` traces can be replayed in tests
/// without a physical radio while production uses `UniversalBlePlatformDriver`.
abstract class BlePlatformDriver {
  Stream<BleAdapterStatus> get availabilityStream;
  Stream<BlePlatformAdv> get scanStream;
  Stream<bool> connectionStream(String deviceKey);
  Stream<Uint8List> notificationStream(String deviceKey, String charUuid);

  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true});
  Future<void> startScan();
  Future<void> stopScan();
  Future<void> connect(String deviceKey);
  Future<void> disconnect(String deviceKey);
  Future<BleDiscoveredCharInfo> discoverOpenDisplayChar(String deviceKey);
  Future<int?> requestMtu(String deviceKey, int mtu);
  Future<void> requestConnectionPriority(
    String deviceKey,
    BleConnectionPriorityHint priority,
  );
  Future<void> subscribeNotifications(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  );
  Future<void> unsubscribe(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  );
  Future<void> write(
    String deviceKey,
    String serviceUuid,
    String charUuid,
    Uint8List data, {
    required bool withResponse,
  });
}

/// Live `universal_ble` implementation of [`BlePlatformDriver`].
///
/// Buffer lifetime & copy contract:
/// - Outbound `write` receives a `Uint8List` from `frb.BleBridgeCommand.data`
///   copied once across the FRB boundary from Rust; it is valid for the duration
///   of the platform GATT write call and not retained afterwards.
/// - Inbound `notificationStream` `Uint8List` chunks are forwarded synchronously
///   into `frb.bleOnNotification` and copied once into Rust's `BleAdapterSession`
///   FIFO receive queue.
class UniversalBlePlatformDriver implements BlePlatformDriver {
  /// Full 128-bit OpenDisplay GATT service UUID (`0x2446`) required by
  /// Chromium Web Bluetooth's `requestDevice` filter (`OD-202`).
  static const String openDisplayServiceUuid =
      '00002446-0000-1000-8000-00805f9b34fb';

  /// MCUmgr / SMP GATT service UUID (`optionalServices` for Web BLE OTA).
  static const String smpOtaServiceUuid =
      '8d53dc1d-1db7-4cd3-868b-8a527460aa84';

  /// OpenDisplay Bluetooth SIG / custom manufacturer ID (`0x2446`).
  static const int openDisplayManufacturerId = 0x2446;

  static final String _odServiceUuid = uble.BleUuidParser.string('2446');

  /// Matches OpenDisplay service/characteristic UUID `0x2446` across 16-bit
  /// short forms (`2446`, `0x2446`) and full 128-bit UUIDs returned by BlueZ,
  /// CoreBluetooth, WinRT, Android GATT, and Web Bluetooth.
  static bool isOpenDisplayUuid(String uuid) {
    final normalized = uuid.trim().toLowerCase();
    if (normalized == '2446' ||
        normalized == '0x2446' ||
        normalized == openDisplayServiceUuid ||
        normalized == _odServiceUuid) {
      return true;
    }
    return uble.BleUuidParser.compareStrings(normalized, _odServiceUuid);
  }

  /// True when running on a native desktop target (Linux, macOS, or Windows).
  static bool get isDesktopNativeTarget =>
      !kIsWeb &&
      (defaultTargetPlatform == TargetPlatform.linux ||
          defaultTargetPlatform == TargetPlatform.macOS ||
          defaultTargetPlatform == TargetPlatform.windows);

  /// Documents platform-specific BLE permission and GATT behavior differences
  /// for build/smoke diagnostics (`OD-44`).
  static String describePlatformBleBehavior(
    TargetPlatform platform, {
    bool isWeb = false,
  }) {
    if (isWeb) {
      return 'Web Bluetooth: foreground user-gesture chooser via service 0x2446; '
          'LAN mDNS/TCP unavailable in browser sandboxes.';
    }
    return switch (platform) {
      TargetPlatform.linux =>
        'Linux BLE (BlueZ D-Bus via universal_ble): requires bluetoothd running '
            'and user access to org.bluez; native Rust LAN mDNS/TCP supported.',
      TargetPlatform.macOS =>
        'macOS BLE (CoreBluetooth via universal_ble): requires '
            'NSBluetoothAlwaysUsageDescription; ATT MTU is OS-negotiated; '
            'native Rust LAN mDNS/TCP supported.',
      TargetPlatform.windows =>
        'Windows BLE (WinRT via universal_ble): uses OS Bluetooth radio state; '
            'native Rust LAN mDNS/TCP supported.',
      TargetPlatform.android =>
        'Android BLE: runtime BLUETOOTH_SCAN/CONNECT permissions and 5/30s '
            'OS scan window; native Rust LAN mDNS/TCP supported.',
      TargetPlatform.iOS =>
        'iOS BLE (CoreBluetooth): foreground-only scheduled sends; ATT MTU is '
            'OS-negotiated; native Rust LAN mDNS/TCP supported.',
      TargetPlatform.fuchsia =>
        'Fuchsia BLE: unsupported native GATT stack; use LAN TCP.',
    };
  }

  /// Builds the Chromium Web Bluetooth `ScanFilter` so `navigator.bluetooth.requestDevice`
  /// lists OpenDisplay tags and grants GATT access to service `0x2446`.
  static uble.ScanFilter buildWebScanFilter() =>
      uble.ScanFilter(withServices: const [openDisplayServiceUuid]);

  /// Builds the Chromium Web Bluetooth `PlatformConfig` declaring optional
  /// GATT services (OpenDisplay `0x2446` + SMP OTA) and manufacturer data IDs.
  static uble.PlatformConfig buildWebPlatformConfig() => uble.PlatformConfig(
    web: uble.WebOptions(
      optionalServices: const [openDisplayServiceUuid, smpOtaServiceUuid],
      optionalManufacturerData: const [openDisplayManufacturerId],
    ),
  );

  @override
  Stream<BleAdapterStatus> get availabilityStream =>
      uble.UniversalBle.availabilityStream.map(_mapAvailability);

  @override
  Stream<BlePlatformAdv> get scanStream => uble.UniversalBle.scanStream.map(
    (d) => BlePlatformAdv(
      deviceKey: d.deviceId,
      localName: d.name ?? d.rawName,
      serviceUuids16: _extract16BitServices(d.services),
      manufacturerEntries: d.manufacturerDataList
          .map(
            (m) =>
                frb_ble.BleMsdEntry(companyId: m.companyId, payload: m.payload),
          )
          .toList(growable: false),
      rssi: d.rssi,
    ),
  );

  @override
  Stream<bool> connectionStream(String deviceKey) =>
      uble.UniversalBle.connectionStream(deviceKey);

  @override
  Stream<Uint8List> notificationStream(String deviceKey, String charUuid) =>
      uble.UniversalBle.characteristicValueStream(deviceKey, charUuid);

  @override
  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true}) async {
    uble.AvailabilityState avail;
    try {
      avail = await uble.UniversalBle.getBluetoothAvailabilityState();
    } on MissingPluginException {
      return BleAdapterStatus.unsupported;
    } on UnimplementedError {
      return BleAdapterStatus.unsupported;
    } catch (err) {
      final msg = err.toString().toLowerCase();
      if (msg.contains('not supported') ||
          msg.contains('unsupported') ||
          msg.contains('adapter not available') ||
          msg.contains('org.bluez')) {
        return BleAdapterStatus.unsupported;
      }
      return BleAdapterStatus.error;
    }
    final mapped = _mapAvailability(avail);
    if (mapped != BleAdapterStatus.ready) {
      return mapped;
    }
    if (kIsWeb) {
      // On Web, browser Bluetooth permissions are granted per-device inside
      // the user-gesture `requestDevice` chooser rather than via OS runtime
      // permission prompts.
      return BleAdapterStatus.ready;
    }
    bool granted;
    try {
      granted = await uble.UniversalBle.hasPermissions();
    } on MissingPluginException {
      return BleAdapterStatus.ready;
    } on UnimplementedError {
      return BleAdapterStatus.ready;
    } catch (_) {
      granted = isDesktopNativeTarget;
    }
    if (!granted && requestPermissions) {
      try {
        await uble.UniversalBle.requestPermissions();
      } catch (_) {
        // Check hasPermissions() below regardless of platform exception shape.
      }
      try {
        granted = await uble.UniversalBle.hasPermissions();
      } catch (_) {
        granted = isDesktopNativeTarget;
      }
    }
    return granted ? BleAdapterStatus.ready : BleAdapterStatus.permissionDenied;
  }

  @override
  Future<void> startScan() {
    if (kIsWeb) {
      return uble.UniversalBle.startScan(
        scanFilter: buildWebScanFilter(),
        platformConfig: buildWebPlatformConfig(),
      );
    }
    return uble.UniversalBle.startScan();
  }

  @override
  Future<void> stopScan() => uble.UniversalBle.stopScan();

  @override
  Future<void> connect(String deviceKey) => uble.UniversalBle.connect(
    deviceKey,
    timeout: const Duration(seconds: 12),
    autoConnect: false,
    platformConfig: uble.ConnectionPlatformConfig(
      android: uble.AndroidConnectionOptions(closeGattOnDetach: true),
    ),
  );

  @override
  Future<void> disconnect(String deviceKey) => uble.UniversalBle.disconnect(
    deviceKey,
    timeout: const Duration(seconds: 5),
  );

  @override
  Future<BleDiscoveredCharInfo> discoverOpenDisplayChar(
    String deviceKey,
  ) async {
    final services = await uble.UniversalBle.discoverServices(deviceKey);
    for (final svc in services) {
      if (!isOpenDisplayUuid(svc.uuid)) continue;
      for (final ch in svc.characteristics) {
        if (!isOpenDisplayUuid(ch.uuid)) continue;
        return BleDiscoveredCharInfo(
          serviceUuid: svc.uuid,
          characteristicUuid: ch.uuid,
          write: ch.properties.contains(uble.CharacteristicProperty.write),
          writeWithoutResponse: ch.properties.contains(
            uble.CharacteristicProperty.writeWithoutResponse,
          ),
          notify: ch.properties.contains(uble.CharacteristicProperty.notify),
        );
      }
    }
    throw StateError('OpenDisplay GATT characteristic 0x2446 not found');
  }

  @override
  Future<int?> requestMtu(String deviceKey, int mtu) async {
    try {
      return await uble.UniversalBle.requestMtu(deviceKey, mtu);
    } catch (_) {
      return null;
    }
  }

  @override
  Future<void> requestConnectionPriority(
    String deviceKey,
    BleConnectionPriorityHint priority,
  ) async {
    final mapped = switch (priority) {
      BleConnectionPriorityHint.balanced => uble.BleConnectionPriority.balanced,
      BleConnectionPriorityHint.highPerformance =>
        uble.BleConnectionPriority.highPerformance,
      BleConnectionPriorityHint.lowPower => uble.BleConnectionPriority.lowPower,
    };
    try {
      await uble.UniversalBle.requestConnectionPriority(deviceKey, mapped);
    } catch (_) {
      // Best-effort: unsupported on desktop/web/iOS or already disconnecting.
    }
  }

  @override
  Future<void> subscribeNotifications(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) => uble.UniversalBle.subscribeNotifications(
    deviceKey,
    serviceUuid,
    charUuid,
  );

  @override
  Future<void> unsubscribe(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) => uble.UniversalBle.unsubscribe(deviceKey, serviceUuid, charUuid);

  @override
  Future<void> write(
    String deviceKey,
    String serviceUuid,
    String charUuid,
    Uint8List data, {
    required bool withResponse,
  }) => uble.UniversalBle.write(
    deviceKey,
    serviceUuid,
    charUuid,
    data,
    withoutResponse: !withResponse,
  );

  static BleAdapterStatus _mapAvailability(uble.AvailabilityState state) {
    return switch (state) {
      uble.AvailabilityState.poweredOn => BleAdapterStatus.ready,
      uble.AvailabilityState.poweredOff => BleAdapterStatus.poweredOff,
      uble.AvailabilityState.unauthorized => BleAdapterStatus.permissionDenied,
      uble.AvailabilityState.unsupported => BleAdapterStatus.unsupported,
      _ => BleAdapterStatus.error,
    };
  }

  static List<int> _extract16BitServices(List<String> uuids) {
    final out = <int>[];
    for (final u in uuids) {
      if (isOpenDisplayUuid(u)) {
        out.add(0x2446);
      }
    }
    return out;
  }
}
