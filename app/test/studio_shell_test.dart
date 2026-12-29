// ignore_for_file: deprecated_member_use
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/widgets/studio_primitives.dart';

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

void main() {
  testWidgets(
    'Mobile (<768 px) renders 3-tab NavigationBar (Studio, Displays, Automate) + top-bar Settings gear',
    (tester) async {
      tester.view.physicalSize = const Size(390, 844);
      tester.view.devicePixelRatio = 1.0;
      addTearDown(() {
        tester.view.resetPhysicalSize();
        tester.view.resetDevicePixelRatio();
      });

      final mocks = StudioMockStore();
      await tester.pumpWidget(
        OpenDisplayStudioApp(
          bridge: _OfflineStudioBridge(),
          mockStore: mocks,
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byType(NavigationBar), findsOneWidget);
      expect(find.text('Studio'), findsOneWidget);
      expect(find.text('Displays'), findsOneWidget);
      expect(find.text('Automate'), findsOneWidget);
      expect(
        find.byKey(const ValueKey('studio_settings_gear_button')),
        findsOneWidget,
      );
      expect(find.text('Scan for Displays'), findsOneWidget);

      // Navigate to Displays (empty mobile state has 1 primary Scan CTA + Claim/LAN links).
      await tester.tap(find.text('Displays'));
      await tester.pumpAndSettle();
      expect(find.byKey(const ValueKey('add_claim_new_tag_card')), findsOneWidget);

      // Navigate to Automate -> Notifications tab exercises SegmentedButton,
      // and collapsible E-Paper Rendering Tuning reveals the 3 sliders.
      await tester.tap(find.text('Automate'));
      await tester.pumpAndSettle();
      expect(find.text('Mirror Notifications'), findsOneWidget);
      expect(find.byType(SegmentedButton<MirrorPrivacyFilter>), findsOneWidget);
      await tester.tap(find.text('Sender only'));
      await tester.pumpAndSettle();
      expect(mocks.privacyFilter, MirrorPrivacyFilter.sender);
      await tester.tap(find.byKey(const ValueKey('automate_tab_widgets')));
      await tester.pumpAndSettle();
      final widgetsScroll = find
          .descendant(
            of: find.byKey(const ValueKey('widgets_view')),
            matching: find.byType(Scrollable),
          )
          .first;
      await tester.scrollUntilVisible(
        find.byKey(const ValueKey('widget_rendering_controls_expansion')),
        200,
        scrollable: widgetsScroll,
      );
      await tester.ensureVisible(
        find.byKey(const ValueKey('widget_rendering_controls_expansion')),
      );
      await tester.pumpAndSettle();
      await tester.tap(
        find.byKey(const ValueKey('widget_rendering_controls_expansion')),
      );
      await tester.pumpAndSettle();
      await tester.scrollUntilVisible(
        find.text('Color Accent Threshold'),
        200,
        scrollable: widgetsScroll,
      );
      expect(find.byType(StudioLabeledSlider), findsNWidgets(3));

      // Tap top-bar Settings gear -> opens real Rust-backed SettingsScreen.
      await tester.tap(
        find.byKey(const ValueKey('studio_settings_gear_button')),
      );
      await tester.pumpAndSettle();
      expect(find.text('Appearance & Units'), findsOneWidget);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
    },
  );

  testWidgets(
    'Narrow mobile (360x640) renders Displays search filter and Settings without overflow',
    (tester) async {
      tester.view.physicalSize = const Size(360, 640);
      tester.view.devicePixelRatio = 1.0;
      addTearDown(() {
        tester.view.resetPhysicalSize();
        tester.view.resetDevicePixelRatio();
      });

      final mocks = StudioMockStore();
      await tester.pumpWidget(
        OpenDisplayStudioApp(
          bridge: _OfflineStudioBridge(),
          mockStore: mocks,
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('Displays'));
      await tester.pumpAndSettle();
      await tester.enterText(find.byType(TextField).first, 'Kitchen');
      await tester.pumpAndSettle();
      expect(find.text('Scan for Displays'), findsOneWidget);

      await tester.tap(
        find.byKey(const ValueKey('studio_settings_gear_button')),
      );
      await tester.pumpAndSettle();
      expect(find.text('Appearance & Units'), findsOneWidget);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
    },
  );

  testWidgets(
    'Exact desktop breakpoint (768x600) renders NavigationRail without overflow',
    (tester) async {
      tester.view.physicalSize = const Size(768, 600);
      tester.view.devicePixelRatio = 1.0;
      addTearDown(() {
        tester.view.resetPhysicalSize();
        tester.view.resetDevicePixelRatio();
      });

      final mocks = StudioMockStore();
      await tester.pumpWidget(
        OpenDisplayStudioApp(
          bridge: _OfflineStudioBridge(),
          mockStore: mocks,
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byType(NavigationRail), findsOneWidget);
      await tester.tap(find.text('Automate'));
      await tester.pumpAndSettle();
      expect(find.byKey(const ValueKey('automate_view')), findsOneWidget);

      await tester.tap(find.text('Settings'));
      await tester.pumpAndSettle();
      expect(find.text('Appearance & Units'), findsOneWidget);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
    },
  );

  testWidgets(
    'Desktop (>=768 px) renders top bar and 4-item NavigationRail',
    (tester) async {
      tester.view.physicalSize = const Size(1280, 800);
      tester.view.devicePixelRatio = 1.0;
      addTearDown(() {
        tester.view.resetPhysicalSize();
        tester.view.resetDevicePixelRatio();
      });

      final mocks = StudioMockStore();
      await tester.pumpWidget(
        OpenDisplayStudioApp(
          bridge: _OfflineStudioBridge(),
          mockStore: mocks,
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byType(NavigationRail), findsOneWidget);
      expect(find.text('OpenDisplay Studio'), findsOneWidget);
      expect(find.text('Add Display'), findsOneWidget);
      expect(find.text('Displays (0 Connected)'), findsOneWidget);

      expect(find.text('Studio'), findsOneWidget);
      expect(find.text('Displays'), findsOneWidget);
      expect(find.text('Automate'), findsOneWidget);
      expect(find.text('Settings'), findsOneWidget);

      await tester.tap(find.text('Automate'));
      await tester.pumpAndSettle();
      expect(find.text('Mirror Notifications'), findsOneWidget);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
    },
  );
}
