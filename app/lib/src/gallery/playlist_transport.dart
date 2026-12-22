import 'package:flutter/foundation.dart';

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

/// Exclusive per-target host admission gate.
class InMemoryHostAdmissionGate implements HostAdmissionGate {
  final Map<String, String> _activeJobByTarget = {};

  @override
  bool isTargetBusy(String targetId) =>
      _activeJobByTarget.containsKey(targetId);

  String? activeJobFor(String targetId) => _activeJobByTarget[targetId];

  @override
  HostAdmissionResult tryAcquire({
    required String targetId,
    required String jobId,
    required HostJobKind kind,
  }) {
    final existing = _activeJobByTarget[targetId];
    if (existing != null) {
      return HostAdmissionResult.denied(
        'Target "$targetId" busy with job "$existing"',
      );
    }
    _activeJobByTarget[targetId] = jobId;
    return HostAdmissionResult.admitted(
      HostAdmissionLease(
        targetId: targetId,
        jobId: jobId,
        kind: kind,
        onRelease: () {
          if (_activeJobByTarget[targetId] == jobId) {
            _activeJobByTarget.remove(targetId);
          }
        },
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

/// Durable persistence boundary for [PlaylistSchedulerSnapshot].
abstract class PlaylistStateStore {
  void save(PlaylistSchedulerSnapshot snapshot);
  PlaylistSchedulerSnapshot? load();
}

/// In-memory JSON-backed [PlaylistStateStore] that exercises full JSON
/// round-trip serialization on every save/load.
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
