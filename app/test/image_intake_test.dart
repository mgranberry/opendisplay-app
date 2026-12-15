import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';

class _NoopIntakeDriver implements ImageIntakeDriver {
  @override
  Future<void> clearTransientIntakeCache() async {}

  @override
  Future<ImageIntakeBatch?> getInitialSharedBatch() async => null;

  @override
  Stream<ImageIntakeBatch> get incomingShareStream => const Stream.empty();

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async => null;

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async => Uint8List(0);
}

void main() {
  test('ImageIntakeController ties midtone contrast boost to autoContrast', () async {
    final controller = ImageIntakeController(driver: _NoopIntakeDriver());
    expect(controller.autoContrast, isTrue);
    expect(controller.contrast, 1.28);

    await controller.setAutoContrast(false);
    expect(controller.autoContrast, isFalse);
    expect(controller.contrast, 1.0);

    await controller.setAutoContrast(true);
    expect(controller.autoContrast, isTrue);
    expect(controller.contrast, 1.28);

    controller.dispose();
  });
}
