import 'dart:async';
import 'dart:convert';
import 'dart:typed_data';

import '../platform/web_indexed_db.dart';
import 'gallery_asset_store.dart';
import 'playlist_models.dart';
import 'playlist_transport.dart';

/// IndexedDB-backed [GalleryAssetStore] for Web Studio (`OD-202`).
///
/// Stores raw binary image blobs in IndexedDB (`gallery_assets` object store)
/// rather than `localStorage`, avoiding the 5 MB synchronous string quota while
/// preserving [GalleryAssetStore]'s synchronous `retainBytes` / `releaseReference`
/// contract via a hydrated in-memory index and write-through persistence.
class IndexedDbGalleryAssetStore implements GalleryAssetStore {
  IndexedDbGalleryAssetStore({
    WebBlobKvStore? kvStore,
    this.storeName = StudioWebObjectStores.galleryAssets,
  }) : _kv = kvStore ?? getPlatformWebBlobKvStore();

  static const String _manifestKey = '__manifest_v1__';
  static const String _blobPrefix = 'blob:';

  final WebBlobKvStore _kv;
  final String storeName;
  final Map<String, _IndexedAssetEntry> _entries = {};
  final Map<String, Uint8List> _hotBytes = {};
  Future<void> _pendingWrite = Future<void>.value();
  bool _hydrated = false;

  bool get isHydrated => _hydrated;

  /// Waits for all queued background IndexedDB writes to settle (useful in
  /// tests and before reload verification).
  Future<void> flush() => _pendingWrite;

  /// Hydrates the asset manifest from IndexedDB on startup / reload.
  ///
  /// Any assets retained in memory before [hydrate] finishes are preserved and
  /// merged into the hydrated index.
  Future<void> hydrate() async {
    try {
      final raw = await _kv.getString(storeName, _manifestKey);
      if (raw != null && raw.isNotEmpty) {
        final decoded = jsonDecode(raw);
        if (decoded is Map<String, dynamic>) {
          final assets = decoded['assets'];
          if (assets is Map<String, dynamic>) {
            for (final entry in assets.entries) {
              final id = entry.key;
              if (_entries.containsKey(id)) continue;
              final meta = entry.value;
              if (meta is! Map<String, dynamic>) continue;
              final owners =
                  (meta['ownerPlaylistIds'] as List<dynamic>? ?? const [])
                      .whereType<String>()
                      .toSet();
              final availName = meta['availability'] as String? ?? 'available';
              final availability = AssetAvailability.values.firstWhere(
                (a) => a.name == availName,
                orElse: () => AssetAvailability.available,
              );
              _entries[id] = _IndexedAssetEntry(
                assetId: id,
                mimeType: meta['mimeType'] as String? ?? 'image/png',
                availability: availability,
                ownerPlaylistIds: owners,
                byteLength: (meta['byteLength'] as num?)?.toInt() ?? 0,
                renewableRef: meta['renewableRef'] as String?,
                unavailableReason: meta['unavailableReason'] as String?,
              );
            }
          }
        }
      }
    } catch (_) {
      // Non-fatal: corrupted or unavailable IndexedDB starts clean.
    }
    _hydrated = true;
  }

  @override
  GalleryAssetRecord retainBytes({
    required String assetId,
    required Uint8List bytes,
    required String playlistId,
    String mimeType = 'image/png',
    String? renewableRef,
  }) {
    final copy = Uint8List.fromList(bytes);
    _hotBytes[assetId] = copy;
    final existing = _entries[assetId];
    if (existing != null) {
      existing.ownerPlaylistIds.add(playlistId);
      existing.mimeType = mimeType;
      existing.byteLength = copy.length;
      existing.availability = AssetAvailability.available;
      existing.unavailableReason = null;
      existing.renewableRef = renewableRef ?? existing.renewableRef;
    } else {
      _entries[assetId] = _IndexedAssetEntry(
        assetId: assetId,
        mimeType: mimeType,
        availability: AssetAvailability.available,
        ownerPlaylistIds: {playlistId},
        byteLength: copy.length,
        renewableRef: renewableRef,
      );
    }
    final manifestJson = _encodeManifest();
    _enqueueWrite(() async {
      await _kv.putBytes(storeName, '$_blobPrefix$assetId', copy);
      await _kv.putString(storeName, _manifestKey, manifestJson);
    });
    return _entries[assetId]!.toRecord();
  }

  @override
  Future<AssetLoadResult> loadAsset(String assetId) async {
    final entry = _entries[assetId];
    if (entry == null) {
      return AssetLoadResult.unavailable(
        assetId: assetId,
        availability: AssetAvailability.missing,
        reason: 'Asset "$assetId" not found in IndexedDB gallery store',
      );
    }
    if (entry.availability != AssetAvailability.available) {
      return AssetLoadResult.unavailable(
        assetId: assetId,
        availability: entry.availability,
        reason:
            entry.unavailableReason ??
            'Asset "$assetId" is ${entry.availability.name}',
      );
    }
    final hot = _hotBytes[assetId];
    if (hot != null) {
      return AssetLoadResult.available(assetId: assetId, bytes: hot);
    }
    try {
      final persisted = await _kv.getBytes(storeName, '$_blobPrefix$assetId');
      if (persisted == null || persisted.isEmpty) {
        entry.availability = AssetAvailability.missing;
        entry.unavailableReason = 'Asset "$assetId" blob missing in IndexedDB';
        return AssetLoadResult.unavailable(
          assetId: assetId,
          availability: AssetAvailability.missing,
          reason: entry.unavailableReason!,
        );
      }
      _hotBytes[assetId] = persisted;
      return AssetLoadResult.available(assetId: assetId, bytes: persisted);
    } catch (err) {
      return AssetLoadResult.unavailable(
        assetId: assetId,
        availability: AssetAvailability.missing,
        reason: 'Failed to read asset "$assetId" from IndexedDB: $err',
      );
    }
  }

