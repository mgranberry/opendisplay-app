import 'dart:async';

import 'package:flutter/foundation.dart';

import 'image_intake.dart';
import 'web_image_intake_driver_stub.dart'
    if (dart.library.js_interop) 'web_image_intake_driver_web.dart'
    as impl;

/// Raw file payload (or rejection record) returned by the browser file picker,
/// drag-and-drop, or clipboard paste (`OD-202`).
class WebPickedImageFile {
  const WebPickedImageFile({
    required this.name,
    required this.mimeType,
    required this.bytes,
    this.errorCode,
    this.errorMessage,
    this.reportedByteSize,
  });

  final String name;
  final String mimeType;
  final Uint8List bytes;
  final String? errorCode;
  final String? errorMessage;
  final int? reportedByteSize;

  bool get isRejected => errorCode != null;
}

/// Metadata captured synchronously from a browser `File` handle before any
/// `await` yields the event loop (`#380` #7).
@immutable
class SnapshottedFileMeta<T> {
  const SnapshottedFileMeta({
    required this.handle,
    required this.name,
    required this.mimeType,
    required this.byteSize,
    required this.orderIndex,
  });

  final T handle;
  final String name;
  final String mimeType;
  final int byteSize;
  final int orderIndex;
}

/// Synchronous validation result partitioning snapshotted handles into
/// accepted handles (in exact selection order) and structured rejections.
@immutable
class SyncIntakeSnapshotResult<T> {
  const SyncIntakeSnapshotResult({
    required this.accepted,
    required this.rejected,
  });

  final List<SnapshottedFileMeta<T>> accepted;
  final List<IntakeRejectedFile> rejected;
}

