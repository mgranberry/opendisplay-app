import 'dart:convert';

import 'package:flutter/foundation.dart';

import 'gallery_settings.dart';

/// How a playlist selects the next image (`OD-52`).
enum PlaylistPlaybackMode {
  /// Only changes when explicitly selected or sent manually.
  manual,

  /// Cycles through `assetIds` in list order, wrapping to index 0.
  ordered,

  /// Shuffles without repeats within a cycle; refills when the cycle exhausts.
  shuffle,
}

/// Whether targets share one synchronized slot or own independent schedules.
enum PlaylistScheduleScope {
  /// One group slot chooses one image and fans out to all targets in the group.
  group,

  /// Each target owns an independent lane with its own cursor/bag and timing.
  independentPerTag,
}

/// Lifecycle state of a scheduled lane.
enum PlaylistRunState {
  playing,
  paused,
}

/// What initiated an [ActiveSlotState].
enum SlotTrigger {
  scheduled,
  manualSendNow,
  manualNext,
}

/// Delivery phase of one target within an [ActiveSlotState].
enum SlotTargetPhase {
  pending,
  inFlight,
  completed,
  retryableFailure,
  terminalFailure,
}

/// Per-target delivery status inside an active slot.
@immutable
class SlotTargetState {
  const SlotTargetState({
    required this.phase,
    this.attemptId,
    this.attemptCount = 0,
    this.lastError,
  });

  final SlotTargetPhase phase;
  final int? attemptId;
  final int attemptCount;
  final String? lastError;

  bool get needsDelivery =>
      phase == SlotTargetPhase.pending ||
      phase == SlotTargetPhase.retryableFailure;

  bool get isTerminal =>
      phase == SlotTargetPhase.completed ||
      phase == SlotTargetPhase.terminalFailure;

  SlotTargetState copyWith({
    SlotTargetPhase? phase,
    int? attemptId,
    bool clearAttemptId = false,
    int? attemptCount,
    String? lastError,
    bool clearLastError = false,
  }) => SlotTargetState(
    phase: phase ?? this.phase,
    attemptId: clearAttemptId ? null : (attemptId ?? this.attemptId),
    attemptCount: attemptCount ?? this.attemptCount,
    lastError: clearLastError ? null : (lastError ?? this.lastError),
  );

  Map<String, Object?> toJson() => {
    'phase': phase.name,
    if (attemptId != null) 'attemptId': attemptId,
    'attemptCount': attemptCount,
    if (lastError != null) 'lastError': lastError,
  };

  factory SlotTargetState.fromJson(Map<String, Object?> json) {
    final phaseName = json['phase'] as String? ?? SlotTargetPhase.pending.name;
    return SlotTargetState(
      phase: SlotTargetPhase.values.firstWhere(
        (v) => v.name == phaseName,
        orElse: () => SlotTargetPhase.pending,
      ),
      attemptId: (json['attemptId'] as num?)?.toInt(),
      attemptCount: (json['attemptCount'] as num?)?.toInt() ?? 0,
      lastError: json['lastError'] as String?,
    );
  }
}

/// Persisted slot choice locked in BEFORE fan-out so retries or restarts never
/// draw a different image (`OD-52`).
@immutable
class ActiveSlotState {
  const ActiveSlotState({
    required this.slotId,
    required this.assetId,
    required this.slotStartedAtUtc,
    required this.trigger,
    required this.targetStates,
    this.slotExpiresAtUtc,
  });

  final int slotId;
  final String assetId;
  final DateTime slotStartedAtUtc;
  final DateTime? slotExpiresAtUtc;
  final SlotTrigger trigger;
  final Map<String, SlotTargetState> targetStates;

  bool get allCompleted =>
      targetStates.values.every((s) => s.phase == SlotTargetPhase.completed);

  bool get hasIncompleteTargets =>
      targetStates.values.any((s) => !s.isTerminal);

  bool get hasInFlightTargets =>
      targetStates.values.any((s) => s.phase == SlotTargetPhase.inFlight);

