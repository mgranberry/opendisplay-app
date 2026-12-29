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
  Future<JSObject?>? _dbFuture;

  Future<JSObject?> _openDb() {
    return _dbFuture ??= _openDbInternal();
  }

  Future<JSObject?> _openDbInternal() async {
    final idbRaw = _globalThis.getProperty('indexedDB'.toJS);
    if (idbRaw.isUndefinedOrNull) return null;
    final idb = idbRaw as JSObject;

    final completer = Completer<JSObject?>();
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
          final hasStore =
              (existing.callMethod<JSBoolean>('contains'.toJS, name.toJS))
                  .toDart;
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
          completer.complete(null);
        }
      }).toJS,
    );

    return completer.future;
  }

  Future<JSAny?> _runRequest(
    String storeName,
    String mode,
    JSObject Function(JSObject objectStore) buildRequest,
  ) async {
    final db = await _openDb();
    if (db == null) return null;

    final tx = db.callMethod<JSObject>(
      'transaction'.toJS,
      storeName.toJS,
      mode.toJS,
    );
    final store = tx.callMethod<JSObject>('objectStore'.toJS, storeName.toJS);
    final req = buildRequest(store);

    final completer = Completer<JSAny?>();
    req.setProperty(
      'onsuccess'.toJS,
      ((JSAny? _) {
        if (!completer.isCompleted) {
          completer.complete(req.getProperty('result'.toJS));
        }
      }).toJS,
    );
    req.setProperty(
      'onerror'.toJS,
      ((JSAny? _) {
        if (!completer.isCompleted) {
          completer.complete(null);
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
      (store) => store.callMethod<JSObject>(
        'put'.toJS,
        value.toJS,
        key.toJS,
      ),
    );
  }

  @override
  Future<String?> getString(String storeName, String key) async {
    final raw = await _runRequest(
      storeName,
      'readonly',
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
      (store) => store.callMethod<JSObject>(
        'put'.toJS,
        value.toJS,
        key.toJS,
      ),
    );
  }

  @override
  Future<void> delete(String storeName, String key) async {
    await _runRequest(
      storeName,
      'readwrite',
      (store) => store.callMethod<JSObject>('delete'.toJS, key.toJS),
    );
  }

  @override
  Future<List<String>> listKeys(String storeName) async {
    final raw = await _runRequest(
      storeName,
      'readonly',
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
      (store) => store.callMethod<JSObject>('clear'.toJS),
    );
  }
}

final WebBlobKvStore _browserStore = _BrowserIndexedDbStore();

WebBlobKvStore getPlatformWebBlobKvStore() => _browserStore;