/// Synchronously filters snapshotted drop/paste files against MIME rules and
/// single-file / batch byte budgets while preserving exact selection order.
SyncIntakeSnapshotResult<T> evaluateSyncIntakeSnapshot<T>(
  List<SnapshottedFileMeta<T>> files, {
  required bool imagesOnly,
  int maxItems = 50,
  int maxFileBytes = kMaxIntakeFileBytes,
  int maxBatchBytes = kMaxIntakeBatchBytes,
}) {
  final accepted = <SnapshottedFileMeta<T>>[];
  final rejected = <IntakeRejectedFile>[];
  var runningBytes = 0;

  for (final file in files) {
    if (accepted.length >= maxItems) {
      rejected.add(
        IntakeRejectedFile(
          name: file.name,
          reasonCode: 'max_items_exceeded',
          message: 'Exceeds maximum of $maxItems files per batch',
          byteSize: file.byteSize,
        ),
      );
      continue;
    }
    final normalizedMime = file.mimeType.trim().toLowerCase();
    if (imagesOnly &&
        normalizedMime.isNotEmpty &&
        !normalizedMime.startsWith('image/')) {
      rejected.add(
        IntakeRejectedFile(
          name: file.name,
          reasonCode: 'unsupported_mime',
          message: 'Unsupported file type "$normalizedMime" (expected image)',
          byteSize: file.byteSize,
        ),
      );
      continue;
    }
    if (file.byteSize <= 0) {
      rejected.add(
        IntakeRejectedFile(
          name: file.name,
          reasonCode: 'empty_file',
          message: 'Selected file "${file.name}" is empty',
          byteSize: file.byteSize,
        ),
      );
      continue;
    }
    if (file.byteSize > maxFileBytes) {
      rejected.add(
        IntakeRejectedFile(
          name: file.name,
          reasonCode: 'file_too_large',
          message:
              'File exceeds ${(maxFileBytes / (1024 * 1024)).round()} MB limit',
          byteSize: file.byteSize,
        ),
      );
      continue;
    }
    if (runningBytes + file.byteSize > maxBatchBytes) {
      rejected.add(
        IntakeRejectedFile(
          name: file.name,
          reasonCode: 'batch_too_large',
          message:
              'Batch exceeds ${(maxBatchBytes / (1024 * 1024)).round()} MB limit',
          byteSize: file.byteSize,
        ),
      );
      continue;
    }
    runningBytes += file.byteSize;
    accepted.add(file);
  }

  return SyncIntakeSnapshotResult<T>(
    accepted: List.unmodifiable(accepted),
    rejected: List.unmodifiable(rejected),
  );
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

/// Browser-native [ImageIntakeDriver] supporting `file_selector` picking,
/// synchronous drag-and-drop, and clipboard paste without hand-rolled
/// `<input type="file">` DOM plumbing (`OD-202`).
class WebImageIntakeDriver implements ImageIntakeDriver {
  WebImageIntakeDriver({
    WebImagePickerBridge? bridge,
    DateTime Function()? clock,
    this.maxFileBytes = kMaxIntakeFileBytes,
    this.maxBatchBytes = kMaxIntakeBatchBytes,
  }) : _bridge = bridge ?? impl.createWebImagePickerBridge(),
       _clock = clock ?? DateTime.now;

  final WebImagePickerBridge _bridge;
  final DateTime Function() _clock;
  final int maxFileBytes;
  final int maxBatchBytes;
  int _batchSeq = 0;

  @override
  Stream<ImageIntakeBatch> get incomingShareStream => _bridge
      .droppedOrPastedImages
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
    final rejected = <IntakeRejectedFile>[];
    var batchBytes = 0;
    var acceptedCount = 0;

    for (var i = 0; i < files.length; i++) {
      final f = files[i];
      if (f.isRejected) {
        final code = f.errorCode ?? 'intake_error';
        final msg = f.errorMessage ?? 'Unable to load "${f.name}"';
        rejected.add(
          IntakeRejectedFile(
            name: f.name,
            reasonCode: code,
            message: msg,
            byteSize: f.reportedByteSize ?? f.bytes.length,
          ),
        );
        items.add(
          IntakeItem(
            id: 'web_${stamp}_${seq}_$i',
            orderIndex: i,
            source: source,
            retention: retention,
            mimeType: f.mimeType,
            byteLength: f.reportedByteSize ?? f.bytes.length,
            errorCode: code,
            errorMessage: msg,
          ),
        );
        continue;
      }
      if (f.bytes.isEmpty) {
        final msg = 'Selected file "${f.name}" is empty';
        rejected.add(
          IntakeRejectedFile(
            name: f.name,
            reasonCode: 'empty_file',
            message: msg,
            byteSize: 0,
          ),
        );
        items.add(
          IntakeItem(
            id: 'web_${stamp}_${seq}_$i',
            orderIndex: i,
            source: source,
            retention: retention,
            mimeType: f.mimeType,
            errorCode: 'empty_file',
            errorMessage: msg,
          ),
        );
        continue;
      }
      if (f.bytes.length > maxFileBytes) {
        final msg =
            'File exceeds ${(maxFileBytes / (1024 * 1024)).round()} MB limit';
        rejected.add(
          IntakeRejectedFile(
            name: f.name,
            reasonCode: 'file_too_large',
            message: msg,
            byteSize: f.bytes.length,
          ),
        );
        items.add(
          IntakeItem(
            id: 'web_${stamp}_${seq}_$i',
            orderIndex: i,
            source: source,
            retention: retention,
            mimeType: f.mimeType,
            byteLength: f.bytes.length,
            errorCode: 'file_too_large',
            errorMessage: msg,
          ),
        );
        continue;
      }
      if (batchBytes + f.bytes.length > maxBatchBytes) {
        final msg =
            'Batch exceeds ${(maxBatchBytes / (1024 * 1024)).round()} MB limit';
        rejected.add(
          IntakeRejectedFile(
            name: f.name,
            reasonCode: 'batch_too_large',
            message: msg,
            byteSize: f.bytes.length,
          ),
        );
        items.add(
          IntakeItem(
            id: 'web_${stamp}_${seq}_$i',
            orderIndex: i,
            source: source,
            retention: retention,
            mimeType: f.mimeType,
            byteLength: f.bytes.length,
            errorCode: 'batch_too_large',
            errorMessage: msg,
          ),
        );
        continue;
      }
      batchBytes += f.bytes.length;
      acceptedCount++;
      items.add(
        IntakeItem(
          id: 'web_${stamp}_${seq}_$i',
          orderIndex: i,
          source: source,
          retention: retention,
          mimeType: f.mimeType.isEmpty
              ? guessImageMimeFromName(f.name)
              : f.mimeType,
          byteLength: f.bytes.length,
          inlineBytes: f.bytes,
        ),
      );
    }
    return ImageIntakeBatch(
      source: source,
      retention: retention,
      items: List.unmodifiable(items),
      report: IntakeBatchReport(
        acceptedCount: acceptedCount,
        rejectedFiles: List.unmodifiable(rejected),
      ),
    );
  }

  void dispose() {
    _bridge.dispose();
  }
}

/// Factory wired into `StudioPlatformConfig` on `StudioRuntimePlatform.web`.
ImageIntakeDriver createWebImageIntakeDriver() => WebImageIntakeDriver();