  @override
  AssetAvailability availabilityOf(String assetId) =>
      _entries[assetId]?.availability ?? AssetAvailability.missing;

  @override
  bool releaseReference({required String assetId, required String playlistId}) {
    final entry = _entries[assetId];
    if (entry == null) return false;
    entry.ownerPlaylistIds.remove(playlistId);
    final purged = entry.ownerPlaylistIds.isEmpty;
    if (purged) {
      _entries.remove(assetId);
      _hotBytes.remove(assetId);
    }
    final manifestJson = _encodeManifest();
    _enqueueWrite(() async {
      if (purged) {
        await _kv.delete(storeName, '$_blobPrefix$assetId');
      }
      await _kv.putString(storeName, _manifestKey, manifestJson);
    });
    return purged;
  }

  @override
  List<String> get retainedAssetIds => List.unmodifiable(_entries.keys);

  void _enqueueWrite(Future<void> Function() op) {
    _pendingWrite = _pendingWrite.then((_) async {
      try {
        await op();
      } catch (_) {
        // Best-effort persistence: in-memory state remains authoritative for
        // the active session even if IndexedDB quota is exceeded.
      }
    });
  }

  String _encodeManifest() {
    final map = <String, dynamic>{};
    for (final e in _entries.entries) {
      map[e.key] = {
        'mimeType': e.value.mimeType,
        'availability': e.value.availability.name,
        'ownerPlaylistIds': e.value.ownerPlaylistIds.toList(growable: false),
        'byteLength': e.value.byteLength,
        'renewableRef': e.value.renewableRef,
        'unavailableReason': e.value.unavailableReason,
      };
    }
    return jsonEncode({'version': 1, 'assets': map});
  }
}

class _IndexedAssetEntry {
  _IndexedAssetEntry({
    required this.assetId,
    required this.mimeType,
    required this.availability,
    required this.ownerPlaylistIds,
    required this.byteLength,
    this.renewableRef,
    this.unavailableReason,
  });

  final String assetId;
  String mimeType;
  AssetAvailability availability;
  final Set<String> ownerPlaylistIds;
  int byteLength;
  String? renewableRef;
  String? unavailableReason;

  GalleryAssetRecord toRecord() => GalleryAssetRecord(
    assetId: assetId,
    mimeType: mimeType,
    availability: availability,
    ownerPlaylistIds: Set.unmodifiable(ownerPlaylistIds),
    renewableRef: renewableRef,
    byteLength: byteLength,
    unavailableReason: unavailableReason,
  );
}

/// IndexedDB-backed [PlaylistStateStore] for Web Studio (`OD-202`).
///
/// Hydrates the persisted [PlaylistSchedulerSnapshot] asynchronously from
/// IndexedDB and writes through every [save] call so playlists, intervals, and
/// playback positions survive browser reloads.
class IndexedDbPlaylistStateStore implements PlaylistStateStore {
  IndexedDbPlaylistStateStore({
    WebBlobKvStore? kvStore,
    this.storeName = StudioWebObjectStores.playlistSnapshots,
    this.snapshotKey = 'playlist_schedule_v1',
  }) : _kv = kvStore ?? getPlatformWebBlobKvStore();

  final WebBlobKvStore _kv;
  final String storeName;
  final String snapshotKey;
  String? _cachedJson;
  String? _pendingPreHydrateJson;
  Future<void> _pendingWrite = Future<void>.value();
  bool _hydrated = false;

  bool get isHydrated => _hydrated;

  Future<void> flush() => _pendingWrite;

  void _enqueuePut(String encoded) {
    _pendingWrite = _pendingWrite.then((_) async {
      try {
        await _kv.putString(storeName, snapshotKey, encoded);
      } catch (_) {}
    });
  }

  Future<PlaylistSchedulerSnapshot?> hydrate() async {
    try {
      final raw = await _kv.getString(storeName, snapshotKey);
      if (raw != null && raw.trim().isNotEmpty) {
        final decoded = PlaylistSchedulerSnapshot.decodeJson(raw);
        // Persisted IndexedDB state is authoritative over any empty default
        // snapshot generated before hydration completed; callers merge any
        // pre-hydration user edits after reloadFromStore().
        _cachedJson = raw;
        _pendingPreHydrateJson = null;
        _hydrated = true;
        return decoded;
      }
    } catch (_) {
      // Ignore corrupt/unreadable snapshot and allow clean start.
    }
    _hydrated = true;
    final pending = _pendingPreHydrateJson;
    _pendingPreHydrateJson = null;
    if (pending != null) {
      _enqueuePut(pending);
    }
    return null;
  }

  @override
  void save(PlaylistSchedulerSnapshot snapshot) {
    final encoded = snapshot.encodeJson();
    _cachedJson = encoded;
    if (!_hydrated) {
      // Buffer pre-hydration saves so an early ensureRuntime() default
      // playlist cannot clobber a persisted IndexedDB snapshot before
      // hydrate() reads it.
      _pendingPreHydrateJson = encoded;
      return;
    }
    _enqueuePut(encoded);
  }

  @override
  PlaylistSchedulerSnapshot? load() {
    final raw = _cachedJson;
    if (raw == null || raw.trim().isEmpty) return null;
    try {
      return PlaylistSchedulerSnapshot.decodeJson(raw);
    } catch (_) {
      return null;
    }
  }
}
