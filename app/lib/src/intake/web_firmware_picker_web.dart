import 'dart:async';
import 'dart:js_interop';
import 'dart:js_interop_unsafe';
import 'dart:typed_data';

import 'web_firmware_picker.dart';

@JS('globalThis')
external JSObject get _globalThis;

Future<WebPickedFirmwareFile?> pickWebFirmwareFile() async {
  final docRaw = _globalThis.getProperty('document'.toJS);
  if (docRaw.isUndefinedOrNull) return null;
  final doc = docRaw as JSObject;

  final input = doc.callMethod<JSObject>('createElement'.toJS, 'input'.toJS);
  input.setProperty('type'.toJS, 'file'.toJS);
  input.setProperty(
    'accept'.toJS,
    '.bin,.zip,application/octet-stream,application/zip'.toJS,
  );
  final styleRaw = input.getProperty('style'.toJS);
  if (!styleRaw.isUndefinedOrNull) {
    (styleRaw as JSObject).setProperty('display'.toJS, 'none'.toJS);
  }
  final bodyRaw = doc.getProperty('body'.toJS);
  if (!bodyRaw.isUndefinedOrNull) {
    (bodyRaw as JSObject).callMethod<JSAny?>('appendChild'.toJS, input);
  }

  final completer = Completer<WebPickedFirmwareFile?>();
  var settled = false;

  void finish(WebPickedFirmwareFile? file) {
    if (settled) return;
    settled = true;
    try {
      input.callMethod<JSAny?>('remove'.toJS);
    } catch (_) {}
    if (!completer.isCompleted) {
      completer.complete(file);
    }
  }

  final onChange = ((JSAny? _) {
    final filesRaw = input.getProperty('files'.toJS);
    if (filesRaw.isUndefinedOrNull) {
      finish(null);
      return;
    }
    final fileList = filesRaw as JSObject;
    final lenRaw = fileList.getProperty('length'.toJS);
    final length = lenRaw.isUndefinedOrNull
        ? 0
        : (lenRaw as JSNumber).toDartInt;
    if (length <= 0) {
      finish(null);
      return;
    }
    final fileRaw = fileList.callMethod<JSAny?>('item'.toJS, 0.toJS);
    if (fileRaw.isUndefinedOrNull) {
      finish(null);
      return;
    }
    final file = fileRaw as JSObject;
    final nameRaw = file.getProperty('name'.toJS);
    final name = nameRaw.isUndefinedOrNull
        ? 'firmware.bin'
        : (nameRaw as JSString).toDart;
    final bufPromise = file.callMethod<JSPromise<JSArrayBuffer>>(
      'arrayBuffer'.toJS,
    );
    unawaited(
      bufPromise.toDart.then((arrayBuf) {
        final bytes = Uint8List.fromList(arrayBuf.toDart.asUint8List());
        finish(
          WebPickedFirmwareFile(
            name: name,
            bytes: bytes,
            kind: WebPickedFirmwareFile.classifyName(name),
          ),
        );
      }, onError: (_) => finish(null)),
    );
  }).toJS;

  final onCancel = ((JSAny? _) => finish(null)).toJS;

  input.callMethod<JSAny?>('addEventListener'.toJS, 'change'.toJS, onChange);
  input.callMethod<JSAny?>('addEventListener'.toJS, 'cancel'.toJS, onCancel);
  input.callMethod<JSAny?>('click'.toJS);

  return completer.future;
}
