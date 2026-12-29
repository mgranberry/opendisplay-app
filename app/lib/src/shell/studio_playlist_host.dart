import 'dart:async' show unawaited;
import 'dart:typed_data' show Uint8List;

import 'package:flutter/foundation.dart'
    show TargetPlatform, defaultTargetPlatform, kIsWeb, visibleForTesting;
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
  String? _warmedDataDir;
  String? _activeDataDir;
  bool _hasAutoAssignedTargets = false;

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

  Future<void> _hydrateWebIndexedDbStores() async {
    final assetStore = _webAssetStore ??= IndexedDbGalleryAssetStore(
      kvStore: webKvStore,
    );
    final stateStore = _webStateStore ??= IndexedDbPlaylistStateStore(
      kvStore: webKvStore,
    );

    final runtime = _runtime;
    final preHydrateDefault =
        (runtime != null && !runtime.isDisposed)
            ? runtime.scheduler.playlistOf(defaultPlaylistId)
            : null;

    await assetStore.hydrate();
    final restoredSnapshot = await stateStore.hydrate();

    final liveRuntime = _runtime;
    if (liveRuntime == null || liveRuntime.isDisposed) return;

    if (restoredSnapshot != null) {
      liveRuntime.reloadFromStore();
      final restored = liveRuntime.scheduler.playlistOf(defaultPlaylistId);
      if (preHydrateDefault != null &&
          preHydrateDefault.assetIds.isNotEmpty &&
          restored != null) {
        final mergedAssets = <String>[
          ...restored.assetIds,
          for (final id in preHydrateDefault.assetIds)
            if (!restored.assetIds.contains(id)) id,
        ];
        if (mergedAssets.length != restored.assetIds.length) {
          liveRuntime.updatePlaylist(restored.copyWith(assetIds: mergedAssets));
        }
      }
    } else {
      // First run on Web IndexedDB: flush any pre-hydration edits/photos now
      // that hydration has confirmed no prior snapshot existed.
      liveRuntime.persistNow();
    }
    _ensureDefaultPlaylist(liveRuntime);
    _syncTargetProfiles();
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

  Future<void> _rebindDurableDirIfNeeded(String durableDir) async {
    final runtime = _runtime;
    if (runtime == null || runtime.isDisposed || _useInMemoryStores) return;
    if (_activeDataDir == durableDir) return;
    _activeDataDir = durableDir;

    // Capture any playlist edits/photos created before warmDurableDataDir()
    // completed so nothing is ever lost during the directory switch.
    final preRebindDefault = runtime.scheduler.playlistOf(defaultPlaylistId);

    _fileStateStore?.rebindFilePath('$durableDir/playlist_schedule_v1.json');
    await _fileAssetStore?.rebindDirectory('$durableDir/gallery_assets');
    if (runtime.isDisposed) return;

    final durableSnapshot = _fileStateStore?.load();
    if (durableSnapshot != null) {
      runtime.reloadFromStore();
      // Merge any photos added during the pre-rebind window into the restored
      // durable playlist so user picks are never discarded.
      final restored = runtime.scheduler.playlistOf(defaultPlaylistId);
      if (preRebindDefault != null &&
          preRebindDefault.assetIds.isNotEmpty &&
          restored != null) {
        final mergedAssets = <String>[
          ...restored.assetIds,
          for (final id in preRebindDefault.assetIds)
            if (!restored.assetIds.contains(id)) id,
        ];
        if (mergedAssets.length != restored.assetIds.length) {
          runtime.updatePlaylist(restored.copyWith(assetIds: mergedAssets));
        }
      }
    } else {
      // First run on durable storage: flush current in-memory state + migrated
      // assets to the newly rebound durable snapshot path.
      runtime.persistNow();
    }

    _ensureDefaultPlaylist(runtime);
    _syncTargetProfiles();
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
        platformConfig.playlistStatePath ?? '$dataDir/playlist_schedule_v1.json';
    const clock = SystemPlaylistClock();
    final PlaylistStateStore store;
    final GalleryAssetStore assetStore;
    if (_useInMemoryStores) {
      store = InMemoryPlaylistStateStore();
      assetStore = InMemoryGalleryAssetStore();
    } else if (_useWebIndexedDb) {
      final webState = _webStateStore ??= IndexedDbPlaylistStateStore(
        kvStore: webKvStore,
      );
      final webAssets = _webAssetStore ??= IndexedDbGalleryAssetStore(
        kvStore: webKvStore,
      );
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
    if (picked == null || picked.isEmpty) {
      return 0;
    }

    final runtime = ensureRuntime();
    final playlist = runtime.scheduler.playlistOf(playlistId);
    if (playlist == null) return 0;

    final nowMs = DateTime.now().millisecondsSinceEpoch;
    final addedIds = <String>[];
    for (var i = 0; i < picked.length; i++) {
      final item = picked[i];
      if (!item.isOk) continue;
      final bytes = await _readIntakeItemBytes(item);
      if (bytes == null || bytes.isEmpty) continue;
      final assetId = 'photo_${nowMs}_${i}_${bytes.length}';
      runtime.scheduler.assetStore.retainBytes(
        assetId: assetId,
        bytes: bytes,
        playlistId: playlist.id,
        mimeType: item.mimeType ?? 'image/png',
      );
      addedIds.add(assetId);
    }

    if (addedIds.isEmpty) return 0;

    final wasEmpty = playlist.assetIds.isEmpty;
    runtime.updatePlaylist(
      playlist.copyWith(assetIds: [...playlist.assetIds, ...addedIds]),
    );
    if (wasEmpty) {
      runtime.selectAsset(playlist.id, addedIds.first);
    }
    return addedIds.length;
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
    ble.removeListener(_syncTargetProfiles);
    _runtime?.dispose();
    _runtime = null;
  }
}
