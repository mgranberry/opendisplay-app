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
    this.onWriteError,
  }) : _kv = kvStore ?? getPlatformWebBlobKvStore();

  static const String _manifestKey = '__manifest_v1__';
  static const String _blobPrefix = 'blob:';

  final WebBlobKvStore _kv;
  final String storeName;
  final void Function(WebKvStorageException error)? onWriteError;
  final Map<String, _IndexedAssetEntry> _entries = {};
  final Map<String, Uint8List> _hotBytes = {};
  final Set<String> _preHydrateStagedIds = {};
  final Set<String> _preHydrateReleasedIds = {};
  Future<void> _pendingWrite = Future<void>.value();
  Future<void>? _hydrationFuture;
  bool _hydrated = false;
  int _manifestRevision = 0;
  WebKvStorageException? _lastStorageError;

  bool get isHydrated => _hydrated;
  int get manifestRevision => _manifestRevision;
  WebKvStorageException? get lastStorageError => _lastStorageError;

  /// Waits for all queued background IndexedDB writes to settle (useful in
  /// tests and before reload verification).
  Future<void> flush() => _pendingWrite;

  /// Hydrates the asset manifest from IndexedDB on startup / reload.
  ///
  /// Concurrent callers share a single in-flight hydration future. Any assets
  /// retained in memory before [hydrate] finishes are preserved and merged
  /// with the loaded manifest before flushing atomically. Storage/browser
  /// failures throw [WebKvStorageException] rather than pretending the store
  /// is empty.
  Future<void> hydrate() {
    if (_hydrated) return Future<void>.value();
    return _hydrationFuture ??= _hydrateInternal();
  }

  static ({int revision, Map<String, _IndexedAssetEntry> entries})
  _decodeManifest(String? raw) {
    final parsed = <String, _IndexedAssetEntry>{};
    var revision = 0;
    if (raw == null || raw.isEmpty) {
      return (revision: revision, entries: parsed);
    }
    try {
      final decoded = jsonDecode(raw);
      if (decoded is Map<String, dynamic>) {
        revision = (decoded['revision'] as num?)?.toInt() ?? 0;
        final assets = decoded['assets'];
        if (assets is Map<String, dynamic>) {
          for (final entry in assets.entries) {
            final id = entry.key;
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
            parsed[id] = _IndexedAssetEntry(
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
    } catch (_) {
      // Non-fatal: corrupt manifest JSON starts from staged in-memory state.
    }
    return (revision: revision, entries: parsed);
  }

  static String _encodeManifestMap(
    Map<String, _IndexedAssetEntry> entries, {
    required int revision,
  }) {
    final map = <String, dynamic>{};
    for (final e in entries.entries) {
      map[e.key] = {
        'mimeType': e.value.mimeType,
        'availability': e.value.availability.name,
        'ownerPlaylistIds': e.value.ownerPlaylistIds.toList(growable: false),
        'byteLength': e.value.byteLength,
        'renewableRef': e.value.renewableRef,
        'unavailableReason': e.value.unavailableReason,
      };
    }
    return jsonEncode({'version': 1, 'revision': revision, 'assets': map});
  }

  void _syncEntriesFromCommitted(Map<String, _IndexedAssetEntry> committed) {
    for (final e in committed.entries) {
      final local = _entries[e.key];
      if (local == null) {
        _entries[e.key] = e.value.copy();
      } else {
        local.ownerPlaylistIds
          ..clear()
          ..addAll(e.value.ownerPlaylistIds);
      }
    }
  }

  Future<void> _hydrateInternal() async {
    final String? raw;
    try {
      raw = await _kv.getString(storeName, _manifestKey);
    } on WebKvStorageException catch (err) {
      _lastStorageError = err;
      _hydrationFuture = null;
      rethrow;
    }

    final decoded = _decodeManifest(raw);
    _manifestRevision = decoded.revision;
    for (final entry in decoded.entries.entries) {
      final id = entry.key;
      if (_preHydrateReleasedIds.contains(id)) continue;
      final existing = _entries[id];
      if (existing != null) {
        existing.ownerPlaylistIds.addAll(entry.value.ownerPlaylistIds);
        continue;
      }
      _entries[id] = entry.value;
    }

    _hydrated = true;
    _lastStorageError = null;
    if (_preHydrateStagedIds.isNotEmpty || _preHydrateReleasedIds.isNotEmpty) {
      final stagedSnapshot = <String, _IndexedAssetEntry>{
        for (final id in _preHydrateStagedIds)
          if (_entries[id] != null) id: _entries[id]!.copy(),
      };
      final releasedIds = Set<String>.of(_preHydrateReleasedIds);
      _preHydrateStagedIds.clear();
      _preHydrateReleasedIds.clear();
      _enqueueWrite(() async {
        await _kv.updateStringAtomic(
          storeName,
          key: _manifestKey,
          transform: (currentRaw) {
            final latest = _decodeManifest(currentRaw);
            final merged = latest.entries;
            for (final id in releasedIds) {
              merged.remove(id);
            }
            for (final e in stagedSnapshot.entries) {
              final existing = merged[e.key];
              if (existing != null) {
                existing.ownerPlaylistIds.addAll(e.value.ownerPlaylistIds);
                existing.mimeType = e.value.mimeType;
                existing.byteLength = e.value.byteLength;
                existing.availability = e.value.availability;
                existing.unavailableReason = e.value.unavailableReason;
                existing.renewableRef =
                    e.value.renewableRef ?? existing.renewableRef;
              } else {
                merged[e.key] = e.value.copy();
              }
            }
            final nextRev = latest.revision + 1;
            _manifestRevision = nextRev;
            _syncEntriesFromCommitted(merged);
            return WebKvAtomicMutation(
              putStringValue: _encodeManifestMap(merged, revision: nextRev),
            );
          },
        );
      });
    }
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
    if (!_hydrated) {
      // Stage pre-hydration retains: persist only the blob so we never
      // overwrite the persisted manifest before hydrate() merges it.
      _preHydrateStagedIds.add(assetId);
      _preHydrateReleasedIds.remove(assetId);
      _enqueueWrite(
        () => _kv.putBytes(storeName, '$_blobPrefix$assetId', copy),
      );
    } else {
      _enqueueWrite(() async {
        await _kv.updateStringAtomic(
          storeName,
          key: _manifestKey,
          transform: (currentRaw) {
            final latest = _decodeManifest(currentRaw);
            final merged = latest.entries;
            final remote = merged[assetId];
            if (remote != null) {
              remote.ownerPlaylistIds.add(playlistId);
              remote.mimeType = mimeType;
              remote.byteLength = copy.length;
              remote.availability = AssetAvailability.available;
              remote.unavailableReason = null;
              remote.renewableRef = renewableRef ?? remote.renewableRef;
            } else {
              merged[assetId] = _IndexedAssetEntry(
                assetId: assetId,
                mimeType: mimeType,
                availability: AssetAvailability.available,
                ownerPlaylistIds: {playlistId},
                byteLength: copy.length,
                renewableRef: renewableRef,
              );
            }
            final nextRev = latest.revision + 1;
            _manifestRevision = nextRev;
            _syncEntriesFromCommitted(merged);
            return WebKvAtomicMutation(
              putBytesKey: '$_blobPrefix$assetId',
              putBytes: copy,
              putStringValue: _encodeManifestMap(merged, revision: nextRev),
            );
          },
        );
      });
    }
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
    if (!_hydrated) {
      if (purged) {
        _preHydrateStagedIds.remove(assetId);
        _preHydrateReleasedIds.add(assetId);
        _enqueueWrite(() => _kv.delete(storeName, '$_blobPrefix$assetId'));
      }
      return purged;
    }
    _enqueueWrite(() async {
      await _kv.updateStringAtomic(
        storeName,
        key: _manifestKey,
        transform: (currentRaw) {
          final latest = _decodeManifest(currentRaw);
          final merged = latest.entries;
          final remote = merged[assetId];
          var deleteBlob = false;
          if (remote != null) {
            remote.ownerPlaylistIds.remove(playlistId);
            if (remote.ownerPlaylistIds.isEmpty) {
              merged.remove(assetId);
              deleteBlob = true;
            }
          }
          final nextRev = latest.revision + 1;
          _manifestRevision = nextRev;
          _syncEntriesFromCommitted(merged);
          return WebKvAtomicMutation(
            deleteKey: deleteBlob ? '$_blobPrefix$assetId' : null,
            putStringValue: _encodeManifestMap(merged, revision: nextRev),
          );
        },
      );
    });
    return purged;
  }

  @override
  List<String> get retainedAssetIds => List.unmodifiable(_entries.keys);

  void _enqueueWrite(Future<void> Function() op) {
    _pendingWrite = _pendingWrite.then((_) async {
      try {
        await op();
      } on WebKvStorageException catch (err) {
        _lastStorageError = err;
        onWriteError?.call(err);
      } catch (_) {
        // Best-effort persistence: in-memory state remains authoritative for
        // the active session even if IndexedDB quota is exceeded.
      }
    });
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

  _IndexedAssetEntry copy() => _IndexedAssetEntry(
    assetId: assetId,
    mimeType: mimeType,
    availability: availability,
    ownerPlaylistIds: Set<String>.of(ownerPlaylistIds),
    byteLength: byteLength,
    renewableRef: renewableRef,
    unavailableReason: unavailableReason,
  );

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
/// IndexedDB and writes through every [save] call inside a single `readwrite`
/// IndexedDB transaction with revision-checked merging so concurrent browser
/// tabs never silently overwrite each other's committed playlists.
class IndexedDbPlaylistStateStore implements PlaylistStateStore {
  IndexedDbPlaylistStateStore({
    WebBlobKvStore? kvStore,
    this.storeName = StudioWebObjectStores.playlistSnapshots,
    this.snapshotKey = 'playlist_schedule_v1',
    this.onWriteError,
    this.onMergedSnapshot,
  }) : _kv = kvStore ?? getPlatformWebBlobKvStore();

  static const int _maxTombstones = 256;

  final WebBlobKvStore _kv;
  final String storeName;
  final String snapshotKey;
  final void Function(WebKvStorageException error)? onWriteError;

  /// Invoked after an atomic save merges concurrent changes from another tab,
  /// allowing the live [PlaylistRuntime] scheduler to reload the merged state
  /// immediately so subsequent local edits never overwrite remote additions or
  /// resurrect remote deletions (`FE-1/2`).
  final void Function(PlaylistSchedulerSnapshot merged)? onMergedSnapshot;

  String? _cachedJson;
  PlaylistSchedulerSnapshot? _lastCommittedSnapshot;
  PlaylistSchedulerSnapshot? _pendingPreHydrateSnapshot;
  Future<void> _pendingWrite = Future<void>.value();
  Future<PlaylistSchedulerSnapshot?>? _hydrationFuture;
  bool _hydrated = false;
  int _revision = 0;
  int _schedulerRevision = 0;
  Map<String, int> _deletedPlaylistRevisions = const {};
  WebKvStorageException? _lastStorageError;

  bool get isHydrated => _hydrated;
  int get revision => _revision;
  WebKvStorageException? get lastStorageError => _lastStorageError;

  Future<void> flush() => _pendingWrite;

  static ({
    int revision,
    PlaylistSchedulerSnapshot? snapshot,
    Map<String, int> deletedPlaylistRevisions,
  })
  _decodeSnapshotWithRevision(String? raw) {
    if (raw == null || raw.trim().isEmpty) {
      return (revision: 0, snapshot: null, deletedPlaylistRevisions: const {});
    }
    try {
      final decoded = jsonDecode(raw);
      if (decoded is! Map<String, Object?>) {
        return (
          revision: 0,
          snapshot: null,
          deletedPlaylistRevisions: const {},
        );
      }
      final rev = (decoded['revision'] as num?)?.toInt() ?? 0;
      final tombstones = <String, int>{};
      final rawTombstones = decoded['deletedPlaylistRevisions'];
      if (rawTombstones is Map) {
        for (final entry in rawTombstones.entries) {
          final id = entry.key.toString();
          final delRev = (entry.value as num?)?.toInt();
          if (id.isNotEmpty && delRev != null && delRev > 0) {
            tombstones[id] = delRev;
          }
        }
      }
      return (
        revision: rev,
        snapshot: PlaylistSchedulerSnapshot.fromJson(decoded),
        deletedPlaylistRevisions: tombstones,
      );
    } catch (_) {
      return (revision: 0, snapshot: null, deletedPlaylistRevisions: const {});
    }
  }

  static Map<String, int> _pruneTombstones(Map<String, int> tombstones) {
    if (tombstones.length <= _maxTombstones) {
      return Map<String, int>.unmodifiable(tombstones);
    }
    final sorted = tombstones.entries.toList()
      ..sort((a, b) => b.value.compareTo(a.value));
    return Map<String, int>.unmodifiable({
      for (final entry in sorted.take(_maxTombstones)) entry.key: entry.value,
    });
  }

  static String _encodeSnapshotWithRevision(
    PlaylistSchedulerSnapshot snapshot, {
    required int revision,
    required Map<String, int> deletedPlaylistRevisions,
  }) {
    final map = snapshot.toJson();
    map['revision'] = revision;
    if (deletedPlaylistRevisions.isNotEmpty) {
      map['deletedPlaylistRevisions'] = deletedPlaylistRevisions;
    }
    return jsonEncode(map);
  }

  static bool _playlistEquals(PlaylistDefinition? a, PlaylistDefinition? b) {
    if (identical(a, b)) return true;
    if (a == null || b == null) return false;
    return jsonEncode(a.toJson()) == jsonEncode(b.toJson());
  }

  static ({
    PlaylistSchedulerSnapshot snapshot,
    Map<String, int> deletedPlaylistRevisions,
  })
  _mergeSnapshots({
    required PlaylistSchedulerSnapshot committed,
    required Map<String, int> committedTombstones,
    required PlaylistSchedulerSnapshot local,
    required PlaylistSchedulerSnapshot? base,
    required int baseRevision,
    required int nextRevision,
  }) {
    final mergedPlaylists = Map<String, PlaylistDefinition>.of(
      committed.playlists,
    );
    final mergedTombstones = Map<String, int>.of(committedTombstones);

    // 1) Remove playlists explicitly deleted by this tab relative to base and
    //    record tombstones so other stale tabs never resurrect them.
    if (base != null) {
      for (final id in base.playlists.keys) {
        if (!local.playlists.containsKey(id)) {
          mergedPlaylists.remove(id);
          mergedTombstones[id] = nextRevision;
        }
      }
    }

    // 2) Apply playlists added or modified by this tab.
    //    - If a playlist existed in `base` and is absent from `committed` (or
    //      has a tombstone newer than `baseRevision`), another tab deleted it:
    //      deletion wins and we MUST NOT resurrect it.
    //    - If another tab also modified the same playlist ID, union newly added
    //      asset IDs so neither tab's committed assets are silently dropped.
    for (final entry in local.playlists.entries) {
      final id = entry.key;
      final localPl = entry.value;
      final basePl = base?.playlists[id];
      final committedPl = committed.playlists[id];
      final remoteDeletedAfterBase = (mergedTombstones[id] ?? 0) > baseRevision;

      if (basePl != null) {
        // Existed before this tab's edit.
        if (committedPl == null || remoteDeletedAfterBase) {
          // Remotely deleted by another tab: do NOT resurrect.
          mergedPlaylists.remove(id);
          continue;
        }
        final localChanged = !_playlistEquals(localPl, basePl);
        if (!localChanged) {
          mergedPlaylists[id] = committedPl;
          continue;
        }
        if (!_playlistEquals(committedPl, basePl)) {
          final baseAssets = basePl.assetIds.toSet();
          final remoteAddedAssets = [
            for (final assetId in committedPl.assetIds)
              if (!baseAssets.contains(assetId) &&
                  !localPl.assetIds.contains(assetId))
                assetId,
          ];
          mergedPlaylists[id] = remoteAddedAssets.isEmpty
              ? localPl
              : localPl.copyWith(
                  assetIds: [...localPl.assetIds, ...remoteAddedAssets],
                );
        } else {
          mergedPlaylists[id] = localPl;
        }
      } else {
        // Newly created by this tab relative to base.
        if (remoteDeletedAfterBase) {
          continue;
        }
        mergedTombstones.remove(id);
        mergedPlaylists[id] = localPl;
      }
    }

    // Remove lanes belonging to playlists that were deleted in the merged view.
    final mergedLanes = Map<String, ScheduleLaneState>.of(committed.lanes);
    for (final entry in local.lanes.entries) {
      if (mergedPlaylists.containsKey(entry.value.playlistId)) {
        mergedLanes[entry.key] = entry.value;
      }
    }
    mergedLanes.removeWhere(
      (_, lane) => !mergedPlaylists.containsKey(lane.playlistId),
    );

    return (
      snapshot: PlaylistSchedulerSnapshot(
        schemaVersion: local.schemaVersion,
        nextSlotId: committed.nextSlotId > local.nextSlotId
            ? committed.nextSlotId
            : local.nextSlotId,
        nextAttemptId: committed.nextAttemptId > local.nextAttemptId
            ? committed.nextAttemptId
            : local.nextAttemptId,
        lanes: Map.unmodifiable(mergedLanes),
        playlists: Map.unmodifiable(mergedPlaylists),
      ),
      deletedPlaylistRevisions: _pruneTombstones(mergedTombstones),
    );
  }

  void _enqueueAtomicSave(
    PlaylistSchedulerSnapshot snapshot,
    PlaylistSchedulerSnapshot? baseSnapshot,
    int baseRevision,
  ) {
    _pendingWrite = _pendingWrite.then((_) async {
      PlaylistSchedulerSnapshot? mergedToNotify;
      try {
        await _kv.updateStringAtomic(
          storeName,
          key: snapshotKey,
          transform: (currentRaw) {
            final latest = _decodeSnapshotWithRevision(currentRaw);
            final committed = latest.snapshot;
            final nextRev = latest.revision + 1;
            final PlaylistSchedulerSnapshot toWrite;
            final Map<String, int> nextTombstones;
            final bool didMerge;

            if (committed != null && latest.revision > baseRevision) {
              final merged = _mergeSnapshots(
                committed: committed,
                committedTombstones: latest.deletedPlaylistRevisions,
                local: snapshot,
                base: baseSnapshot ?? _lastCommittedSnapshot,
                baseRevision: baseRevision,
                nextRevision: nextRev,
              );
              toWrite = merged.snapshot;
              nextTombstones = merged.deletedPlaylistRevisions;
              didMerge = true;
            } else {
              final tombstones = Map<String, int>.of(
                latest.deletedPlaylistRevisions,
              );
              final effectiveBase = baseSnapshot ?? _lastCommittedSnapshot;
              if (effectiveBase != null) {
                for (final id in effectiveBase.playlists.keys) {
                  if (!snapshot.playlists.containsKey(id)) {
                    tombstones[id] = nextRev;
                  }
                }
              }
              for (final id in snapshot.playlists.keys) {
                if (effectiveBase == null ||
                    !effectiveBase.playlists.containsKey(id)) {
                  tombstones.remove(id);
                }
              }
              toWrite = snapshot;
              nextTombstones = _pruneTombstones(tombstones);
              didMerge = false;
            }

            final encoded = _encodeSnapshotWithRevision(
              toWrite,
              revision: nextRev,
              deletedPlaylistRevisions: nextTombstones,
            );
            _revision = nextRev;
            _lastCommittedSnapshot = toWrite;
            _deletedPlaylistRevisions = nextTombstones;
            _cachedJson = encoded;
            if (!didMerge) {
              _schedulerRevision = nextRev;
            } else {
              mergedToNotify = toWrite;
            }
            return WebKvAtomicMutation(putStringValue: encoded);
          },
        );
      } on WebKvStorageException catch (err) {
        _lastStorageError = err;
        onWriteError?.call(err);
      } catch (_) {}

      final merged = mergedToNotify;
      if (merged != null) {
        onMergedSnapshot?.call(merged);
      }
    });
  }

  /// Hydrates the persisted snapshot from IndexedDB.
  ///
  /// Concurrent callers share a single in-flight future. Storage/browser read
  /// errors throw [WebKvStorageException] rather than returning `null`, so
  /// callers never mistake an unreadable store for a clean first boot.
  Future<PlaylistSchedulerSnapshot?> hydrate() {
    if (_hydrated) return Future<PlaylistSchedulerSnapshot?>.value(load());
    return _hydrationFuture ??= _hydrateInternal();
  }

  Future<PlaylistSchedulerSnapshot?> _hydrateInternal() async {
    final String? raw;
    try {
      raw = await _kv.getString(storeName, snapshotKey);
    } on WebKvStorageException catch (err) {
      _lastStorageError = err;
      _hydrationFuture = null;
      rethrow;
    }

    final decoded = _decodeSnapshotWithRevision(raw);
    if (decoded.snapshot != null) {
      // Persisted IndexedDB state is authoritative over any empty default
      // snapshot generated before hydration completed; callers merge any
      // pre-hydration user edits after reloadFromStore().
      _cachedJson = raw;
      _revision = decoded.revision;
      _schedulerRevision = decoded.revision;
      _lastCommittedSnapshot = decoded.snapshot;
      _deletedPlaylistRevisions = decoded.deletedPlaylistRevisions;
      _pendingPreHydrateSnapshot = null;
      _hydrated = true;
      _lastStorageError = null;
      return decoded.snapshot;
    }
    _hydrated = true;
    _lastStorageError = null;
    final pending = _pendingPreHydrateSnapshot;
    _pendingPreHydrateSnapshot = null;
    if (pending != null) {
      _enqueueAtomicSave(pending, null, 0);
    }
    return null;
  }

  @override
  void save(PlaylistSchedulerSnapshot snapshot) {
    final base = _lastCommittedSnapshot;
    final baseRevision = _schedulerRevision;
    _cachedJson = _encodeSnapshotWithRevision(
      snapshot,
      revision: _revision,
      deletedPlaylistRevisions: _deletedPlaylistRevisions,
    );
    if (!_hydrated) {
      // Buffer pre-hydration saves so an early ensureRuntime() default
      // playlist cannot clobber a persisted IndexedDB snapshot before
      // hydrate() reads it.
      _pendingPreHydrateSnapshot = snapshot;
      return;
    }
    _enqueueAtomicSave(snapshot, base, baseRevision);
  }

  @override
  PlaylistSchedulerSnapshot? load() {
    final raw = _cachedJson;
    if (raw == null || raw.trim().isEmpty) return null;
    try {
      final decoded = PlaylistSchedulerSnapshot.decodeJson(raw);
      _schedulerRevision = _revision;
      return decoded;
    } catch (_) {
      return null;
    }
  }
}
