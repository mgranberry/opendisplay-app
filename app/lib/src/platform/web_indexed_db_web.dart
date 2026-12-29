import 'dart:async';
import 'dart:js_interop';
import 'dart:js_interop_unsafe';
import 'dart:typed_data';

import 'web_indexed_db.dart';

@JS('globalThis')
external JSObject get _globalThis;

/// Pure `dart:js_interop` IndexedDB implementation of [WebBlobKvStore]
/// compatible with both `dart2js` and `dart2wasm` (`OD-202`).
class _BrowserIndexedDbStore implements WebBlobKvStore {
  Future<JSObject>? _dbFuture;

  static String _extractJsErrorMessage(JSObject source, String fallback) {
    try {
      final errRaw = source.getProperty('error'.toJS);
      if (errRaw != null && !errRaw.isUndefinedOrNull) {
        final errObj = errRaw as JSObject;
        final nameRaw = errObj.getProperty('name'.toJS);
        final msgRaw = errObj.getProperty('message'.toJS);
        final name = (nameRaw != null && nameRaw.isA<JSString>())
            ? (nameRaw as JSString).toDart
            : '';
        final msg = (msgRaw != null && msgRaw.isA<JSString>())
            ? (msgRaw as JSString).toDart
            : '';
        if (name.isNotEmpty && msg.isNotEmpty) return '$name: $msg';
        if (name.isNotEmpty) return name;
        if (msg.isNotEmpty) return msg;
      }
    } catch (_) {
      // Fall back to generic message if DOMException properties are unreadable.
    }
    return fallback;
  }

  Future<JSObject> _openDb() {
    return _dbFuture ??= _openDbInternal();
  }

  Future<JSObject> _openDbInternal() async {
    final idbRaw = _globalThis.getProperty('indexedDB'.toJS);
    if (idbRaw.isUndefinedOrNull) {
      _dbFuture = null;
      throw const WebKvStorageException(
        operation: 'open',
        storeName: StudioWebObjectStores.databaseName,
        message: 'IndexedDB is unavailable in this browser context',
      );
    }
    final idb = idbRaw as JSObject;

    final completer = Completer<JSObject>();
    final request = idb.callMethod<JSObject>(
      'open'.toJS,
      StudioWebObjectStores.databaseName.toJS,
      StudioWebObjectStores.databaseVersion.toJS,
    );

    request.setProperty(
      'onupgradeneeded'.toJS,
      ((JSAny? _) {
        final db = request.getProperty('result'.toJS) as JSObject;
        final existing = db.getProperty('objectStoreNames'.toJS) as JSObject;
        for (final name in StudioWebObjectStores.all) {
          final hasStore = (existing.callMethod<JSBoolean>(
            'contains'.toJS,
            name.toJS,
          )).toDart;
          if (!hasStore) {
            db.callMethod<JSObject>('createObjectStore'.toJS, name.toJS);
          }
        }
      }).toJS,
    );

    request.setProperty(
      'onsuccess'.toJS,
      ((JSAny? _) {
        if (!completer.isCompleted) {
          completer.complete(request.getProperty('result'.toJS) as JSObject);
        }
      }).toJS,
    );

    request.setProperty(
      'onerror'.toJS,
      ((JSAny? _) {
        if (!completer.isCompleted) {
          _dbFuture = null;
          completer.completeError(
            WebKvStorageException(
              operation: 'open',
              storeName: StudioWebObjectStores.databaseName,
              message: _extractJsErrorMessage(
                request,
                'Failed to open IndexedDB database',
              ),
            ),
          );
        }
      }).toJS,
    );

    request.setProperty(
      'onblocked'.toJS,
      ((JSAny? _) {
        if (!completer.isCompleted) {
          _dbFuture = null;
          completer.completeError(
            const WebKvStorageException(
              operation: 'open',
              storeName: StudioWebObjectStores.databaseName,
              message: 'IndexedDB open blocked by another tab or connection',
            ),
          );
        }
      }).toJS,
    );

    return completer.future;
  }

