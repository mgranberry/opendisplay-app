// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/gallery/file_gallery_asset_store.dart';
import 'package:opendisplay_studio/src/gallery/gallery.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/shell/studio_playlist_host.dart';

import 'support/rust_mirror_store_test_helper.dart';

Future<Uint8List> _encodeTestPng(int width, int height, {int seed = 1}) {
  final rgba = Uint8List(width * height * 4);
  for (var y = 0; y < height; y++) {
    for (var x = 0; x < width; x++) {
      final idx = (y * width + x) * 4;
      final checker = ((x + seed) ~/ 4 + y ~/ 4).isEven;
      rgba[idx] = checker ? 235 : 24;
      rgba[idx + 1] = checker ? 230 : 24;
      rgba[idx + 2] = checker ? 220 : 24;
      rgba[idx + 3] = 255;
    }
  }
  return frb.encodeRgbaToPng(width: width, height: height, rgba: rgba);
}

Uint8List _buildReadIdentAck({
  required int width,
  required int height,
  int colorScheme = 0,
}) {
  return Uint8List.fromList([
    0x00, // RESP_ACK
    0x46, // CMD_READ_IDENT
    0x01, // protocol_minor
    0x01, // FirmwareTarget::Esp32
    0x01, // 1 display
    0x00,
    0x00, // panel_ic_type u16 LE
    width & 0xFF,
    (width >> 8) & 0xFF,
    height & 0xFF,
    (height >> 8) & 0xFF,
    colorScheme & 0xFF,
  ]);
}

int _crc16Update(int crc, int byte) {
  var x = ((crc >> 8) ^ (byte & 0xFF)) & 0xFF;
  x ^= x >> 4;
  return ((crc << 8) ^ (x << 12) ^ (x << 5) ^ x) & 0xFFFF;
}

/// Builds an independent single-chunk `CMD_CONFIG_READ` (`0x0040`) wire reply
/// carrying a valid outer Flex envelope + `DisplayConfig` (`0x20`, 46 bytes)
/// advertising `OD_TRANSMISSION_MODE_PIPE_WRITE` (`0x10`) and
/// `OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION` (`0x01`) with CRC-16/CCITT-FALSE.
Uint8List _buildReadConfigAck({
  required int width,
  required int height,
  int colorScheme = 0,
  int transmissionModes = 0x11, // PIPE_WRITE (0x10) | STREAMING_DECOMPRESSION (0x01)
}) {
  final disp = Uint8List(46);
  disp[4] = width & 0xFF;
  disp[5] = (width >> 8) & 0xFF;
  disp[6] = height & 0xFF;
  disp[7] = (height >> 8) & 0xFF;
  disp[21] = colorScheme & 0xFF;
  disp[22] = transmissionModes & 0x9F;

  const formatVersion = 1;
  const packetNumber = 0;
  const displayPacketId = 0x20;
  final totalLen = 3 + 2 + disp.length + 2; // header(3) + pkt_hdr(2) + body(46) + crc(2) = 53

  var crc = 0xFFFF;
  crc = _crc16Update(crc, 0x00); // outer length hashed as zero
  crc = _crc16Update(crc, 0x00);
  crc = _crc16Update(crc, formatVersion);
  crc = _crc16Update(crc, packetNumber);
  crc = _crc16Update(crc, displayPacketId);
  for (final b in disp) {
    crc = _crc16Update(crc, b);
  }

  return Uint8List.fromList([
    0x00, // RESP_ACK
    0x40, // CMD_CONFIG_READ
    0x00,
    0x00, // chunk_index = 0 u16 LE
    totalLen & 0xFF,
    (totalLen >> 8) & 0xFF, // declared config total_len u16 LE
    totalLen & 0xFF,
    (totalLen >> 8) & 0xFF, // outer Flex header total_len u16 LE
    formatVersion,
    packetNumber,
    displayPacketId,
    ...disp,
    crc & 0xFF,
    (crc >> 8) & 0xFF,
  ]);
}

/// Real OS loopback TCP OpenDisplay wire responder (`u16` LE length-prefixed
/// frames) exercised by Rust `frb.lanRunUploadSession` (`RustLanTransportAdapter`).
class _LoopbackOpenDisplayTcpServer {
  _LoopbackOpenDisplayTcpServer._(
    this._server, {
    required this.panelWidth,
    required this.panelHeight,
    required this.colorScheme,
  });

