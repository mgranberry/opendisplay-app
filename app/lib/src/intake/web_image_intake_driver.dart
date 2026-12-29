import 'dart:async';
import 'dart:typed_data';

import 'image_intake.dart';
import 'web_image_intake_driver_stub.dart'
    if (dart.library.js_interop) 'web_image_intake_driver_web.dart'
    as impl;

/// Raw file payload returned by the browser file picker, drag-and-drop, or
/// clipboard paste (`OD-202`).
class WebPickedImageFile {
  const WebPickedImageFile({
    required this.name,
    required this.mimeType,
    required this.bytes,
  });

  final String name;
  final String mimeType;
  final Uint8List bytes;
}

/// Narrow platform bridge for browser image picking and drop/paste events so
/// [WebImageIntakeDriver] can be deterministically unit-tested on the Dart VM.
abstract class WebImagePickerBridge {
  Future<List<WebPickedImageFile>> pickImageFiles({
    required bool allowMultiple,
    required int maxItems,
  });

  /// Stream of dropped or pasted image batches from the browser document.
  Stream<List<WebPickedImageFile>> get droppedOrPastedImages;

  void dispose();
}

/// Browser-native [ImageIntakeDriver] supporting multi-file `<input type="file">`,
/// drag-and-drop, and clipboard paste without any mobile-only plugins (`OD-202`).
class WebImageIntakeDriver implements ImageIntakeDriver {
  WebImageIntakeDriver({
    WebImagePickerBridge? bridge,
    DateTime Function()? clock,
  }) : _bridge = bridge ?? impl.createWebImagePickerBridge(),
       _clock = clock ?? DateTime.now;

  final WebImagePickerBridge _bridge;
  final DateTime Function() _clock;
  int _batchSeq = 0;

  @override
  Stream<ImageIntakeBatch> get incomingShareStream =>
      _bridge.droppedOrPastedImages
          .where((files) => files.isNotEmpty)
          .map(
            (files) => _buildBatch(
              files,
              source: files.length > 1
                  ? ImageIntakeSource.multipleShare
                  : ImageIntakeSource.singleShare,
              retention: ImageRetentionMode.transient,
            ),
          );

  @override
  Future<ImageIntakeBatch?> getInitialSharedBatch() async => null;

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async {
    final limit = allowMultiple ? (maxItems <= 0 ? 1 : maxItems) : 1;
    final picked = await _bridge.pickImageFiles(
      allowMultiple: allowMultiple,
      maxItems: limit,
    );
    if (picked.isEmpty) return null;
    final bounded = picked.length > limit ? picked.sublist(0, limit) : picked;
    return _buildBatch(
      bounded,
      source: ImageIntakeSource.localPicker,
      retention: retention,
    );
  }

  @override
  Future<void> clearTransientIntakeCache() async {
    // Browser intake keeps bytes in memory / IndexedDB rather than local temp files.
  }

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async {
    final bytes = item.inlineBytes;
    if (bytes != null) return bytes;
    throw StateError(item.errorMessage ?? 'Web image bytes unavailable');
  }

  ImageIntakeBatch _buildBatch(
    List<WebPickedImageFile> files, {
    required ImageIntakeSource source,
    required ImageRetentionMode retention,
  }) {
    final stamp = _clock().millisecondsSinceEpoch;
    final seq = ++_batchSeq;
    final items = <IntakeItem>[];
    for (var i = 0; i < files.length; i++) {
      final f = files[i];
      if (f.bytes.isEmpty) {
        items.add(
          IntakeItem(
            id: 'web_${stamp}_${seq}_$i',
            orderIndex: i,
            source: source,
            retention: retention,
            mimeType: f.mimeType,
            errorCode: 'empty_file',
            errorMessage: 'Selected file "${f.name}" is empty',
          ),
        );
        continue;
      }
      items.add(
        IntakeItem(
          id: 'web_${stamp}_${seq}_$i',
          orderIndex: i,
          source: source,
          retention: retention,
          mimeType: f.mimeType.isEmpty ? 'image/png' : f.mimeType,
          byteLength: f.bytes.length,
          inlineBytes: f.bytes,
        ),
      );
    }
    return ImageIntakeBatch(
      source: source,
      retention: retention,
      items: List.unmodifiable(items),
    );
  }

  void dispose() {
    _bridge.dispose();
  }
}

/// Factory wired into `StudioPlatformConfig` on `StudioRuntimePlatform.web`.
ImageIntakeDriver createWebImageIntakeDriver() => WebImageIntakeDriver();
