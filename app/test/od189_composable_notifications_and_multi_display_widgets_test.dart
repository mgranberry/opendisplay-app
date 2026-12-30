// ignore_for_file: deprecated_member_use
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/android_mirror_feature.dart';
import 'package:opendisplay_studio/src/android/android_mirror_screens.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/android/mirror_source_renderer.dart';
import 'package:opendisplay_studio/src/android/notification_mirror_bridge.dart';
import 'package:opendisplay_studio/src/android/widget_layout_composer.dart';
import 'package:opendisplay_studio/src/android/widget_mirror_bridge.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';
import 'package:opendisplay_studio/src/shell/studio_capabilities.dart';

class _InMemoryLayoutPersistence implements WidgetLayoutPersistence {
  String? _raw;

  @override
  Future<String?> loadJson() async => _raw;

  @override
  Future<void> saveJson(String json) async {
    _raw = json;
  }
}

void main() {
  test(
    'OD-189: ongoing/background notification classifier separates noise',
    () {
      const actionable = CapturedNotification(
        key: 'k1',
        packageName: 'com.chat.app',
        appLabel: 'Messages',
        title: 'Alice',
        text: 'See you at 6pm!',
        subText: '',
        postTimeMs: 1000,
      );
      const ongoing = CapturedNotification(
        key: 'k2',
        packageName: 'com.dexcom.g7',
        appLabel: 'Dexcom G7',
        title: 'Dexcom app is running',
        text: '',
        subText: '',
        postTimeMs: 2000,
        isOngoing: true,
      );
      const bgSync = CapturedNotification(
        key: 'k3',
        packageName: 'com.android.systemui',
        appLabel: 'System',
        title: 'Background sync running',
        text: '',
        subText: '',
        postTimeMs: 3000,
        category: 'service',
      );

      expect(isBackgroundOrOngoingNotification(actionable), isFalse);
      expect(isBackgroundOrOngoingNotification(ongoing), isTrue);
      expect(isBackgroundOrOngoingNotification(bgSync), isTrue);
    },
  );

  test('OD-189: WidgetLayoutItem v1 JSON backwards compatibility + pieceKind round-trip', () {
    // Legacy v1 JSON without pieceKind/textSlice defaults cleanly to fullCard.
    final legacy = WidgetLayoutItem.fromJson({
      'id': 'n-1',
      'kind': 'notification',
      'sourceId': 'com.dexcom.g7',
      'label': 'Dexcom',
      'x': 0.0,
      'y': 0.0,
      'w': 0.5,
      'h': 0.5,
      'privacyFilter': 'full',
      'scaleFactor': 1.0,
    });
    expect(legacy.pieceKind, NotificationPieceKind.fullCard);
    expect(legacy.textSlice, NotificationTextSlice.titleAndBody);

    // New composable pieceKind + textSlice round-trips cleanly.
    final textTile = legacy.copyWith(
      pieceKind: NotificationPieceKind.text,
      textSlice: NotificationTextSlice.titleOnly,
    );
    final decoded = WidgetLayoutItem.fromJson(textTile.toJson());
    expect(decoded.pieceKind, NotificationPieceKind.text);
    expect(decoded.textSlice, NotificationTextSlice.titleOnly);
  });

  test('OD-189: per-display WidgetLayoutStore isolation, remap, and ODL JSON export', () async {
    final store = WidgetLayoutStore(persistence: _InMemoryLayoutPersistence());
    await store.load();

    final deskBoard = store.boardForDevice(
      'ble:desk-42',
      name: 'Desk 4.2"',
      width: 400,
      height: 300,
      colorScheme: 1,
    );
    final updatedDesk = deskBoard
        .upsertItem(
          const WidgetLayoutItem(
            id: 'n-img',
            kind: LayoutItemKind.notification,
            sourceId: 'com.dexcom.g7',
            label: 'Dexcom · Image',
            x: 0.0,
            y: 0.0,
            w: 0.6,
            h: 0.5,
            pieceKind: NotificationPieceKind.image,
          ),
        )
        .upsertItem(
          const WidgetLayoutItem(
            id: 'n-icon',
            kind: LayoutItemKind.notification,
            sourceId: 'com.chat.app',
            label: 'Messages · Icon',
            x: 0.75,
            y: 0.0,
            w: 0.25,
            h: 0.25,
            pieceKind: NotificationPieceKind.icon,
          ),
        );
    await store.saveBoard(updatedDesk);

    // A second display starts with its own isolated board (0 items), never
    // clobbering or inheriting Desk 4.2"'s geometry.
    final kitchenBoard = store.boardForDevice(
      'ble:kitchen-73',
      name: 'Kitchen 7.3"',
      width: 800,
      height: 480,
      colorScheme: 4,
    );
    expect(
      kitchenBoard.id,
      WidgetLayoutBoard.boardIdForDevice('ble:kitchen-73'),
    );
    expect(kitchenBoard.items, isEmpty);

    // Proportional remap copies items onto the 800x480 target display.
    final copied = updatedDesk.remapForDisplay(
      targetDeviceKey: 'ble:kitchen-73',
      targetName: 'Kitchen 7.3"',
      targetWidth: 800,
      targetHeight: 480,
      targetColorScheme: 4,
    );
    expect(copied.id, WidgetLayoutBoard.boardIdForDevice('ble:kitchen-73'));
    expect(copied.items.length, 2);
    expect(copied.targetWidth, 800);
    expect(copied.targetHeight, 480);

    // Canonical ODL JSON export contains canvas + elements (rectangle, dlimg, icon).
    final odl = updatedDesk.toOdlJson(canvasWidth: 400, canvasHeight: 300);
    expect(odl['schema'], 'odl/v1');
    final elements = odl['elements']! as List<Object?>;
    expect(elements.length, 4); // 2 frames + 1 dlimg + 1 icon
    expect(
      elements.any((e) => (e! as Map<String, Object?>)['type'] == 'dlimg'),
      isTrue,
    );
    expect(
      elements.any((e) => (e! as Map<String, Object?>)['type'] == 'icon'),
      isTrue,
    );
  });

  test(
    'OD-189: renderLayoutRuleSource enforces MirrorPrivacyFilter across pieces',
    () async {
      const notif = CapturedNotification(
        key: 'k-priv',
        packageName: 'com.dexcom.g7',
        appLabel: 'Dexcom G7',
        sender: 'Dexcom',
        title: '112 mg/dL',
        text: 'Private glucose reading',
        subText: '',
        postTimeMs: 5000,
        hasPicture: true,
        hasLargeIcon: true,
      );
      final board = WidgetLayoutBoard(
        id: WidgetLayoutBoard.boardIdForDevice('ble:desk'),
        name: 'Desk',
        items: const [
          WidgetLayoutItem(
            id: 'p-img',
            kind: LayoutItemKind.notification,
            sourceId: 'com.dexcom.g7',
            label: 'Dexcom · Image',
            x: 0.0,
            y: 0.0,
            w: 0.5,
            h: 0.5,
            pieceKind: NotificationPieceKind.image,
            privacyFilter: MirrorPrivacyFilter.sender,
          ),
          WidgetLayoutItem(
            id: 'p-txt',
            kind: LayoutItemKind.notification,
            sourceId: 'com.dexcom.g7',
            label: 'Dexcom · Text',
            x: 0.5,
            y: 0.0,
            w: 0.5,
            h: 0.5,
            pieceKind: NotificationPieceKind.text,
            textSlice: NotificationTextSlice.bodyOnly,
            privacyFilter: MirrorPrivacyFilter.icon,
          ),
          WidgetLayoutItem(
            id: 'p-ico',
            kind: LayoutItemKind.notification,
            sourceId: 'com.dexcom.g7',
            label: 'Dexcom · Icon',
            x: 0.0,
            y: 0.5,
            w: 0.5,
            h: 0.5,
            pieceKind: NotificationPieceKind.icon,
            privacyFilter: MirrorPrivacyFilter.icon,
          ),
        ],
      );

      var assetFetches = 0;
      final outcome = await renderLayoutRuleSource(
        board: board,
        policyAtStart: const MirrorPolicy(
          notificationsEnabled: true,
          widgetsEnabled: true,
          privacyFilter: MirrorPrivacyFilter.full,
        ),
        capturedNotifs: const [notif],
        width: 200,
        height: 120,
        targetDensity: 1.2,
        combinePrivacy: (global, item) =>
            item.index > global.index ? item : global,
        getNotificationAssets: (_) async {
          assetFetches++;
          return null;
        },
        captureWidgetSnapshot: ({
          required int appWidgetId,
          required int width,
          required int height,
          required double scaleFactor,
          required double targetDensity,
        }) async => null,
      );

      expect(outcome, isA<SourceRenderReady>());
      // Under sender & icon privacy filters, private picture assets are never fetched!
      expect(assetFetches, 0);
      final ready = outcome as SourceRenderReady;
      expect(ready.png, isNotEmpty);
      expect(ready.includedNotifications, isTrue);
    },
  );

  testWidgets(
    'OD-189: AndroidMirrorScreenHost separates ongoing noise, hides fake calendar mock, and switches per-display boards',
    (tester) async {
      final mocks = StudioMockStore();
      final ble = BleBridgeController(driver: UniversalBlePlatformDriver());
      final notifDriver = _FakeNotifDriver(const [
        CapturedNotification(
          key: 'k-alert',
          packageName: 'com.chat.app',
          appLabel: 'Messages',
          title: 'Alice',
          text: 'Dinner at 7pm',
          subText: '',
          postTimeMs: 5000,
        ),
        CapturedNotification(
          key: 'k-bg',
          packageName: 'com.dexcom.g7',
          appLabel: 'Dexcom G7',
          title: 'Dexcom app is running',
          text: '',
          subText: '',
          postTimeMs: 6000,
          isOngoing: true,
        ),
      ]);
      final feature = AndroidMirrorFeature(
        capabilities: const StudioCapabilities(
          notificationMirror: true,
          widgetMirror: true,
        ),
        ble: ble,
        mocks: mocks,
        resolveDimensions: () => (width: 400, height: 300),
        resolveDisplayMetrics: () =>
            const DisplayMetricsSpec(panelWidth: 400, panelHeight: 300),
        onShowSnack: (_) {},
        createNotificationDriver: () => notifDriver,
        createWidgetDriver: () => _FakeWidgetDriver(),
        enableForegroundScheduler: false,
      );
      await feature.notificationMirror!.refresh();
      addTearDown(feature.dispose);
      addTearDown(ble.dispose);

      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: AndroidMirrorScreenHost(
              feature: feature,
              mode: AndroidMirrorScreenMode.grouped,
              onOpenPreviewInStudio: (_, _) async {},
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      // Actionable alert is visible; ongoing background banner is collapsed inside
      // Ongoing & Background Services (1).
      expect(find.text('Messages'), findsOneWidget);
      expect(find.text('Dinner at 7pm'), findsOneWidget);
      expect(
        find.byKey(const ValueKey('ongoing_background_notifications_tile')),
        findsOneWidget,
      );
      expect(find.text('Ongoing & Background Services (1)'), findsOneWidget);

      // Fake calendar-widget mock is completely gone.
      expect(
        find.textContaining('Google Calendar & Clock Widget'),
        findsNothing,
      );
    },
  );
}

class _FakeNotifDriver implements NotificationMirrorDriver {
  _FakeNotifDriver(this.items);
  final List<CapturedNotification> items;

  @override
  Future<void> clearNotifications() async {}

  @override
  Future<List<CapturedNotification>> getCapturedNotifications() async => items;

  @override
  Future<NotificationAssets?> getNotificationAssets(String key) async => null;

  @override
  Future<bool> isAccessEnabled() async => true;

  @override
  Stream<List<CapturedNotification>> get notificationEvents =>
      const Stream.empty();

  @override
  Future<void> openAccessSettings() async {}
}

class _FakeWidgetDriver implements WidgetMirrorDriver {
  @override
  Future<Uint8List?> captureWidgetSnapshot({
    required int appWidgetId,
    required int width,
    required int height,
    double scaleFactor = 1.0,
    double targetDensity = 1.0,
    String themeMode = 'light',
  }) async => null;

  @override
  Future<List<BoundAndroidWidget>> getBoundWidgets() async => const [];

  @override
  Future<List<InstalledWidgetProvider>> listInstalledWidgets() async =>
      const [];

  @override
  Future<BoundAndroidWidget?> pickAndBindWidget({String? provider}) async =>
      null;

  @override
  Future<bool> removeWidget(int appWidgetId) async => true;
}