  final ServerSocket _server;
  final int panelWidth;
  final int panelHeight;
  final int colorScheme;

  bool dropBeforeRefreshSuccess = false;
  int connectionsAccepted = 0;
  final List<int> observedOpcodes = [];
  final BytesBuilder deliveredImageBytes = BytesBuilder(copy: false);
  final List<Socket> _sockets = [];

  int get port => _server.port;

  static Future<_LoopbackOpenDisplayTcpServer> start({
    int panelWidth = 24,
    int panelHeight = 16,
    int colorScheme = 0,
  }) async {
    final srv = await ServerSocket.bind(InternetAddress.loopbackIPv4, 0);
    final instance = _LoopbackOpenDisplayTcpServer._(
      srv,
      panelWidth: panelWidth,
      panelHeight: panelHeight,
      colorScheme: colorScheme,
    );
    srv.listen(instance._handleClient);
    return instance;
  }

  void _sendLanFrame(Socket socket, List<int> payload) {
    final len = payload.length;
    final framed = Uint8List(2 + len);
    framed[0] = len & 0xFF;
    framed[1] = (len >> 8) & 0xFF;
    framed.setRange(2, 2 + len, payload);
    socket.add(framed);
  }

  void _handleClient(Socket socket) {
    connectionsAccepted += 1;
    _sockets.add(socket);
    socket.done.catchError((_) {});
    final buf = <int>[];
    socket.listen(
      (chunk) {
        buf.addAll(chunk);
        while (buf.length >= 2) {
          final declaredLen = buf[0] | (buf[1] << 8);
          if (buf.length < 2 + declaredLen) break;
          final frame = Uint8List.fromList(buf.sublist(2, 2 + declaredLen));
          buf.removeRange(0, 2 + declaredLen);
          _onWireFrame(socket, frame);
        }
      },
      onError: (_) {},
      cancelOnError: true,
    );
  }

  void _onWireFrame(Socket socket, Uint8List frame) {
    if (frame.length < 2) return;
    final op = (frame[0] << 8) | frame[1];
    observedOpcodes.add(op);
    switch (op) {
      case 0x0046: // CMD_READ_IDENT
        _sendLanFrame(
          socket,
          _buildReadIdentAck(
            width: panelWidth,
            height: panelHeight,
            colorScheme: colorScheme,
          ),
        );
      case 0x0040: // CMD_CONFIG_READ -> valid Flex DisplayConfig advertising Pipe + zlib
        _sendLanFrame(
          socket,
          _buildReadConfigAck(
            width: panelWidth,
            height: panelHeight,
            colorScheme: colorScheme,
          ),
        );
      case 0x0070: // CMD_DIRECT_WRITE_START
      case 0x0074: // CMD_PARTIAL_WRITE_START
        deliveredImageBytes.clear();
        _sendLanFrame(socket, [0x00, frame[1]]);
      case 0x0071: // CMD_DIRECT_WRITE_DATA
        if (frame.length > 2) {
          deliveredImageBytes.add(frame.sublist(2));
        }
        _sendLanFrame(socket, const [0x00, 0x71]);
      case 0x0072: // CMD_DIRECT_WRITE_END
        _sendLanFrame(socket, const [0x00, 0x72]);
        if (dropBeforeRefreshSuccess) {
          unawaited(
            socket.flush().then((_) => socket.close()).catchError((_) {}),
          );
        } else {
          _sendLanFrame(socket, const [0x00, 0x73]); // REFRESH_SUCCESS
        }
      case 0x0080: // CMD_PIPE_WRITE_START
        deliveredImageBytes.clear();
        _sendLanFrame(socket, const [
          0x00,
          0x80,
          0x01,
          0x08,
          0x01,
          0xF4,
          0x00,
          0x00,
        ]);
      case 0x0081: // CMD_PIPE_WRITE_DATA
        final seq = frame.length > 2 ? frame[2] : 0;
        if (frame.length > 3) {
          deliveredImageBytes.add(frame.sublist(3));
        }
        _sendLanFrame(socket, [0x00, 0x81, seq, 0x01, 0x00, 0x00, 0x00]);
      case 0x0082: // CMD_PIPE_WRITE_END
        _sendLanFrame(socket, const [0x00, 0x82]);
        if (dropBeforeRefreshSuccess) {
          unawaited(
            socket.flush().then((_) => socket.close()).catchError((_) {}),
          );
        } else {
          _sendLanFrame(socket, const [0x00, 0x73]);
        }
      default:
        _sendLanFrame(socket, [0xFF, frame[1]]);
    }
  }

