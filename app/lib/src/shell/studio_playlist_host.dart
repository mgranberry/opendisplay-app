import 'dart:async' show Completer, unawaited;
import 'dart:typed_data' show Uint8List;

import 'package:flutter/foundation.dart'
    show
        TargetPlatform,
        ValueListenable,
        ValueNotifier,
        VoidCallback,
        defaultTargetPlatform,
        kIsWeb,
        visibleForTesting;
import 'package:flutter/services.dart' show MethodChannel;
import 'package:flutter/widgets.dart' show AppLifecycleState;

import '../ble/universal_ble_adapter.dart';
import '../gallery/file_gallery_asset_store.dart';
import '../gallery/gallery_asset_store.dart';
import '../gallery/gallery_settings.dart';
import '../gallery/playlist_models.dart';
import '../gallery/playlist_runtime.dart';
import '../gallery/playlist_scheduler.dart';
import '../gallery/playlist_transport.dart';
import '../gallery/web_indexed_db_stores.dart';
import '../intake/image_intake.dart';
import '../platform/local_fs.dart';
import '../platform/web_indexed_db.dart';

/// Observable persistence status for [StudioPlaylistHost].
sealed class PlaylistPersistenceStatus {
  const PlaylistPersistenceStatus();
}

final class PlaylistPersistenceIdle extends PlaylistPersistenceStatus {
  const PlaylistPersistenceIdle();
}

final class PlaylistPersistenceSaving extends PlaylistPersistenceStatus {
  const PlaylistPersistenceSaving(this.pendingCount);
  final int pendingCount;
}

final class PlaylistPersistenceSaved extends PlaylistPersistenceStatus {
  const PlaylistPersistenceSaved();
}

final class PlaylistPersistenceFailed extends PlaylistPersistenceStatus {
  const PlaylistPersistenceFailed({required this.reason, required this.retry});
  final String reason;
  final VoidCallback retry;
}

/// Owns the durable file-backed [PlaylistRuntime] and [FileGalleryAssetStore]
/// lifecycle for `StudioShellPage`, keeping `app/lib/main.dart` thin.
class StudioPlaylistHost {
  StudioPlaylistHost({
    required this.platformConfig,
    required this.ble,
    required this.intake,
    this.useInMemoryStoresOverride,
    this.webKvStore,
  });

  static const String defaultPlaylistId = 'studio-default';

  final StudioPlatformConfig platformConfig;
  final BleBridgeController ble;
  final ImageIntakeController intake;
  final bool? useInMemoryStoresOverride;
  final WebBlobKvStore? webKvStore;

  bool get _useInMemoryStores => useInMemoryStoresOverride ?? false;
  bool get _useWebIndexedDb =>
      !_useInMemoryStores &&
      (kIsWeb ||
          platformConfig.platform == StudioRuntimePlatform.web ||
          webKvStore != null);

  static const MethodChannel _deviceStoreChannel = MethodChannel(
    'org.opendisplay.studio/device_store',
  );

  PlaylistRuntime? _runtime;

  /// Returns the currently active [PlaylistRuntime] without lazily creating
  /// disk-backed stores if playlists have not been initialized yet.
  PlaylistRuntime? get activeRuntime =>
      (_runtime != null && !_runtime!.isDisposed) ? _runtime : null;

  FilePlaylistStateStore? _fileStateStore;
  FileGalleryAssetStore? _fileAssetStore;
  IndexedDbPlaylistStateStore? _webStateStore;
  IndexedDbGalleryAssetStore? _webAssetStore;
  Future<void>? _hydrationFuture;
  Future<void> _mutationQueue = Future<void>.value();
  WebKvStorageException? _storageError;
  final ValueNotifier<PlaylistPersistenceStatus> _persistenceStatus =
      ValueNotifier<PlaylistPersistenceStatus>(const PlaylistPersistenceIdle());
  String? _warmedDataDir;
  String? _activeDataDir;
  bool _hasAutoAssignedTargets = false;
  bool _disposed = false;
  int _nextPickSeq = 0;

  /// Current persistence status (`idle`, `saving`, `saved`, or `failed` with
  /// retry callback).
  ValueListenable<PlaylistPersistenceStatus> get persistenceStatus =>
      _persistenceStatus;

