import 'package:flutter/foundation.dart';

import '../ble/universal_ble_adapter.dart';
import '../platform/local_fs.dart';
import '../platform/studio_platform_config.dart'
    show PlaylistTransportKind, StudioRuntimePlatform;
import '../rust/api.dart' as frb;
import '../rust/frb_generated.dart' show RustLib;
import '../widgets/error_formatter.dart';
import 'gallery_settings.dart';
import 'playlist_models.dart';

/// Injectable UTC clock for deterministic scheduling tests (`OD-52`).
abstract class PlaylistClock {
  DateTime nowUtc();
}

/// System wall-clock implementation.
class SystemPlaylistClock implements PlaylistClock {
  const SystemPlaylistClock();

  @override
  DateTime nowUtc() => DateTime.now().toUtc();
}

/// Deterministic mutable clock supporting forward and backward jumps.
class FakePlaylistClock implements PlaylistClock {
  FakePlaylistClock(DateTime initialUtc) : _nowUtc = initialUtc.toUtc();

  DateTime _nowUtc;

  @override
  DateTime nowUtc() => _nowUtc;

  void advance(Duration delta) {
    _nowUtc = _nowUtc.add(delta);
  }

  void setNow(DateTime utc) {
    _nowUtc = utc.toUtc();
  }
}

/// Job category requesting host admission on a target display.
enum HostJobKind {
  scheduledPlaylist,
  manualPlaylistSend,
  externalManualSend,
}

/// RAII-style lease token returned by [HostAdmissionGate.tryAcquire].
class HostAdmissionLease {
  HostAdmissionLease({
    required this.targetId,
    required this.jobId,
    required this.kind,
    required void Function() onRelease,
  }) : _onRelease = onRelease; // ignore: prefer_initializing_formals

  final String targetId;
  final String jobId;
  final HostJobKind kind;
  final void Function() _onRelease;
  bool _released = false;

  bool get isReleased => _released;

  void release() {
    if (_released) return;
    _released = true;
    _onRelease();
  }
}

/// Result of requesting host admission for a target upload.
@immutable
class HostAdmissionResult {
  const HostAdmissionResult._({this.lease, this.deniedReason});

  factory HostAdmissionResult.admitted(HostAdmissionLease lease) =>
      HostAdmissionResult._(lease: lease);

  factory HostAdmissionResult.denied(String reason) =>
      HostAdmissionResult._(deniedReason: reason);

  final HostAdmissionLease? lease;
  final String? deniedReason;

  bool get isAdmitted => lease != null;
}

/// Single owner of per-target host admission for manual and scheduled jobs
/// (`OD-30`, `OD-52`).
abstract class HostAdmissionGate {
  HostAdmissionResult tryAcquire({
    required String targetId,
    required String jobId,
    required HostJobKind kind,
  });

  bool isTargetBusy(String targetId);
}

/// Process-wide per-target host admission gate backed directly by the Rust
/// `TargetLeaseRegistry` (`crates/od-bridge/src/lease.rs`, `OD-149`).
class RustTargetLeaseAdmissionGate implements HostAdmissionGate {
  RustTargetLeaseAdmissionGate({BigInt? ownerId, this.routeKind = 'playlist'})
    : _ownerId =
          ownerId ??
          (RustLib.instance.initialized
              ? frb.bleAllocateOwnerId()
              : BigInt.from(99001));

  final BigInt _ownerId;
  final String routeKind;
  int _nextAttemptSeq = 1;

  String _canonical(String targetId) {
    if (!RustLib.instance.initialized) return targetId.trim().toLowerCase();
    return frb.canonicalizePhysicalTargetId(raw: targetId);
  }

  @override
  bool isTargetBusy(String targetId) {
    if (!RustLib.instance.initialized) return false;
    return frb.transportIsTargetLeased(
      canonicalTargetId: _canonical(targetId),
    );
  }

