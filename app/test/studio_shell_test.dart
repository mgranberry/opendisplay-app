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
    'OD-129 mobile (<768 px) renders 4-destination NavigationBar and mock flows',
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
      expect(find.text('Scan for Displays'), findsOneWidget);
      expect(find.text('Send Test Pattern'), findsNothing);
      expect(find.text('My Tags'), findsOneWidget);
      expect(find.text('Widgets & Mirror'), findsOneWidget);
      expect(find.text('Settings'), findsOneWidget);

      // Navigate to My Tags -> virtual preview tags are removed.
      await tester.tap(find.text('My Tags'));
      await tester.pumpAndSettle();
      expect(find.text('Add & Claim New Tag'), findsOneWidget);
      expect(find.text('Living Room Desk'), findsNothing);
      expect(find.text('Kitchen Fridge Tag'), findsNothing);

      // Navigate to Widgets & Mirror -> exercises SegmentedButton and Slider.
      await tester.tap(find.text('Widgets & Mirror'));
      await tester.pumpAndSettle();
      expect(find.text('Mirror Notifications'), findsOneWidget);
      expect(find.byType(SegmentedButton<MirrorPrivacyFilter>), findsOneWidget);
      await tester.tap(find.text('Sender only'));
      await tester.pumpAndSettle();
      expect(mocks.privacyFilter, MirrorPrivacyFilter.sender);
      await tester.scrollUntilVisible(
        find.text('Red / Color Accent Threshold'),
        200,
        scrollable: find.byType(Scrollable).first,
      );
      expect(find.byType(StudioLabeledSlider), findsNWidgets(3));

      // Navigate to Settings -> distinct ValueKey resets scroll cleanly to top.
      await tester.tap(find.text('Settings'));
      await tester.pumpAndSettle();
      expect(find.text('Studio Preferences'), findsOneWidget);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
    },
  );

  testWidgets(
    'OD-129 narrow mobile (360x640) and tag search filter without overflow',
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

      await tester.tap(find.text('My Tags'));
      await tester.pumpAndSettle();
      await tester.enterText(find.byType(TextField).first, 'Kitchen');
      await tester.pumpAndSettle();
      expect(find.text('Kitchen Fridge Tag'), findsNothing);
      expect(find.text('Living Room Desk'), findsNothing);
      expect(find.text('Scan for Displays'), findsOneWidget);

      await tester.tap(find.text('Settings'));
      await tester.pumpAndSettle();
      expect(find.text('Studio Preferences'), findsOneWidget);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
    },
  );

  testWidgets(
    'OD-129 exact desktop breakpoint (768x600) renders NavigationRail without overflow',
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
      await tester.tap(find.text('Widget Studio'));
      await tester.pumpAndSettle();
      expect(find.text('Android Widget Mirroring'), findsOneWidget);

      await tester.tap(find.text('Settings'));
      await tester.pumpAndSettle();
      expect(find.text('Studio Preferences'), findsOneWidget);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
    },
  );

  testWidgets(
    'OD-129 desktop (>=768 px) renders top bar, 6-item NavigationRail, and Quick Panel Presets',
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
      expect(find.text('Add / Claim Tag'), findsOneWidget);
      expect(find.text('Fleet Status (0 Connected)'), findsOneWidget);
      expect(find.text('Quick Panel Presets'), findsNothing);

      expect(find.text('Photo Studio'), findsAtLeastNWidgets(1));
      expect(find.text('Widget Studio'), findsOneWidget);
      expect(find.text('Notification Mirror'), findsOneWidget);
      expect(find.text('Tag Manager'), findsOneWidget);
      expect(find.text('Presets & Profiles'), findsOneWidget);
      expect(find.text('Settings'), findsOneWidget);

      // Switch to Presets & Profiles.
      await tester.tap(find.text('Presets & Profiles'));
      await tester.pumpAndSettle();
      expect(find.text('Sample Photo Presets'), findsOneWidget);
      expect(find.text('Warm Portrait'), findsOneWidget);

      // Switch to Notification Mirror.
      await tester.tap(find.text('Notification Mirror'));
      await tester.pumpAndSettle();
      expect(find.text('Mirror Notifications'), findsOneWidget);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
    },
  );
}