  /// Latched storage error when IndexedDB hydration or write fails.
  ///
  /// When non-null, [StudioPlaylistHost] quarantines persistence and refuses to
  /// overwrite an unreadable store with empty defaults.
  WebKvStorageException? get storageError => _storageError;

  bool get isStorageQuarantined => _storageError != null;

  void _recordStorageError(WebKvStorageException err) {
    if (_disposed) return;
    _storageError = err;
    _persistenceStatus.value = PlaylistPersistenceFailed(
      reason: err.message,
      retry: () => unawaited(_hydrateWebIndexedDbStores()),
    );
  }

  Future<T> _enqueueMutation<T>(Future<T> Function() action) {
    final completer = Completer<T>();
    _mutationQueue = _mutationQueue.then((_) async {
      try {
        completer.complete(await action());
      } catch (err, st) {
        completer.completeError(err, st);
      }
    });
    return completer.future;
  }

  /// Resolves durable storage off the startup critical path:
  /// - On Web (`OD-202`): hydrates IndexedDB-backed playlist snapshot & gallery
  ///   asset manifest so retained photos and schedules survive browser reloads.
  /// - On Android: resolves internal app `filesDir` so opening Automate
  ///   persists playlist state and gallery assets durably.
  Future<void> warmDurableDataDir() async {
    if (_useWebIndexedDb) {
      await _hydrateWebIndexedDbStores();
      return;
    }
    if (kIsWeb ||
        defaultTargetPlatform != TargetPlatform.android ||
        (platformConfig.playlistStatePath?.isNotEmpty ?? false)) {
      return;
    }
    try {
      final mirrorPath = await _deviceStoreChannel.invokeMethod<String>(
        'getMirrorStatePath',
      );
      if (mirrorPath != null && mirrorPath.isNotEmpty) {
        final idx = mirrorPath.lastIndexOf('/');
        if (idx > 0) {
          final durableDir =
              '${mirrorPath.substring(0, idx)}/opendisplay_studio';
          _warmedDataDir = durableDir;
          await _rebindDurableDirIfNeeded(durableDir);
        }
      }
    } catch (_) {
      // Non-Android host or test environment without platform channel.
    }
  }

  Future<void> _hydrateWebIndexedDbStores() {
    return _hydrationFuture ??= _runWebHydration();
  }

  IndexedDbPlaylistStateStore _ensureWebStateStore() {
    return _webStateStore ??= IndexedDbPlaylistStateStore(
      kvStore: webKvStore,
      onWriteError: _recordStorageError,
      onMergedSnapshot: (_) {
        final liveRuntime = _runtime;
        if (_disposed || liveRuntime == null || liveRuntime.isDisposed) return;
        liveRuntime.reloadFromStore();
      },
    );
  }

  IndexedDbGalleryAssetStore _ensureWebAssetStore() {
    return _webAssetStore ??= IndexedDbGalleryAssetStore(
      kvStore: webKvStore,
      onWriteError: _recordStorageError,
    );
  }

  Future<void> _runWebHydration() async {
    final assetStore = _ensureWebAssetStore();
    final stateStore = _ensureWebStateStore();

    final PlaylistSchedulerSnapshot? restoredSnapshot;
    try {
      await assetStore.hydrate();
      restoredSnapshot = await stateStore.hydrate();
    } on WebKvStorageException catch (err) {
      // Quarantine on read failure: latch error and NEVER call persistNow()
      // over an unreadable store.
      _hydrationFuture = null;
      _recordStorageError(err);
      return;
    }

    if (_disposed) return;
    _storageError = null;

    final liveRuntime = _runtime;
    if (liveRuntime == null || liveRuntime.isDisposed) {
      _persistenceStatus.value = const PlaylistPersistenceSaved();
      return;
    }

    if (restoredSnapshot != null) {
      final preHydratePlaylists = Map<String, PlaylistDefinition>.of(
        liveRuntime.scheduler.playlists,
      );
      liveRuntime.reloadFromStore();
      _mergePreSwitchPlaylists(liveRuntime, preHydratePlaylists);
    } else {
      // First run on Web IndexedDB: flush any pre-hydration edits/photos now
      // that hydration has confirmed no prior snapshot existed.
      liveRuntime.persistNow();
    }
    _ensureDefaultPlaylist(liveRuntime);
    _syncTargetProfiles();
    if (!_disposed && _storageError == null) {
      _persistenceStatus.value = const PlaylistPersistenceSaved();
    }
  }

