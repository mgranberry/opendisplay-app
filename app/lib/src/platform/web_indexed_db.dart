import 'dart:typed_data';

import 'web_indexed_db_stub.dart'
    if (dart.library.js_interop) 'web_indexed_db_web.dart'
    as impl;

/// Named IndexedDB object stores for OpenDisplay Studio Web (`OD-202`).
abstract final class StudioWebObjectStores {
  static const String databaseName = 'opendisplay_studio_v1';
  static const int databaseVersion = 1;

  static const String galleryAssets = 'gallery_assets';
  static const String playlistSnapshots = 'playlist_snapshots';
  static const String lastSentPreviews = 'last_sent_previews';
  static const String deviceRegistry = 'device_registry';
  static const String appPrefs = 'app_prefs';

  static const List<String> all = [
    galleryAssets,
    playlistSnapshots,
    lastSentPreviews,
    deviceRegistry,
    appPrefs,
  ];
}

/// Abstract browser-durable key-value / binary blob store backed by IndexedDB
/// on Web and injectable in-memory in unit tests.
///
/// Storing photo blobs and RGBA previews in IndexedDB avoids `localStorage`'s
/// 5 MB synchronous string quota and requires zero mobile-only Flutter plugins.
abstract class WebBlobKvStore {
  Future<Uint8List?> getBytes(String storeName, String key);
  Future<void> putBytes(String storeName, String key, Uint8List value);
  Future<String?> getString(String storeName, String key);
  Future<void> putString(String storeName, String key, String value);
  Future<void> delete(String storeName, String key);
  Future<List<String>> listKeys(String storeName);
  Future<void> clearStore(String storeName);
}

/// Deterministic in-memory [WebBlobKvStore] for Dart VM unit tests and
/// non-Web fallbacks.
class InMemoryWebBlobKvStore implements WebBlobKvStore {
  final Map<String, Map<String, Uint8List>> _bytes = {};
  final Map<String, Map<String, String>> _strings = {};

  Map<String, Uint8List> _byteBucket(String storeName) =>
      _bytes.putIfAbsent(storeName, () => <String, Uint8List>{});

  Map<String, String> _stringBucket(String storeName) =>
      _strings.putIfAbsent(storeName, () => <String, String>{});

  @override
  Future<Uint8List?> getBytes(String storeName, String key) async {
    final value = _byteBucket(storeName)[key];
    return value == null ? null : Uint8List.fromList(value);
  }

  @override
  Future<void> putBytes(String storeName, String key, Uint8List value) async {
    _byteBucket(storeName)[key] = Uint8List.fromList(value);
  }

  @override
  Future<String?> getString(String storeName, String key) async =>
      _stringBucket(storeName)[key];

  @override
  Future<void> putString(String storeName, String key, String value) async {
    _stringBucket(storeName)[key] = value;
  }

  @override
  Future<void> delete(String storeName, String key) async {
    _byteBucket(storeName).remove(key);
    _stringBucket(storeName).remove(key);
  }

  @override
  Future<List<String>> listKeys(String storeName) async {
    final keys = <String>{
      ..._byteBucket(storeName).keys,
      ..._stringBucket(storeName).keys,
    };
    final sorted = keys.toList(growable: false)..sort();
    return sorted;
  }

  @override
  Future<void> clearStore(String storeName) async {
    _bytes.remove(storeName);
    _strings.remove(storeName);
  }
}

/// Returns the singleton platform [WebBlobKvStore] (IndexedDB on Web,
/// [InMemoryWebBlobKvStore] on non-Web).
WebBlobKvStore getPlatformWebBlobKvStore() => impl.getPlatformWebBlobKvStore();
