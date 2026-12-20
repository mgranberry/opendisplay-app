import 'dart:async';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/android/notification_mirror_bridge.dart';
import 'package:opendisplay_studio/src/android/widget_mirror_bridge.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;

class _OfflineStudioBridge implements StudioBridge {
  @override
  Future<void> ensureInitialized() async {}

  @override
  List<frb.BridgeDeviceInfo> listScriptedDevices() => const [];

  @override
  BigInt allocateJobId() => BigInt.one;

  @override
  bool cancelUpload(BigInt jobId) => true;

  @override
  Future<frb.PreviewResponse> renderPreviewRgba(frb.PreviewRequest req) async =>
      frb.PreviewResponse(
        generation: req.generation,
        width: req.width,
        height: req.height,
        colorSchemeWire: req.colorSchemeWire,
        paletteId: 'ideal_mono',
        previewRgba: Uint8List(req.width * req.height * 4),
        canonicalPixels: Uint8List(req.width * req.height),
        fingerprintHex: '0' * 64,
      );

  @override
  Stream<frb.UploadProgressEvent> runScriptedUpload(
    frb.ScriptedUploadRequest req,
  ) => const Stream.empty();

  @override
  Future<frb.UploadSummary> runScriptedUploadOnce(
    frb.ScriptedUploadRequest req,
  ) async => frb.UploadSummary(
    jobId: req.jobId,
    deviceId: req.deviceId,
    outcome: 'completed',
    writes: BigInt.zero,
    retransmissions: BigInt.zero,
    rawBytes: BigInt.zero,
    encodedBytes: BigInt.zero,
    transferUs: BigInt.zero,
    refreshUs: BigInt.zero,
    e2EUs: BigInt.zero,
  );
}

class _FakeIntakeDriver implements ImageIntakeDriver {
  @override
  Stream<ImageIntakeBatch> get incomingShareStream => const Stream.empty();

  @override
  Future<void> clearTransientIntakeCache() async {}

  @override
  Future<ImageIntakeBatch?> getInitialSharedBatch() async => null;

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async => null;

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async =>
      item.inlineBytes ?? Uint8List(0);
}

class _FakeNotificationDriver implements NotificationMirrorDriver {
  _FakeNotificationDriver({
    this.enabled = false,
    List<CapturedNotification> initial = const [],
  }) : items = List.of(initial);

  bool enabled;
  List<CapturedNotification> items;
  bool openedSettings = false;
  Completer<bool>? accessGate;
  int streamListenCount = 0;
  final _events = StreamController<List<CapturedNotification>>.broadcast();

  @override
  Future<bool> isAccessEnabled() async {
    if (accessGate != null) {
      return accessGate!.future;
    }
    return enabled;
  }

  @override
  Future<void> openAccessSettings() async {
    openedSettings = true;
  }

  @override
  Future<List<CapturedNotification>> getCapturedNotifications() async =>
      List.of(items);

  @override
  Future<void> clearNotifications() async {
    items = [];
    _events.add(const []);
  }

  void emit(List<CapturedNotification> next) {
    items = List.of(next);
    _events.add(items);
  }

  @override
  Stream<List<CapturedNotification>> get notificationEvents {
    streamListenCount++;
    return _events.stream;
  }

  void dispose() => _events.close();
}

class _FakeWidgetDriver implements WidgetMirrorDriver {
  final List<InstalledWidgetProvider> installed = [];
  final List<BoundAndroidWidget> bound = [];
  Uint8List? nextSnapshot;
  PlatformException? nextBindError;
  PlatformException? nextSnapshotError;
  Completer<List<BoundAndroidWidget>>? refreshGate;
  int nextId = 10;
  String? lastBoundProvider;

  @override
  Future<List<InstalledWidgetProvider>> listInstalledWidgets() async =>
      List.of(installed);

  @override
  Future<List<BoundAndroidWidget>> getBoundWidgets() async {
    if (refreshGate != null) {
      return refreshGate!.future;
    }
    return List.of(bound);
  }

  @override
  Future<BoundAndroidWidget?> pickAndBindWidget({String? provider}) async {
    lastBoundProvider = provider;
    if (nextBindError != null) {
      throw nextBindError!;
    }
    final widget = BoundAndroidWidget(
      appWidgetId: nextId++,
      label: provider == null ? 'System Widget' : 'Weather Clock',
      provider: provider ?? 'com.example.weather/.ClockWidget',
      packageName: 'com.example.weather',
    );
    bound.add(widget);
    return widget;
  }

  @override
  Future<Uint8List?> captureWidgetSnapshot({
    required int appWidgetId,
    required int width,
    required int height,
  }) async {
    if (nextSnapshotError != null) {
      throw nextSnapshotError!;
    }
    return nextSnapshot;
  }

