import 'dart:io';

import 'package:flutter/foundation.dart';

import '../ble/universal_ble_adapter.dart';
import '../rust/api.dart' as frb;
import '../rust/frb_generated.dart' show RustLib;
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

/// Production [PlaylistTransport] adapter routing playlist deliveries through
/// the real [BleBridgeController] / `TransportRunner` (`BLE` / `Wi-Fi` / `Thread`).
class BleControllerPlaylistTransport implements PlaylistTransport {
  BleControllerPlaylistTransport({required this.ble});

  final BleBridgeController ble;
  final Map<int, String> _activeTargetByAttempt = {};

  @override
  Future<TransportSendOutcome> send(PlaylistSendRequest request) async {
    final targetId = request.targetProfile.targetId;
    _activeTargetByAttempt[request.attemptId] = targetId;
    try {
      final s = request.resolvedSettings;
      final report = await ble.sendTestPattern(
        deviceKeyOverride: targetId,
        refreshMode: s.refreshMode,
        algorithm: s.algorithm,
        encodedImage: request.assetBytes,
        rotationDeg: s.rotationDeg,
        fitMode: s.fitMode,
        contrast: s.contrast,
        exposure: s.exposure,
        saturation: s.saturation,
        toneMapKnee: s.toneMapKnee,
        trigger: 'playlist',
      );
      if (report == null) {
        return TransportSendOutcome.offline('Display "$targetId" not found.');
      }
      return switch (report.outcome) {
        'completed' => TransportSendOutcome.refreshCompleted,
        'cancelled' => TransportSendOutcome.cancelled,
        'busy' => TransportSendOutcome.busy(report.error),
        'route_unavailable' => TransportSendOutcome.offline(report.error),
        'uncertain' => TransportSendOutcome.transportAckOnly,
        _ => TransportSendOutcome.failed(
          report.error ?? 'Upload failed (${report.outcome})',
        ),
      };
    } catch (err) {
      return TransportSendOutcome.failed(err.toString());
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
  FilePlaylistStateStore({required this.filePath});

  final String filePath;

  @override
  void save(PlaylistSchedulerSnapshot snapshot) {
    final file = File(filePath);
    file.parent.createSync(recursive: true);
    final tmp = File('$filePath.tmp');
    tmp.writeAsStringSync(snapshot.encodeJson(), flush: true);
    tmp.renameSync(filePath);
  }

  @override
  PlaylistSchedulerSnapshot? load() {
    final file = File(filePath);
    if (!file.existsSync()) return null;
    try {
      final raw = file.readAsStringSync();
      if (raw.trim().isEmpty) return null;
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