  @override
  HostAdmissionResult tryAcquire({
    required String targetId,
    required String jobId,
    required HostJobKind kind,
  }) {
    if (!RustLib.instance.initialized) {
      return HostAdmissionResult.denied(
        'Native Rust TargetLeaseRegistry is not initialized.',
      );
    }
    final canonical = _canonical(targetId);
    final attemptId = BigInt.from(_nextAttemptSeq++);
    final rustJobId = frb.allocateJobId();
    final grant = frb.transportTryAcquireTargetLease(
      canonicalTargetId: canonical,
      ownerId: _ownerId,
      attemptId: attemptId,
      jobId: rustJobId,
      routeKind: '$routeKind:${kind.name}',
    );
    if (!grant.acquired) {
      frb.releaseJobId(jobId: rustJobId);
      return HostAdmissionResult.denied(
        'Target "$canonical" busy (holder owner=${grant.holderOwnerId}, '
        'route=${grant.holderRoute ?? "unknown"})',
      );
    }
    final generation = grant.connectionGeneration;
    return HostAdmissionResult.admitted(
      HostAdmissionLease(
        targetId: targetId,
        jobId: jobId,
        kind: kind,
        onRelease: () {
          if (RustLib.instance.initialized) {
            frb.transportReleaseTargetLease(
              canonicalTargetId: canonical,
              ownerId: _ownerId,
              attemptId: attemptId,
              connectionGeneration: generation,
            );
            frb.releaseJobId(jobId: rustJobId);
          }
        },
      ),
    );
  }

  /// Forcibly releases all leases owned by this gate (e.g., on disposal).
  void dispose() {
    if (RustLib.instance.initialized) {
      frb.transportRetireOwnerLeases(ownerId: _ownerId);
    }
  }
}

/// Admission gate for production playlist deliveries routed through
/// [BleControllerPlaylistTransport] (`TransportRunner` owns the authoritative
/// Rust `TargetLeaseRegistry` lease for each upload).
///
/// Acquiring a second Rust `TargetLeaseRegistry` lease here under a different
/// `ownerId` would cause `TransportRunner._acquireLeaseOrThrow` to self-reject
/// every playlist delivery as `busy`. Instead, this gate checks Rust lease
/// occupancy to defer when another owner is active and tracks in-flight
/// playlist deliveries locally while delegating the atomic Rust lease to
/// `TransportRunner`.
class BleControllerAdmissionGate implements HostAdmissionGate {
  final Set<String> _inFlightCanonical = <String>{};

  String _canonical(String targetId) {
    if (!RustLib.instance.initialized) return targetId.trim().toLowerCase();
    return frb.canonicalizePhysicalTargetId(raw: targetId);
  }

  @override
  bool isTargetBusy(String targetId) {
    final canonical = _canonical(targetId);
    if (_inFlightCanonical.contains(canonical)) return true;
    if (!RustLib.instance.initialized) return false;
    return frb.transportIsTargetLeased(canonicalTargetId: canonical);
  }

  @override
  HostAdmissionResult tryAcquire({
    required String targetId,
    required String jobId,
    required HostJobKind kind,
  }) {
    final canonical = _canonical(targetId);
    if (_inFlightCanonical.contains(canonical)) {
      return HostAdmissionResult.denied(
        'Target "$canonical" busy (playlist delivery already in flight)',
      );
    }
    if (RustLib.instance.initialized &&
        frb.transportIsTargetLeased(canonicalTargetId: canonical)) {
      return HostAdmissionResult.denied(
        'Target "$canonical" busy (active transport lease)',
      );
    }
    _inFlightCanonical.add(canonical);
    return HostAdmissionResult.admitted(
      HostAdmissionLease(
        targetId: targetId,
        jobId: jobId,
        kind: kind,
        onRelease: () => _inFlightCanonical.remove(canonical),
      ),
    );
  }
}

/// Explicit transport outcome classification (`OD-52`).
enum TransportOutcomeKind {
  /// Device confirmed a completed display refresh. Only this advances
  /// `lastCompleted*`.
  refreshCompleted,

  /// Transport acknowledged frame/upload delivery, but refresh completion was
  /// NOT established. Never advances `lastCompleted*`.
  transportAckOnly,

  /// Target display is offline or unreachable; eligible for retry within slot.
  targetOffline,

  /// Target or transport is temporarily busy; eligible for retry within slot.
  busy,

