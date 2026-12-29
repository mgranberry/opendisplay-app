import 'dart:async';
import 'dart:js_interop';
import 'dart:js_interop_unsafe';
import 'dart:typed_data';

import 'package:file_selector/file_selector.dart' as fs;

import 'image_intake.dart';
import 'web_image_intake_driver.dart';

@JS('globalThis')
external JSObject get _globalThis;

/// Browser image intake bridge (`OD-202`):
/// - Delegates file picking to official `package:file_selector` (no hand-rolled
///   `<input type="file">` DOM boilerplate).
/// - Attaches `window` `dragover`, `drop`, and `paste` listeners that snapshot
///   `DataTransfer.files` / `ClipboardEvent.clipboardData.files` synchronously
///   inside the DOM event callback before any `await` yields (`#380` #7).
class _BrowserWebImagePickerBridge implements WebImagePickerBridge {
  _BrowserWebImagePickerBridge() {
    _attachDocumentListeners();
  }

  final StreamController<List<WebPickedImageFile>> _dropController =
      StreamController<List<WebPickedImageFile>>.broadcast();
  JSFunction? _dragOverListener;
  JSFunction? _dropListener;
  JSFunction? _pasteListener;
  bool _disposed = false;

  JSObject? get _window => _globalThis;

  void _attachDocumentListeners() {
    final win = _window;
    if (win == null) return;

    _dragOverListener = ((JSObject event) {
      event.callMethod<JSAny?>('preventDefault'.toJS);
    }).toJS;

    _dropListener = ((JSObject event) {
      event.callMethod<JSAny?>('preventDefault'.toJS);
      final dt = event.getProperty('dataTransfer'.toJS);
      if (dt.isUndefinedOrNull) return;
      final filesRaw = (dt as JSObject).getProperty('files'.toJS);
      if (filesRaw.isUndefinedOrNull) return;
      // Snapshot FileList synchronously before yielding to any async microtask!
      final snapshot = _snapshotJsFileListSync(
        filesRaw as JSObject,
        imagesOnly: true,
        maxItems: 50,
      );
      if (snapshot.accepted.isEmpty && snapshot.rejected.isEmpty) return;
      unawaited(_readAndEmitSnapshot(snapshot));
    }).toJS;

    _pasteListener = ((JSObject event) {
      final cd = event.getProperty('clipboardData'.toJS);
      if (cd.isUndefinedOrNull) return;
      final filesRaw = (cd as JSObject).getProperty('files'.toJS);
      if (filesRaw.isUndefinedOrNull) return;
      // Snapshot FileList synchronously before yielding to any async microtask!
      final snapshot = _snapshotJsFileListSync(
        filesRaw as JSObject,
        imagesOnly: true,
        maxItems: 50,
      );
      if (snapshot.accepted.isEmpty && snapshot.rejected.isEmpty) return;
      unawaited(_readAndEmitSnapshot(snapshot));
    }).toJS;

    win.callMethod<JSAny?>(
      'addEventListener'.toJS,
      'dragover'.toJS,
      _dragOverListener,
    );
    win.callMethod<JSAny?>('addEventListener'.toJS, 'drop'.toJS, _dropListener);
    win.callMethod<JSAny?>(
      'addEventListener'.toJS,
      'paste'.toJS,
      _pasteListener,
    );
  }

  /// Synchronously extracts concrete `File` handles, names, MIME types, and
  /// byte sizes from a transient DOM `FileList` and applies MIME + byte-budget
  /// filtering before the event handler returns.
  static SyncIntakeSnapshotResult<JSObject> _snapshotJsFileListSync(
    JSObject fileList, {
    required bool imagesOnly,
    required int maxItems,
  }) {
    final lenRaw = fileList.getProperty('length'.toJS);
    final length = lenRaw.isUndefinedOrNull
        ? 0
        : (lenRaw as JSNumber).toDartInt;
    if (length <= 0) {
      return const SyncIntakeSnapshotResult<JSObject>(
        accepted: [],
        rejected: [],
      );
    }

    final rawMetas = <SnapshottedFileMeta<JSObject>>[];
    for (var i = 0; i < length; i++) {
      final fileRaw = fileList.callMethod<JSAny?>('item'.toJS, i.toJS);
      if (fileRaw.isUndefinedOrNull) continue;
      final file = fileRaw as JSObject;
      final nameRaw = file.getProperty('name'.toJS);
      final typeRaw = file.getProperty('type'.toJS);
      final sizeRaw = file.getProperty('size'.toJS);
      final name = nameRaw.isUndefinedOrNull
          ? 'image_$i'
          : (nameRaw as JSString).toDart;
      final mime = typeRaw.isUndefinedOrNull
          ? ''
          : (typeRaw as JSString).toDart;
      final byteSize = sizeRaw.isUndefinedOrNull
          ? 0
          : (sizeRaw as JSNumber).toDartInt;
      rawMetas.add(
        SnapshottedFileMeta<JSObject>(
          handle: file,
          name: name,
          mimeType: mime,
          byteSize: byteSize,
          orderIndex: i,
        ),
      );
    }

    return evaluateSyncIntakeSnapshot<JSObject>(
      rawMetas,
      imagesOnly: imagesOnly,
      maxItems: maxItems,
      maxFileBytes: kMaxIntakeFileBytes,
      maxBatchBytes: kMaxIntakeBatchBytes,
    );
  }

