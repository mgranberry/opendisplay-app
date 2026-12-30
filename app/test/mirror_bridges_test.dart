// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:io';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/android/notification_mirror_bridge.dart';
import 'package:opendisplay_studio/src/android/widget_mirror_bridge.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;

import 'support/rust_mirror_store_test_helper.dart';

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
  NotificationAssets? nextAssets;
  bool openedSettings = false;
  Completer<bool>? accessGate;
  Completer<List<CapturedNotification>>? fetchGate;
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
  Future<List<CapturedNotification>> getCapturedNotifications() async {
    if (fetchGate != null) {
      return fetchGate!.future;
    }
    return List.of(items);
  }

  @override
  Future<NotificationAssets?> getNotificationAssets(String key) async =>
      nextAssets;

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
  PlatformException? nextListError;
  PlatformException? nextBindError;
  PlatformException? nextSnapshotError;
  Completer<List<BoundAndroidWidget>>? refreshGate;
  int nextId = 10;
  String? lastBoundProvider;

  @override
  Future<List<InstalledWidgetProvider>> listInstalledWidgets() async {
    if (nextListError != null) {
      throw nextListError!;
    }
    return List.of(installed);
  }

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
    double scaleFactor = 1.0,
    double targetDensity = 0.0,
    String themeMode = 'light',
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

Future<Uint8List> _makeSolidPng(int width, int height, Color color) async {
  final rec = ui.PictureRecorder();
  final canvas = Canvas(
    rec,
    Rect.fromLTWH(0, 0, width.toDouble(), height.toDouble()),
  );
  canvas.drawRect(
    Rect.fromLTWH(0, 0, width.toDouble(), height.toDouble()),
    Paint()..color = color,
  );
  final pic = rec.endRecording();
  final img = await pic.toImage(width, height);
  try {
    final data = await img.toByteData(format: ui.ImageByteFormat.png);
    return data!.buffer.asUint8List();
  } finally {
    img.dispose();
    pic.dispose();
  }
}

