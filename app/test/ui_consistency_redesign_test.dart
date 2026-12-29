// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/android/widget_layout_composer.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_controller.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/screens/display_screen_widgets.dart';
import 'package:opendisplay_studio/src/theme/studio_theme.dart';
import 'package:opendisplay_studio/src/widgets/mirror_rule_sheet.dart';
import 'package:opendisplay_studio/src/widgets/transfer_status_panel.dart';
import 'package:opendisplay_studio/src/widgets/transfer_status_view.dart';
import 'package:opendisplay_studio/src/widgets/widget_layout_editor.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;

void main() {
  testWidgets(
    'StudioSendActionStage morphs in-place between Send CTA, active progress, and report with zero duplicate spinner button',
    (tester) async {
      var sendTaps = 0;
      var cancelTaps = 0;
      var dismissTaps = 0;

      Widget buildStage(TransferStatusSnapshot snapshot) {
        return MaterialApp(
          theme: buildStudioTheme(),
          home: Scaffold(
            body: Padding(
              padding: const EdgeInsets.all(16),
              child: StudioSendActionStage(
                buttonKey: const ValueKey('test_send_btn'),
                snapshot: snapshot,
                buttonLabel: 'Send to Living Room',
                onSend: () => sendTaps++,
                onCancel: () => cancelTaps++,
                onDismiss: () => dismissTaps++,
              ),
            ),
          ),
        );
      }

      // 1. Idle -> shows ONE Send button, zero TransferStatusPanel.
      await tester.pumpWidget(buildStage(TransferStatusSnapshot.idle));
      expect(find.byKey(const ValueKey('test_send_btn')), findsOneWidget);
      expect(find.text('Send to Living Room'), findsOneWidget);
      expect(find.byType(TransferStatusPanel), findsNothing);

      await tester.tap(find.byKey(const ValueKey('test_send_btn')));
      expect(sendTaps, 1);

      // 2. Active -> button is replaced in-place by compact progress bar + Cancel.
      final active = TransferStatusSnapshot.fromBle(
        progress: frb_ble.TransferProgressEvent(
          jobId: BigInt.one,
          stage: 'uploading',
          fraction: 0.52,
          bytesSent: BigInt.from(25000),
          bytesAcked: BigInt.from(24000),
          totalBytes: BigInt.from(48000),
          writes: BigInt.from(20),
          elapsedMs: BigInt.from(500),
          panelWidth: 800,
          panelHeight: 480,
          colorSchemeWire: 4,
        ),
        isUploading: true,
        report: null,
        displayName: 'Living Room',
      );
      await tester.pumpWidget(buildStage(active));
      await tester.pumpAndSettle();

      expect(find.byKey(const ValueKey('test_send_btn')), findsNothing);
      expect(find.text('Sending…'), findsNothing);
      expect(
        find.byKey(const ValueKey('transfer_status_compact_active')),
        findsOneWidget,
      );
      expect(find.text('52%'), findsOneWidget);
      await tester.tap(find.text('Cancel'));
      expect(cancelTaps, 1);

      // 3. Completed -> calm report banner with Done action.
      final completed = TransferStatusSnapshot.fromBle(
        progress: null,
        isUploading: false,
        report: frb_ble.TransferSessionReport(
          jobId: BigInt.one,
          connectionId: BigInt.one,
          deviceKey: 'AA:BB',
          simulated: false,
          attMtu: 247,
          maxWriteValue: 244,
          maxWriteNrValue: 244,
          configReadOk: true,
          panelWidth: 800,
          panelHeight: 480,
          colorSchemeWire: 4,
          compressedUpload: true,
          outcome: 'completed',
          writes: BigInt.from(40),
          retransmissions: BigInt.zero,
          rawBytes: BigInt.from(48000),
          encodedBytes: BigInt.from(24000),
          transferUs: BigInt.from(1200000),
          refreshUs: BigInt.from(2000000),
          e2EUs: BigInt.from(3200000),
          error: null,
        ),
        displayName: 'Living Room',
      );
      await tester.pumpWidget(buildStage(completed));
      await tester.pumpAndSettle();

      expect(find.text('Sent to Living Room'), findsOneWidget);
      await tester.tap(find.text('Done'));
      expect(dismissTaps, 1);
    },
  );

  testWidgets(
    'EmptyDisplaysCard constrains width on wide desktop viewports (<= 540 px)',
    (tester) async {
      await tester.binding.setSurfaceSize(const Size(1280, 800));
      addTearDown(() => tester.binding.setSurfaceSize(null));

      await tester.pumpWidget(
        MaterialApp(
          theme: buildStudioTheme(),
          home: Scaffold(
            body: ListView(
              padding: const EdgeInsets.all(16),
              children: [
                EmptyDisplaysCard(
                  isScanning: false,
                  onScan: () {},
                ),
              ],
            ),
          ),
        ),
      );

      final cardSize = tester.getSize(find.byType(Card));
      expect(cardSize.width, lessThanOrEqualTo(StudioPageWidths.emptyState));
    },
  );

  testWidgets(
    'WidgetLayoutEditorCard offers 1-tap Left/Right board layout and >=44dp finger-friendly resize handles',
    (tester) async {
      var board = WidgetLayoutBoard(
        id: 'board-1',
        name: 'Living Room',
        items: [
          WidgetLayoutItem(
            id: 'w1',
            kind: LayoutItemKind.widget,
            sourceId: '1',
            label: 'Calendar',
            x: 0.1,
            y: 0.1,
            w: 0.4,
            h: 0.4,
          ),
          WidgetLayoutItem(
            id: 'w2',
            kind: LayoutItemKind.widget,
            sourceId: '2',
            label: 'Weather',
            x: 0.2,
            y: 0.2,
            w: 0.4,
            h: 0.4,
          ),
        ],
      );

      await tester.pumpWidget(
        MaterialApp(
          theme: buildStudioTheme(),
          home: Scaffold(
            body: SingleChildScrollView(
              child: StatefulBuilder(
                builder: (context, setState) => WidgetLayoutEditorCard(
                  board: board,
                  panelWidth: 800,
                  panelHeight: 480,
                  itemPreviews: const {},
                  onBoardChanged: (next) => setState(() => board = next),
                  onAddWidget: () {},
                  onAddNotification: () {},
                  onRefreshPreviews: () {},
                  onSendLayout: () {},
                  autoRuleEnabled: false,
                  onToggleAutoRule: (_) {},
                ),
              ),
            ),
          ),
        ),
      );

      // Corner resize handle has >= 44x44 dp touch target.
      final handleSize = tester.getSize(find.byKey(const ValueKey('resize-w1')));
      expect(handleSize.width, greaterThanOrEqualTo(44));
      expect(handleSize.height, greaterThanOrEqualTo(44));

      // 1-tap Left / Right quick layout arranges both items side-by-side cleanly.
      await tester.tap(find.text('Left / Right'));
      await tester.pumpAndSettle();
      expect(board.items[0].x, closeTo(0.0, 0.01));
      expect(board.items[0].w, closeTo(0.5, 0.01));
      expect(board.items[1].x, closeTo(0.5, 0.01));
      expect(board.items[1].w, closeTo(0.5, 0.01));
    },
  );

  testWidgets(
    'MirrorRuleConfigSheet leads with essentials and collapses Advanced options by default',
    (tester) async {
      final rule = MirrorRule(
        id: MirrorRule.notificationId('com.example.chat'),
        kind: MirrorRuleKind.notification,
        sourceId: 'com.example.chat',
        label: 'Messages',
        targetDeviceKeys: const ['TAG-A'],
        minIntervalSeconds: 60,
      );

      await tester.pumpWidget(
        MaterialApp(
          theme: buildStudioTheme(),
          home: Scaffold(
            body: MirrorRuleConfigSheet(
              rule: rule,
              targets: const [
                MirrorRuleTargetOption(
                  deviceKey: 'TAG-A',
                  friendlyName: 'Living Room',
                ),
              ],
            ),
          ),
        ),
      );

      expect(find.text('Show on Displays'), findsOneWidget);
      expect(find.text('Update Cadence'), findsOneWidget);
      expect(find.text('Advanced options'), findsOneWidget);
      // Advanced refresh style is tucked away until expanded.
      expect(find.text('E-Paper Refresh Style'), findsNothing);

      await tester.tap(find.byKey(const ValueKey('mirror_rule_advanced_options')));
      await tester.pumpAndSettle();
      expect(find.text('E-Paper Refresh Style'), findsOneWidget);
    },
  );

  test(
    'PhotoEditorController disengages autoContrast when manual tone sliders are adjusted',
    () async {
      final ble = BleBridgeController(driver: UniversalBlePlatformDriver());
      final intake = ImageIntakeController(
        driver: const NoopImageIntakeDriver(),
      );
      final controller = PhotoEditorController(
        ble: ble,
        intake: intake,
        debounce: Duration.zero,
      );
      addTearDown(() {
        controller.dispose();
        ble.dispose();
        intake.dispose();
      });

      expect(controller.autoContrast, isTrue);
      await controller.setTone(exposure: 1.25, immediate: true);
      expect(controller.autoContrast, isFalse);

      // Explicit opt-in still works when user toggles Auto Contrast back on.
      await controller.setTone(autoContrast: true, immediate: true);
      expect(controller.autoContrast, isTrue);

      await controller.setTone(contrast: 1.35, immediate: true);
      expect(controller.autoContrast, isFalse);
    },
  );

  testWidgets(
    'Empty WidgetLayoutEditorCard shows bindable Weather + Calendar starter slots',
    (tester) async {
      var addWidgetTaps = 0;
      await tester.pumpWidget(
        MaterialApp(
          theme: buildStudioTheme(),
          home: Scaffold(
            body: SingleChildScrollView(
              child: WidgetLayoutEditorCard(
                board: WidgetLayoutBoard(
                  id: 'starter-1',
                  name: 'Living Room',
                  items: const [],
                ),
                panelWidth: 800,
                panelHeight: 480,
                itemPreviews: const {},
                onBoardChanged: (_) {},
                onAddWidget: () => addWidgetTaps++,
                onRefreshPreviews: () {},
                onSendLayout: () {},
                autoRuleEnabled: false,
                onToggleAutoRule: (_) {},
              ),
            ),
          ),
        ),
      );

      expect(
        find.byKey(const ValueKey('widget_starter_dashboard_blueprint')),
        findsOneWidget,
      );
      expect(find.text('Weather'), findsOneWidget);
      expect(find.text('Calendar'), findsOneWidget);

      await tester.tap(find.byKey(const ValueKey('starter_slot_weather')));
      await tester.tap(find.byKey(const ValueKey('starter_slot_calendar')));
      expect(addWidgetTaps, 2);
    },
  );
}