  /// Send was cancelled before completion.
  cancelled,

  /// Non-retryable delivery failure.
  failed,
}

/// Result returned by [PlaylistTransport.send].
@immutable
class TransportSendOutcome {
  const TransportSendOutcome(this.kind, {this.message});

  static const TransportSendOutcome refreshCompleted = TransportSendOutcome(
    TransportOutcomeKind.refreshCompleted,
  );

  static const TransportSendOutcome transportAckOnly = TransportSendOutcome(
    TransportOutcomeKind.transportAckOnly,
    message: 'Transport acknowledged without confirmed refresh completion',
  );

  static const TransportSendOutcome cancelled = TransportSendOutcome(
    TransportOutcomeKind.cancelled,
    message: 'Cancelled',
  );

  factory TransportSendOutcome.offline([String? message]) =>
      TransportSendOutcome(
        TransportOutcomeKind.targetOffline,
        message: message ?? 'Target offline',
      );

  factory TransportSendOutcome.busy([String? message]) => TransportSendOutcome(
    TransportOutcomeKind.busy,
    message: message ?? 'Target busy',
  );

  factory TransportSendOutcome.failed(String message) =>
      TransportSendOutcome(TransportOutcomeKind.failed, message: message);

  final TransportOutcomeKind kind;
  final String? message;

  bool get isRefreshCompleted => kind == TransportOutcomeKind.refreshCompleted;

  bool get isRetryable =>
      kind == TransportOutcomeKind.targetOffline ||
      kind == TransportOutcomeKind.busy ||
      kind == TransportOutcomeKind.transportAckOnly;
}

/// Fully resolved delivery request handed to [PlaylistTransport].
@immutable
class PlaylistSendRequest {
  const PlaylistSendRequest({
    required this.attemptId,
    required this.slotId,
    required this.laneId,
    required this.playlistId,
    required this.targetProfile,
    required this.assetId,
    required this.assetBytes,
    required this.resolvedSettings,
    required this.trigger,
  });

  final int attemptId;
  final int slotId;
  final String laneId;
  final String playlistId;
  final TargetDisplayProfile targetProfile;
  final String assetId;
  final Uint8List assetBytes;
  final ResolvedImageSettings resolvedSettings;
  final SlotTrigger trigger;
}

/// Portable transport boundary for delivering a resolved playlist image.
abstract class PlaylistTransport {
  Future<TransportSendOutcome> send(PlaylistSendRequest request);
  void cancel(int attemptId);
}

/// Per-attempt route & provenance observation reported by real transport
/// delegates so [PlatformAdapterPlaylistTransport] never conflates LAN vs BLE
/// routes or tags loopback/simulated runs as physical (`OD-151`).
abstract class PlaylistDelegateSendObservation {
  ({PlaylistTransportKind? actualTransport, bool simulatedOrLoopback})?
  takeSendObservation(int attemptId);
}

