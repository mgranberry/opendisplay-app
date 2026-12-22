import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';

class _BootstrapPersistence extends MirrorRulePersistence {
  _BootstrapPersistence({required this.bootstrapResult});

  MirrorBootstrapResult bootstrapResult;
  String? _rawRules;
  String? _rawPolicy;
  int saveJsonCalls = 0;
  int savePolicyCalls = 0;

  @override
  Future<MirrorBootstrapResult> loadBootstrap() async => bootstrapResult;

  @override
  Future<String?> loadJson() async => _rawRules;

  @override
  Future<void> saveJson(String json) async {
    saveJsonCalls += 1;
    _rawRules = json;
  }

  @override
  Future<String?> loadPolicyJson() async => _rawPolicy;

  @override
  Future<void> savePolicyJson(String json) async {
    savePolicyCalls += 1;
    _rawPolicy = json;
  }
}

Map<String, Object?> _committedDoc({
  required int stateGen,
  required int policyGen,
  required bool notifEnabled,
  required String ruleId,
  required String label,
}) => {
  'stateGeneration': stateGen,
  'wakePlan': {'nextGlobalWakeAtMs': stateGen * 1000},
  'state': {
    'policy': {
      'policyGeneration': policyGen,
      'notificationsEnabled': notifEnabled,
      'widgetsEnabled': true,
      'privacyFilter': 'full',
      'failClosed': false,
    },
    'boards': <String, Object?>{},
    'boardGenerations': <String, Object?>{},
    'rules': {
      ruleId: {
        'id': ruleId,
        'kind': 'notification',
        'sourceId': 'com.dexcom.g7',
        'label': label,
        'targetDeviceKeys': ['ble:AA:BB:CC:DD:EE:01'],
        'enabled': true,
        'minIntervalSeconds': 60,
      },
    },
  },
};

void main() {
  test(
    'OD-161 item 4: reversed publication cannot resurrect older state generation',
    () {
      final store = MirrorRuleStore(
        persistence: _BootstrapPersistence(
          bootstrapResult: const MirrorBootstrapResult.unsupported(),
        ),
      );

      store.applyCommittedDocumentForTesting(
        _committedDoc(
          stateGen: 5,
          policyGen: 2,
          notifEnabled: false,
          ruleId: 'notif:com.dexcom.g7',
          label: 'Newer',
        ),
      );
      expect(store.stateGeneration, 5);
      expect(store.policyGeneration, 2);
      expect(store.currentPolicy.notificationsEnabled, isFalse);
      expect(store.ruleForId('notif:com.dexcom.g7')!.label, 'Newer');

      // Stale/reversed document (gen 4 < 5) must be completely ignored.
      store.applyCommittedDocumentForTesting(
        _committedDoc(
          stateGen: 4,
          policyGen: 1,
          notifEnabled: true,
          ruleId: 'notif:com.dexcom.g7',
          label: 'Stale',
        ),
      );
      expect(store.stateGeneration, 5);
      expect(store.policyGeneration, 2);
      expect(store.currentPolicy.notificationsEnabled, isFalse);
      expect(store.ruleForId('notif:com.dexcom.g7')!.label, 'Newer');

      store.dispose();
    },
  );

  test(
    'OD-161 item 4: unavailable native bootstrap fails closed and never writes legacy JSON',
    () async {
      final persistence = _BootstrapPersistence(
        bootstrapResult: const MirrorBootstrapResult.error('bootstrap failed'),
      );
      final store = MirrorRuleStore(persistence: persistence);

      await store.load();
      expect(store.isFailedClosed, isTrue);
      expect(store.usesRustEngine, isFalse);

      final policy = await store.loadPolicy();
      expect(policy.notificationsEnabled, isFalse);
      expect(policy.widgetsEnabled, isFalse);
      expect(policy.privacyFilter, MirrorPrivacyFilter.icon);

      // Mutations while failed-closed MUST NOT fall back to legacy JSON writes.
      await store.savePolicy(
        const MirrorPolicy(
          notificationsEnabled: true,
          widgetsEnabled: true,
          privacyFilter: MirrorPrivacyFilter.full,
        ),
      );
      await store.upsert(
        MirrorRule(
          id: 'notif:com.dexcom.g7',
          kind: MirrorRuleKind.notification,
          sourceId: 'com.dexcom.g7',
          label: 'Dexcom',
          targetDeviceKeys: const ['ble:AA:BB:CC:DD:EE:01'],
          minIntervalSeconds: 60,
          enabled: true,
        ),
      );
      expect(persistence.saveJsonCalls, 0);
      expect(persistence.savePolicyCalls, 0);

      store.dispose();
    },
  );

  test(
    'OD-161 item 4: simultaneous edits serialize and newer demand survives old completion',
    () async {
      final persistence = _BootstrapPersistence(
        bootstrapResult: const MirrorBootstrapResult.unsupported(),
      );
      final store = MirrorRuleStore(persistence: persistence);
      await store.load();

      // Simultaneous upserts serialize cleanly without losing either rule.
      await Future.wait([
        store.upsert(
          MirrorRule(
            id: 'notif:a',
            kind: MirrorRuleKind.notification,
            sourceId: 'a',
            label: 'App A',
            targetDeviceKeys: const ['T1'],
            minIntervalSeconds: 60,
            enabled: true,
          ),
        ),
        store.upsert(
          MirrorRule(
            id: 'notif:b',
            kind: MirrorRuleKind.notification,
            sourceId: 'b',
            label: 'App B',
            targetDeviceKeys: const ['T1'],
            minIntervalSeconds: 60,
            enabled: true,
          ),
        ),
      ]);
      expect(store.ruleForId('notif:a'), isNotNull);
      expect(store.ruleForId('notif:b'), isNotNull);

      // Mark pending demand (bumps demandSeq), then simulate an old completion
      // carrying the pre-demand sequence -> newer pending demand MUST survive
      // both clearPending and recordSent.
      final oldSeq = store.demandSeqForRule('notif:a');
      await store.markPending('notif:a', const ['T1']);
      expect(store.ruleForId('notif:a')!.pendingTargets, contains('T1'));

      await store.clearPending('notif:a', 'T1', expectedSourceSeq: oldSeq);
      expect(
        store.ruleForId('notif:a')!.pendingTargets,
        contains('T1'),
        reason: 'old clearPending must not erase newer pending demand',
      );

      await store.recordSent(
        'notif:a',
        'T1',
        10000,
        contentKey: 'hash-old',
        expectedSourceSeq: oldSeq,
      );
      expect(
        store.ruleForId('notif:a')!.pendingTargets,
        contains('T1'),
        reason: 'old recordSent must not erase newer pending demand',
      );
      expect(store.ruleForId('notif:a')!.lastSentByTargetMs['T1'], 10000);

      // A completion matching the current demand sequence clears pendingTargets.
      final curSeq = store.demandSeqForRule('notif:a');
      await store.clearPending('notif:a', 'T1', expectedSourceSeq: curSeq);
      expect(store.ruleForId('notif:a')!.pendingTargets, isEmpty);

      store.dispose();
    },
  );
}