  Future<void> _readAndEmitSnapshot(
    SyncIntakeSnapshotResult<JSObject> snapshot,
  ) async {
    final out = <WebPickedImageFile>[];
    for (final meta in snapshot.accepted) {
      try {
        final bufPromise = meta.handle.callMethod<JSPromise<JSArrayBuffer>>(
          'arrayBuffer'.toJS,
        );
        final arrayBuf = await bufPromise.toDart;
        if (_disposed) return;
        final bytes = Uint8List.fromList(arrayBuf.toDart.asUint8List());
        out.add(
          WebPickedImageFile(
            name: meta.name,
            mimeType: meta.mimeType.isEmpty
                ? guessImageMimeFromName(meta.name)
                : meta.mimeType,
            bytes: bytes,
            reportedByteSize: bytes.length,
          ),
        );
      } catch (err) {
        if (_disposed) return;
        out.add(
          WebPickedImageFile(
            name: meta.name,
            mimeType: meta.mimeType,
            bytes: Uint8List(0),
            errorCode: 'read_error',
            errorMessage: 'Failed to read "${meta.name}": $err',
            reportedByteSize: meta.byteSize,
          ),
        );
      }
    }
    for (final rej in snapshot.rejected) {
      out.add(
        WebPickedImageFile(
          name: rej.name,
          mimeType: '',
          bytes: Uint8List(0),
          errorCode: rej.reasonCode,
          errorMessage: rej.message,
          reportedByteSize: rej.byteSize,
        ),
      );
    }
    if (!_disposed && out.isNotEmpty) {
      _dropController.add(out);
    }
  }

  @override
  Stream<List<WebPickedImageFile>> get droppedOrPastedImages =>
      _dropController.stream;

  @override
  Future<List<WebPickedImageFile>> pickImageFiles({
    required bool allowMultiple,
    required int maxItems,
  }) async {
    final List<fs.XFile> picked;
    if (allowMultiple) {
      picked = await fs.openFiles(
        acceptedTypeGroups: const [kStudioImageTypeGroup],
      );
    } else {
      final one = await fs.openFile(
        acceptedTypeGroups: const [kStudioImageTypeGroup],
      );
      picked = one == null ? const [] : [one];
    }
    if (picked.isEmpty) return const [];

    final limit = allowMultiple ? (maxItems <= 0 ? 1 : maxItems) : 1;
    final bounded = picked.length > limit ? picked.sublist(0, limit) : picked;
    final out = <WebPickedImageFile>[];
    for (var i = 0; i < bounded.length; i++) {
      final file = bounded[i];
      final name = file.name.isNotEmpty ? file.name : 'image_$i';
      final rawMime = file.mimeType ?? '';
      final mime = rawMime.isNotEmpty ? rawMime : guessImageMimeFromName(name);
      try {
        final bytes = await file.readAsBytes();
        out.add(
          WebPickedImageFile(
            name: name,
            mimeType: mime,
            bytes: bytes,
            reportedByteSize: bytes.length,
          ),
        );
      } catch (err) {
        out.add(
          WebPickedImageFile(
            name: name,
            mimeType: mime,
            bytes: Uint8List(0),
            errorCode: 'read_error',
            errorMessage: 'Failed to read "$name": $err',
          ),
        );
      }
    }
    return out;
  }

  @override
  void dispose() {
    if (_disposed) return;
    _disposed = true;
    final win = _window;
    if (win != null) {
      if (_dragOverListener != null) {
        win.callMethod<JSAny?>(
          'removeEventListener'.toJS,
          'dragover'.toJS,
          _dragOverListener,
        );
      }
      if (_dropListener != null) {
        win.callMethod<JSAny?>(
          'removeEventListener'.toJS,
          'drop'.toJS,
          _dropListener,
        );
      }
      if (_pasteListener != null) {
        win.callMethod<JSAny?>(
          'removeEventListener'.toJS,
          'paste'.toJS,
          _pasteListener,
        );
      }
    }
    unawaited(_dropController.close());
  }
}

WebImagePickerBridge createWebImagePickerBridge() =>
    _BrowserWebImagePickerBridge();
