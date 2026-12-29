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

/// Thrown when an IndexedDB open, read, write, or transaction commit fails.
///
/// Distinguishes genuine storage/quota/browser failures from an absent key
/// (`null`) so callers never mistake a failed read for a clean first boot and
/// overwrite persisted user data.
class WebKvStorageException implements Exception {
  const WebKvStorageException({
    required this.operation,
    required this.storeName,
    required this.message,
  });

  final String operation;
  final String storeName;
  final String message;

  @override
  String toString() =>
      'WebKvStorageException($operation on $storeName): $message';
}

/// Mutation plan returned synchronously inside a single IndexedDB `readwrite`
/// transaction by [WebBlobKvStore.updateStringAtomic].
class WebKvAtomicMutation {
  const WebKvAtomicMutation({
    this.putStringValue,
    this.putBytesKey,
    this.putBytes,
    this.deleteKey,
    this.abort = false,
  });

  final String? putStringValue;
  final String? putBytesKey;
  final Uint8List? putBytes;
  final String? deleteKey;
  final bool abort;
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

  /// Atomically writes [bytes] at [bytesKey] and [stringValue] at [stringKey]
  /// within a single `readwrite` transaction so blob and manifest state cannot
  /// diverge across crashes or tab reloads.
  Future<void> putBytesAndString(
    String storeName, {
    required String bytesKey,
    required Uint8List bytes,
    required String stringKey,
    required String stringValue,
  });

  /// Atomically reads [key] and applies the [WebKvAtomicMutation] returned by
  /// [transform] inside a single `readwrite` transaction.
  ///
  /// IndexedDB serializes overlapping `readwrite` transactions on the same
  /// object store across all browser tabs, guaranteeing [transform] always
  /// observes the latest committed value before writing.
  Future<String?> updateStringAtomic(
    String storeName, {
    required String key,
    required WebKvAtomicMutation Function(String? current) transform,
  });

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
  Future<void> putBytesAndString(
    String storeName, {
    required String bytesKey,
    required Uint8List bytes,
    required String stringKey,
    required String stringValue,
  }) async {
    _byteBucket(storeName)[bytesKey] = Uint8List.fromList(bytes);
    _stringBucket(storeName)[stringKey] = stringValue;
  }

  @override
  Future<String?> updateStringAtomic(
    String storeName, {
    required String key,
    required WebKvAtomicMutation Function(String? current) transform,
  }) async {
    final current = _stringBucket(storeName)[key];
    final mutation = transform(current);
    if (mutation.abort) return current;
    if (mutation.putBytesKey != null && mutation.putBytes != null) {
      _byteBucket(storeName)[mutation.putBytesKey!] = Uint8List.fromList(
        mutation.putBytes!,
      );
    }
    if (mutation.deleteKey != null) {
      _byteBucket(storeName).remove(mutation.deleteKey!);
      _stringBucket(storeName).remove(mutation.deleteKey!);
    }
    if (mutation.putStringValue != null) {
      _stringBucket(storeName)[key] = mutation.putStringValue!;
      return mutation.putStringValue;
    }
    return current;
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