void main() {
  setUpAll(ensureTestRustLib);
  TestWidgetsFlutterBinding.ensureInitialized();

  test('Privacy filters never expose medical/financial titles without verified sender', () {
    const dexcom = CapturedNotification(
      key: 'dex1',
      packageName: 'com.dexcom.g7',
      appLabel: 'Dexcom G7',
      title: '142 mg/dL ↗',
      text: 'Rising steadily',
      subText: '',
      postTimeMs: 1000,
      hasRemoteView: true,
    );

    final full = dexcom.applyPrivacy(MirrorPrivacyFilter.full);
    expect(full.headline, '142 mg/dL ↗');
    expect(full.body, 'Rising steadily');
    expect(full.allowVisualAssets, isTrue);

    final sender = dexcom.applyPrivacy(MirrorPrivacyFilter.sender);
    expect(sender.headline, 'Dexcom G7');
    expect(sender.headline, isNot(contains('142')));
    expect(sender.body, 'Alert received');
    expect(sender.allowVisualAssets, isFalse);

    final icon = dexcom.applyPrivacy(MirrorPrivacyFilter.icon);
    expect(icon.headline, 'Dexcom G7');
    expect(icon.headline, isNot(contains('142')));
    expect(icon.body, 'Notification received');
    expect(icon.allowVisualAssets, isFalse);

    // Banking alert without structured sender must not leak amount.
    const bank = CapturedNotification(
      key: 'bank1',
      packageName: 'com.example.bank',
      appLabel: 'Bank',
      title: r'Debit $420.00 at Acme',
      text: 'Card ending 1234',
      subText: '',
      postTimeMs: 1500,
    );
    expect(bank.applyPrivacy(MirrorPrivacyFilter.sender).headline, 'Bank');
    expect(
      bank.applyPrivacy(MirrorPrivacyFilter.sender).headline,
      isNot(contains('420')),
    );

    // Verified structured sender IS shown in sender mode, but hides title/text/visuals.
    const msg = CapturedNotification(
      key: 'msg1',
      packageName: 'com.example.chat',
      appLabel: 'Messages',
      sender: 'Alice',
      title: 'Secret subject',
      text: 'Secret body',
      subText: '',
      postTimeMs: 2000,
      hasPicture: true,
    );
    final msgSender = msg.applyPrivacy(MirrorPrivacyFilter.sender);
    expect(msgSender.headline, 'Alice');
    expect(msgSender.body, 'Message content hidden');
    expect(msgSender.allowVisualAssets, isFalse);

    final sparse = CapturedNotification.fromMap(const {});
    expect(sparse.appLabel, 'App');
    expect(sparse.sender, isNull);
    expect(sparse.applyPrivacy(MirrorPrivacyFilter.full).headline, 'App');
  });

  test(
    'renderNotificationCardPng embeds Dexcom remoteViewPng only in full mode',
    () async {
      const dexcom = CapturedNotification(
        key: 'dex-rv',
        packageName: 'com.dexcom.g7',
        appLabel: 'Dexcom G7',
        title: '--- mg/dL',
        text: 'Signal Loss / Out of Range',
        subText: '',
        postTimeMs: 2000,
        hasRemoteView: true,
      );
      final redCard = await _makeSolidPng(200, 120, const Color(0xFFC43D33));
      final assets = NotificationAssets(remoteViewPng: redCard);

      final fullPng = await renderNotificationCardPng(
        dexcom,
        width: 200,
        height: 150,
        privacyFilter: MirrorPrivacyFilter.full,
        assets: assets,
      );
      final hiddenPng = await renderNotificationCardPng(
        dexcom,
        width: 200,
        height: 150,
        privacyFilter: MirrorPrivacyFilter.sender,
        assets: assets,
      );

      expect(fullPng.sublist(0, 4), [0x89, 0x50, 0x4E, 0x47]);
      expect(hiddenPng.sublist(0, 4), [0x89, 0x50, 0x4E, 0x47]);
      // Full mode draws the red RemoteView image; sender mode suppresses visuals completely.
      expect(fullPng, isNot(equals(hiddenPng)));
    },
  );

  test('NotificationMirrorController drops stale refresh after clear and guards dispose', () async {
    final driver = _FakeNotificationDriver(enabled: true);
    final ctrl = NotificationMirrorController(driver: driver);
    await ctrl.initialize();

    // Start a slow refresh, then call clear() before it returns.
    driver.fetchGate = Completer<List<CapturedNotification>>();
    final refreshFuture = ctrl.refresh();
    await Future<void>.delayed(Duration.zero);
    await ctrl.clear();
    driver.fetchGate!.complete(const [
      CapturedNotification(
        key: 'stale',
        packageName: 'com.example.old',
        appLabel: 'Old',
        title: 'Stale',
        text: 'Should not reappear',
        subText: '',
        postTimeMs: 1,
      ),
    ]);
    await refreshFuture;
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

  test(
    'WidgetMirrorController surfaces PlatformException and guards dispose',
    () async {
      final driver = _FakeWidgetDriver()
        ..nextSnapshot = Uint8List.fromList([0x89, 0x50, 0x4E, 0x47]);
      final ctrl = WidgetMirrorController(driver: driver);

      driver.nextListError = PlatformException(
        code: 'list_failed',
        message: 'Catalog unavailable',
      );
      expect(await ctrl.listInstalledWidgets(), isEmpty);
      expect(ctrl.lastError, 'Catalog unavailable');
      driver.nextListError = null;

      await ctrl.refresh();
      expect(ctrl.boundWidgets, isEmpty);

      driver.nextBindError = PlatformException(
        code: 'configure_failed',
        message: 'Configuration activity failed',
      );
      expect(await ctrl.pickAndBindWidget(provider: 'a/b'), isNull);
      expect(ctrl.lastError, 'Configuration activity failed');

      driver.nextBindError = null;
      final added = await ctrl.pickAndBindWidget(provider: 'a/b');
      expect(added, isNotNull);
      expect(ctrl.lastError, isNull);
      expect(ctrl.boundWidgets.length, 1);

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

      driver.refreshGate = Completer<List<BoundAndroidWidget>>();
      final refreshFuture = ctrl.refresh();
      ctrl.dispose();
      driver.refreshGate!.complete(const []);
      await refreshFuture;
    },
  );

  test(
    'ImageIntakeController.loadInMemoryImage sets inlineBytes and isOk',
    () async {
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
    },
  );

  testWidgets(
    'Draft preview stays isolated from Studio and clears on privacy change',
    (tester) async {
      final intake = ImageIntakeController(driver: _FakeIntakeDriver());
      final notifDriver = _FakeNotificationDriver(
        enabled: true,
        initial: const [
          CapturedNotification(
            key: 'dex-1',
            packageName: 'com.dexcom.g7',
            appLabel: 'Dexcom G7',
            title: '142 mg/dL ↗',
            text: 'Rising steadily',
            subText: '',
            postTimeMs: 5000,
          ),
        ],
      );
      final mockStore = StudioMockStore();

      await tester.pumpWidget(
        OpenDisplayStudioApp(
          bridge: _OfflineStudioBridge(),
          intakeController: intake,
          mockStore: mockStore,
          autoDiscoverOnBoot: false,
          notificationMirrorDriver: notifDriver,
          widgetMirrorDriver: _FakeWidgetDriver(),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('Automate').first);
      await tester.pumpAndSettle();

      // Preview notification -> inline preview appears, Studio intake stays untouched.
      await tester.ensureVisible(find.text('Send to Tag').first);
      await tester.pumpAndSettle();
      await tester.runAsync(() async {
        await tester.tap(find.text('Send to Tag').first);
        await Future<void>.delayed(const Duration(milliseconds: 50));
      });
      await tester.pumpAndSettle();
      await tester.drag(find.byType(ListView).first, const Offset(0, 900));
      await tester.pumpAndSettle();
      await tester.ensureVisible(find.text('Open in Studio'));
      expect(find.text('Open in Studio'), findsOneWidget);
      expect(intake.selectedBytes, isNull);

      // Tightening privacy clears the draft preview immediately.
      await tester.ensureVisible(find.text('App icon only'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('App icon only'));
      await tester.pumpAndSettle();
      expect(find.text('Open in Studio'), findsNothing);
      expect(intake.selectedBytes, isNull);

      notifDriver.dispose();
      mockStore.dispose();
      intake.dispose();
    },
  );

  testWidgets('Widget search sheet has no overflow with keyboard open', (
    tester,
  ) async {
    tester.view.physicalSize = const Size(800, 360);
    tester.view.devicePixelRatio = 1.0;
    tester.view.viewInsets = const FakeViewPadding(bottom: 240);
    addTearDown(() {
      tester.view.resetPhysicalSize();
      tester.view.resetDevicePixelRatio();
      tester.view.resetViewInsets();
    });

    final widgetDriver = _FakeWidgetDriver()
      ..installed.addAll(const [
        InstalledWidgetProvider(
          provider: 'com.example.weather/.ClockWidget',
          packageName: 'com.example.weather',
          label: 'Weather Clock',
          minWidth: 250,
          minHeight: 110,
        ),
        InstalledWidgetProvider(
          provider: 'com.example.cal/.AgendaWidget',
          packageName: 'com.example.cal',
          label: 'Calendar Agenda',
          minWidth: 250,
          minHeight: 110,
        ),
      ]);

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: Builder(
            builder: (context) => Center(
              child: ElevatedButton(
                onPressed: () {
                  showModalBottomSheet<String?>(
                    context: context,
                    isScrollControlled: true,
                    builder: (ctx) {
                      var query = '';
                      return StatefulBuilder(
                        builder: (ctx, setSheetState) {
                          final filtered = widgetDriver.installed
                              .where(
                                (p) => p.label.toLowerCase().contains(
                                  query.toLowerCase(),
                                ),
                              )
                              .toList();
                          final maxHeight =
                              (MediaQuery.sizeOf(ctx).height -
                                      MediaQuery.viewInsetsOf(ctx).bottom -
                                      16)
                                  .clamp(120.0, 460.0);
                          return SafeArea(
                            child: Padding(
                              padding: EdgeInsets.only(
                                bottom: MediaQuery.viewInsetsOf(ctx).bottom,
                              ),
                              child: ConstrainedBox(
                                constraints: BoxConstraints(
                                  maxHeight: maxHeight,
                                ),
                                child: SingleChildScrollView(
                                  child: Column(
                                    mainAxisSize: MainAxisSize.min,
                                    children: [
                                      TextField(
                                        onChanged: (v) =>
                                            setSheetState(() => query = v),
                                      ),
                                      for (final p in filtered)
                                        ListTile(
                                          title: Text(p.label),
                                          onTap: () =>
                                              Navigator.of(ctx).pop(p.provider),
                                        ),
                                    ],
                                  ),
                                ),
                              ),
                            ),
                          );
                        },
                      );
                    },
                  );
                },
                child: const Text('Open'),
              ),
            ),
          ),
        ),
      ),
    );

    await tester.tap(find.text('Open'));
    await tester.pumpAndSettle();
    await tester.enterText(find.byType(TextField), 'Weather');
    await tester.pumpAndSettle();
    expect(find.text('Weather Clock'), findsOneWidget);
    expect(find.text('Calendar Agenda'), findsNothing);
    expect(tester.takeException(), isNull);
  });

  test('OD-131/132 concurrent recordSent preserves both targets and racing disable is not overwritten', () async {
    final persistence = _AsyncMemoryRulePersistence();
    var nowMs = 100;
    final store1 = MirrorRuleStore(
      persistence: persistence,
      clockMs: () => nowMs,
    );
    final store2 = MirrorRuleStore(
      persistence: persistence,
      clockMs: () => nowMs,
    );
    await store1.load();
    await store2.load();

    final rule = MirrorRule(
      id: MirrorRule.notificationId('com.dexcom.g7'),
      kind: MirrorRuleKind.notification,
      sourceId: 'com.dexcom.g7',
      label: 'Dexcom G7',
      targetDeviceKeys: const ['tag-A', 'tag-B'],
      refreshMode: 'fast',
      fullRefreshEvery: 5,
    );
    // Fresh fast rule must promote first send to 'full' to establish baseline.
    expect(rule.effectiveRefreshModeFor('tag-A'), 'full');

    await store1.upsert(rule);
    await store2.load();

    // Parallel recordSent on one store must keep both target checkpoints.
    await Future.wait([
      store1.recordSent(rule.id, 'tag-A', 100, contentKey: 'sigA'),
      store1.recordSent(rule.id, 'tag-B', 100, contentKey: 'sigB'),
    ]);
    await store2.load();
    final afterBoth = store2.ruleForId(rule.id)!;
    expect(afterBoth.lastSentByTargetMs['tag-A'], 100);
    expect(afterBoth.lastSentByTargetMs['tag-B'], 100);
    // Subsequent send after baseline exists may use fast refresh.
    expect(afterBoth.effectiveRefreshModeFor('tag-A'), 'fast');

    // Racing disable on store1 against recordSent on store2 must leave rule disabled.
    final revBeforeDisable = afterBoth.revision;
    await Future.wait([
      store1.setEnabled(rule.id, false),
      store2.recordSent(
        rule.id,
        'tag-A',
        200,
        contentKey: 'sigA2',
        expectedRevision: revBeforeDisable,
      ),
    ]);
    await store1.load();
    expect(store1.ruleForId(rule.id)!.enabled, isFalse);

    // Stale edit from an older copy (revision 0) is rejected by Rust OCC,
    // preserving live checkpoints and disabled state.
    final staleCopy = rule.copyWith(
      minIntervalSeconds: 900,
      maxIntervalSeconds: 300,
    );
    await expectLater(store1.upsert(staleCopy), throwsA(isA<Object>()));
    await store1.load();
    final afterEdit = store1.ruleForId(rule.id)!;
    expect(afterEdit.enabled, isFalse);
    expect(afterEdit.lastSentByTargetMs, {'tag-A': 100, 'tag-B': 100});
    expect(afterEdit.isHeartbeatDue('tag-A', 301000), isFalse);

    // MirrorPolicy persistence round-trip + fail-closed on corrupt JSON.
    const policy = MirrorPolicy(
      notificationsEnabled: false,
      widgetsEnabled: false,
      privacyFilter: MirrorPrivacyFilter.icon,
    );
    await store1.savePolicy(policy);
    expect(await store2.loadPolicy(), policy);

    File(persistence.storePath).writeAsStringSync('{corrupt');
    final failClosed = await store2.loadPolicy();
    expect(failClosed.notificationsEnabled, isFalse);
    expect(failClosed.widgetsEnabled, isFalse);
    expect(failClosed.privacyFilter, MirrorPrivacyFilter.icon);

    store1.dispose();
    store2.dispose();
  });

  test('OD-131 inspectRenderedMirrorFrame rejects all-transparent blank frame (91cd05a5 incident)', () async {
    final recorder = ui.PictureRecorder();
    final canvas = Canvas(recorder);
    // Draw nothing -> 16x16 all-zero transparent RGBA pixels.
    canvas.drawRect(
      const Rect.fromLTWH(0, 0, 16, 16),
      Paint()..color = const Color(0x00000000),
    );
    final pic = recorder.endRecording();
    final img = await pic.toImage(16, 16);
    final png = (await img.toByteData(format: ui.ImageByteFormat.png))!.buffer
        .asUint8List();
    img.dispose();
    pic.dispose();

    final bad = await inspectRenderedMirrorFrame(
      png,
      expectedWidth: 16,
      expectedHeight: 16,
      requireOpaqueBackground: true,
    );
    expect(bad.isValid, isFalse);
    expect(bad.alphaZeroCount, 16 * 16);

    // Opaque white frame passes inspection.
    final rec2 = ui.PictureRecorder();
    final c2 = Canvas(rec2);
    c2.drawRect(
      const Rect.fromLTWH(0, 0, 16, 16),
      Paint()..color = const Color(0xFFFFFFFF),
    );
    final pic2 = rec2.endRecording();
    final img2 = await pic2.toImage(16, 16);
    final png2 = (await img2.toByteData(format: ui.ImageByteFormat.png))!.buffer
        .asUint8List();
    img2.dispose();
    pic2.dispose();

    final good = await inspectRenderedMirrorFrame(
      png2,
      expectedWidth: 16,
      expectedHeight: 16,
      requireOpaqueBackground: true,
    );
    expect(good.isValid, isTrue);
    expect(good.alphaZeroCount, 0);
  });
}

class _AsyncMemoryRulePersistence extends RustTestMirrorRulePersistence {
  @override
  Future<String?> loadJson() async {
    await Future<void>.delayed(const Duration(milliseconds: 5));
    return legacyRulesJson;
  }

  @override
  Future<void> saveJson(String json) async {
    await Future<void>.delayed(const Duration(milliseconds: 5));
    legacyRulesJson = json;
  }
}