  void _mergePreSwitchPlaylists(
    PlaylistRuntime runtime,
    Map<String, PlaylistDefinition> preSwitchPlaylists,
  ) {
    for (final entry in preSwitchPlaylists.entries) {
      final id = entry.key;
      final prePl = entry.value;
      final restored = runtime.scheduler.playlistOf(id);
      if (restored != null) {
        if (prePl.assetIds.isEmpty) continue;
        final mergedAssets = <String>[
          ...restored.assetIds,
          for (final assetId in prePl.assetIds)
            if (!restored.assetIds.contains(assetId)) assetId,
        ];
        if (mergedAssets.length != restored.assetIds.length) {
          runtime.updatePlaylist(restored.copyWith(assetIds: mergedAssets));
        }
      } else if (id != defaultPlaylistId) {
        runtime.registerPlaylist(prePl);
      }
    }
  }

  /// Waits for any queued Web IndexedDB writes to settle (useful in tests).
  @visibleForTesting
  Future<void> flushWebStoresForTest() async {
    await _webAssetStore?.flush();
    await _webStateStore?.flush();
  }

  /// Exposes durable-dir rebinding for deterministic migration tests.
  @visibleForTesting
  Future<void> rebindDurableDataDirForTest(String durableDir) async {
    _warmedDataDir = durableDir;
    await _rebindDurableDirIfNeeded(durableDir);
  }

  Future<void> _rebindDurableDirIfNeeded(String durableDir) {
    return _enqueueMutation(() async {
      final runtime = _runtime;
      if (_disposed ||
          runtime == null ||
          runtime.isDisposed ||
          _useInMemoryStores) {
        return;
      }
      if (_activeDataDir == durableDir) return;

      // 1) Migrate and rebind the asset directory BEFORE rebinding the state
      //    file so any concurrently persisted state references valid blobs.
      await _fileAssetStore?.rebindDirectory('$durableDir/gallery_assets');
      if (_disposed || runtime.isDisposed) return;

      // 2) Snapshot all in-memory playlists right before reloading durable
      //    state so edits across every playlist ID are preserved.
      final preRebindPlaylists = Map<String, PlaylistDefinition>.of(
        runtime.scheduler.playlists,
      );

      _activeDataDir = durableDir;
      _fileStateStore?.rebindFilePath('$durableDir/playlist_schedule_v1.json');

      final durableSnapshot = _fileStateStore?.load();
      if (durableSnapshot != null) {
        runtime.reloadFromStore();
        _mergePreSwitchPlaylists(runtime, preRebindPlaylists);
      } else {
        // First run on durable storage: flush current in-memory state +
        // migrated assets to the newly rebound durable snapshot path.
        runtime.persistNow();
      }

      _ensureDefaultPlaylist(runtime);
      _syncTargetProfiles();
    });
  }

  String _resolveDataDir() {
    final configured = platformConfig.playlistStatePath;
    if (configured != null && configured.isNotEmpty) {
      final idx = configured.lastIndexOf('/');
      if (idx > 0) return configured.substring(0, idx);
    }
    final warmed = _warmedDataDir;
    if (warmed != null && warmed.isNotEmpty) {
      return warmed;
    }
    if (!kIsWeb) {
      return resolveDefaultStudioDataDirSync();
    }
    return 'opendisplay_studio';
  }

  List<TargetDisplayProfile> _collectCurrentTargetProfiles() {
    final profiles = <TargetDisplayProfile>[];
    for (final tag in ble.visibleTags) {
      final cfg = ble.cachedConfigFor(tag.deviceKey);
      final wire = cfg?.colorSchemeWire ?? 0;
      profiles.add(
        TargetDisplayProfile(
          targetId: tag.deviceKey,
          displayName: ble.displayNameForKey(tag.deviceKey),
          width: cfg?.panelWidth ?? 800,
          height: cfg?.panelHeight ?? 480,
          colorSchemeWire: wire,
          supportsColor: wire != 0 && wire != 5 && wire != 6,
        ),
      );
    }
    return profiles;
  }