  ActiveSlotState copyWith({
    Map<String, SlotTargetState>? targetStates,
    DateTime? slotExpiresAtUtc,
    bool clearSlotExpiresAtUtc = false,
  }) => ActiveSlotState(
    slotId: slotId,
    assetId: assetId,
    slotStartedAtUtc: slotStartedAtUtc,
    slotExpiresAtUtc: clearSlotExpiresAtUtc
        ? null
        : (slotExpiresAtUtc ?? this.slotExpiresAtUtc),
    trigger: trigger,
    targetStates: targetStates ?? this.targetStates,
  );

  Map<String, Object?> toJson() => {
    'slotId': slotId,
    'assetId': assetId,
    'slotStartedAtUtc': slotStartedAtUtc.toUtc().toIso8601String(),
    if (slotExpiresAtUtc != null)
      'slotExpiresAtUtc': slotExpiresAtUtc!.toUtc().toIso8601String(),
    'trigger': trigger.name,
    'targetStates': {
      for (final entry in targetStates.entries) entry.key: entry.value.toJson(),
    },
  };

  factory ActiveSlotState.fromJson(Map<String, Object?> json) {
    final triggerName =
        json['trigger'] as String? ?? SlotTrigger.scheduled.name;
    final rawTargets =
        json['targetStates'] as Map<String, Object?>? ?? const {};
    return ActiveSlotState(
      slotId: (json['slotId'] as num).toInt(),
      assetId: json['assetId'] as String,
      slotStartedAtUtc: DateTime.parse(
        json['slotStartedAtUtc'] as String,
      ).toUtc(),
      slotExpiresAtUtc: json['slotExpiresAtUtc'] is String
          ? DateTime.parse(json['slotExpiresAtUtc']! as String).toUtc()
          : null,
      trigger: SlotTrigger.values.firstWhere(
        (v) => v.name == triggerName,
        orElse: () => SlotTrigger.scheduled,
      ),
      targetStates: Map.unmodifiable({
        for (final entry in rawTargets.entries)
          if (entry.value is Map<String, Object?>)
            entry.key: SlotTargetState.fromJson(
              entry.value! as Map<String, Object?>,
            ),
      }),
    );
  }
}

/// Separate per-target attempted and completed delivery records (`OD-52`).
///
/// A transport acknowledgement alone never updates `lastCompleted*`.
@immutable
class TargetDeliveryRecord {
  const TargetDeliveryRecord({
    this.lastAttemptedAssetId,
    this.lastAttemptedAtUtc,
    this.lastAttemptedSlotId,
    this.lastCompletedAssetId,
    this.lastCompletedAtUtc,
    this.lastCompletedSlotId,
    this.lastError,
  });

  static const TargetDeliveryRecord empty = TargetDeliveryRecord();

  final String? lastAttemptedAssetId;
  final DateTime? lastAttemptedAtUtc;
  final int? lastAttemptedSlotId;
  final String? lastCompletedAssetId;
  final DateTime? lastCompletedAtUtc;
  final int? lastCompletedSlotId;
  final String? lastError;

  TargetDeliveryRecord recordAttempt({
    required String assetId,
    required DateTime atUtc,
    required int slotId,
  }) => TargetDeliveryRecord(
    lastAttemptedAssetId: assetId,
    lastAttemptedAtUtc: atUtc.toUtc(),
    lastAttemptedSlotId: slotId,
    lastCompletedAssetId: lastCompletedAssetId,
    lastCompletedAtUtc: lastCompletedAtUtc,
    lastCompletedSlotId: lastCompletedSlotId,
    lastError: lastError,
  );

  TargetDeliveryRecord recordCompleted({
    required String assetId,
    required DateTime atUtc,
    required int slotId,
  }) => TargetDeliveryRecord(
    lastAttemptedAssetId: lastAttemptedAssetId ?? assetId,
    lastAttemptedAtUtc: lastAttemptedAtUtc ?? atUtc.toUtc(),
    lastAttemptedSlotId: lastAttemptedSlotId ?? slotId,
    lastCompletedAssetId: assetId,
    lastCompletedAtUtc: atUtc.toUtc(),
    lastCompletedSlotId: slotId,
    lastError: null,
  );

