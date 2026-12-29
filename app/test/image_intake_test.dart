import 'dart:async';
import 'dart:io';

import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/rust/frb_generated.dart';

// Valid 1x1 opaque white PNG.
final Uint8List _tinyPng = Uint8List.fromList([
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
  0x02,
  0x00,
  0x00,
  0x00,
  0x90,
  0x77,
  0x53,
  0xDE,
  0x00,
  0x00,
  0x00,
  0x0C,
  0x49,
  0x44,
  0x41,
  0x54,
  0x08,
  0xD7,
  0x63,
  0xF8,
  0xFF,
  0xFF,
  0x3F,
  0x00,
  0x05,
  0xFE,
  0x02,
  0xFE,
  0xDC,
  0xCC,
  0x59,
  0xE7,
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

String? _locateDebugBridgeLib() {
  for (final p in [
    '../target/debug/libod_bridge.so',
    'target/debug/libod_bridge.so',
  ]) {
    if (File(p).existsSync()) return File(p).absolute.path;
  }
  return null;
}

class _FakeIntakeDriver implements ImageIntakeDriver {
  final _shareCtrl = StreamController<ImageIntakeBatch>.broadcast();
  ImageIntakeBatch? initialBatch;
  ImageIntakeBatch? nextPickBatch;
  int clearCalls = 0;

  @override
  Stream<ImageIntakeBatch> get incomingShareStream => _shareCtrl.stream;

  @override
  Future<ImageIntakeBatch?> getInitialSharedBatch() async => initialBatch;

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async => nextPickBatch;

  @override
  Future<void> clearTransientIntakeCache() async {
    clearCalls += 1;
  }

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async {
    if (item.inlineBytes != null) return item.inlineBytes!;
    throw StateError(item.errorMessage ?? 'missing bytes');
  }

  void emitShare(ImageIntakeBatch batch) => _shareCtrl.add(batch);

  Future<void> dispose() => _shareCtrl.close();
}

void main() {
  final libPath = _locateDebugBridgeLib();

  test(
    'OD-51 handles single share, multiple share order, cloud/local picker, MIME/expiry errors, and live Rust preview',
    () async {
      if (!RustLib.instance.initialized) {
        await RustLib.init(externalLibrary: ExternalLibrary.open(libPath!));
      }

      final driver = _FakeIntakeDriver()
        ..initialBatch = ImageIntakeBatch(
          source: ImageIntakeSource.singleShare,
          retention: ImageRetentionMode.transient,
          items: [
            IntakeItem(
              id: 's1',
              orderIndex: 0,
              source: ImageIntakeSource.singleShare,
              retention: ImageRetentionMode.transient,
              mimeType: 'image/png',
              byteLength: _tinyPng.length,
              inlineBytes: _tinyPng,
            ),
          ],
        );

      final ctrl = ImageIntakeController(driver: driver);
      ctrl.setDisplayTarget(width: 16, height: 8, colorSchemeWire: 0);
      await ctrl.initialize();
      await Future<void>.delayed(const Duration(milliseconds: 20));
      expect(driver.clearCalls, 0);
      expect(ctrl.preview, isNotNull);
      expect(ctrl.preview!.width, 16);
      expect(ctrl.preview!.height, 8);
      expect(ctrl.preview!.previewRgba.length, 16 * 8 * 4);

      // Multiple share preserves order and surfaces actionable error on bad item.
      driver.emitShare(
        ImageIntakeBatch.fromMap({
          'source': 'multipleShare',
          'retention': 'transient',
          'items': [
            {
              'id': 'm2',
              'orderIndex': 1,
              'source': 'multipleShare',
              'retention': 'transient',
              'mimeType': 'video/mp4',
              'errorCode': 'unsupported_mime',
              'errorMessage': 'Unsupported MIME type: video/mp4',
            },
            {
              'id': 'm1',
              'orderIndex': 0,
              'source': 'multipleShare',
              'retention': 'transient',
              'mimeType': 'image/png',
              'cachedPath': '/tmp/fake_m1.png',
              'byteLength': _tinyPng.length,
            },
          ],
        }),
      );
      await Future<void>.delayed(const Duration(milliseconds: 20));
      expect(ctrl.items.length, 2);
      expect(ctrl.items[0].id, 'm1');
      expect(ctrl.items[1].id, 'm2');

      // Selecting the unsupported MIME item surfaces actionable error.
      await ctrl.selectIndex(1);
      expect(ctrl.intakeError, contains('unsupported_mime'));

      // Cloud picker async materialization + playlist retention + expired URI check.
      driver.nextPickBatch = ImageIntakeBatch(
        source: ImageIntakeSource.cloudPicker,
        retention: ImageRetentionMode.playlist,
        items: [
          IntakeItem(
            id: 'c1',
            orderIndex: 0,
            source: ImageIntakeSource.cloudPicker,
            retention: ImageRetentionMode.playlist,
            mimeType: 'image/png',
            byteLength: _tinyPng.length,
            inlineBytes: _tinyPng,
          ),
          const IntakeItem(
            id: 'c2',
            orderIndex: 1,
            source: ImageIntakeSource.cloudPicker,
            retention: ImageRetentionMode.playlist,
            errorCode: 'permission_expired',
            errorMessage: 'Content URI permission expired',
          ),
        ],
      );
      await ctrl.pickMultiple(retention: ImageRetentionMode.playlist);
      expect(ctrl.selectedItem?.retention, ImageRetentionMode.playlist);
      expect(ctrl.preview, isNotNull);

      await ctrl.selectIndex(1);
      expect(ctrl.intakeError, contains('permission_expired'));

      final beforeClearGen = ctrl.previewGeneration;
      await ctrl.clear();
      expect(driver.clearCalls, 1);
      expect(ctrl.previewGeneration > beforeClearGen, isTrue);
      expect(ctrl.previewBusy, isFalse);

      ctrl.dispose();
      await driver.dispose();
    },
    skip: libPath == null
        ? 'Run `cargo build -p od-bridge` to enable live OD-51 preview FFI test'
        : false,
  );

  test('OD-51 initialize clears leftover transient cache when no initial share exists', () async {
    final driver = _FakeIntakeDriver();
    final ctrl = ImageIntakeController(driver: driver);
    await ctrl.initialize();
    expect(driver.clearCalls, 1);
    ctrl.dispose();
    await driver.dispose();
  });

  test(
    'ImageIntakeController ties midtone contrast boost to autoContrast',
    () async {
      final driver = _FakeIntakeDriver();
      final ctrl = ImageIntakeController(driver: driver);
      expect(ctrl.autoContrast, isTrue);
      expect(ctrl.contrast, 1.28);

      await ctrl.setAutoContrast(false);
      expect(ctrl.autoContrast, isFalse);
      expect(ctrl.contrast, 1.0);

      await ctrl.setAutoContrast(true);
      expect(ctrl.autoContrast, isTrue);
      expect(ctrl.contrast, 1.28);

      ctrl.dispose();
      await driver.dispose();
    },
  );
}
