import 'dart:async';
import 'dart:io';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/shell/preview_image_cache.dart';
import 'package:opendisplay_studio/src/widgets/companion_association_controller.dart';

Future<ui.Image> _createTestImage() async {
  final completer = Completer<ui.Image>();
  ui.decodeImageFromPixels(
    Uint8List.fromList([255, 0, 0, 255]),
    1,
    1,
    ui.PixelFormat.rgba8888,
    completer.complete,
  );
  return completer.future;
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test(
    'OD-161 item 10: DisplayStudioCard no longer imports CompanionDeviceBridge directly',
    () {
      final source = File(
        'lib/src/widgets/display_studio_card.dart',
      ).readAsStringSync();
      expect(source.contains('companion_device_bridge.dart'), isFalse);
      expect(source.contains('CompanionDeviceBridge'), isFalse);
    },
  );

  test(
    'OD-161 item 10: PreviewImageSlot discards stale decode on generation change and disposal',
    () async {
      final pending = <void Function(ui.Image)>[];
      var updates = 0;
      final slot = PreviewImageSlot(
        onUpdated: () => updates += 1,
        decoder: (pixels, w, h, onDecoded) => pending.add(onDecoded),
      );

      var sourceGen = BigInt.from(1);
      final pixels = Uint8List.fromList([0, 0, 0, 255]);

      // Start gen 1, then switch source to gen 2 before gen 1 finishes.
      slot.update(
        pixels: pixels,
        width: 1,
        height: 1,
        generation: BigInt.from(1),
        currentSourceGeneration: () => sourceGen,
      );
      sourceGen = BigInt.from(2);
      slot.update(
        pixels: pixels,
        width: 1,
        height: 1,
        generation: BigInt.from(2),
        currentSourceGeneration: () => sourceGen,
      );
      expect(pending.length, 2);

      final img2 = await _createTestImage();
      pending[1](img2);
      expect(slot.generation, BigInt.from(2));
      expect(slot.image, same(img2));
      expect(updates, 1);

      // Late gen 1 completes after gen 2 -> disposed, never replaces gen 2.
      final img1 = await _createTestImage();
      pending[0](img1);
      expect(slot.generation, BigInt.from(2));
      expect(slot.image, same(img2));
      expect(updates, 1);

      // Start gen 3, dispose slot before gen 3 completes -> late image disposed, no notify.
      sourceGen = BigInt.from(3);
      slot.update(
        pixels: pixels,
        width: 1,
        height: 1,
        generation: BigInt.from(3),
        currentSourceGeneration: () => sourceGen,
      );
      slot.dispose();
      final img3 = await _createTestImage();
      pending[2](img3);
      expect(slot.image, isNull);
      expect(updates, 1);
    },
  );

  test(
    'OD-161 item 10: CompanionAssociationController fences target switches and disposal',
    () async {
      final revision = ValueNotifier<int>(0);
      final assocGates = <Completer<Set<String>>>[];
      final ctrl = CompanionAssociationController(
        deviceKey: 'ble:AA:BB:CC:DD:EE:01',
        isLan: false,
        revisionListenable: revision,
        isSupported: () async => true,
        getAssociations: () {
          final c = Completer<Set<String>>();
          assocGates.add(c);
          return c.future;
        },
        getPresentDevices: () async => const {'AA:BB:CC:DD:EE:02'},
        associate: (_) async {},
        disassociate: (_) async {},
      );

      var notifications = 0;
      ctrl.addListener(() => notifications += 1);
      await Future<void>.delayed(Duration.zero);
      expect(assocGates.length, 1);

      // Switch target to device 02 before device 01 refresh completes.
      ctrl.updateTarget(deviceKey: 'ble:AA:BB:CC:DD:EE:02', isLan: false);
      await Future<void>.delayed(Duration.zero);
      expect(assocGates.length, 2);

      // Complete device 02 first.
      assocGates[1].complete(const {'AA:BB:CC:DD:EE:02'});
      await Future<void>.delayed(Duration.zero);
      expect(ctrl.state.supported, isTrue);
      expect(ctrl.state.associated, isTrue);
      expect(ctrl.state.present, isTrue);
      final countAfter02 = notifications;

      // Late completion for device 01 must be ignored.
      assocGates[0].complete(const {});
      await Future<void>.delayed(Duration.zero);
      expect(ctrl.state.associated, isTrue);
      expect(notifications, countAfter02);

      // Dispose before a triggered refresh completes.
      revision.value += 1;
      await Future<void>.delayed(Duration.zero);
      ctrl.dispose();
      if (assocGates.length > 2) {
        assocGates[2].complete(const {});
        await Future<void>.delayed(Duration.zero);
      }
      expect(notifications, countAfter02);
      revision.dispose();
    },
  );

  test(
    'OD-161 item 10: PreparedStudioSendRequest holds an immutable target and request',
    () {
      final bytes = Uint8List.fromList([1, 2, 3, 4]);
      final req = PreparedStudioSendRequest(
        deviceKey: 'AA:BB:CC:DD:EE:01',
        encodedImage: bytes,
        refreshMode: 'full',
        algorithm: 'dizzy',
        colorSchemeWire: 0,
        driveMode: 0,
        rotationDeg: 90,
        fitMode: 'cover',
        contrast: 1.0,
        autoContrast: true,
        trigger: 'playlist',
      );
      expect(req.deviceKey, 'AA:BB:CC:DD:EE:01');
      expect(req.trigger, 'playlist');
      expect(req.refreshMode, 'full');
      expect(req.rotationDeg, 90);
      expect(req.encodedImage, same(bytes));
    },
  );
}