  TargetDeliveryRecord recordFailure(String error) => TargetDeliveryRecord(
    lastAttemptedAssetId: lastAttemptedAssetId,
    lastAttemptedAtUtc: lastAttemptedAtUtc,
    lastAttemptedSlotId: lastAttemptedSlotId,
    lastCompletedAssetId: lastCompletedAssetId,
    lastCompletedAtUtc: lastCompletedAtUtc,
    lastCompletedSlotId: lastCompletedSlotId,
    lastError: error,
  );

  Map<String, Object?> toJson() => {
    if (lastAttemptedAssetId != null)
      'lastAttemptedAssetId': lastAttemptedAssetId,
    if (lastAttemptedAtUtc != null)
      'lastAttemptedAtUtc': lastAttemptedAtUtc!.toUtc().toIso8601String(),
    if (lastAttemptedSlotId != null) 'lastAttemptedSlotId': lastAttemptedSlotId,
    if (lastCompletedAssetId != null)
      'lastCompletedAssetId': lastCompletedAssetId,
    if (lastCompletedAtUtc != null)
      'lastCompletedAtUtc': lastCompletedAtUtc!.toUtc().toIso8601String(),
    if (lastCompletedSlotId != null) 'lastCompletedSlotId': lastCompletedSlotId,
    if (lastError != null) 'lastError': lastError,
  };

  factory TargetDeliveryRecord.fromJson(Map<String, Object?> json) =>
      TargetDeliveryRecord(
        lastAttemptedAssetId: json['lastAttemptedAssetId'] as String?,
        lastAttemptedAtUtc: json['lastAttemptedAtUtc'] is String
            ? DateTime.parse(json['lastAttemptedAtUtc']! as String).toUtc()
            : null,
        lastAttemptedSlotId: (json['lastAttemptedSlotId'] as num?)?.toInt(),
        lastCompletedAssetId: json['lastCompletedAssetId'] as String?,
        lastCompletedAtUtc: json['lastCompletedAtUtc'] is String
            ? DateTime.parse(json['lastCompletedAtUtc']! as String).toUtc()
            : null,
        lastCompletedSlotId: (json['lastCompletedSlotId'] as num?)?.toInt(),
        lastError: json['lastError'] as String?,
      );
}

/// Editable definition of a portable gallery playlist (`OD-52`, `OD-150`).
@immutable
class PlaylistDefinition {
  const PlaylistDefinition({
    required this.id,
    required this.assetIds,
    required this.targetIds,
    required this.interval,
    this.name = '',
    this.groupSettings = ImageRenderOverrides.empty,
    this.imageOverrides = const {},
    this.scheduleScope = PlaylistScheduleScope.group,
    this.perTargetIntervals = const {},
    this.playbackMode = PlaylistPlaybackMode.shuffle,
    this.sendNowResetsSchedule = false,
  });

  final String id;
  final String name;

  /// Ordered list of durable retained image IDs.
  final List<String> assetIds;

  /// Editable group defaults applied over display defaults.
  final ImageRenderOverrides groupSettings;

  /// Sparse per-image overrides keyed by `assetId`.
  final Map<String, ImageRenderOverrides> imageOverrides;

  /// Target display IDs assigned to this playlist.
  final List<String> targetIds;

  /// Group-synchronized slots vs independent per-tag schedules.
  final PlaylistScheduleScope scheduleScope;

  /// Default periodic interval between slots.
  final Duration interval;

  /// Optional per-target interval overrides used in
  /// [PlaylistScheduleScope.independentPerTag] mode.
  final Map<String, Duration> perTargetIntervals;

  /// Selection mode; defaults to [PlaylistPlaybackMode.shuffle].
  final PlaylistPlaybackMode playbackMode;

