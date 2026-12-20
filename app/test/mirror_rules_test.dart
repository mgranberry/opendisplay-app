import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';

class _InMemoryRulePersistence implements MirrorRulePersistence {
  String? stored;
  Completer<String?>? loadGate;

  @override
  Future<String?> loadJson() async {
    if (loadGate != null) return loadGate!.future;
    return stored;
  }

  @override
  Future<void> saveJson(String json) async {
    stored = json;
  }
}

void main() {
  test('MirrorRule.isDue enforces enabled, target, and debounce interval', () {
    final rule = MirrorRule(
      id: MirrorRule.notificationId('com.dexcom.g7'),
      kind: MirrorRuleKind.notification,
      sourceId: 'com.dexcom.g7',
      label: 'Dexcom G7',
      targetDeviceKey: 'E1:96:E3:FA:E5:EC',
      enabled: true,
      minIntervalSeconds: 300,
      privacyFilter: MirrorPrivacyFilter.full,
      autoContrast: false,
    );

    // Never sent before -> immediately due.
    expect(rule.isDue(1_000_000), isTrue);

    // Disabled or missing target -> never due.
    expect(rule.copyWith(enabled: false).isDue(1_000_000), isFalse);
    expect(rule.copyWith(clearTarget: true).isDue(1_000_000), isFalse);

    // Sent at 1_000_000: not due 1ms before 300s, due at exact 300s.
    final sent = rule.copyWith(lastSentAtMs: 1_000_000);
    expect(sent.isDue(1_299_999), isFalse);
    expect(sent.isDue(1_300_000), isTrue);
    expect(sent.isDue(1_500_000), isTrue);
  });

  test('MirrorRuleStore persists notification and widget rules across reload', () async {
    final persistence = _InMemoryRulePersistence();
    final store = MirrorRuleStore(persistence: persistence);
    await store.load();
    expect(store.isLoaded, isTrue);
    expect(store.rules, isEmpty);

    final dexcom = MirrorRule(
      id: MirrorRule.notificationId('com.dexcom.g7'),
      kind: MirrorRuleKind.notification,
      sourceId: 'com.dexcom.g7',
      label: 'Dexcom G7',
      targetDeviceKey: 'E1:96:E3:FA:E5:EC',
      minIntervalSeconds: 300,
      privacyFilter: MirrorPrivacyFilter.full,
      autoContrast: false,
    );
    final widget = MirrorRule(
      id: MirrorRule.widgetId(42),
      kind: MirrorRuleKind.widget,
      sourceId: '42',
      label: 'Weather Clock',
      targetDeviceKey: 'E1:96:E3:FA:E5:EC',
      minIntervalSeconds: 900,
    );

    await store.upsert(dexcom);
    await store.upsert(widget);
    await store.recordSent(dexcom.id, 123_456);
    await store.setEnabled(widget.id, false);
    store.dispose();

    // Reload from persisted JSON into a fresh store instance.
    final reloaded = MirrorRuleStore(persistence: persistence);
    await reloaded.load();
    expect(reloaded.rules.length, 2);

    final rDex = reloaded.ruleForNotification('com.dexcom.g7')!;
    expect(rDex.lastSentAtMs, 123_456);
    expect(rDex.autoContrast, isFalse);
    expect(rDex.privacyFilter, MirrorPrivacyFilter.full);

    final rWid = reloaded.ruleForWidget(42)!;
    expect(rWid.enabled, isFalse);
    expect(rWid.minIntervalSeconds, 900);

    await reloaded.remove(widget.id);
    expect(reloaded.rules.length, 1);
    reloaded.dispose();
  });

  test('MirrorRuleStore tolerates corrupt JSON and dispose during load()', () async {
    final corrupt = _InMemoryRulePersistence()..stored = '{not valid json';
    final s1 = MirrorRuleStore(persistence: corrupt);
    await s1.load();
    expect(s1.isLoaded, isTrue);
    expect(s1.rules, isEmpty);
    s1.dispose();

    final slow = _InMemoryRulePersistence()..loadGate = Completer<String?>();
    final s2 = MirrorRuleStore(persistence: slow);
    final f = s2.load();
    s2.dispose();
    slow.loadGate!.complete('[]');
    await f;
  });
}
