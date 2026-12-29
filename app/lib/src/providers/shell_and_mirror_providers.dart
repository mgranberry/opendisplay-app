import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../android/android_mirror_feature.dart';
import '../bridge/studio_bridge.dart';
import '../gallery/playlist_runtime.dart';
import '../shell/studio_capabilities.dart';
import '../shell/studio_shell_controller.dart';

/// Active [StudioShellController] provided to descendant screens via
/// [ProviderScope] so screens can read shell actions/state without deep prop
/// drilling.
final studioShellControllerProvider = Provider<StudioShellController?>((ref) {
  return null;
});

/// Active platform capabilities snapshot.
final studioCapabilitiesProvider = Provider<StudioCapabilities>((ref) {
  final caps = ref.watch(
    studioShellControllerProvider.select((s) => s?.capabilities),
  );
  return caps ?? StudioPlatformConfig.forCurrentPlatform().capabilities;
}, dependencies: [studioShellControllerProvider]);

/// Active [PlaylistRuntime] when mounted inside [StudioShellPage].
final playlistRuntimeProvider = Provider<PlaylistRuntime?>((ref) {
  return ref.watch(
    studioShellControllerProvider.select((s) => s?.playlistHost.activeRuntime),
  );
}, dependencies: [studioShellControllerProvider]);

/// Active [AndroidMirrorFeature] when mounted inside [StudioShellPage].
final androidMirrorFeatureProvider = Provider<AndroidMirrorFeature?>((ref) {
  return ref.watch(
    studioShellControllerProvider.select((s) => s?.androidMirror),
  );
}, dependencies: [studioShellControllerProvider]);

/// Active [StudioUploadController] when mounted inside [StudioShellPage].
final studioUploadControllerProvider = Provider<StudioUploadController?>((ref) {
  return ref.watch(studioShellControllerProvider.select((s) => s?.controller));
}, dependencies: [studioShellControllerProvider]);
