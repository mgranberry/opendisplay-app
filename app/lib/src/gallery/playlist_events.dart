import 'package:flutter/foundation.dart';

import 'gallery_asset_store.dart';
import 'playlist_models.dart';
import 'playlist_transport.dart';

/// Base class for observable scheduler events and diagnostics (`OD-52`).
@immutable
sealed class PlaylistEvent {
  const PlaylistEvent({required this.atUtc, required this.laneId});

  final DateTime atUtc;
  final String laneId;
}

final class SlotPersistedEvent extends PlaylistEvent {
  const SlotPersistedEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.assetId,
    required this.trigger,
  });

  final int slotId;
  final String assetId;
  final SlotTrigger trigger;
}

final class TargetAttemptStartedEvent extends PlaylistEvent {
  const TargetAttemptStartedEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.attemptId,
    required this.targetId,
    required this.assetId,
  });

  final int slotId;
  final int attemptId;
  final String targetId;
  final String assetId;
}

final class TargetRefreshCompletedEvent extends PlaylistEvent {
  const TargetRefreshCompletedEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.attemptId,
    required this.targetId,
    required this.assetId,
  });

  final int slotId;
  final int attemptId;
  final String targetId;
  final String assetId;
}

final class TargetAckWithoutRefreshEvent extends PlaylistEvent {
  const TargetAckWithoutRefreshEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.attemptId,
    required this.targetId,
    required this.assetId,
    required this.reason,
  });

  final int slotId;
  final int attemptId;
  final String targetId;
  final String assetId;
  final String reason;
}

final class TargetRetryableFailureEvent extends PlaylistEvent {
  const TargetRetryableFailureEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.targetId,
    required this.assetId,
    required this.reason,
  });

  final int slotId;
  final String targetId;
  final String assetId;
  final String reason;
}

final class TargetTerminalFailureEvent extends PlaylistEvent {
  const TargetTerminalFailureEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.targetId,
    required this.assetId,
    required this.reason,
  });

  final int slotId;
  final String targetId;
  final String assetId;
  final String reason;
}

final class AssetUnavailableEvent extends PlaylistEvent {
  const AssetUnavailableEvent({
    required super.atUtc,
    required super.laneId,
    required this.playlistId,
    required this.assetId,
    required this.availability,
    required this.reason,
  });

  final String playlistId;
  final String assetId;
  final AssetAvailability availability;
  final String reason;
}

final class AdmissionDeniedEvent extends PlaylistEvent {
  const AdmissionDeniedEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.targetId,
    required this.reason,
  });

  final int slotId;
  final String targetId;
  final String reason;
}

final class StaleCompletionIgnoredEvent extends PlaylistEvent {
  const StaleCompletionIgnoredEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.attemptId,
    required this.targetId,
    required this.outcome,
  });

  final int slotId;
  final int attemptId;
  final String targetId;
  final TransportSendOutcome outcome;
}

final class MissedSlotsSkippedEvent extends PlaylistEvent {
  const MissedSlotsSkippedEvent({
    required super.atUtc,
    required super.laneId,
    required this.missedCount,
    required this.nextDeadlineUtc,
  });

  final int missedCount;
  final DateTime nextDeadlineUtc;
}

final class ClockAdjustedEvent extends PlaylistEvent {
  const ClockAdjustedEvent({
    required super.atUtc,
    required super.laneId,
    required this.previousNextDeadlineUtc,
    required this.newNextDeadlineUtc,
  });

  final DateTime previousNextDeadlineUtc;
  final DateTime newNextDeadlineUtc;
}

final class SlotCancelledEvent extends PlaylistEvent {
  const SlotCancelledEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.reason,
  });

  final int slotId;
  final String reason;
}

/// Pure, portable, deterministic gallery playlist playback & scheduling engine
/// (`OD-52`).
///
/// Single authoritative owner of:
/// - ordered cycling & cycle-exhausting shuffle without repeats
/// - persisting slot choice before fan-out so retries/restarts never re-draw
/// - group-synchronized slots vs independent per-tag schedules
/// - play, pause, next, cancel, and Send-now (leaving next slot unchanged by default)
/// - missed-slot skipping (zero catch-up burst, zero double advancement)
/// - forward and backward clock jump handling
/// - per-target `lastAttempted` vs `lastCompleted` separation (transport ACK
///   alone never marks refresh completed)
/// - strict `(laneId, slotId, attemptId)` correlation dropping stale completions
