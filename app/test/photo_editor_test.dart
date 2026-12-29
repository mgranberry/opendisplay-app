// ignore_for_file: deprecated_member_use
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_controller.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_screen.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;

import 'support/rust_mirror_store_test_helper.dart';

class _RecordingEditorBle extends BleBridgeController {
  _RecordingEditorBle() : super(driver: UniversalBlePlatformDriver());

  String? lastAlgorithm;
  double? lastGamma;
  double? lastShadowBoost;
  double? lastHighlightCompress;
  double? lastSharpen;
  int? lastMattePx;

  @override
  Future<frb_ble.TransferSessionReport?> sendTestPattern({
    String? deviceKeyOverride,
    String refreshMode = 'full',
    String algorithm = 'burkes',
    int colorSchemeWire = 0xFF,
    int? driveMode,
    Uint8List? encodedImage,
    int rotationDeg = 0,
    String fitMode = 'cover',
    double contrast = 1.0,
    double exposure = 1.0,
    double saturation = 1.0,
    double toneMapKnee = 0.0,
    bool autoContrast = false,
    double? gamma,
    double? shadowBoost,
    double? highlightCompress,
    double? vibrance,
    double? sharpen,
    int? mattePx,
    String trigger = 'foreground',
  }) async {
    lastAlgorithm = algorithm;
    lastGamma = gamma;
    lastShadowBoost = shadowBoost;
    lastHighlightCompress = highlightCompress;
    lastSharpen = sharpen;
    lastMattePx = mattePx;
    return frb_ble.TransferSessionReport(
      jobId: BigInt.one,
      connectionId: BigInt.one,
      deviceKey: deviceKeyOverride ?? 'lan:192.168.1.50:2446',
      simulated: true,
      attMtu: 247,
      maxWriteValue: 244,
      maxWriteNrValue: 244,
      configReadOk: true,
      panelWidth: 800,
      panelHeight: 480,
      colorSchemeWire: colorSchemeWire == 0xFF ? 4 : colorSchemeWire,
      compressedUpload: true,
      rawBytes: BigInt.from(192000),
      encodedBytes: BigInt.from(40000),
      writes: BigInt.from(10),
      retransmissions: BigInt.zero,
      transferUs: BigInt.from(20000),
      refreshUs: BigInt.from(10000),
      e2EUs: BigInt.from(35000),
      outcome: 'completed',
      error: null,
    );
  }
}

