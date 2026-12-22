import 'package:flutter/foundation.dart';

import '../mock/studio_mocks.dart';
import 'mirror_rules.dart';

/// Immutable decoded snapshot of a committed Rust mirror store document
/// (`OD-161` item 4).
///
/// Separates pure JSON document decoding from [MirrorRuleStore] state
/// publication and listener notification.
@immutable
class CommittedMirrorDocument {
  const CommittedMirrorDocument({
    required this.stateGeneration,
    required this.nextGlobalWakeAtMs,
    required this.policyGeneration,
    required this.policy,
    required this.boardsJson,
    required this.boardGenerations,
    required this.rules,
  });

  final int stateGeneration;
  final int? nextGlobalWakeAtMs;
  final int? policyGeneration;
  final MirrorPolicy? policy;
  final Map<String, Map<String, Object?>> boardsJson;
  final Map<String, int> boardGenerations;
  final Map<String, MirrorRule> rules;

  /// Pure decoder from raw Rust bridge JSON into a [CommittedMirrorDocument].
  /// Returns `null` if the document does not contain a valid `state` object.
  static CommittedMirrorDocument? tryDecode(Map<String, Object?> doc) {
    final docGen = (doc['stateGeneration'] as num?)?.toInt() ?? 0;

    int? nextWake;
    final wakePlan = doc['wakePlan'];
    if (wakePlan is Map<String, Object?>) {
      nextWake = (wakePlan['nextGlobalWakeAtMs'] as num?)?.toInt();
    }

    final state = doc['state'];
    if (state is! Map<String, Object?>) return null;

    int? policyGen;
    MirrorPolicy? policy;
    final policyMap = state['policy'];
    if (policyMap is Map<String, Object?>) {
      policyGen = (policyMap['policyGeneration'] as num?)?.toInt();
      final failClosed = (policyMap['failClosed'] as bool?) ?? false;
      policy = failClosed
          ? const MirrorPolicy(
              notificationsEnabled: false,
              widgetsEnabled: false,
              privacyFilter: MirrorPrivacyFilter.icon,
            )
          : MirrorPolicy.fromJson(policyMap);
    }

    final boardsJson = <String, Map<String, Object?>>{};
    final boardGenerations = <String, int>{};
    final rawBoardGens = state['boardGenerations'];
    if (rawBoardGens is Map<String, Object?>) {
      for (final entry in rawBoardGens.entries) {
        if (entry.value is num) {
          boardGenerations[entry.key] = (entry.value as num).toInt();
        }
      }
    }
    final rawBoards = state['boards'];
    if (rawBoards is Map<String, Object?>) {
      for (final entry in rawBoards.entries) {
        final rec = entry.value;
        if (rec is Map<String, Object?>) {
          final bj = rec['boardJson'];
          if (bj is Map<String, Object?>) {
            boardsJson[entry.key] = Map.unmodifiable(bj);
          }
          final gen = (rec['generation'] as num?)?.toInt();
          if (gen != null) {
            boardGenerations[entry.key] = gen;
          }
        }
      }
    }

    final rules = <String, MirrorRule>{};
    final rawRules = state['rules'];
    if (rawRules is Map<String, Object?>) {
      for (final entry in rawRules.values) {
        if (entry is Map<String, Object?>) {
          final rule = MirrorRule.fromJson(entry);
          if (rule.id.isNotEmpty && rule.sourceId.isNotEmpty) {
            rules[rule.id] = rule;
          }
        }
      }
    }

    return CommittedMirrorDocument(
      stateGeneration: docGen,
      nextGlobalWakeAtMs: nextWake,
      policyGeneration: policyGen,
      policy: policy,
      boardsJson: Map.unmodifiable(boardsJson),
      boardGenerations: Map.unmodifiable(boardGenerations),
      rules: Map.unmodifiable(rules),
    );
  }
}

/// Narrow read-only view over committed mirror rules and policy (`OD-161` item 4).
abstract interface class MirrorRuleReader {
  bool get isLoaded;
  bool get isFailedClosed;
  bool get usesRustEngine;
  int get stateGeneration;
  int get policyGeneration;
  MirrorPolicy get currentPolicy;
  int? get nextGlobalWakeAtMs;
  List<MirrorRule> get rules;
  MirrorRule? ruleForId(String id);
}

/// Narrow rule/policy editing surface over the same single-writer store (`OD-161` item 4).
abstract interface class MirrorRuleEditor {
  Future<MirrorPolicy> loadPolicy();
  Future<void> savePolicy(
    MirrorPolicy policy, {
    int? expectedPolicyGeneration,
  });
  Future<void> upsert(MirrorRule rule);
  Future<void> setEnabled(String id, bool enabled);
  Future<void> remove(String id);
}

/// Narrow delivery-attempt lifecycle surface over the same single-writer store (`OD-161` item 4).
abstract interface class MirrorAttemptStore {
  Future<MirrorClaimOutcome> claimAttempt(
    String ruleId,
    String targetKey, {
    bool force = false,
    int expectedCheckpointVersion = 0,
  });
  Future<bool> validateClaim(int attemptId);
  Future<bool> completeClaimSent(
    int attemptId, {
    required String contentKey,
    required bool usedFullRefresh,
  });
  Future<void> completeClaimUnchanged(int attemptId);
  Future<void> completeClaimDeferred(
    int attemptId, {
    required int retryDelayMs,
  });
  Future<void> completeClaimFailed(int attemptId);
  Future<void> releaseClaim(int attemptId);
}
