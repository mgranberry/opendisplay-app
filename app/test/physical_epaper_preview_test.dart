// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/widgets/physical_epaper_preview.dart';

import 'support/rust_mirror_store_test_helper.dart';

Future<ui.Image> _makeTestImage(int width, int height) {
  final completer = Completer<ui.Image>();
  final rgba = Uint8List(width * height * 4);
  for (var i = 0; i < width * height; i++) {
    final v = (i % 2 == 0) ? 20 : 240;
    rgba[i * 4] = v;
    rgba[i * 4 + 1] = v;
    rgba[i * 4 + 2] = v;
    rgba[i * 4 + 3] = 255;
  }
  ui.decodeImageFromPixels(
    rgba,
    width,
    height,
    ui.PixelFormat.rgba8888,
    completer.complete,
  );
  return completer.future;
}

void main() {
  test('EpaperRefreshWaveform.forScheme maps schemes and modes', () {
    expect(
      EpaperRefreshWaveform.forScheme(0, 'full'),
      EpaperRefreshWaveform.fullMono,
    );
    expect(
      EpaperRefreshWaveform.forScheme(0, 'fast'),
      EpaperRefreshWaveform.fastPartial,
    );
    expect(
      EpaperRefreshWaveform.forScheme(5, 'partial'),
      EpaperRefreshWaveform.fastPartial,
    );
    expect(
      EpaperRefreshWaveform.forScheme(1, 'full'),
      EpaperRefreshWaveform.multiColor,
    );
    expect(
      EpaperRefreshWaveform.forScheme(4, 'full'),
      EpaperRefreshWaveform.multiColor,
    );
    expect(
      EpaperRefreshWaveform.forScheme(7, 'fast'),
      EpaperRefreshWaveform.multiColor,
    );
  });

  testWidgets(
    'OD-47 PhysicalEpaperPreview renders bezel, deterministic waveforms, and fallback path',
    (tester) async {
      final img = await tester.runAsync(() => _makeTestImage(8, 6));
      expect(img, isNotNull);

      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: PhysicalEpaperPreview(
              image: img,
              panelWidth: 800,
              panelHeight: 480,
              colorSchemeWire: 4,
              algorithmLabel: 'dizzy',
              paletteLabel: 'spectra_7_3_6color_v2',
              waveform: EpaperRefreshWaveform.multiColor,
              grainSeed: 1.0,
              refreshProgressOverride: 0.4,
              preferFallback: true,
            ),
          ),
        ),
      );
      await tester.pump();

      expect(
        find.text(
          '800×480 px · Spectra 6 · dizzy · spectra_7_3_6color_v2 · Fallback',
        ),
        findsOneWidget,
      );
      expect(find.byIcon(Icons.replay_rounded), findsOneWidget);

      // Default shader path also renders cleanly without crashing if shader asset is unavailable in test host.
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: PhysicalEpaperPreview(
              image: img,
              panelWidth: 400,
              panelHeight: 300,
              colorSchemeWire: 0,
              algorithmLabel: 'burkes',
              waveform: EpaperRefreshWaveform.fastPartial,
              grainSeed: 2.0,
              refreshProgressOverride: 0.5,
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();
      expect(find.textContaining('400×300 px · Mono · burkes'), findsOneWidget);

      img!.dispose();
    },
  );

  testWidgets(
    'OD-47 preserves all 8 supported ColorScheme wire palette mappings and records representative frame timing',
    (tester) async {
      await tester.runAsync(ensureTestRustLib);

      // Exercise all 8 OpenDisplay wire color schemes:
      // 0=Mono, 1=BWR, 2=BWY, 3=BWRY, 4=Spectra6, 5=Gray4, 6=Gray16, 7=7-Color.
      final rgba16x12 = Uint8List(16 * 12 * 4);
      for (var i = 0; i < 16 * 12; i++) {
        rgba16x12[i * 4] = (i * 19) & 0xFF;
        rgba16x12[i * 4 + 1] = (i * 53) & 0xFF;
        rgba16x12[i * 4 + 2] = (i * 97) & 0xFF;
        rgba16x12[i * 4 + 3] = 255;
      }

      for (final wire in const [0, 1, 2, 3, 4, 5, 6, 7]) {
        final resp = await tester.runAsync(
          () => frb.renderPreviewRgba(
            req: frb.PreviewRequest(
              generation: BigInt.from(wire + 1),
              width: 16,
              height: 12,
              rgba: rgba16x12,
              colorSchemeWire: wire,
              paletteName: null,
              algorithm: 'burkes',
              contrast: 1.0,
              exposure: 1.0,
              saturation: 1.0,
              autoContrast: false,
              toneMapKnee: 0.0,
            ),
          ),
        );
        expect(resp, isNotNull);
        expect(resp!.colorSchemeWire, wire);
        expect(resp.previewRgba.length, 16 * 12 * 4);

        final decoded = await tester.runAsync(() {
          final c = Completer<ui.Image>();
          ui.decodeImageFromPixels(
            resp.previewRgba,
            resp.width,
            resp.height,
            ui.PixelFormat.rgba8888,
            c.complete,
          );
          return c.future;
        });
        expect(decoded, isNotNull);

        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: PhysicalEpaperPreview(
                image: decoded,
                panelWidth: resp.width,
                panelHeight: resp.height,
                colorSchemeWire: wire,
                paletteLabel: resp.paletteId,
                waveform: EpaperRefreshWaveform.forScheme(wire, 'full'),
                grainSeed: 7.0,
                refreshProgressOverride: 0.35,
                preferFallback: true,
              ),
            ),
          ),
        );
        await tester.pump();
        expect(find.textContaining(resp.paletteId), findsOneWidget);
        decoded!.dispose();
      }

      // Representative target frame-build timing (296x128, 400x300, 800x480).
      for (final dims in const [(296, 128), (400, 300), (800, 480)]) {
        final img = await tester.runAsync(
          () => _makeTestImage(dims.$1, dims.$2),
        );
        final progressNotifier = ValueNotifier<double>(0.0);
        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: ValueListenableBuilder<double>(
                valueListenable: progressNotifier,
                builder: (_, p, _) => PhysicalEpaperPreview(
                  image: img,
                  panelWidth: dims.$1,
                  panelHeight: dims.$2,
                  colorSchemeWire: 4,
                  waveform: EpaperRefreshWaveform.multiColor,
                  grainSeed: 3.0,
                  refreshProgressOverride: p,
                ),
              ),
            ),
          ),
        );
        // Warm up initial layout & shader load before timing steady-state frames.
        await tester.pump();

        const frames = 20;
        final sw = Stopwatch()..start();
        for (var i = 1; i <= frames; i++) {
          progressNotifier.value = i / frames;
          await tester.pump();
        }
        sw.stop();
        progressNotifier.dispose();
        final avgMs = sw.elapsedMicroseconds / (frames * 1000.0);
        // ignore: avoid_print
        print(
          '[od47] ${dims.$1}x${dims.$2} avgFrameMs=${avgMs.toStringAsFixed(2)}',
        );
        expect(
          avgMs,
          lessThan(16.67),
          reason: '${dims.$1}x${dims.$2} preview frame exceeded 60 FPS budget',
        );
        img!.dispose();
      }
    },
  );
}