  Future<void> close() async {
    for (final s in _sockets) {
      s.destroy();
    }
    await _server.close();
  }
}

/// Real GATT wire-protocol responder driving Rust `frb.BleLink` (`od-bridge/src/ble.rs`)
/// end-to-end through `BleBridgeController` -> `TransportRunner`.
class _WireProtocolBleDriver implements BlePlatformDriver {
  _WireProtocolBleDriver({
    this.panelWidth = 24,
    this.panelHeight = 16,
    this.colorScheme = 0,
  });

  final int panelWidth;
  final int panelHeight;
  final int colorScheme;

  final _availCtrl = Zone.root.run(
    () => StreamController<BleAdapterStatus>.broadcast(sync: true),
  );
  final _scanCtrl = Zone.root.run(
    () => StreamController<BlePlatformAdv>.broadcast(sync: true),
  );
  final _connCtrls = <String, StreamController<bool>>{};
  final _notifyCtrls = <String, StreamController<Uint8List>>{};

  int writeCount = 0;
  final List<int> observedOpcodes = [];
  final BytesBuilder deliveredImageBytes = BytesBuilder(copy: false);

  StreamController<bool> _connController(String deviceKey) =>
      _connCtrls.putIfAbsent(
        deviceKey,
        () => Zone.root.run(() => StreamController<bool>.broadcast(sync: true)),
      );

  StreamController<Uint8List> _notifyController(String deviceKey) =>
      _notifyCtrls.putIfAbsent(
        deviceKey,
        () => Zone.root.run(
          () => StreamController<Uint8List>.broadcast(sync: true),
        ),
      );

  @override
  Stream<BleAdapterStatus> get availabilityStream => _availCtrl.stream;

  @override
  Stream<BlePlatformAdv> get scanStream => _scanCtrl.stream;

  @override
  Stream<bool> connectionStream(String deviceKey) =>
      _connController(deviceKey).stream;

  @override
  Stream<Uint8List> notificationStream(String deviceKey, String charUuid) =>
      _notifyController(deviceKey).stream;

