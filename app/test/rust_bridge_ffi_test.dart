import 'dart:io';

import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/frb_generated.dart';

String? _locateDebugBridgeLib() {
  final candidates = [
    '../target/debug/libod_bridge.so',
    'target/debug/libod_bridge.so',
    '../target/debug/libod_bridge.dylib',
    '../target/debug/od_bridge.dll',
  ];
  for (final path in candidates) {
    if (File(path).existsSync()) {
      return File(path).absolute.path;
    }
  }
  return null;
}

void main() {
  final libPath = _locateDebugBridgeLib();

  test(
    'live Rust FFI discovery, preview dithering, and scripted upload',
    () async {
      await RustLib.init(externalLibrary: ExternalLibrary.open(libPath!));

      final devices = frb.listScriptedDevices();
      expect(devices.any((d) => d.id == 'scripted-mono-odd'), isTrue);
      expect(devices.any((d) => d.id == 'scripted-pipe-24x8'), isTrue);

      final preview = await frb.renderPreviewRgba(
        req: frb.PreviewRequest(
          generation: BigInt.from(7),
          width: 9,
          height: 3,
          rgba: syntheticTestRgba(9, 3),
          colorSchemeWire: 0,
          paletteName: null,
          algorithm: 'ordered',
          contrast: 1.0,
          exposure: 1.0,
          saturation: 1.0,
          autoContrast: false,
        ),
      );
      expect(preview.generation, BigInt.from(7));
      expect(preview.previewRgba.length, 9 * 3 * 4);
      expect(preview.canonicalPixels.length, 9 * 3);
      expect(preview.fingerprintHex.length, 64);

      final j1 = frb.allocateJobId();
      final j2 = frb.allocateJobId();
      final j3 = frb.allocateJobId();
      expect(j2 > j1, isTrue);
      expect(j3 > j2, isTrue);
      expect(frb.cancelUpload(jobId: j2), isFalse);
      expect(frb.isJobCancelled(jobId: j2), isTrue);
      frb.releaseJobId(jobId: j2);

      final monoSummary = await frb.runScriptedUploadOnce(
        req: frb.ScriptedUploadRequest(
          jobId: j1,
          deviceId: 'scripted-mono-odd',
          fixtureName: null,
          width: preview.width,
          height: preview.height,
          colorSchemeWire: preview.colorSchemeWire,
          canonicalPixels: preview.canonicalPixels,
          refreshMode: 'full',
        ),
      );
      expect(monoSummary.outcome, 'completed');
      expect(monoSummary.writes > BigInt.zero, isTrue);

      final pipeSummary = await frb.runScriptedUploadOnce(
        req: frb.ScriptedUploadRequest(
          jobId: j3,
          deviceId: 'scripted-pipe-24x8',
          fixtureName: 'aligned_24x8_zero',
          width: 24,
          height: 8,
          colorSchemeWire: 0,
          canonicalPixels: syntheticTestRgba(0, 0),
          refreshMode: 'full',
        ),
      );
      expect(pipeSummary.outcome, 'completed');
      expect(pipeSummary.writes > BigInt.zero, isTrue);
    },
    skip: libPath == null
        ? 'Run `cargo build -p od-bridge` to enable live FFI verification'
        : false,
  );
}