  /// Defaults to `false`: `Send now` leaves the next scheduled slot unchanged.
  final bool sendNowResetsSchedule;

  Duration intervalForTarget(String targetId) =>
      perTargetIntervals[targetId] ?? interval;

  PlaylistDefinition copyWith({
    String? name,
    List<String>? assetIds,
    ImageRenderOverrides? groupSettings,
    Map<String, ImageRenderOverrides>? imageOverrides,
    List<String>? targetIds,
    PlaylistScheduleScope? scheduleScope,
    Duration? interval,
    Map<String, Duration>? perTargetIntervals,
    PlaylistPlaybackMode? playbackMode,
    bool? sendNowResetsSchedule,
  }) => PlaylistDefinition(
    id: id,
    name: name ?? this.name,
    assetIds: assetIds ?? this.assetIds,
    groupSettings: groupSettings ?? this.groupSettings,
    imageOverrides: imageOverrides ?? this.imageOverrides,
    targetIds: targetIds ?? this.targetIds,
    scheduleScope: scheduleScope ?? this.scheduleScope,
    interval: interval ?? this.interval,
    perTargetIntervals: perTargetIntervals ?? this.perTargetIntervals,
    playbackMode: playbackMode ?? this.playbackMode,
    sendNowResetsSchedule: sendNowResetsSchedule ?? this.sendNowResetsSchedule,
  );

  Map<String, Object?> toJson() => {
    'id': id,
    'name': name,
    'assetIds': assetIds,
    'groupSettings': groupSettings.toJson(),
    'imageOverrides': {
      for (final entry in imageOverrides.entries)
        entry.key: entry.value.toJson(),
    },
    'targetIds': targetIds,
    'scheduleScope': scheduleScope.name,
    'intervalMs': interval.inMilliseconds,
    'perTargetIntervalsMs': {
      for (final entry in perTargetIntervals.entries)
        entry.key: entry.value.inMilliseconds,
    },
    'playbackMode': playbackMode.name,
    'sendNowResetsSchedule': sendNowResetsSchedule,
  };

  factory PlaylistDefinition.fromJson(Map<String, Object?> json) {
    final scopeName =
        json['scheduleScope'] as String? ?? PlaylistScheduleScope.group.name;
    final modeName =
        json['playbackMode'] as String? ?? PlaylistPlaybackMode.shuffle.name;
    final rawOverrides =
        json['imageOverrides'] as Map<String, Object?>? ?? const {};
    final rawIntervals =
        json['perTargetIntervalsMs'] as Map<String, Object?>? ?? const {};
    return PlaylistDefinition(
      id: json['id'] as String,
      name: json['name'] as String? ?? '',
      assetIds: List.unmodifiable(
        (json['assetIds'] as List<Object?>? ?? const []).whereType<String>(),
      ),
      groupSettings: json['groupSettings'] is Map<String, Object?>
          ? ImageRenderOverrides.fromJson(
              json['groupSettings']! as Map<String, Object?>,
            )
          : ImageRenderOverrides.empty,
      imageOverrides: Map.unmodifiable({
        for (final entry in rawOverrides.entries)
          if (entry.value is Map<String, Object?>)
            entry.key: ImageRenderOverrides.fromJson(
              entry.value! as Map<String, Object?>,
            ),
      }),
      targetIds: List.unmodifiable(
        (json['targetIds'] as List<Object?>? ?? const []).whereType<String>(),
      ),
      scheduleScope: PlaylistScheduleScope.values.firstWhere(
        (v) => v.name == scopeName,
        orElse: () => PlaylistScheduleScope.group,
      ),
      interval: Duration(
        milliseconds: (json['intervalMs'] as num?)?.toInt() ?? 60000,
      ),
      perTargetIntervals: Map.unmodifiable({
        for (final entry in rawIntervals.entries)
          if (entry.value is num)
            entry.key: Duration(milliseconds: (entry.value! as num).toInt()),
      }),
      playbackMode: PlaylistPlaybackMode.values.firstWhere(
        (v) => v.name == modeName,
        orElse: () => PlaylistPlaybackMode.shuffle,
      ),
      sendNowResetsSchedule: json['sendNowResetsSchedule'] as bool? ?? false,
    );
  }
}