  void _ensureDefaultPlaylist(PlaylistRuntime runtime) {
    final existing = runtime.scheduler.playlistOf(defaultPlaylistId);
    if (existing != null) {
      if (existing.targetIds.isNotEmpty) {
        _hasAutoAssignedTargets = true;
      }
      return;
    }
    final initialTargets = _collectInitialTargetIds();
    if (initialTargets.isNotEmpty) {
      _hasAutoAssignedTargets = true;
    }
    runtime.registerPlaylist(
      PlaylistDefinition(
        id: defaultPlaylistId,
        name: 'Automagic Frame',
        assetIds:
            _webAssetStore?.retainedAssetIds ??
            _fileAssetStore?.retainedAssetIds ??
            const [],
        targetIds: initialTargets,
        interval: const Duration(minutes: 15),
        playbackMode: PlaylistPlaybackMode.ordered,
        groupSettings: const ImageRenderOverrides(
          fitMode: 'cover',
          algorithm: 'dizzy',
          autoContrast: true,
        ),
      ),
    );
  }

  List<String> _collectInitialTargetIds() {
    final selected = ble.selectedTag;
    if (selected != null) return [selected.deviceKey];
    final visible = ble.visibleTags;
    if (visible.isNotEmpty) return [visible.first.deviceKey];
    return const [];
  }

  PlaylistRuntime ensureRuntime() {
    final existing = _runtime;
    if (existing != null && !existing.isDisposed) return existing;

    final dataDir = _resolveDataDir();
    _activeDataDir = dataDir;
    final statePath =
        platformConfig.playlistStatePath ??
        '$dataDir/playlist_schedule_v1.json';
    const clock = SystemPlaylistClock();
    final PlaylistStateStore store;
    final GalleryAssetStore assetStore;
    if (_useInMemoryStores) {
      store = InMemoryPlaylistStateStore();
      assetStore = InMemoryGalleryAssetStore();
    } else if (_useWebIndexedDb) {
      final webState = _ensureWebStateStore();
      final webAssets = _ensureWebAssetStore();
      store = webState;
      assetStore = webAssets;
      if (!webState.isHydrated || !webAssets.isHydrated) {
        unawaited(_hydrateWebIndexedDbStores());
      }
    } else {
      store = (_fileStateStore ??= FilePlaylistStateStore(filePath: statePath));
      assetStore = (_fileAssetStore ??= FileGalleryAssetStore(
        directoryPath: '$dataDir/gallery_assets',
      ));
    }

    final gate = BleControllerAdmissionGate();
    final transport = PlatformAdapterPlaylistTransport(
      capabilities: platformConfig,
      transportKind: platformConfig.platform == StudioRuntimePlatform.web
          ? PlaylistTransportKind.webBluetooth
          : PlaylistTransportKind.ble,
      resolveTransportKind: (req) =>
          BleControllerPlaylistTransport.resolvePreSendTransportKind(
            ble,
            req.targetProfile.targetId,
            platform: platformConfig.platform,
          ),
      evidenceKind: platformConfig.isSimulator
          ? VerificationEvidenceKind.simulator
          : (ble.simulated
                ? VerificationEvidenceKind.scripted
                : VerificationEvidenceKind.physical),
      delegate: BleControllerPlaylistTransport(ble: ble),
      clock: clock,
    );
    final profiles = _collectCurrentTargetProfiles();
    final targetProfiles = <String, TargetDisplayProfile>{
      for (final p in profiles) p.targetId: p,
    };
    final scheduler = PlaylistScheduler(
      assetStore: assetStore,
      transport: transport,
      admissionGate: gate,
      clock: clock,
      stateStore: store,
      targetProfiles: targetProfiles,
    );
    final runtime = PlaylistRuntime(
      scheduler: scheduler,
      clock: clock,
      capabilities: platformConfig,
      adapterTransport: transport,
      bindWidgetsLifecycle: false,
    );
    _ensureDefaultPlaylist(runtime);
    _runtime = runtime;
    ble.addListener(_syncTargetProfiles);
    return runtime;
  }

  void _syncTargetProfiles() {
    final runtime = _runtime;
    if (runtime == null || runtime.isDisposed) return;
    final profiles = _collectCurrentTargetProfiles();
    runtime.syncTargetProfiles(profiles);

    // If the default playlist was created before discovery finished and has no
    // targets assigned yet, attach the selected (or first) display once so
    // 1-tap Play / Send now works immediately out of the box.
    if (!_hasAutoAssignedTargets && profiles.isNotEmpty) {
      final playlist = runtime.scheduler.playlistOf(defaultPlaylistId);
      if (playlist != null && playlist.targetIds.isEmpty) {
        final preferred = _collectInitialTargetIds();
        if (preferred.isNotEmpty) {
          _hasAutoAssignedTargets = true;
          runtime.updatePlaylist(playlist.copyWith(targetIds: preferred));
        }
      }
    }
  }

