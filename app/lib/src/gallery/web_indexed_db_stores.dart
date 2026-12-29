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
    int Function()? clockMs,
  }) : _kv = kvStore ?? getPlatformWebBlobKvStore(),
       _clockMs = clockMs ?? (() => DateTime.now().millisecondsSinceEpoch);

  static const int _maxTombstones = 256;
  static const int _maxDeletedAssetsPerPlaylist = 512;

  final WebBlobKvStore _kv;
  final String storeName;
  final String snapshotKey;
  final void Function(WebKvStorageException error)? onWriteError;
  final int Function() _clockMs;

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
  int _mergeGeneration = 0;
  int _lastClockMs = 0;
  Map<String, int> _deletedPlaylistRevisions = const {};
  Map<String, int> _playlistUpdatedAtMs = const {};
  Map<String, int> _laneUpdatedAtMs = const {};
  Map<String, Map<String, int>> _deletedAssetTimestamps = const {};
  WebKvStorageException? _lastStorageError;

  bool get isHydrated => _hydrated;
  int get revision => _revision;
  WebKvStorageException? get lastStorageError => _lastStorageError;

  Future<void> flush() => _pendingWrite;

  int _nextTimestampMs([int minAfter = 0]) {
    final now = _clockMs();
    final floor = _lastClockMs > minAfter ? _lastClockMs : minAfter;
    final next = now > floor ? now : floor + 1;
    _lastClockMs = next;
    return next;
  }

  static Map<String, int> _decodeIntMap(Object? raw) {
    final out = <String, int>{};
    if (raw is Map) {
      for (final entry in raw.entries) {
        final key = entry.key.toString();
        final value = (entry.value as num?)?.toInt();
        if (key.isNotEmpty && value != null && value > 0) {
          out[key] = value;
        }
      }
    }
    return out;
  }

  static Map<String, Map<String, int>> _decodeNestedIntMap(Object? raw) {
    final out = <String, Map<String, int>>{};
    if (raw is Map) {
      for (final entry in raw.entries) {
        final outerKey = entry.key.toString();
        if (outerKey.isEmpty) continue;
        final inner = _decodeIntMap(entry.value);
        if (inner.isNotEmpty) {
          out[outerKey] = inner;
        }
      }
    }
    return out;
  }

  static ({
    int revision,
    PlaylistSchedulerSnapshot? snapshot,
    Map<String, int> deletedPlaylistRevisions,
    Map<String, int> playlistUpdatedAtMs,
    Map<String, int> laneUpdatedAtMs,
    Map<String, Map<String, int>> deletedAssetTimestamps,
  })
  _decodeSnapshotWithRevision(String? raw) {
    if (raw == null || raw.trim().isEmpty) {
      return (
        revision: 0,
        snapshot: null,
        deletedPlaylistRevisions: const {},
        playlistUpdatedAtMs: const {},
        laneUpdatedAtMs: const {},
        deletedAssetTimestamps: const {},
      );
    }
    try {
      final decoded = jsonDecode(raw);
      if (decoded is! Map<String, Object?>) {
        return (
          revision: 0,
          snapshot: null,
          deletedPlaylistRevisions: const {},
          playlistUpdatedAtMs: const {},
          laneUpdatedAtMs: const {},
          deletedAssetTimestamps: const {},
        );
      }
      final rev = (decoded['revision'] as num?)?.toInt() ?? 0;
      return (
        revision: rev,
        snapshot: PlaylistSchedulerSnapshot.fromJson(decoded),
        deletedPlaylistRevisions: _decodeIntMap(
          decoded['deletedPlaylistRevisions'],
        ),
        playlistUpdatedAtMs: _decodeIntMap(decoded['playlistUpdatedAtMs']),
        laneUpdatedAtMs: _decodeIntMap(decoded['laneUpdatedAtMs']),
        deletedAssetTimestamps: _decodeNestedIntMap(
          decoded['deletedAssetTimestamps'],
        ),
      );
    } catch (_) {
      return (
        revision: 0,
        snapshot: null,
        deletedPlaylistRevisions: const {},
        playlistUpdatedAtMs: const {},
        laneUpdatedAtMs: const {},
        deletedAssetTimestamps: const {},
      );
    }
  }

  static Map<String, int> _pruneTombstones(
    Map<String, int> tombstones, {
    int maxEntries = _maxTombstones,
  }) {
    if (tombstones.length <= maxEntries) {
      return Map<String, int>.unmodifiable(tombstones);
    }
    final sorted = tombstones.entries.toList()
      ..sort((a, b) => b.value.compareTo(a.value));
    return Map<String, int>.unmodifiable({
      for (final entry in sorted.take(maxEntries)) entry.key: entry.value,
    });
  }

  static Map<String, Map<String, int>> _pruneDeletedAssetTimestamps(
    Map<String, Map<String, int>> byPlaylist,
    Set<String> livePlaylistIds,
  ) {
    final out = <String, Map<String, int>>{};
    for (final entry in byPlaylist.entries) {
      if (!livePlaylistIds.contains(entry.key) || entry.value.isEmpty) continue;
      out[entry.key] = _pruneTombstones(
        entry.value,
        maxEntries: _maxDeletedAssetsPerPlaylist,
      );
    }
    return Map<String, Map<String, int>>.unmodifiable(out);
  }

  static String _encodeSnapshotWithRevision(
    PlaylistSchedulerSnapshot snapshot, {
    required int revision,
    required Map<String, int> deletedPlaylistRevisions,
    required Map<String, int> playlistUpdatedAtMs,
    required Map<String, int> laneUpdatedAtMs,
    required Map<String, Map<String, int>> deletedAssetTimestamps,
  }) {
    final map = snapshot.toJson();
    map['revision'] = revision;
    if (deletedPlaylistRevisions.isNotEmpty) {
      map['deletedPlaylistRevisions'] = deletedPlaylistRevisions;
    }
    if (playlistUpdatedAtMs.isNotEmpty) {
      map['playlistUpdatedAtMs'] = playlistUpdatedAtMs;
    }
    if (laneUpdatedAtMs.isNotEmpty) {
      map['laneUpdatedAtMs'] = laneUpdatedAtMs;
    }
    if (deletedAssetTimestamps.isNotEmpty) {
      map['deletedAssetTimestamps'] = deletedAssetTimestamps;
    }
    return jsonEncode(map);
  }

  static bool _playlistEquals(PlaylistDefinition? a, PlaylistDefinition? b) {
    if (identical(a, b)) return true;
    if (a == null || b == null) return false;
    return jsonEncode(a.toJson()) == jsonEncode(b.toJson());
  }

  static bool _laneEquals(ScheduleLaneState? a, ScheduleLaneState? b) {
    if (identical(a, b)) return true;
    if (a == null || b == null) return false;
    return jsonEncode(a.toJson()) == jsonEncode(b.toJson());
  }

  static bool _jsonEquals(Object? a, Object? b) =>
      jsonEncode(a) == jsonEncode(b);

  static T _pickThreeWayField<T>({
    required T base,
    required T committed,
    required T local,
    required int committedTs,
    required int localTs,
    required bool Function(T a, T b) equals,
  }) {
    final localChanged = !equals(local, base);
    final remoteChanged = !equals(committed, base);
    if (!localChanged) return committed;
    if (!remoteChanged) return local;
    return localTs >= committedTs ? local : committed;
  }

  static PlaylistDefinition _mergePlaylistDefinitions({
    required PlaylistDefinition basePl,
    required PlaylistDefinition committedPl,
    required PlaylistDefinition localPl,
    required int committedTs,
    required int localTs,
    required Map<String, int> deletedAssetTs,
  }) {
    // 1) Merge asset lists using base diff + per-asset tombstones so neither
    //    remote asset removals nor remote asset additions are lost.
    final baseAssets = basePl.assetIds.toSet();
    final localAssetSet = localPl.assetIds.toSet();
    final localRemoved = <String>{
      for (final assetId in baseAssets)
        if (!localAssetSet.contains(assetId)) assetId,
    };
    for (final removedId in localRemoved) {
      final prev = deletedAssetTs[removedId] ?? 0;
      if (localTs > prev) {
        deletedAssetTs[removedId] = localTs;
      }
    }

    final localAdded = <String>[
      for (final assetId in localPl.assetIds)
        if (!baseAssets.contains(assetId)) assetId,
    ];
    for (final addedId in localAdded) {
      final delTs = deletedAssetTs[addedId] ?? 0;
      if (localTs > delTs) {
        deletedAssetTs.remove(addedId);
      }
    }

    final mergedAssetIds = <String>[];
    final seenAssets = <String>{};
    for (final assetId in committedPl.assetIds) {
      if (localRemoved.contains(assetId)) continue;
      if (seenAssets.add(assetId)) {
        mergedAssetIds.add(assetId);
      }
    }
    for (final assetId in localAdded) {
      final delTs = deletedAssetTs[assetId] ?? 0;
      if (delTs > localTs) continue;
      if (seenAssets.add(assetId)) {
        mergedAssetIds.add(assetId);
      }
    }

    // 2) Merge independent playlist settings field-by-field with timestamp
    //    tie-breaking when both tabs modified the exact same field.
    final mergedName = _pickThreeWayField<String>(
      base: basePl.name,
      committed: committedPl.name,
      local: localPl.name,
      committedTs: committedTs,
      localTs: localTs,
      equals: (a, b) => a == b,
    );
    final mergedGroupSettings = _pickThreeWayField(
      base: basePl.groupSettings,
      committed: committedPl.groupSettings,
      local: localPl.groupSettings,
      committedTs: committedTs,
      localTs: localTs,
      equals: (a, b) => _jsonEquals(a.toJson(), b.toJson()),
    );
    final mergedTargetIds = _pickThreeWayField<List<String>>(
      base: basePl.targetIds,
      committed: committedPl.targetIds,
      local: localPl.targetIds,
      committedTs: committedTs,
      localTs: localTs,
      equals: (a, b) => _jsonEquals(a, b),
    );
    final mergedScope = _pickThreeWayField<PlaylistScheduleScope>(
      base: basePl.scheduleScope,
      committed: committedPl.scheduleScope,
      local: localPl.scheduleScope,
      committedTs: committedTs,
      localTs: localTs,
      equals: (a, b) => a == b,
    );
    final mergedInterval = _pickThreeWayField<Duration>(
      base: basePl.interval,
      committed: committedPl.interval,
      local: localPl.interval,
      committedTs: committedTs,
      localTs: localTs,
      equals: (a, b) => a == b,
    );
    final mergedPerTargetIntervals = _pickThreeWayField<Map<String, Duration>>(
      base: basePl.perTargetIntervals,
      committed: committedPl.perTargetIntervals,
      local: localPl.perTargetIntervals,
      committedTs: committedTs,
      localTs: localTs,
      equals: (a, b) => _jsonEquals(
        {for (final e in a.entries) e.key: e.value.inMilliseconds},
        {for (final e in b.entries) e.key: e.value.inMilliseconds},
      ),
    );
    final mergedPlaybackMode = _pickThreeWayField<PlaylistPlaybackMode>(
      base: basePl.playbackMode,
      committed: committedPl.playbackMode,
      local: localPl.playbackMode,
      committedTs: committedTs,
      localTs: localTs,
      equals: (a, b) => a == b,
    );
    final mergedSendNowResets = _pickThreeWayField<bool>(
      base: basePl.sendNowResetsSchedule,
      committed: committedPl.sendNowResetsSchedule,
      local: localPl.sendNowResetsSchedule,
      committedTs: committedTs,
      localTs: localTs,
      equals: (a, b) => a == b,
    );

    // 3) Merge per-image overrides keyed by surviving asset IDs.
    final allOverrideKeys = <String>{
      ...basePl.imageOverrides.keys,
      ...committedPl.imageOverrides.keys,
      ...localPl.imageOverrides.keys,
    };
    final mergedImageOverrides = <String, dynamic>{};
    for (final assetId in allOverrideKeys) {
      if (!seenAssets.contains(assetId)) continue;
      final picked = _pickThreeWayField(
        base: basePl.imageOverrides[assetId],
        committed: committedPl.imageOverrides[assetId],
        local: localPl.imageOverrides[assetId],
        committedTs: committedTs,
        localTs: localTs,
        equals: (a, b) => _jsonEquals(a?.toJson(), b?.toJson()),
      );
      if (picked != null) {
        mergedImageOverrides[assetId] = picked;
      }
    }

    return PlaylistDefinition(
      id: committedPl.id,
      name: mergedName,
      assetIds: List.unmodifiable(mergedAssetIds),
      groupSettings: mergedGroupSettings,
      imageOverrides: Map.unmodifiable(mergedImageOverrides.cast()),
      targetIds: List.unmodifiable(mergedTargetIds),
      scheduleScope: mergedScope,
      interval: mergedInterval,
      perTargetIntervals: Map.unmodifiable(mergedPerTargetIntervals),
      playbackMode: mergedPlaybackMode,
      sendNowResetsSchedule: mergedSendNowResets,
    );
  }

  static ({
    PlaylistSchedulerSnapshot snapshot,
    Map<String, int> deletedPlaylistRevisions,
    Map<String, int> playlistUpdatedAtMs,
    Map<String, int> laneUpdatedAtMs,
    Map<String, Map<String, int>> deletedAssetTimestamps,
  })
  _mergeSnapshots({
    required PlaylistSchedulerSnapshot committed,
    required Map<String, int> committedTombstones,
    required Map<String, int> committedPlaylistUpdatedAtMs,
    required Map<String, int> committedLaneUpdatedAtMs,
    required Map<String, Map<String, int>> committedDeletedAssetTimestamps,
    required PlaylistSchedulerSnapshot local,
    required PlaylistSchedulerSnapshot? base,
    required int baseRevision,
    required int nextRevision,
    required int localTimestampMs,
  }) {
    final mergedPlaylists = Map<String, PlaylistDefinition>.of(
      committed.playlists,
    );
    final mergedTombstones = Map<String, int>.of(committedTombstones);
    final mergedPlaylistUpdatedAt = Map<String, int>.of(
      committedPlaylistUpdatedAtMs,
    );
    final mergedLaneUpdatedAt = Map<String, int>.of(committedLaneUpdatedAtMs);
    final mergedDeletedAssets = <String, Map<String, int>>{
      for (final entry in committedDeletedAssetTimestamps.entries)
        entry.key: Map<String, int>.of(entry.value),
    };

    // 1) Remove playlists explicitly deleted by this tab relative to base and
    //    record tombstones so other stale tabs never resurrect them.
    if (base != null) {
      for (final id in base.playlists.keys) {
        if (!local.playlists.containsKey(id)) {
          mergedPlaylists.remove(id);
          mergedTombstones[id] = nextRevision;
          mergedPlaylistUpdatedAt.remove(id);
          mergedDeletedAssets.remove(id);
        }
      }
    }

    // 2) Apply playlists added or modified by this tab with per-playlist
    //    timestamps, per-asset tombstones, and field-level 3-way merge.
    for (final entry in local.playlists.entries) {
      final id = entry.key;
      final localPl = entry.value;
      final basePl = base?.playlists[id];
      final committedPl = committed.playlists[id];
      final remoteDeletedAfterBase = (mergedTombstones[id] ?? 0) > baseRevision;

      if (basePl != null) {
        if (committedPl == null || remoteDeletedAfterBase) {
          mergedPlaylists.remove(id);
          mergedPlaylistUpdatedAt.remove(id);
          mergedDeletedAssets.remove(id);
          continue;
        }
        final localChanged = !_playlistEquals(localPl, basePl);
        if (!localChanged) {
          mergedPlaylists[id] = committedPl;
          continue;
        }
        final committedTs = mergedPlaylistUpdatedAt[id] ?? 0;
        final plDeletedAssets = mergedDeletedAssets.putIfAbsent(id, () => {});
        if (!_playlistEquals(committedPl, basePl)) {
          mergedPlaylists[id] = _mergePlaylistDefinitions(
            basePl: basePl,
            committedPl: committedPl,
            localPl: localPl,
            committedTs: committedTs,
            localTs: localTimestampMs,
            deletedAssetTs: plDeletedAssets,
          );
        } else {
          final localAssetSet = localPl.assetIds.toSet();
          for (final assetId in basePl.assetIds) {
            if (!localAssetSet.contains(assetId)) {
              plDeletedAssets[assetId] = localTimestampMs;
            }
          }
          for (final assetId in localPl.assetIds) {
            if ((plDeletedAssets[assetId] ?? 0) < localTimestampMs) {
              plDeletedAssets.remove(assetId);
            }
          }
          mergedPlaylists[id] = localPl;
        }
        mergedPlaylistUpdatedAt[id] = committedTs > localTimestampMs
            ? committedTs
            : localTimestampMs;
      } else {
        if (remoteDeletedAfterBase) {
          continue;
        }
        mergedTombstones.remove(id);
        mergedPlaylists[id] = localPl;
        mergedPlaylistUpdatedAt[id] = localTimestampMs;
      }
    }

    // 3) Merge lanes per-lane using 3-way diff + laneUpdatedAtMs so an
    //    unrelated local save never overwrites another tab's pause or cursor.
    final mergedLanes = <String, ScheduleLaneState>{};
    final allLaneIds = <String>{...committed.lanes.keys, ...local.lanes.keys};
    for (final laneId in allLaneIds) {
      final committedLane = committed.lanes[laneId];
      final localLane = local.lanes[laneId];
      final baseLane = base?.lanes[laneId];

      final committedValid =
          committedLane != null &&
          mergedPlaylists.containsKey(committedLane.playlistId);
      final localValid =
          localLane != null &&
          mergedPlaylists.containsKey(localLane.playlistId);

      if (!committedValid && !localValid) {
        mergedLaneUpdatedAt.remove(laneId);
        continue;
      }
      if (committedValid && !localValid) {
        if (baseLane != null && localLane == null) {
          // Local explicitly removed this lane.
          mergedLaneUpdatedAt.remove(laneId);
        } else {
          mergedLanes[laneId] = committedLane;
        }
        continue;
      }
      if (!committedValid && localValid) {
        if (baseLane != null && committedLane == null) {
          // Remote explicitly removed this lane.
          mergedLaneUpdatedAt.remove(laneId);
        } else {
          mergedLanes[laneId] = localLane;
          mergedLaneUpdatedAt[laneId] = localTimestampMs;
        }
        continue;
      }

      // Both committedLane and localLane exist and belong to live playlists.
      final localChanged =
          baseLane == null || !_laneEquals(localLane!, baseLane);
      final remoteChanged =
          baseLane == null || !_laneEquals(committedLane!, baseLane);
      final committedLaneTs = mergedLaneUpdatedAt[laneId] ?? 0;

      if (!localChanged) {
        mergedLanes[laneId] = committedLane!;
      } else if (!remoteChanged) {
        mergedLanes[laneId] = localLane!;
        mergedLaneUpdatedAt[laneId] = localTimestampMs;
      } else if (committedLaneTs > localTimestampMs) {
        mergedLanes[laneId] = committedLane!;
      } else {
        mergedLanes[laneId] = localLane!;
        mergedLaneUpdatedAt[laneId] = localTimestampMs;
      }
    }

    final livePlaylistIds = mergedPlaylists.keys.toSet();
    mergedPlaylistUpdatedAt.removeWhere((k, _) => !livePlaylistIds.contains(k));
    mergedLaneUpdatedAt.removeWhere((k, _) => !mergedLanes.containsKey(k));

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
      playlistUpdatedAtMs: Map<String, int>.unmodifiable(
        mergedPlaylistUpdatedAt,
      ),
      laneUpdatedAtMs: Map<String, int>.unmodifiable(mergedLaneUpdatedAt),
      deletedAssetTimestamps: _pruneDeletedAssetTimestamps(
        mergedDeletedAssets,
        livePlaylistIds,
      ),
    );
  }

  void _enqueueAtomicSave(
    PlaylistSchedulerSnapshot snapshot,
    PlaylistSchedulerSnapshot? capturedBaseSnapshot,
    int capturedBaseRevision,
    int capturedMergeGeneration,
    int saveTimestampMs,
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

            // Within the same tab (no intervening remote merge), back-to-back
            // saves execute sequentially and read the tab's monotonically
            // advanced `_schedulerRevision` so a same-tab save NEVER mistakes
            // its own preceding commit for a concurrent cross-tab edit (`FE-1/2`).
            final sameTabGeneration =
                capturedMergeGeneration == _mergeGeneration;
            final effectiveBase = sameTabGeneration
                ? _lastCommittedSnapshot
                : capturedBaseSnapshot;
            final effectiveBaseRev = sameTabGeneration
                ? _schedulerRevision
                : capturedBaseRevision;

            final PlaylistSchedulerSnapshot toWrite;
            final Map<String, int> nextTombstones;
            final Map<String, int> nextPlaylistUpdatedAt;
            final Map<String, int> nextLaneUpdatedAt;
            final Map<String, Map<String, int>> nextDeletedAssets;
            final bool didMerge;

            if (committed != null && latest.revision > effectiveBaseRev) {
              final merged = _mergeSnapshots(
                committed: committed,
                committedTombstones: latest.deletedPlaylistRevisions,
                committedPlaylistUpdatedAtMs: latest.playlistUpdatedAtMs,
                committedLaneUpdatedAtMs: latest.laneUpdatedAtMs,
                committedDeletedAssetTimestamps: latest.deletedAssetTimestamps,
                local: snapshot,
                base: effectiveBase,
                baseRevision: effectiveBaseRev,
                nextRevision: nextRev,
                localTimestampMs: saveTimestampMs,
              );
              toWrite = merged.snapshot;
              nextTombstones = merged.deletedPlaylistRevisions;
              nextPlaylistUpdatedAt = merged.playlistUpdatedAtMs;
              nextLaneUpdatedAt = merged.laneUpdatedAtMs;
              nextDeletedAssets = merged.deletedAssetTimestamps;
              didMerge = true;
            } else {
              final tombstones = Map<String, int>.of(
                latest.deletedPlaylistRevisions,
              );
              final playlistUpdatedAt = Map<String, int>.of(
                latest.playlistUpdatedAtMs,
              );
              final laneUpdatedAt = Map<String, int>.of(latest.laneUpdatedAtMs);
              final deletedAssets = <String, Map<String, int>>{
                for (final entry in latest.deletedAssetTimestamps.entries)
                  entry.key: Map<String, int>.of(entry.value),
              };

              if (effectiveBase != null) {
                for (final id in effectiveBase.playlists.keys) {
                  if (!snapshot.playlists.containsKey(id)) {
                    tombstones[id] = nextRev;
                    playlistUpdatedAt.remove(id);
                    deletedAssets.remove(id);
                  }
                }
              }
              for (final entry in snapshot.playlists.entries) {
                final id = entry.key;
                final nextPl = entry.value;
                final basePl = effectiveBase?.playlists[id];
                if (basePl == null) {
                  tombstones.remove(id);
                  playlistUpdatedAt[id] = saveTimestampMs;
                } else if (!_playlistEquals(nextPl, basePl)) {
                  playlistUpdatedAt[id] = saveTimestampMs;
                  final nextAssetSet = nextPl.assetIds.toSet();
                  final plDeleted = deletedAssets.putIfAbsent(id, () => {});
                  for (final assetId in basePl.assetIds) {
                    if (!nextAssetSet.contains(assetId)) {
                      plDeleted[assetId] = saveTimestampMs;
                    }
                  }
                  for (final assetId in nextPl.assetIds) {
                    if ((plDeleted[assetId] ?? 0) < saveTimestampMs) {
                      plDeleted.remove(assetId);
                    }
                  }
                }
              }
              for (final entry in snapshot.lanes.entries) {
                final laneId = entry.key;
                final nextLane = entry.value;
                final baseLane = effectiveBase?.lanes[laneId];
                if (baseLane == null || !_laneEquals(nextLane, baseLane)) {
                  laneUpdatedAt[laneId] = saveTimestampMs;
                }
              }
              final livePlaylistIds = snapshot.playlists.keys.toSet();
              playlistUpdatedAt.removeWhere(
                (k, _) => !livePlaylistIds.contains(k),
              );
              laneUpdatedAt.removeWhere(
                (k, _) => !snapshot.lanes.containsKey(k),
              );

              toWrite = snapshot;
              nextTombstones = _pruneTombstones(tombstones);
              nextPlaylistUpdatedAt = Map<String, int>.unmodifiable(
                playlistUpdatedAt,
              );
              nextLaneUpdatedAt = Map<String, int>.unmodifiable(laneUpdatedAt);
              nextDeletedAssets = _pruneDeletedAssetTimestamps(
                deletedAssets,
                livePlaylistIds,
              );
              didMerge = false;
            }

            final encoded = _encodeSnapshotWithRevision(
              toWrite,
              revision: nextRev,
              deletedPlaylistRevisions: nextTombstones,
              playlistUpdatedAtMs: nextPlaylistUpdatedAt,
              laneUpdatedAtMs: nextLaneUpdatedAt,
              deletedAssetTimestamps: nextDeletedAssets,
            );
            _revision = nextRev;
            _lastCommittedSnapshot = toWrite;
            _deletedPlaylistRevisions = nextTombstones;
            _playlistUpdatedAtMs = nextPlaylistUpdatedAt;
            _laneUpdatedAtMs = nextLaneUpdatedAt;
            _deletedAssetTimestamps = nextDeletedAssets;
            _cachedJson = encoded;
            if (!didMerge) {
              _schedulerRevision = nextRev;
            } else {
              _mergeGeneration += 1;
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
      _playlistUpdatedAtMs = decoded.playlistUpdatedAtMs;
      _laneUpdatedAtMs = decoded.laneUpdatedAtMs;
      _deletedAssetTimestamps = decoded.deletedAssetTimestamps;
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
      _enqueueAtomicSave(
        pending,
        null,
        0,
        _mergeGeneration,
        _nextTimestampMs(),
      );
    }
    return null;
  }

  @override
  void save(PlaylistSchedulerSnapshot snapshot) {
    final base = _lastCommittedSnapshot;
    final baseRevision = _schedulerRevision;
    final mergeGen = _mergeGeneration;
    final saveTs = _nextTimestampMs();
    _cachedJson = _encodeSnapshotWithRevision(
      snapshot,
      revision: _revision,
      deletedPlaylistRevisions: _deletedPlaylistRevisions,
      playlistUpdatedAtMs: _playlistUpdatedAtMs,
      laneUpdatedAtMs: _laneUpdatedAtMs,
      deletedAssetTimestamps: _deletedAssetTimestamps,
    );
    if (!_hydrated) {
      // Buffer pre-hydration saves so an early ensureRuntime() default
      // playlist cannot clobber a persisted IndexedDB snapshot before
      // hydrate() reads it.
      _pendingPreHydrateSnapshot = snapshot;
      return;
    }
    _enqueueAtomicSave(snapshot, base, baseRevision, mergeGen, saveTs);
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
