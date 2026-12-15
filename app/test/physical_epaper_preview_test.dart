// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/widgets/physical_epaper_preview.dart';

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
        find.text('800×480 px · Spectra 6 · dizzy · spectra_7_3_6color_v2 · Fallback'),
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
}