  /// Picks one or more photos via [ImageIntakeController] (multi-select) and
  /// retains them durably in the playlist's [GalleryAssetStore].
  ///
  /// Returns the number of photos added (`0` if the user cancelled).
  Future<int> pickAndAddPhotos({
    String playlistId = defaultPlaylistId,
    int maxItems = 50,
  }) async {
    final picked = await intake.pickMultiple(
      maxItems: maxItems,
      retention: ImageRetentionMode.playlist,
    );
    if (_disposed || picked == null || picked.isEmpty) {
      return 0;
    }

    // Read all intake item bytes before entering the serialized playlist
    // mutation queue so concurrent reorders/rebinds/hydration are never
    // overwritten by a stale playlist snapshot captured before I/O awaits.
    final loadedItems = <({Uint8List bytes, String mimeType})>[];
    for (final item in picked) {
      if (!item.isOk) continue;
      final bytes = await _readIntakeItemBytes(item);
      if (bytes == null || bytes.isEmpty) continue;
      loadedItems.add((bytes: bytes, mimeType: item.mimeType ?? 'image/png'));
    }
    if (_disposed || loadedItems.isEmpty) return 0;

    return _enqueueMutation(() async {
      if (_disposed) return 0;
      final runtime = ensureRuntime();
      if (runtime.isDisposed) return 0;

      final hydration = _hydrationFuture;
      if (hydration != null) {
        await hydration;
        if (_disposed || runtime.isDisposed) return 0;
      }

      // Re-read the live playlist synchronously right before mutating.
      final live = runtime.scheduler.playlistOf(playlistId);
      if (live == null) return 0;

      final nowMs = DateTime.now().millisecondsSinceEpoch;
      final addedIds = <String>[];
      for (final item in loadedItems) {
        final assetId = 'photo_${nowMs}_${_nextPickSeq++}_${item.bytes.length}';
        runtime.scheduler.assetStore.retainBytes(
          assetId: assetId,
          bytes: item.bytes,
          playlistId: live.id,
          mimeType: item.mimeType,
        );
        addedIds.add(assetId);
      }

      final dedupedNewIds = <String>[
        for (final id in addedIds)
          if (!live.assetIds.contains(id)) id,
      ];
      if (dedupedNewIds.isEmpty) return 0;

      final wasEmpty = live.assetIds.isEmpty;
      runtime.updatePlaylist(
        live.copyWith(assetIds: [...live.assetIds, ...dedupedNewIds]),
      );
      if (wasEmpty) {
        runtime.selectAsset(live.id, dedupedNewIds.first);
      }
      return dedupedNewIds.length;
    });
  }

  /// Convenience wrapper used by `StudioShellController` returning `true` when
  /// at least one photo was picked and retained.
  Future<bool> pickAndAddPhoto() async => (await pickAndAddPhotos()) > 0;

  Future<Uint8List?> _readIntakeItemBytes(IntakeItem item) async {
    if (item.inlineBytes != null && item.inlineBytes!.isNotEmpty) {
      return item.inlineBytes;
    }
    final path = item.cachedPath;
    if (path == null || path.isEmpty) return null;
    try {
      return await readLocalFileBytes(path);
    } catch (_) {
      return null;
    }
  }

  /// Forwards `StudioShellPage` platform lifecycle transitions to the active
  /// [PlaylistRuntime] (`OD-151`) so foreground timers suspend on pause/detach
  /// and re-evaluate missed slots cleanly on resume.
  void onLifecycleChanged(AppLifecycleState state) {
    final runtime = _runtime;
    if (runtime == null || runtime.isDisposed) return;
    unawaited(runtime.handleLifecycleState(state));
  }

  void dispose() {
    if (_disposed) return;
    _disposed = true;
    ble.removeListener(_syncTargetProfiles);
    _runtime?.dispose();
    _runtime = null;
    _persistenceStatus.dispose();
  }
}