void main() {
  setUpAll(() async {
    await ensureTestRustLib();
  });

  test('Rust SSOT exposes tone presets', () {
    final presets = frb.listTonePresets();
    expect(
      presets.map((p) => p.id),
      containsAll(['auto', 'balanced', 'vivid', 'portrait', 'crisp_bw']),
    );
  });

  testWidgets(
    'Unified PhotoEditorScreen loads Rust presets, hides Vibrance on Mono, and sends with S-Curve/Gamma',
    (tester) async {
      final ble = _RecordingEditorBle();
      ble.addLanEndpoint(
        host: '192.168.1.50',
        port: 2446,
        name: 'Spectra Frame',
      );
      final intake = ImageIntakeController(
        driver: const NoopImageIntakeDriver(),
      );
      addTearDown(ble.dispose);
      addTearDown(intake.dispose);

      // Minimal valid 1x1 PNG bytes.
      final png1x1 = Uint8List.fromList(const [
        0x89,
        0x50,
        0x4E,
        0x47,
        0x0D,
        0x0A,
        0x1A,
        0x0A,
        0x00,
        0x00,
        0x00,
        0x0D,
        0x49,
        0x48,
        0x44,
        0x52,
        0x00,
        0x00,
        0x00,
        0x01,
        0x00,
        0x00,
        0x00,
        0x01,
        0x08,
        0x06,
        0x00,
        0x00,
        0x00,
        0x1F,
        0x15,
        0xC4,
        0x89,
        0x00,
        0x00,
        0x00,
        0x0D,
        0x49,
        0x44,
        0x41,
        0x54,
        0x78,
        0x9C,
        0x63,
        0xF8,
        0xCF,
        0xC0,
        0xF0,
        0x1F,
        0x00,
        0x05,
        0x00,
        0x01,
        0xFF,
        0x89,
        0x99,
        0x3D,
        0x1D,
        0x00,
        0x00,
        0x00,
        0x00,
        0x49,
        0x45,
        0x4E,
        0x44,
        0xAE,
        0x42,
        0x60,
        0x82,
      ]);

      final controller = PhotoEditorController(
        ble: ble,
        intake: intake,
        debounce: Duration.zero,
      );
      addTearDown(controller.dispose);

      await tester.binding.setSurfaceSize(const Size(430, 960));
      addTearDown(() => tester.binding.setSurfaceSize(null));

      await tester.pumpWidget(
        MaterialApp(
          home: PhotoEditorScreen(
            ble: ble,
            intake: intake,
            controller: controller,
          ),
        ),
      );
      await tester.runAsync(() async {
        await controller.initialize();
        await controller.setEncodedPhoto(png1x1);
      });
      await tester.pump(const Duration(milliseconds: 50));

      // Single-flow Photo Studio lands immediately on the live E-Paper hero
      // preview with Tune collapsed out of the way.
      expect(
        find.byKey(const ValueKey('mobile_hero_preview_card')),
        findsOneWidget,
      );
      expect(find.byKey(const ValueKey('mobile_tune_panel')), findsNothing);

      // Expand Tune -> Style tab shows Rust presets.
      await tester.tap(find.byKey(const ValueKey('editor_tune_toggle')));
      await tester.pumpAndSettle();
      expect(find.byKey(const ValueKey('tone_preset_vivid')), findsOneWidget);
      await tester.runAsync(() async {
        await controller.applyPreset(
          controller.presets.firstWhere((p) => p.id == 'vivid'),
        );
      });
      await tester.pump(const Duration(milliseconds: 50));

      // Switch to Tone tab and verify Shadows, Highlights, Gamma, Vibrance (color panel).
      await tester.tap(find.byKey(const ValueKey('editor_tab_tone')));
      await tester.pumpAndSettle();
      await tester.scrollUntilVisible(
        find.byKey(const ValueKey('tone_vibrance_slider')),
        120,
      );
      expect(
        find.byKey(const ValueKey('tone_shadow_boost_slider')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('tone_highlight_compress_slider')),
        findsOneWidget,
      );
      expect(find.byKey(const ValueKey('tone_gamma_slider')), findsOneWidget);
      expect(
        find.byKey(const ValueKey('tone_vibrance_slider')),
        findsOneWidget,
      );

      await tester.runAsync(() async {
        await controller.setTone(
          shadowBoost: 0.35,
          highlightCompress: 0.25,
          gamma: 1.15,
          sharpen: 0.4,
          immediate: true,
        );
        await controller.setMattePx(12, immediate: true);
      });
      await tester.pump(const Duration(milliseconds: 50));

      // Send with standard algorithm passes Guy-Sie tone overrides.
      await tester.runAsync(() => controller.send());
      await tester.pump(const Duration(milliseconds: 50));
      expect(ble.lastAlgorithm, 'atkinson');
      expect(ble.lastShadowBoost, closeTo(0.35, 1e-6));
      expect(ble.lastHighlightCompress, closeTo(0.25, 1e-6));
      expect(ble.lastGamma, closeTo(1.15, 1e-6));
      expect(ble.lastSharpen, closeTo(0.4, 1e-6));
      expect(ble.lastMattePx, 12);

      // Switch back to Style tab -> expand Dither Engines & Matte -> verify
      // standard algorithms and hiding Vibrance on Mono.
      final editorScroll = find
          .descendant(
            of: find.byKey(const ValueKey('mobile_single_flow_scroll')),
            matching: find.byType(Scrollable),
          )
          .first;
      await tester.scrollUntilVisible(
        find.byKey(const ValueKey('editor_tab_presets')),
        -120,
        scrollable: editorScroll,
      );
      await tester.ensureVisible(
        find.byKey(const ValueKey('editor_tab_presets')),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const ValueKey('editor_tab_presets')));
      await tester.pumpAndSettle();
      await tester.scrollUntilVisible(
        find.byKey(const ValueKey('mobile_fine_controls_toggle')),
        120,
        scrollable: editorScroll,
      );
      await tester.ensureVisible(
        find.byKey(const ValueKey('mobile_fine_controls_toggle')),
      );
      await tester.pumpAndSettle();
      await tester.tap(
        find.byKey(const ValueKey('mobile_fine_controls_toggle')),
      );
      await tester.pumpAndSettle();
      await tester.scrollUntilVisible(
        find.byKey(const ValueKey('dither_std_burkes')),
        120,
        scrollable: editorScroll,
      );
      expect(find.byKey(const ValueKey('dither_std_burkes')), findsOneWidget);

      await tester.runAsync(() async {
        await controller.selectDitherMethod('burkes');
        await controller.send();
        await controller.setColorSchemeOverride(0); // Mono 1bpp
      });
      await tester.pump(const Duration(milliseconds: 50));
      expect(ble.lastAlgorithm, 'burkes');
      expect(ble.lastMattePx, 12);
      await tester.scrollUntilVisible(
        find.byKey(const ValueKey('editor_tab_tone')),
        -120,
        scrollable: editorScroll,
      );
      await tester.ensureVisible(find.byKey(const ValueKey('editor_tab_tone')));
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const ValueKey('editor_tab_tone')));
      await tester.pumpAndSettle();
      expect(find.byKey(const ValueKey('tone_vibrance_slider')), findsNothing);
    },
  );
}