/// Production [PlaylistTransport] adapter routing playlist deliveries through
/// the real [BleBridgeController] / `TransportRunner` (`BLE` / `Wi-Fi` / `Thread`).
class BleControllerPlaylistTransport
    implements PlaylistTransport, PlaylistDelegateSendObservation {
  BleControllerPlaylistTransport({required this.ble});

  final BleBridgeController ble;
  final Map<int, String> _activeTargetByAttempt = {};
  final Map<
    int,
    ({PlaylistTransportKind? actualTransport, bool simulatedOrLoopback})
  >
  _observationsByAttempt = {};

  /// Resolves the pre-send [PlaylistTransportKind] for [targetId] on [platform]
  /// before `PlatformAdapterPlaylistTransport` checks platform capability support.
  static PlaylistTransportKind resolvePreSendTransportKind(
    BleBridgeController ble,
    String targetId, {
    required StudioRuntimePlatform platform,
  }) {
    final normalized = targetId.trim().toLowerCase();
    final isExplicitLan = normalized.startsWith('lan:');
    if (platform == StudioRuntimePlatform.web) {
      return isExplicitLan
          ? PlaylistTransportKind.threadTcp
          : PlaylistTransportKind.webBluetooth;
    }
    if (isExplicitLan ||
        (ble.isLanReachable(targetId) && !ble.isHeard(targetId))) {
      return PlaylistTransportKind.threadTcp;
    }
    return PlaylistTransportKind.ble;
  }

  static bool isLoopbackTarget(BleBridgeController ble, String targetId) {
    final normalized = targetId.trim().toLowerCase();
    if (normalized.startsWith('lan:127.0.0.1') ||
        normalized.startsWith('lan:localhost') ||
        normalized.startsWith('lan:[::1]') ||
        normalized.startsWith('lan:::1')) {
      return true;
    }
    final ep =
        ble.routeAvailabilityFor(targetId).lanEndpoint ??
        ble.transportRunner.resolveBinding(targetId).lanEndpoint;
    if (ep != null) {
      final host = ep.host.trim().toLowerCase();
      if (host == '127.0.0.1' ||
          host == 'localhost' ||
          host == '::1' ||
          host == '[::1]') {
        return true;
      }
    }
    return false;
  }

  @override
  ({PlaylistTransportKind? actualTransport, bool simulatedOrLoopback})?
  takeSendObservation(int attemptId) =>
      _observationsByAttempt.remove(attemptId);

  Future<Uint8List> _prepareCroppedBytesIfNeeded(
    Uint8List assetBytes,
    ResolvedImageSettings s,
    TargetDisplayProfile profile,
  ) async {
    if (s.crop == CropRect.full || !RustLib.instance.initialized) {
      return assetBytes;
    }
    try {
      final rendered = await frb.smartCropRenderEncoded(
        req: frb.SmartCropEncodedPreviewRequest(
          generation: BigInt.one,
          bytes: assetBytes,
          targetWidth: profile.width,
          targetHeight: profile.height,
          colorSchemeWire: profile.colorSchemeWire,
          algorithm: s.algorithm,
          deviceRotationDeg: s.rotationDeg,
          userRotationDeg: 0.0,
          flipHorizontal: false,
          flipVertical: false,
          fitMode: s.fitMode,
          aspectPreset: 'free',
          manualCrop: frb.SmartCropRectDto(
            x: s.crop.left,
            y: s.crop.top,
            width: s.crop.width,
            height: s.crop.height,
          ),
          saliencyFraming: false,
          contrast: s.contrast,
          exposure: s.exposure,
          saturation: s.saturation,
          autoContrast: s.autoContrast,
          toneMapKnee: s.toneMapKnee,
          gamma: 1.0,
          shadowBoost: 0.0,
          highlightCompress: 0.0,
          vibrance: 0.0,
          sharpen: 0.0,
          mattePx: 0,
          refineDithering: false,
          dbsMaxPasses: 0,
        ),
      );
      final src = rendered.sourceRgba;
      if (src != null &&
          src.length == rendered.width * rendered.height * 4 &&
          rendered.width > 0 &&
          rendered.height > 0) {
        return await frb.encodeRgbaToPng(
          width: rendered.width,
          height: rendered.height,
          rgba: src,
        );
      }
    } catch (_) {
      // Fall back to uncropped encoded bytes so delivery still proceeds.
    }
    return assetBytes;
  }

  @override
  Future<TransportSendOutcome> send(PlaylistSendRequest request) async {
    final targetId = request.targetProfile.targetId;
    _activeTargetByAttempt[request.attemptId] = targetId;
    try {
      final s = request.resolvedSettings;
      final hasCustomCrop = s.crop != CropRect.full;
      final encodedBytes = await _prepareCroppedBytesIfNeeded(
        request.assetBytes,
        s,
        request.targetProfile,
      );
      final preCropped = !identical(encodedBytes, request.assetBytes) && hasCustomCrop;
      final report = await ble.sendTestPattern(
        deviceKeyOverride: targetId,
        refreshMode: s.refreshMode,
        algorithm: s.algorithm,
        colorSchemeWire: request.targetProfile.colorSchemeWire,
        encodedImage: encodedBytes,
        rotationDeg: preCropped ? 0 : s.rotationDeg,
        fitMode: preCropped ? 'stretch' : s.fitMode,
        contrast: s.contrast,
        exposure: s.exposure,
        saturation: s.saturation,
        toneMapKnee: s.toneMapKnee,
        autoContrast: s.autoContrast,
        trigger: 'playlist',
      );
      final usedRoute = ble.lastUploadTransportForDevice(targetId);
      final actualKind = switch (usedRoute) {
        'lan' => PlaylistTransportKind.threadTcp,
        'ble' => PlaylistTransportKind.ble,
        _ => null,
      };
      final isSimOrLoopback =
          ble.simulated ||
          (report?.simulated ?? false) ||
          (usedRoute == 'lan' && isLoopbackTarget(ble, targetId));
      _observationsByAttempt[request.attemptId] = (
        actualTransport: actualKind,
        simulatedOrLoopback: isSimOrLoopback,
      );
      if (report == null) {
        return TransportSendOutcome.offline(
          'Display "${request.targetProfile.label}" is not currently reachable.',
        );
      }
      final formattedErr = report.error != null
          ? formatStudioError(report.error!, context: 'playlist.send')
          : null;
      return switch (report.outcome) {
        'completed' => TransportSendOutcome.refreshCompleted,
        'cancelled' => TransportSendOutcome.cancelled,
        'busy' => TransportSendOutcome.busy(formattedErr),
        'route_unavailable' => TransportSendOutcome.offline(formattedErr),
        'uncertain' => TransportSendOutcome.transportAckOnly,
        _ => TransportSendOutcome.failed(
          formattedErr ?? 'Upload failed (${report.outcome})',
        ),
      };
    } catch (err) {
      _observationsByAttempt[request.attemptId] = (
        actualTransport: null,
        simulatedOrLoopback: ble.simulated || isLoopbackTarget(ble, targetId),
      );
      return TransportSendOutcome.failed(
        formatStudioError(err, context: 'playlist.send'),
      );
    } finally {
      _activeTargetByAttempt.remove(request.attemptId);
    }
  }

  @override
  void cancel(int attemptId) {
    final targetId = _activeTargetByAttempt.remove(attemptId);
    if (targetId != null) {
      ble.cancelUpload(deviceKey: targetId);
    }
  }
}