/// Persisted runtime state for one scheduling lane (either a whole target group
/// or a single independent target).
@immutable
class ScheduleLaneState {
  const ScheduleLaneState({
    required this.laneId,
    required this.playlistId,
    required this.targetIds,
    this.status = PlaylistRunState.paused,
    this.anchorUtc,
    this.nextDeadlineUtc,
    this.orderedCursor = 0,
    this.shuffleBag = const [],
    this.shuffleCycleCount = 0,
    this.selectedAssetId,
    this.activeSlot,
    this.perTargetHistory = const {},
  });

  final String laneId;
  final String playlistId;
  final List<String> targetIds;
  final PlaylistRunState status;
  final DateTime? anchorUtc;
  final DateTime? nextDeadlineUtc;
  final int orderedCursor;
  final List<String> shuffleBag;
  final int shuffleCycleCount;
  final String? selectedAssetId;
  final ActiveSlotState? activeSlot;
  final Map<String, TargetDeliveryRecord> perTargetHistory;

  TargetDeliveryRecord historyFor(String targetId) =>
      perTargetHistory[targetId] ?? TargetDeliveryRecord.empty;

  ScheduleLaneState copyWith({
    List<String>? targetIds,
    PlaylistRunState? status,
    DateTime? anchorUtc,
    bool clearAnchorUtc = false,
    DateTime? nextDeadlineUtc,
    bool clearNextDeadlineUtc = false,
    int? orderedCursor,
    List<String>? shuffleBag,
    int? shuffleCycleCount,
    String? selectedAssetId,
    bool clearSelectedAssetId = false,
    ActiveSlotState? activeSlot,
    bool clearActiveSlot = false,
    Map<String, TargetDeliveryRecord>? perTargetHistory,
  }) => ScheduleLaneState(
    laneId: laneId,
    playlistId: playlistId,
    targetIds: targetIds ?? this.targetIds,
    status: status ?? this.status,
    anchorUtc: clearAnchorUtc ? null : (anchorUtc ?? this.anchorUtc),
    nextDeadlineUtc: clearNextDeadlineUtc
        ? null
        : (nextDeadlineUtc ?? this.nextDeadlineUtc),
    orderedCursor: orderedCursor ?? this.orderedCursor,
    shuffleBag: shuffleBag ?? this.shuffleBag,
    shuffleCycleCount: shuffleCycleCount ?? this.shuffleCycleCount,
    selectedAssetId: clearSelectedAssetId
        ? null
        : (selectedAssetId ?? this.selectedAssetId),
    activeSlot: clearActiveSlot ? null : (activeSlot ?? this.activeSlot),
    perTargetHistory: perTargetHistory ?? this.perTargetHistory,
  );

  Map<String, Object?> toJson() => {
    'laneId': laneId,
    'playlistId': playlistId,
    'targetIds': targetIds,
    'status': status.name,
    if (anchorUtc != null) 'anchorUtc': anchorUtc!.toUtc().toIso8601String(),
    if (nextDeadlineUtc != null)
      'nextDeadlineUtc': nextDeadlineUtc!.toUtc().toIso8601String(),
    'orderedCursor': orderedCursor,
    'shuffleBag': shuffleBag,
    'shuffleCycleCount': shuffleCycleCount,
    if (selectedAssetId != null) 'selectedAssetId': selectedAssetId,
    if (activeSlot != null) 'activeSlot': activeSlot!.toJson(),
    'perTargetHistory': {
      for (final entry in perTargetHistory.entries)
        entry.key: entry.value.toJson(),
    },
  };