  Future<JSAny?> _runRequest(
    String storeName,
    String mode,
    String operation,
    JSObject Function(JSObject objectStore) buildRequest,
  ) async {
    final db = await _openDb();
    final isReadWrite = mode == 'readwrite';

    final tx = db.callMethod<JSObject>(
      'transaction'.toJS,
      storeName.toJS,
      mode.toJS,
    );
    final store = tx.callMethod<JSObject>('objectStore'.toJS, storeName.toJS);
    final req = buildRequest(store);

    final completer = Completer<JSAny?>();
    JSAny? capturedResult;

    req.setProperty(
      'onsuccess'.toJS,
      ((JSAny? _) {
        capturedResult = req.getProperty('result'.toJS);
        if (!isReadWrite && !completer.isCompleted) {
          completer.complete(capturedResult);
        }
      }).toJS,
    );

    req.setProperty(
      'onerror'.toJS,
      ((JSAny? _) {
        if (!completer.isCompleted) {
          completer.completeError(
            WebKvStorageException(
              operation: operation,
              storeName: storeName,
              message: _extractJsErrorMessage(req, 'IndexedDB request failed'),
            ),
          );
        }
      }).toJS,
    );

    tx.setProperty(
      'oncomplete'.toJS,
      ((JSAny? _) {
        if (!completer.isCompleted) {
          completer.complete(capturedResult);
        }
      }).toJS,
    );

    tx.setProperty(
      'onerror'.toJS,
      ((JSAny? _) {
        if (!completer.isCompleted) {
          completer.completeError(
            WebKvStorageException(
              operation: operation,
              storeName: storeName,
              message: _extractJsErrorMessage(
                tx,
                'IndexedDB transaction failed',
              ),
            ),
          );
        }
      }).toJS,
    );

    tx.setProperty(
      'onabort'.toJS,
      ((JSAny? _) {
        if (!completer.isCompleted) {
          completer.completeError(
            WebKvStorageException(
              operation: operation,
              storeName: storeName,
              message: _extractJsErrorMessage(
                tx,
                'IndexedDB transaction aborted',
              ),
            ),
          );
        }
      }).toJS,
    );

    return completer.future;
  }

  @override
  Future<Uint8List?> getBytes(String storeName, String key) async {
    final raw = await _runRequest(
      storeName,
      'readonly',
      'getBytes',
      (store) => store.callMethod<JSObject>('get'.toJS, key.toJS),
    );
    if (raw.isUndefinedOrNull) return null;
    if (raw.isA<JSUint8Array>()) {
      return (raw as JSUint8Array).toDart;
    }
    if (raw.isA<JSArrayBuffer>()) {
      return (raw as JSArrayBuffer).toDart.asUint8List();
    }
    return null;
  }

  @override
  Future<void> putBytes(String storeName, String key, Uint8List value) async {
    await _runRequest(
      storeName,
      'readwrite',
      'putBytes',
      (store) => store.callMethod<JSObject>('put'.toJS, value.toJS, key.toJS),
    );
  }

  @override
  Future<String?> getString(String storeName, String key) async {
    final raw = await _runRequest(
      storeName,
      'readonly',
      'getString',
      (store) => store.callMethod<JSObject>('get'.toJS, key.toJS),
    );
    if (raw.isUndefinedOrNull) return null;
    if (raw.isA<JSString>()) {
      return (raw as JSString).toDart;
    }
    return null;
  }

  @override
  Future<void> putString(String storeName, String key, String value) async {
    await _runRequest(
      storeName,
      'readwrite',
      'putString',
      (store) => store.callMethod<JSObject>('put'.toJS, value.toJS, key.toJS),
    );
  }

  @override
  Future<void> putBytesAndString(
    String storeName, {
    required String bytesKey,
    required Uint8List bytes,
    required String stringKey,
    required String stringValue,
  }) async {
    final db = await _openDb();
    final tx = db.callMethod<JSObject>(
      'transaction'.toJS,
      storeName.toJS,
      'readwrite'.toJS,
    );
    final store = tx.callMethod<JSObject>('objectStore'.toJS, storeName.toJS);
    final bytesReq = store.callMethod<JSObject>(
      'put'.toJS,
      bytes.toJS,
      bytesKey.toJS,
    );
    final stringReq = store.callMethod<JSObject>(
      'put'.toJS,
      stringValue.toJS,
      stringKey.toJS,
    );

    final completer = Completer<void>();
    void failFrom(JSObject source, String fallback) {
      if (!completer.isCompleted) {
        completer.completeError(
          WebKvStorageException(
            operation: 'putBytesAndString',
            storeName: storeName,
            message: _extractJsErrorMessage(source, fallback),
          ),
        );
      }
    }

    bytesReq.setProperty(
      'onerror'.toJS,
      ((JSAny? _) => failFrom(bytesReq, 'IndexedDB putBytes failed')).toJS,
    );
    stringReq.setProperty(
      'onerror'.toJS,
      ((JSAny? _) => failFrom(stringReq, 'IndexedDB putString failed')).toJS,
    );
    tx.setProperty(
      'oncomplete'.toJS,
      ((JSAny? _) {
        if (!completer.isCompleted) {
          completer.complete();
        }
      }).toJS,
    );
    tx.setProperty(
      'onerror'.toJS,
      ((JSAny? _) => failFrom(tx, 'IndexedDB transaction failed')).toJS,
    );
    tx.setProperty(
      'onabort'.toJS,
      ((JSAny? _) => failFrom(tx, 'IndexedDB transaction aborted')).toJS,
    );

    return completer.future;
  }