/// Durable persistence boundary for [PlaylistSchedulerSnapshot].
abstract class PlaylistStateStore {
  void save(PlaylistSchedulerSnapshot snapshot);
  PlaylistSchedulerSnapshot? load();
}

/// Durable JSON file-backed [PlaylistStateStore] using atomic temp-file rename.
class FilePlaylistStateStore implements PlaylistStateStore {
  FilePlaylistStateStore({required String filePath})
    : _filePath = filePath; // ignore: prefer_initializing_formals

  String _filePath;
  String get filePath => _filePath;

  /// Rebinds the backing snapshot file path (e.g. after Android `filesDir`
  /// resolves asynchronously).
  void rebindFilePath(String newFilePath) {
    _filePath = newFilePath;
  }

  @override
  void save(PlaylistSchedulerSnapshot snapshot) {
    writeLocalFileStringAtomicSync(_filePath, snapshot.encodeJson());
  }

  @override
  PlaylistSchedulerSnapshot? load() {
    try {
      final raw = readLocalFileStringSync(_filePath);
      if (raw == null || raw.trim().isEmpty) return null;
      return PlaylistSchedulerSnapshot.decodeJson(raw);
    } catch (_) {
      return null;
    }
  }
}

/// In-memory JSON-backed [PlaylistStateStore] for deterministic unit tests.
class InMemoryPlaylistStateStore implements PlaylistStateStore {
  String? _encodedJson;
  int _saveCount = 0;

  int get saveCount => _saveCount;
  String? get rawJson => _encodedJson;

  @override
  void save(PlaylistSchedulerSnapshot snapshot) {
    _encodedJson = snapshot.encodeJson();
    _saveCount++;
  }

  @override
  PlaylistSchedulerSnapshot? load() {
    final raw = _encodedJson;
    if (raw == null) return null;
    return PlaylistSchedulerSnapshot.decodeJson(raw);
  }
}
