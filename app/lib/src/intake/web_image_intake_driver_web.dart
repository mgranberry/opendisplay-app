import 'dart:async';
import 'dart:js_interop';
import 'dart:js_interop_unsafe';
import 'dart:typed_data';

import 'web_image_intake_driver.dart';

@JS('globalThis')
external JSObject get _globalThis;

/// Pure `dart:js_interop` browser file picker + drag-and-drop + clipboard paste
/// bridge (`OD-202`). Works under both `dart2js` and `dart2wasm`.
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

  JSObject? get _document {
    final doc = _globalThis.getProperty('document'.toJS);
    if (doc.isUndefinedOrNull) return null;
    return doc as JSObject;
  }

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
      unawaited(_emitJsFileList(filesRaw as JSObject, imagesOnly: true));
    }).toJS;

    _pasteListener = ((JSObject event) {
      final cd = event.getProperty('clipboardData'.toJS);
      if (cd.isUndefinedOrNull) return;
      final filesRaw = (cd as JSObject).getProperty('files'.toJS);
      if (filesRaw.isUndefinedOrNull) return;
      unawaited(_emitJsFileList(filesRaw as JSObject, imagesOnly: true));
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

  Future<void> _emitJsFileList(
    JSObject fileList, {
    required bool imagesOnly,
  }) async {
    final files = await _readJsFileList(
      fileList,
      maxItems: 50,
      imagesOnly: imagesOnly,
    );
    if (!_disposed && files.isNotEmpty) {
      _dropController.add(files);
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
    final doc = _document;
    if (doc == null) return const [];

    final input = doc.callMethod<JSObject>('createElement'.toJS, 'input'.toJS);
    input.setProperty('type'.toJS, 'file'.toJS);
    input.setProperty('accept'.toJS, 'image/*'.toJS);
    if (allowMultiple) {
      input.setProperty('multiple'.toJS, true.toJS);
    }
    final styleRaw = input.getProperty('style'.toJS);
    if (!styleRaw.isUndefinedOrNull) {
      (styleRaw as JSObject).setProperty('display'.toJS, 'none'.toJS);
    }
    final bodyRaw = doc.getProperty('body'.toJS);
    if (!bodyRaw.isUndefinedOrNull) {
      (bodyRaw as JSObject).callMethod<JSAny?>('appendChild'.toJS, input);
    }

    final completer = Completer<List<WebPickedImageFile>>();
    var settled = false;

    void finish(List<WebPickedImageFile> result) {
      if (settled) return;
      settled = true;
      try {
        input.callMethod<JSAny?>('remove'.toJS);
      } catch (_) {}
      if (!completer.isCompleted) {
        completer.complete(result);
      }
    }

    final onChange = ((JSAny? _) {
      final filesRaw = input.getProperty('files'.toJS);
      if (filesRaw.isUndefinedOrNull) {
        finish(const []);
        return;
      }
      unawaited(
        _readJsFileList(
          filesRaw as JSObject,
          maxItems: maxItems,
          imagesOnly: false,
        ).then(finish, onError: (_) => finish(const [])),
      );
    }).toJS;

    final onCancel = ((JSAny? _) {
      finish(const []);
    }).toJS;

    input.callMethod<JSAny?>('addEventListener'.toJS, 'change'.toJS, onChange);
    input.callMethod<JSAny?>('addEventListener'.toJS, 'cancel'.toJS, onCancel);
    input.callMethod<JSAny?>('click'.toJS);

    return completer.future;
  }

  static Future<List<WebPickedImageFile>> _readJsFileList(
    JSObject fileList, {
    required int maxItems,
    required bool imagesOnly,
  }) async {
    final lenRaw = fileList.getProperty('length'.toJS);
    final length = lenRaw.isUndefinedOrNull
        ? 0
        : (lenRaw as JSNumber).toDartInt;
    if (length <= 0) return const [];

    final out = <WebPickedImageFile>[];
    for (var i = 0; i < length && out.length < maxItems; i++) {
      final fileRaw = fileList.callMethod<JSAny?>('item'.toJS, i.toJS);
      if (fileRaw.isUndefinedOrNull) continue;
      final file = fileRaw as JSObject;
      final nameRaw = file.getProperty('name'.toJS);
      final typeRaw = file.getProperty('type'.toJS);
      final name = nameRaw.isUndefinedOrNull
          ? 'image_$i'
          : (nameRaw as JSString).toDart;
      final mime = typeRaw.isUndefinedOrNull
          ? ''
          : (typeRaw as JSString).toDart;
      if (imagesOnly && mime.isNotEmpty && !mime.startsWith('image/')) {
        continue;
      }
      final bufPromise = file.callMethod<JSPromise<JSArrayBuffer>>(
        'arrayBuffer'.toJS,
      );
      final arrayBuf = await bufPromise.toDart;
      final bytes = Uint8List.fromList(arrayBuf.toDart.asUint8List());
      out.add(
        WebPickedImageFile(
          name: name,
          mimeType: mime.isEmpty ? _guessImageMime(name) : mime,
          bytes: bytes,
        ),
      );
    }
    return out;
  }

  static String _guessImageMime(String name) {
    final lower = name.toLowerCase();
    if (lower.endsWith('.jpg') || lower.endsWith('.jpeg')) return 'image/jpeg';
    if (lower.endsWith('.webp')) return 'image/webp';
    if (lower.endsWith('.gif')) return 'image/gif';
    if (lower.endsWith('.bmp')) return 'image/bmp';
    return 'image/png';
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