  @override
  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true}) async =>
      BleAdapterStatus.ready;

  @override
  Future<void> startScan() async {}

  @override
  Future<void> stopScan() async {}

  @override
  Future<void> connect(String deviceKey) async {
    _connController(deviceKey).add(true);
  }

  @override
  Future<void> disconnect(String deviceKey) async {
    _connController(deviceKey).add(false);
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
    writeCount += 1;
    if (data.length < 2) return;
    final op = (data[0] << 8) | data[1];
    observedOpcodes.add(op);

    void notify(List<int> bytes) {
      final ctrl = _notifyController(deviceKey);
      if (!ctrl.isClosed) {
        ctrl.add(Uint8List.fromList(bytes));
      }
    }

    switch (op) {
      case 0x0046: // CMD_READ_IDENT
        notify(
          _buildReadIdentAck(
            width: panelWidth,
            height: panelHeight,
            colorScheme: colorScheme,
          ),
        );
      case 0x0040: // CMD_CONFIG_READ -> valid Flex DisplayConfig advertising Pipe + zlib
        notify(
          _buildReadConfigAck(
            width: panelWidth,
            height: panelHeight,
            colorScheme: colorScheme,
          ),
        );
      case 0x0070: // CMD_DIRECT_WRITE_START
        deliveredImageBytes.clear();
        notify(const [0x00, 0x70]);
      case 0x0071: // CMD_DIRECT_WRITE_DATA
        if (data.length > 2) deliveredImageBytes.add(data.sublist(2));
        notify(const [0x00, 0x71]);
      case 0x0072: // CMD_DIRECT_WRITE_END
        notify(const [0x00, 0x72]);
        notify(const [0x00, 0x73]);
      case 0x0080: // CMD_PIPE_WRITE_START
        deliveredImageBytes.clear();
        notify(const [0x00, 0x80, 0x01, 0x08, 0x01, 0xF4, 0x00, 0x00]);
      case 0x0081: // CMD_PIPE_WRITE_DATA
        final seq = data.length > 2 ? data[2] : 0;
        if (data.length > 3) deliveredImageBytes.add(data.sublist(3));
        notify([0x00, 0x81, seq, 0x01, 0x00, 0x00, 0x00]);
      case 0x0082: // CMD_PIPE_WRITE_END
        notify(const [0x00, 0x82]);
        notify(const [0x00, 0x73]);
      default:
        notify([0xFF, data[1]]);
    }
  }

  void emitAdv(String deviceKey, {String name = 'Tag', int rssi = -52}) {
    _scanCtrl.add(
      BlePlatformAdv(
        deviceKey: deviceKey,
        localName: name,
        serviceUuids16: const [0x2446],
        manufacturerEntries: [
          frb_ble.BleMsdEntry(
            companyId: 0x2446,
            payload: Uint8List.fromList(List<int>.filled(14, 0)),
          ),
        ],
        rssi: rssi,
      ),
    );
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

Future<void> _ingestHeardBleTag({
  required BleBridgeController ble,
  required _WireProtocolBleDriver driver,
  required String deviceKey,
  required String name,
}) async {
  for (var attempt = 0; attempt < 4 && !ble.isHeard(deviceKey); attempt++) {
    await ble.startScan();
    driver.emitAdv(deviceKey, name: name);
    await Future<void>.delayed(const Duration(milliseconds: 10));
    await ble.stopScan();
  }
  expect(
    ble.isHeard(deviceKey),
    isTrue,
    reason: 'Expected $deviceKey to be accepted by ScanRegistry',
  );
}

void main() {
  setUpAll(() async {
    await ensureTestRustLib();
    final tmpVault = Directory.systemTemp.createTempSync('od151_real_vault_');
    await frb.fleetVaultInit(storePath: '${tmpVault.path}/vault.db');
  });

  testWidgets(
    'OD-151 Linux desktop platform card executes real Rust od-bridge TCP upload '
    'over loopback socket, tags loopback as scripted (never physical), and '
    'separates uncertain transportAckOnly from completed refresh',
    (tester) async {
      final tmpDir = Directory.systemTemp.createTempSync('od151_linux_lan_');
      final (:tcpServer, :bleDriver, :ble, :intake, :host) =
          (await tester.runAsync(() async {
            final srv = await _LoopbackOpenDisplayTcpServer.start(
              panelWidth: 24,
              panelHeight: 16,
              colorScheme: 0,
            );
            final drv = _WireProtocolBleDriver();
            // Even when BleBridgeController is constructed with `simulated: false`,
            // loopback 127.0.0.1 sends MUST be downgraded to `scripted` provenance!
            final b = BleBridgeController(
              ownerFencingChannel:
                  const UnsupportedPlatformTransportOwnerFencing(),
              driver: drv,
              registryStore: SessionOnlyDeviceStore(),
              simulated: false,
            );
            final i = ImageIntakeController(
              driver: const NoopImageIntakeDriver(),
            );
            final cfg = StudioPlatformConfig.forPlatform(
              StudioRuntimePlatform.linux,
              playlistStatePath: '${tmpDir.path}/playlist_schedule_v1.json',
            );
            final h = StudioPlaylistHost(
              platformConfig: cfg,
              ble: b,
              intake: i,
              useInMemoryStoresOverride: false,
            );
            return (
              tcpServer: srv,
              bleDriver: drv,
              ble: b,
              intake: i,
              host: h,
            );
          }))!;

      try {
        await tester.runAsync(() async {
          ble.addLanEndpoint(
            host: '127.0.0.1',
            port: tcpServer.port,
            name: 'Desktop Loopback Tag',
          );
          await Future<void>.delayed(const Duration(milliseconds: 80));
        });
        final targetKey = 'lan:127.0.0.1:${tcpServer.port}';

        final runtime = host.ensureRuntime();
        expect(runtime.scheduler.assetStore, isA<FileGalleryAssetStore>());
        final pngA = (await tester.runAsync(
          () => _encodeTestPng(24, 16, seed: 1),
        ))!;
        final pngB = (await tester.runAsync(
          () => _encodeTestPng(24, 16, seed: 5),
        ))!;
        runtime.scheduler.assetStore.retainBytes(
          assetId: 'art-1',
          bytes: pngA,
          playlistId: 'studio-default',
        );
        runtime.scheduler.assetStore.retainBytes(
          assetId: 'art-2',
          bytes: pngB,
          playlistId: 'studio-default',
        );
        runtime.updatePlaylist(
          runtime.scheduler.playlistOf('studio-default')!.copyWith(
            assetIds: const ['art-1', 'art-2'],
            targetIds: [targetKey],
            playbackMode: PlaylistPlaybackMode.ordered,
          ),
        );

        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: PlaylistScheduleScreen(
                runtime: runtime,
                playlistId: 'studio-default',
              ),
            ),
          ),
        );

        expect(find.text('Platform: Linux'), findsOneWidget);
        expect(find.text('Android mirroring absent'), findsOneWidget);
        expect(
          find.byKey(const Key('transport-supported-threadTcp')),
          findsOneWidget,
        );

        // 1) Execute real Rust `lanRunUploadSession` over loopback TCP socket.
        await tester.runAsync(
          () => runtime.sendNow('studio-default', assetId: 'art-1'),
        );
        await tester.pumpAndSettle();

        expect(tcpServer.connectionsAccepted, greaterThanOrEqualTo(1));
        expect(
          tcpServer.observedOpcodes,
          containsAll(<int>[0x0046, 0x0040, 0x0070, 0x0071, 0x0072]),
        );
        final tcpReport = ble.reportForDevice(targetKey)!;
        expect(tcpReport.configReadOk, isTrue);
        expect(tcpReport.compressedUpload, isTrue);
        final tcpDecoded = zlib.decode(tcpServer.deliveredImageBytes.toBytes());
        // 24x16 @ 1bpp = 48 unpacked bytes delivered via zlib-compressed TCP Direct Write!
        expect(tcpDecoded.length, (24 * 16) ~/ 8);

        final recs = runtime.verificationRecords;
        expect(recs, hasLength(1));
        expect(recs.single.platform, StudioRuntimePlatform.linux);
        expect(recs.single.transportKind, PlaylistTransportKind.threadTcp);
        expect(recs.single.evidenceKind, VerificationEvidenceKind.scripted);
        expect(recs.single.outcomeKind, TransportOutcomeKind.refreshCompleted);

        final completedAfterFirst = runtime.scheduler
            .laneOf(PlaylistScheduler.groupLaneId('studio-default'))!
            .historyFor(targetKey);
        expect(completedAfterFirst.lastCompletedAssetId, 'art-1');

        // 2) Mid-refresh TCP disconnect after WRITE_END ACK before 0x0073 ->
        //    Rust Coordinator reports `uncertain` -> `transportAckOnly` advances
        //    `lastAttempted` to `art-2` while preserving `lastCompleted` == `art-1`.
        tcpServer.dropBeforeRefreshSuccess = true;
        await tester.runAsync(
          () => runtime.sendNow('studio-default', assetId: 'art-2'),
        );
        await tester.pumpAndSettle();

        final historyAfterUncertain = runtime.scheduler
            .laneOf(PlaylistScheduler.groupLaneId('studio-default'))!
            .historyFor(targetKey);
        expect(historyAfterUncertain.lastAttemptedAssetId, 'art-2');
        expect(historyAfterUncertain.lastCompletedAssetId, 'art-1');
        expect(
          runtime.verificationRecords.last.outcomeKind,
          TransportOutcomeKind.transportAckOnly,
        );

        await tester.scrollUntilVisible(
          find.byKey(const Key('playlist-verification-counts')),
          200,
        );
        expect(
          find.text('Physical: 0 · Simulator: 0 · Scripted: 2'),
          findsOneWidget,
        );
      } finally {
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.runAsync(() async {
          host.dispose();
          intake.dispose();
          ble.dispose();
          await bleDriver.dispose();
          await tcpServer.close();
          tmpDir.deleteSync(recursive: true);
        });
      }
    },
  );

  testWidgets(
    'OD-151 Android platform card executes real Rust BleLink compressed Pipe '
    'GATT wire upload with scripted provenance',
    (tester) async {
      final (:driver, :ble, :intake, :host) = (await tester.runAsync(() async {
        final drv = _WireProtocolBleDriver(
          panelWidth: 24,
          panelHeight: 16,
          colorScheme: 0,
        );
        final b = BleBridgeController(
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
          driver: drv,
          registryStore: SessionOnlyDeviceStore(),
          simulated: true,
        );
        final i = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        final h = StudioPlaylistHost(
          platformConfig: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.android,
            androidMirrorAvailable: true,
          ),
          ble: b,
          intake: i,
          useInMemoryStoresOverride: true,
        );
        return (driver: drv, ble: b, intake: i, host: h);
      }))!;

      try {
        const androidTagKey = 'AA:BB:CC:15:10:01';
        final pngBytes = (await tester.runAsync(
          () => _encodeTestPng(24, 16, seed: 3),
        ))!;

        await tester.runAsync(() async {
          await _ingestHeardBleTag(
            ble: ble,
            driver: driver,
            deviceKey: androidTagKey,
            name: 'Android Desk Tag',
          );
        });

        final runtime = host.ensureRuntime();
        runtime.scheduler.assetStore.retainBytes(
          assetId: 'ble-art',
          bytes: pngBytes,
          playlistId: 'studio-default',
        );
        runtime.updatePlaylist(
          runtime.scheduler.playlistOf('studio-default')!.copyWith(
            assetIds: const ['ble-art'],
            targetIds: const [androidTagKey],
          ),
        );

        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: PlaylistScheduleScreen(
                runtime: runtime,
                playlistId: 'studio-default',
              ),
            ),
          ),
        );
        expect(find.text('Platform: Android'), findsOneWidget);
        expect(find.text('Mirroring independent'), findsOneWidget);

        await tester.runAsync(
          () => runtime.sendNow('studio-default', assetId: 'ble-art'),
        );
        await tester.pumpAndSettle();

        expect(driver.writeCount, greaterThan(2));
        expect(
          driver.observedOpcodes,
          containsAll(<int>[0x0040, 0x0080, 0x0081, 0x0082]),
        );
        final report = ble.reportForDevice(androidTagKey)!;
        expect(report.outcome, 'completed');
        expect(report.configReadOk, isTrue);
        expect(report.compressedUpload, isTrue);
        expect(report.rawBytes, BigInt.from((24 * 16) ~/ 8));
        final wireBytes = driver.deliveredImageBytes.toBytes();
        expect(zlib.decode(wireBytes).length, (24 * 16) ~/ 8);
        expect(
          runtime.verificationRecords.single.platform,
          StudioRuntimePlatform.android,
        );
        expect(
          runtime.verificationRecords.single.transportKind,
          PlaylistTransportKind.ble,
        );
        expect(
          runtime.verificationRecords.single.evidenceKind,
          VerificationEvidenceKind.scripted,
        );
        expect(
          runtime.verificationRecords.single.outcomeKind,
          TransportOutcomeKind.refreshCompleted,
        );
      } finally {
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.runAsync(() async {
          host.dispose();
          intake.dispose();
          ble.dispose();
          await driver.dispose();
        });
      }
    },
  );

  testWidgets(
    'OD-151 iOS Simulator platform card executes real Rust BleLink compressed '
    'Pipe GATT wire upload with simulator provenance',
    (tester) async {
      final (:driver, :ble, :intake, :host) = (await tester.runAsync(() async {
        final drv = _WireProtocolBleDriver(
          panelWidth: 24,
          panelHeight: 16,
          colorScheme: 0,
        );
        final b = BleBridgeController(
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
          driver: drv,
          registryStore: SessionOnlyDeviceStore(),
          simulated: false,
        );
        final i = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        final h = StudioPlaylistHost(
          platformConfig: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.ios,
            isSimulator: true,
          ),
          ble: b,
          intake: i,
          useInMemoryStoresOverride: true,
        );
        return (driver: drv, ble: b, intake: i, host: h);
      }))!;

      try {
        const iosTagKey = 'AA:BB:CC:15:10:02';
        final pngBytes = (await tester.runAsync(
          () => _encodeTestPng(24, 16, seed: 7),
        ))!;

        await tester.runAsync(() async {
          await _ingestHeardBleTag(
            ble: ble,
            driver: driver,
            deviceKey: iosTagKey,
            name: 'iOS Sim Tag',
          );
        });

        final runtime = host.ensureRuntime();
        runtime.scheduler.assetStore.retainBytes(
          assetId: 'ios-art',
          bytes: pngBytes,
          playlistId: 'studio-default',
        );
        runtime.updatePlaylist(
          runtime.scheduler.playlistOf('studio-default')!.copyWith(
            assetIds: const ['ios-art'],
            targetIds: const [iosTagKey],
          ),
        );

        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: PlaylistScheduleScreen(
                runtime: runtime,
                playlistId: 'studio-default',
              ),
            ),
          ),
        );
        expect(find.text('Platform: iOS'), findsOneWidget);
        expect(find.text('Android mirroring absent'), findsOneWidget);

        await tester.runAsync(
          () => runtime.sendNow('studio-default', assetId: 'ios-art'),
        );
        await tester.pumpAndSettle();

        expect(driver.writeCount, greaterThan(2));
        expect(
          driver.observedOpcodes,
          containsAll(<int>[0x0040, 0x0080, 0x0081, 0x0082]),
        );
        final report = ble.reportForDevice(iosTagKey)!;
        expect(report.outcome, 'completed');
        expect(report.configReadOk, isTrue);
        expect(report.compressedUpload, isTrue);
        expect(report.rawBytes, BigInt.from((24 * 16) ~/ 8));
        final wireBytes = driver.deliveredImageBytes.toBytes();
        expect(zlib.decode(wireBytes).length, (24 * 16) ~/ 8);
        expect(
          runtime.verificationRecords.single.platform,
          StudioRuntimePlatform.ios,
        );
        expect(
          runtime.verificationRecords.single.transportKind,
          PlaylistTransportKind.ble,
        );
        expect(
          runtime.verificationRecords.single.evidenceKind,
          VerificationEvidenceKind.simulator,
        );
        expect(
          runtime.verificationRecords.single.outcomeKind,
          TransportOutcomeKind.refreshCompleted,
        );
      } finally {
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.runAsync(() async {
          host.dispose();
          intake.dispose();
          ble.dispose();
          await driver.dispose();
        });
      }
    },
  );

  testWidgets(
    'OD-151 Web platform card honestly blocks sends until OD-45 Web Bluetooth lands',
    (tester) async {
      final (:driver, :ble, :intake, :host) = (await tester.runAsync(() async {
        final drv = _WireProtocolBleDriver();
        final b = BleBridgeController(
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
          driver: drv,
          registryStore: SessionOnlyDeviceStore(),
          simulated: true,
        );
        final i = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        final h = StudioPlaylistHost(
          platformConfig: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.web,
          ),
          ble: b,
          intake: i,
          useInMemoryStoresOverride: true,
        );
        return (driver: drv, ble: b, intake: i, host: h);
      }))!;

      try {
        const webTagKey = 'AA:BB:CC:15:10:03';
        final pngBytes = (await tester.runAsync(
          () => _encodeTestPng(24, 16, seed: 9),
        ))!;

        final runtime = host.ensureRuntime();
        runtime.scheduler.registerTargetProfile(
          const TargetDisplayProfile(
            targetId: webTagKey,
            width: 24,
            height: 16,
            colorSchemeWire: 0,
          ),
        );
        runtime.scheduler.assetStore.retainBytes(
          assetId: 'web-art',
          bytes: pngBytes,
          playlistId: 'studio-default',
        );
        runtime.updatePlaylist(
          runtime.scheduler.playlistOf('studio-default')!.copyWith(
            assetIds: const ['web-art'],
            targetIds: const [webTagKey],
          ),
        );

        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: PlaylistScheduleScreen(
                runtime: runtime,
                playlistId: 'studio-default',
              ),
            ),
          ),
        );
        expect(find.text('Platform: Web'), findsOneWidget);
        expect(
          find.byKey(const Key('transport-unsupported-webBluetooth')),
          findsOneWidget,
        );
        expect(
          find.byKey(const Key('transport-unsupported-threadTcp')),
          findsOneWidget,
        );

        await tester.runAsync(
          () => runtime.sendNow('studio-default', assetId: 'web-art'),
        );
        await tester.pumpAndSettle();

        expect(driver.writeCount, 0);
        expect(
          runtime.verificationRecords.single.platform,
          StudioRuntimePlatform.web,
        );
        expect(
          runtime.verificationRecords.single.transportKind,
          PlaylistTransportKind.webBluetooth,
        );
        expect(
          runtime.verificationRecords.single.outcomeKind,
          TransportOutcomeKind.failed,
        );
        expect(runtime.verificationRecords.single.detail, contains('OD-45'));
      } finally {
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.runAsync(() async {
          host.dispose();
          intake.dispose();
          ble.dispose();
          await driver.dispose();
        });
      }
    },
  );
}
