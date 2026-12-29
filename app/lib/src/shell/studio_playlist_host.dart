import 'dart:async' show unawaited;

import 'package:flutter/foundation.dart'
    show TargetPlatform, defaultTargetPlatform, kIsWeb;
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
import '../intake/image_intake.dart';
import '../platform/local_fs.dart';

/// Owns the durable file-backed [PlaylistRuntime] and [FileGalleryAssetStore]
/// lifecycle for `StudioShellPage`, keeping `app/lib/main.dart` thin.
class StudioPlaylistHost {
  StudioPlaylistHost({
    required this.platformConfig,
    required this.ble,
    required this.intake,
    this.useInMemoryStoresOverride,
  });

  final StudioPlatformConfig platformConfig;
  final BleBridgeController ble;
  final ImageIntakeController intake;
  final bool? useInMemoryStoresOverride;

  bool get _useInMemoryStores => useInMemoryStoresOverride ?? kIsWeb;

  static const MethodChannel _deviceStoreChannel = MethodChannel(
    'org.opendisplay.studio/device_store',
  );

  PlaylistRuntime? _runtime;

  /// Returns the currently active [PlaylistRuntime] without lazily creating
  /// disk-backed stores if playlists have not been initialized yet.
  PlaylistRuntime? get activeRuntime =>
      (_runtime != null && !_runtime!.isDisposed) ? _runtime : null;
  FileGalleryAssetStore? _fileAssetStore;
  String? _warmedDataDir;

  /// Resolves the durable internal app `filesDir` on Android off the startup
  /// critical path so opening Automate persists playlist state and gallery
  /// assets in durable storage rather than volatile `systemTemp`.
  Future<void> warmDurableDataDir() async {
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
          _warmedDataDir = '${mirrorPath.substring(0, idx)}/opendisplay_studio';
        }
      }
    } catch (_) {
      // Non-Android host or test environment without platform channel.
    }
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

  PlaylistRuntime ensureRuntime() {
    final existing = _runtime;
    if (existing != null && !existing.isDisposed) return existing;

    final dataDir = _resolveDataDir();
    final statePath =
        platformConfig.playlistStatePath ?? '$dataDir/playlist_schedule_v1.json';
    const clock = SystemPlaylistClock();
    final store = _useInMemoryStores
        ? InMemoryPlaylistStateStore()
        : FilePlaylistStateStore(filePath: statePath);
    final GalleryAssetStore assetStore = _useInMemoryStores
        ? InMemoryGalleryAssetStore()
        : (_fileAssetStore ??= FileGalleryAssetStore(
            directoryPath: '$dataDir/gallery_assets',
          ));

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
    final targetProfiles = <String, TargetDisplayProfile>{};
    for (final tag in ble.visibleTags) {
      final cfg = ble.cachedConfigFor(tag.deviceKey);
      final wire = cfg?.colorSchemeWire ?? 0;
      targetProfiles[tag.deviceKey] = TargetDisplayProfile(
        targetId: tag.deviceKey,
        width: cfg?.panelWidth ?? 800,
        height: cfg?.panelHeight ?? 480,
        colorSchemeWire: wire,
        supportsColor: wire != 0 && wire != 5 && wire != 6,
      );
    }
    final scheduler = PlaylistScheduler(
      assetStore: assetStore,
      transport: transport,
      admissionGate: gate,
      clock: clock,
      stateStore: store,
      targetProfiles: targetProfiles,
    );
    if (scheduler.playlistOf('studio-default') == null) {
      scheduler.registerPlaylist(
        PlaylistDefinition(
          id: 'studio-default',
          name: 'Studio Schedule',
          assetIds: _fileAssetStore?.retainedAssetIds ?? const [],
          targetIds: targetProfiles.keys.toList(),
          interval: const Duration(minutes: 15),
          playbackMode: PlaylistPlaybackMode.manual,
        ),
      );
    }
    final runtime = PlaylistRuntime(
      scheduler: scheduler,
      clock: clock,
      capabilities: platformConfig,
      adapterTransport: transport,
      bindWidgetsLifecycle: false,
    );
    _runtime = runtime;
    ble.addListener(_syncTargetProfiles);
    return runtime;
  }

  void _syncTargetProfiles() {
    final runtime = _runtime;
    if (runtime == null || runtime.isDisposed) return;
    for (final tag in ble.visibleTags) {
      final cfg = ble.cachedConfigFor(tag.deviceKey);
      final wire = cfg?.colorSchemeWire ?? 0;
      runtime.scheduler.registerTargetProfile(
        TargetDisplayProfile(
          targetId: tag.deviceKey,
          width: cfg?.panelWidth ?? 800,
          height: cfg?.panelHeight ?? 480,
          colorSchemeWire: wire,
          supportsColor: wire != 0 && wire != 5 && wire != 6,
        ),
      );
    }
  }

  /// Picks a photo via [ImageIntakeController] and retains it durably on disk.
  Future<bool> pickAndAddPhoto() async {
    await intake.pickSingle(retention: ImageRetentionMode.playlist);
    final bytes = intake.selectedBytes;
    if (bytes == null || bytes.isEmpty) return false;
    final runtime = ensureRuntime();
    final playlist = runtime.scheduler.playlistOf('studio-default');
    if (playlist == null) return false;
    final assetId =
        'photo_${DateTime.now().millisecondsSinceEpoch}_${bytes.length}';
    runtime.scheduler.assetStore.retainBytes(
      assetId: assetId,
      bytes: bytes,
      playlistId: playlist.id,
      mimeType: intake.selectedItem?.mimeType ?? 'image/png',
    );
    runtime.updatePlaylist(
      playlist.copyWith(assetIds: [...playlist.assetIds, assetId]),
    );
    return true;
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