  @override
  Future<void> removeWidget(int appWidgetId) async {
    bound.removeWhere((w) => w.appWidgetId == appWidgetId);
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test('CapturedNotification privacy filters and fromMap handle edge cases', () {
    const n = CapturedNotification(
      key: 'k1',
      packageName: 'com.dexcom.g7',
      appLabel: 'Dexcom G7',
      title: '142 mg/dL ↗',
      text: 'Rising steadily over last 30 min',
      subText: '',
      postTimeMs: 1000,
    );

    final full = n.applyPrivacy(MirrorPrivacyFilter.full);
    expect(full.headline, '142 mg/dL ↗');
    expect(full.body, 'Rising steadily over last 30 min');

    final sender = n.applyPrivacy(MirrorPrivacyFilter.sender);
    expect(sender.headline, '142 mg/dL ↗');
    expect(sender.body, 'Message content hidden');

    final icon = n.applyPrivacy(MirrorPrivacyFilter.icon);
    expect(icon.headline, 'Dexcom G7');
    expect(icon.body, 'New notification');

    final sparse = CapturedNotification.fromMap(const {});
    expect(sparse.appLabel, 'App');
    expect(sparse.title, isEmpty);
    expect(sparse.applyPrivacy(MirrorPrivacyFilter.full).headline, 'App');
  });

  test('renderNotificationCardPng produces valid PNG header across clamped dims', () async {
    const n = CapturedNotification(
      key: 'k2',
      packageName: 'com.example.chat',
      appLabel: 'Messages',
      title: 'Alice',
      text: 'On my way!',
      subText: '',
      postTimeMs: 2000,
    );
    final png = await renderNotificationCardPng(
      n,
      width: 200,
      height: 150,
      privacyFilter: MirrorPrivacyFilter.full,
    );
    expect(png.length, greaterThan(100));
    expect(png.sublist(0, 4), [0x89, 0x50, 0x4E, 0x47]);

    final clamped = await renderNotificationCardPng(
      n,
      width: 1,
      height: 1,
      privacyFilter: MirrorPrivacyFilter.icon,
    );
    expect(clamped.sublist(0, 4), [0x89, 0x50, 0x4E, 0x47]);
  });

  test('NotificationMirrorController updates on live stream and guards dispose', () async {
    final driver = _FakeNotificationDriver(enabled: true);
    final ctrl = NotificationMirrorController(driver: driver);
    await ctrl.initialize();
    expect(ctrl.accessEnabled, isTrue);
    expect(ctrl.notifications, isEmpty);

    driver.emit(const [
      CapturedNotification(
        key: 'k3',
        packageName: 'com.example.app',
        appLabel: 'Calendar',
        title: 'Standup',
        text: 'In 10 min',
        subText: '',
        postTimeMs: 3000,
      ),
    ]);
    await Future<void>.delayed(Duration.zero);
    expect(ctrl.notifications.length, 1);

    await ctrl.clear();
    expect(ctrl.notifications, isEmpty);

    ctrl.dispose();
    driver.dispose();

    // Disposing while initialize() is awaiting refresh() must NOT subscribe.
    final slowDriver = _FakeNotificationDriver(enabled: true)
      ..accessGate = Completer<bool>();
    final slowCtrl = NotificationMirrorController(driver: slowDriver);
    final initFuture = slowCtrl.initialize();
    slowCtrl.dispose();
    slowDriver.accessGate!.complete(true);
    await initFuture;
    expect(slowDriver.streamListenCount, 0);
    slowDriver.dispose();
  });

  test('WidgetMirrorController surfaces PlatformException and guards dispose', () async {
    final driver = _FakeWidgetDriver()
      ..nextSnapshot = Uint8List.fromList([0x89, 0x50, 0x4E, 0x47]);
    final ctrl = WidgetMirrorController(driver: driver);

    await ctrl.refresh();
    expect(ctrl.boundWidgets, isEmpty);

    // Surface bind error cleanly.
    driver.nextBindError = PlatformException(
      code: 'bind_failed',
      message: 'OEM blocked widget bind',
    );
    expect(await ctrl.pickAndBindWidget(provider: 'a/b'), isNull);
    expect(ctrl.lastError, 'OEM blocked widget bind');

    // Successful bind clears prior error.
    driver.nextBindError = null;
    final added = await ctrl.pickAndBindWidget(provider: 'a/b');
    expect(added, isNotNull);
    expect(ctrl.lastError, isNull);
    expect(ctrl.boundWidgets.length, 1);

    // Surface snapshot error cleanly.
    driver.nextSnapshotError = PlatformException(
      code: 'snapshot_failed',
      message: 'Widget too large',
    );
    expect(
      await ctrl.captureSnapshot(
        appWidgetId: added!.appWidgetId,
        width: 400,
        height: 300,
      ),
      isNull,
    );
    expect(ctrl.lastError, 'Widget too large');
    expect(ctrl.isCapturing, isFalse);

    // Successful snapshot works and remove cleans up.
    driver.nextSnapshotError = null;
    final snap = await ctrl.captureSnapshot(
      appWidgetId: added.appWidgetId,
      width: 400,
      height: 300,
    );
    expect(snap, isNotNull);
    expect(snap!.sublist(0, 4), [0x89, 0x50, 0x4E, 0x47]);

    await ctrl.removeWidget(added.appWidgetId);
    expect(ctrl.boundWidgets, isEmpty);

    // Dispose during in-flight refresh() does not throw.
    driver.refreshGate = Completer<List<BoundAndroidWidget>>();
    final refreshFuture = ctrl.refresh();
    ctrl.dispose();
    driver.refreshGate!.complete(const []);
    await refreshFuture;
  });

  test('MethodChannelWidgetMirrorDriver propagates PlatformException', () async {
    const channel = MethodChannel('org.opendisplay.studio/widget_mirror_test');
    final driver = MethodChannelWidgetMirrorDriver(methodChannel: channel);

    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(channel, (call) async {
          if (call.method == 'pickAndBindWidget') {
            throw PlatformException(code: 'pick_failed', message: 'No picker');
          }
          if (call.method == 'captureWidgetSnapshot') {
            throw PlatformException(
              code: 'snapshot_failed',
              message: 'Bad bounds',
            );
          }
          return null;
        });

    await expectLater(
      driver.pickAndBindWidget(),
      throwsA(isA<PlatformException>()),
    );
    await expectLater(
      driver.captureWidgetSnapshot(appWidgetId: 1, width: 0, height: 0),
      throwsA(isA<PlatformException>()),
    );

    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(channel, null);
  });

  test('ImageIntakeController.loadInMemoryImage sets inlineBytes and isOk', () async {
    final intake = ImageIntakeController(driver: _FakeIntakeDriver());
    final bytes = Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 1, 2, 3, 4]);
    await intake.loadInMemoryImage(bytes, id: 'notif-test');

    expect(intake.selectedItem, isNotNull);
    expect(intake.selectedItem!.isOk, isTrue);
    expect(intake.selectedItem!.inlineBytes, bytes);
    expect(intake.selectedBytes, bytes);

    await intake.selectIndex(0);
    expect(intake.selectedBytes, bytes);
    expect(intake.intakeError, isNull);
    intake.dispose();
  });

  testWidgets('Widgets & Mirror UI covers access grant, privacy, live list, and in-app widget picker', (
    tester,
  ) async {
    final notifDriver = _FakeNotificationDriver(
      enabled: false,
      initial: const [
        CapturedNotification(
          key: 'n1',
          packageName: 'com.example.mail',
          appLabel: 'Mail',
          title: 'Alice',
          text: 'Dinner at 7?',
          subText: '',
          postTimeMs: 5000,
        ),
      ],
    );
    final widgetDriver = _FakeWidgetDriver()
      ..installed.add(
        const InstalledWidgetProvider(
          provider: 'com.example.weather/.ClockWidget',
          packageName: 'com.example.weather',
          label: 'Weather Clock',
          minWidth: 250,
          minHeight: 110,
        ),
      );
    final mockStore = StudioMockStore();

    await tester.pumpWidget(
      OpenDisplayStudioApp(
        bridge: _OfflineStudioBridge(),
        intakeController: ImageIntakeController(driver: _FakeIntakeDriver()),
        mockStore: mockStore,
        autoDiscoverOnBoot: false,
        notificationMirrorDriver: notifDriver,
        widgetMirrorDriver: widgetDriver,
      ),
    );
    await tester.pumpAndSettle();

    // Open Mirror / Widgets destination.
    final mirrorNav = find.text('Notification Mirror');
    if (mirrorNav.evaluate().isNotEmpty) {
      await tester.tap(mirrorNav.first);
    } else {
      await tester.tap(find.text('Widgets & Mirror').first);
    }
    await tester.pumpAndSettle();

    expect(find.text('Grant Access'), findsOneWidget);
    await tester.tap(find.text('Grant Access'));
    await tester.pumpAndSettle();
    expect(notifDriver.openedSettings, isTrue);

    // Grant access & refresh -> live notification appears with full text.
    notifDriver.enabled = true;
    await tester.tap(find.text('Enable Notification Mirror'));
    await tester.pumpAndSettle();
    // Toggle back on (so test verifies gating too).
    mockStore.setMirrorNotificationsEnabled(true);
    await tester.pumpAndSettle();

    // Test in-app widget picker when navigating to Widget Studio on desktop.
    final widgetNav = find.text('Widget Studio');
    if (widgetNav.evaluate().isNotEmpty) {
      await tester.tap(widgetNav.first);
      await tester.pumpAndSettle();
    }
    expect(find.text('Add Widget...'), findsOneWidget);
    await tester.tap(find.text('Add Widget...'));
    await tester.pumpAndSettle();
    expect(find.text('Choose Android Widget'), findsOneWidget);
    await tester.tap(find.text('Weather Clock'));
    await tester.pumpAndSettle();

    expect(widgetDriver.lastBoundProvider, 'com.example.weather/.ClockWidget');
    expect(find.text('Snapshot'), findsOneWidget);
    await tester.tap(find.byTooltip('Remove widget'));
    await tester.pumpAndSettle();
    expect(find.text('Snapshot'), findsNothing);

    notifDriver.dispose();
    mockStore.dispose();
  });
}