  @override
  Future<String?> updateStringAtomic(
    String storeName, {
    required String key,
    required WebKvAtomicMutation Function(String? current) transform,
  }) async {
    final db = await _openDb();
    final tx = db.callMethod<JSObject>(
      'transaction'.toJS,
      storeName.toJS,
      'readwrite'.toJS,
    );
    final store = tx.callMethod<JSObject>('objectStore'.toJS, storeName.toJS);
    final getReq = store.callMethod<JSObject>('get'.toJS, key.toJS);

    final completer = Completer<String?>();
    String? committedValue;

    void failFrom(JSObject source, String fallback) {
      if (!completer.isCompleted) {
        completer.completeError(
          WebKvStorageException(
            operation: 'updateStringAtomic',
            storeName: storeName,
            message: _extractJsErrorMessage(source, fallback),
          ),
        );
      }
    }

    getReq.setProperty(
      'onsuccess'.toJS,
      ((JSAny? _) {
        final raw = getReq.getProperty('result'.toJS);
        final current =
            (raw != null && !raw.isUndefinedOrNull && raw.isA<JSString>())
            ? (raw as JSString).toDart
            : null;
        final WebKvAtomicMutation mutation;
        try {
          mutation = transform(current);
        } catch (err) {
          try {
            tx.callMethod<JSAny?>('abort'.toJS);
          } catch (_) {}
          if (!completer.isCompleted) {
            completer.completeError(
              WebKvStorageException(
                operation: 'updateStringAtomic',
                storeName: storeName,
                message: 'Atomic transform failed: $err',
              ),
            );
          }
          return;
        }
        if (mutation.abort) {
          committedValue = current;
          return;
        }
        if (mutation.putBytesKey != null && mutation.putBytes != null) {
          final putBytesReq = store.callMethod<JSObject>(
            'put'.toJS,
            mutation.putBytes!.toJS,
            mutation.putBytesKey!.toJS,
          );
          putBytesReq.setProperty(
            'onerror'.toJS,
            ((JSAny? _) => failFrom(
              putBytesReq,
              'IndexedDB putBytes failed',
            )).toJS,
          );
        }
        if (mutation.deleteKey != null) {
          final delReq = store.callMethod<JSObject>(
            'delete'.toJS,
            mutation.deleteKey!.toJS,
          );
          delReq.setProperty(
            'onerror'.toJS,
            ((JSAny? _) => failFrom(delReq, 'IndexedDB delete failed')).toJS,
          );
        }
        if (mutation.putStringValue != null) {
          committedValue = mutation.putStringValue;
          final putStrReq = store.callMethod<JSObject>(
            'put'.toJS,
            mutation.putStringValue!.toJS,
            key.toJS,
          );
          putStrReq.setProperty(
            'onerror'.toJS,
            ((JSAny? _) => failFrom(
              putStrReq,
              'IndexedDB putString failed',
            )).toJS,
          );
        } else {
          committedValue = current;
        }
      }).toJS,
    );

    getReq.setProperty(
      'onerror'.toJS,
      ((JSAny? _) => failFrom(getReq, 'IndexedDB get failed')).toJS,
    );
    tx.setProperty(
      'oncomplete'.toJS,
      ((JSAny? _) {
        if (!completer.isCompleted) {
          completer.complete(committedValue);
        }
      }).toJS,
    );
    tx.setProperty(
      'onerror'.toJS,
      ((JSAny? _) => failFrom(tx, 'IndexedDB transaction failed')).toJS,
    );
    tx.setProperty(
      'onabort'.toJS,
      ((JSAny? _) => failFrom(tx, 'IndexedDB transaction aborted')).toJS,
    );

    return completer.future;
  }

  @override
  Future<void> delete(String storeName, String key) async {
    await _runRequest(
      storeName,
      'readwrite',
      'delete',
      (store) => store.callMethod<JSObject>('delete'.toJS, key.toJS),
    );
  }

  @override
  Future<List<String>> listKeys(String storeName) async {
    final raw = await _runRequest(
      storeName,
      'readonly',
      'listKeys',
      (store) => store.callMethod<JSObject>('getAllKeys'.toJS),
    );
    if (raw.isUndefinedOrNull) return const [];
    final jsArr = raw as JSArray<JSAny?>;
    final list = jsArr.toDart;
    final out = <String>[];
    for (final item in list) {
      if (item != null && item.isA<JSString>()) {
        out.add((item as JSString).toDart);
      }
    }
    out.sort();
    return out;
  }

  @override
  Future<void> clearStore(String storeName) async {
    await _runRequest(
      storeName,
      'readwrite',
      'clearStore',
      (store) => store.callMethod<JSObject>('clear'.toJS),
    );
  }
}

final WebBlobKvStore _browserStore = _BrowserIndexedDbStore();

WebBlobKvStore getPlatformWebBlobKvStore() => _browserStore;