  factory ScheduleLaneState.fromJson(Map<String, Object?> json) {
    final statusName =
        json['status'] as String? ?? PlaylistRunState.paused.name;
    final rawHistory =
        json['perTargetHistory'] as Map<String, Object?>? ?? const {};
    return ScheduleLaneState(
      laneId: json['laneId'] as String,
      playlistId: json['playlistId'] as String,
      targetIds: List.unmodifiable(
        (json['targetIds'] as List<Object?>? ?? const []).whereType<String>(),
      ),
      status: PlaylistRunState.values.firstWhere(
        (v) => v.name == statusName,
        orElse: () => PlaylistRunState.paused,
      ),
      anchorUtc: json['anchorUtc'] is String
          ? DateTime.parse(json['anchorUtc']! as String).toUtc()
          : null,
      nextDeadlineUtc: json['nextDeadlineUtc'] is String
          ? DateTime.parse(json['nextDeadlineUtc']! as String).toUtc()
          : null,
      orderedCursor: (json['orderedCursor'] as num?)?.toInt() ?? 0,
      shuffleBag: List.unmodifiable(
        (json['shuffleBag'] as List<Object?>? ?? const []).whereType<String>(),
      ),
      shuffleCycleCount: (json['shuffleCycleCount'] as num?)?.toInt() ?? 0,
      selectedAssetId: json['selectedAssetId'] as String?,
      activeSlot: json['activeSlot'] is Map<String, Object?>
          ? ActiveSlotState.fromJson(
              json['activeSlot']! as Map<String, Object?>,
            )
          : null,
      perTargetHistory: Map.unmodifiable({
        for (final entry in rawHistory.entries)
          if (entry.value is Map<String, Object?>)
            entry.key: TargetDeliveryRecord.fromJson(
              entry.value! as Map<String, Object?>,
            ),
      }),
    );
  }
}

/// Complete serializable snapshot of the scheduler state across restarts.
@immutable
class PlaylistSchedulerSnapshot {
  const PlaylistSchedulerSnapshot({
    this.schemaVersion = currentSchemaVersion,
    required this.nextSlotId,
    required this.nextAttemptId,
    required this.lanes,
    this.playlists = const {},
  });

  static const int currentSchemaVersion = 1;

  final int schemaVersion;
  final int nextSlotId;
  final int nextAttemptId;
  final Map<String, ScheduleLaneState> lanes;
  final Map<String, PlaylistDefinition> playlists;

  Map<String, Object?> toJson() => {
    'schemaVersion': schemaVersion,
    'nextSlotId': nextSlotId,
    'nextAttemptId': nextAttemptId,
    'lanes': {
      for (final entry in lanes.entries) entry.key: entry.value.toJson(),
    },
    'playlists': {
      for (final entry in playlists.entries) entry.key: entry.value.toJson(),
    },
  };

  String encodeJson() => jsonEncode(toJson());

  factory PlaylistSchedulerSnapshot.fromJson(Map<String, Object?> json) {
    final rawLanes = json['lanes'] as Map<String, Object?>? ?? const {};
    final rawPlaylists =
        json['playlists'] as Map<String, Object?>? ?? const {};
    return PlaylistSchedulerSnapshot(
      schemaVersion:
          (json['schemaVersion'] as num?)?.toInt() ?? currentSchemaVersion,
      nextSlotId: (json['nextSlotId'] as num?)?.toInt() ?? 1,
      nextAttemptId: (json['nextAttemptId'] as num?)?.toInt() ?? 1,
      lanes: Map.unmodifiable({
        for (final entry in rawLanes.entries)
          if (entry.value is Map<String, Object?>)
            entry.key: ScheduleLaneState.fromJson(
              entry.value! as Map<String, Object?>,
            ),
      }),
      playlists: Map.unmodifiable({
        for (final entry in rawPlaylists.entries)
          if (entry.value is Map<String, Object?>)
            entry.key: PlaylistDefinition.fromJson(
              entry.value! as Map<String, Object?>,
            ),
      }),
    );
  }

  factory PlaylistSchedulerSnapshot.decodeJson(String encoded) =>
      PlaylistSchedulerSnapshot.fromJson(
        jsonDecode(encoded) as Map<String, Object?>,
      );
}
