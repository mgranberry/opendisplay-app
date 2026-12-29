// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/android/notification_mirror_bridge.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';
import 'package:opendisplay_studio/src/widgets/mirror_rule_sheet.dart';

import 'support/rust_mirror_store_test_helper.dart';

class _InMemoryRulePersistence extends RustTestMirrorRulePersistence {
  Completer<String?>? loadGate;

  @override
  Future<String?> loadJson() async {
    if (loadGate != null) return loadGate!.future;
    return legacyRulesJson;
  }
}

void main() {
  setUpAll(ensureTestRustLib);
  test(
    'MirrorRule tracks per-target debounce independently across multiple tags',
    () {
      const tagA = 'E1:96:E3:FA:E5:EC';
      const tagB = 'AA:BB:CC:DD:EE:FF';
      final rule = MirrorRule(
        id: MirrorRule.notificationId('com.dexcom.g7'),
        kind: MirrorRuleKind.notification,
        sourceId: 'com.dexcom.g7',
        label: 'Dexcom G7',
        targetDeviceKeys: const [tagA, tagB],
        enabled: true,
        minIntervalSeconds: 300,
        privacyFilter: MirrorPrivacyFilter.full,
        autoContrast: false,
      );

      // Never sent -> both due.
      expect(rule.dueTargets(1_000_000), [tagA, tagB]);
      expect(rule.isDue(1_000_000), isTrue);

      // Disabled or empty targets -> none due.
      expect(rule.copyWith(enabled: false).dueTargets(1_000_000), isEmpty);
      expect(
        rule.copyWith(targetDeviceKeys: const []).dueTargets(1_000_000),
        isEmpty,
      );

      // Tag A sent at 1_000_000 -> Tag A debounced, Tag B still due!
      final partial = rule.copyWith(
        lastSentByTargetMs: const {tagA: 1_000_000},
      );
      expect(partial.isTargetDue(tagA, 1_299_999), isFalse);
      expect(partial.isTargetDue(tagB, 1_299_999), isTrue);
      expect(partial.dueTargets(1_299_999), [tagB]);
      expect(partial.isTargetDue(tagA, 1_300_000), isTrue);
      expect(partial.dueTargets(1_300_000), [tagA, tagB]);
    },
  );

  test('MirrorRule.fromJson migrates legacy single-target format cleanly', () {
    final migrated = MirrorRule.fromJson(const {
      'id': 'notif:com.dexcom.g7',
      'kind': 'notification',
      'sourceId': 'com.dexcom.g7',
      'label': 'Dexcom G7',
      'targetDeviceKey': 'E1:96:E3:FA:E5:EC',
      'lastSentAtMs': 555_000,
      'minIntervalSeconds': 300,
    });
    expect(migrated.targetDeviceKeys, ['E1:96:E3:FA:E5:EC']);
    expect(migrated.lastSentByTargetMs, {'E1:96:E3:FA:E5:EC': 555_000});
  });

  test('MirrorRuleStore persists multi-target notification and widget rules across reload', () async {
    final persistence = _InMemoryRulePersistence();
    var nowMs = 123_456;
    final store = MirrorRuleStore(
      persistence: persistence,
      clockMs: () => nowMs,
    );
    await store.load();
    expect(store.isLoaded, isTrue);
    expect(store.rules, isEmpty);

    final dexcom = MirrorRule(
      id: MirrorRule.notificationId('com.dexcom.g7'),
      kind: MirrorRuleKind.notification,
      sourceId: 'com.dexcom.g7',
      label: 'Dexcom G7',
      targetDeviceKeys: const ['TAG-1', 'TAG-2'],
      minIntervalSeconds: 300,
      privacyFilter: MirrorPrivacyFilter.full,
      autoContrast: false,
    );
    final widget = MirrorRule(
      id: MirrorRule.widgetId(42),
      kind: MirrorRuleKind.widget,
      sourceId: '42',
      label: 'Weather Clock',
      targetDeviceKeys: const ['TAG-1'],
      minIntervalSeconds: 900,
    );

    await store.upsert(dexcom);
    await store.upsert(widget);
    await store.recordSent(dexcom.id, 'TAG-1', 123_456);
    await store.setEnabled(widget.id, false);
    store.dispose();

    final reloaded = MirrorRuleStore(persistence: persistence);
    await reloaded.load();
    expect(reloaded.rules.length, 2);

    final rDex = reloaded.ruleForNotification('com.dexcom.g7')!;
    expect(rDex.targetDeviceKeys, ['TAG-1', 'TAG-2']);
    expect(rDex.lastSentByTargetMs, {'TAG-1': 123_456});
    expect(rDex.lastSentAtMs, 123_456);
    expect(rDex.autoContrast, isFalse);

    final rWid = reloaded.ruleForWidget(42)!;
    expect(rWid.enabled, isFalse);
    expect(rWid.minIntervalSeconds, 900);

    await reloaded.remove(widget.id);
    expect(reloaded.rules.length, 1);
    reloaded.dispose();
  });

  test(
    'MirrorRuleStore tolerates corrupt JSON and dispose during load()',
    () async {
      final corrupt = _InMemoryRulePersistence()
        ..legacyRulesJson = '{not valid json';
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
    },
  );

  test('selectBestForPackage prefers rich RemoteView over newer keepalive', () {
    const keepalive = CapturedNotification(
      key: '0|com.dexcom.g7|1|null|10286',
      packageName: 'com.dexcom.g7',
      appLabel: 'Dexcom G7',
      title: 'Dexcom app is running',
      text: '',
      subText: '',
      postTimeMs: 2000,
      isOngoing: true,
    );
    const readingCard = CapturedNotification(
      key: '0|com.dexcom.g7|36|null|10286',
      packageName: 'com.dexcom.g7',
      appLabel: 'Dexcom G7',
      title: '',
      text: '',
      subText: '',
      postTimeMs: 1000,
      isOngoing: true,
      hasRemoteView: true,
    );
    final picked = CapturedNotification.selectBestForPackage(const [
      keepalive,
      readingCard,
    ], 'com.dexcom.g7');
    expect(picked?.key, readingCard.key);
  });

  test('MirrorRule supports refreshMode, content gating, and queued pending targets', () async {
    final persistence = _InMemoryRulePersistence();
    var nowMs = 100_000;
    final store = MirrorRuleStore(
      persistence: persistence,
      clockMs: () => nowMs,
    );
    await store.load();

    final rule = MirrorRule(
      id: MirrorRule.notificationId('com.dexcom.g7'),
      kind: MirrorRuleKind.notification,
      sourceId: 'com.dexcom.g7',
      label: 'Dexcom G7',
      targetDeviceKeys: const ['TAG-A'],
      minIntervalSeconds: 60,
      refreshMode: 'partial',
      onlyOnUpdate: true,
    );
    await store.upsert(rule);
    await store.recordSent(rule.id, 'TAG-A', 100_000, contentKey: 'v1');

    final afterSend = store.ruleForId(rule.id)!;
    expect(afterSend.refreshMode, 'partial');
    expect(afterSend.hasNewContentFor('TAG-A', 'v1'), isFalse);
    expect(afterSend.hasNewContentFor('TAG-A', 'v2'), isTrue);
    expect(afterSend.remainingCooldownMs('TAG-A', 140_000), 20_000);

    await store.markPending(rule.id, const ['TAG-A']);
    final queued = store.ruleForId(rule.id)!;
    expect(queued.nextPendingDelayMs(140_000), 20_000);

    final reloaded = MirrorRuleStore(persistence: persistence);
    await reloaded.load();
    final r2 = reloaded.ruleForId(rule.id)!;
    expect(r2.refreshMode, 'partial');
    expect(r2.onlyOnUpdate, isTrue);
    expect(r2.pendingTargets, {'TAG-A'});
    expect(r2.lastContentKeyByTarget['TAG-A'], 'v1');

    store.dispose();
    reloaded.dispose();
  });

  test('mirrorContentHash is deterministic and sensitive to pixel changes', () {
    final a = Uint8List.fromList([1, 2, 3, 4, 5]);
    final b = Uint8List.fromList([1, 2, 3, 4, 5]);
    final c = Uint8List.fromList([1, 2, 3, 4, 6]);
    expect(mirrorContentHash(a), mirrorContentHash(b));
    expect(mirrorContentHash(a), isNot(mirrorContentHash(c)));
  });

  test('mirrorSignaturesDiffer detects distinct signatures', () {
    const a = 'rgba:800x480:1000:aaaa0000:0_floyd_full_false';
    const b = 'rgba:800x480:1000:aaaa0001:0_floyd_full_false';
    expect(mirrorSignaturesDiffer(null, a), isTrue);
    expect(mirrorSignaturesDiffer(a, a), isFalse);
    expect(mirrorSignaturesDiffer(a, b), isTrue);
  });

  test(
    'stale MirrorRuleStore recordSent never re-enables a disabled rule',
    () async {
      final persistence = _InMemoryRulePersistence();
      var nowMs = 1000;
      final uiStore = MirrorRuleStore(
        persistence: persistence,
        clockMs: () => nowMs,
      );
      final bgStore = MirrorRuleStore(
        persistence: persistence,
        clockMs: () => nowMs,
      );
      await uiStore.load();

      final rule = MirrorRule(
        id: MirrorRule.notificationId('com.dexcom.g7'),
        kind: MirrorRuleKind.notification,
        sourceId: 'com.dexcom.g7',
        label: 'Dexcom G7',
        targetDeviceKeys: const ['TAG-A', 'TAG-B'],
        enabled: true,
      );
      await uiStore.upsert(rule);
      await bgStore.load();

      // UI disables rule while background still holds stale enabled copy.
      await uiStore.setEnabled(rule.id, false);
      await bgStore.recordSent(rule.id, 'TAG-A', 1000, contentKey: 'v1');

      final reloaded = MirrorRuleStore(persistence: persistence);
      await reloaded.load();
      final finalRule = reloaded.ruleForId(rule.id)!;
      expect(finalRule.enabled, isFalse);
      expect(finalRule.lastSentByTargetMs['TAG-A'], 1000);

      uiStore.dispose();
      bgStore.dispose();
      reloaded.dispose();
    },
  );

  test(
    'WatchRegion ignores bottom-half drift while catching top-half edits',
    () async {
      Future<Uint8List> drawCard({
        required Color topDot,
        required Color bottomDot,
      }) async {
        final recorder = ui.PictureRecorder();
        final canvas = Canvas(recorder, const Rect.fromLTWH(0, 0, 80, 60));
        canvas.drawRect(
          const Rect.fromLTWH(0, 0, 80, 60),
          Paint()..color = const Color(0xFFFFFFFF),
        );
        canvas.drawRect(
          const Rect.fromLTWH(10, 8, 12, 12),
          Paint()..color = topDot,
        );
        canvas.drawRect(
          const Rect.fromLTWH(20, 42, 12, 12),
          Paint()..color = bottomDot,
        );
        final pic = recorder.endRecording();
        final img = await pic.toImage(80, 60);
        final data = await img.toByteData(format: ui.ImageByteFormat.png);
        img.dispose();
        pic.dispose();
        return data!.buffer.asUint8List();
      }

      final frameA = await drawCard(
        topDot: const Color(0xFF000000),
        bottomDot: const Color(0xFF000000),
      );
      final frameBottomDrift = await drawCard(
        topDot: const Color(0xFF000000),
        bottomDot: const Color(0xFFCC0000),
      );
      final frameTopChanged = await drawCard(
        topDot: const Color(0xFF00AA00),
        bottomDot: const Color(0xFF000000),
      );

      // Full-frame signatures see bottom drift; WatchRegion.topHalf ignores it.
      final fullA = await mirrorVisualSignature(frameA);
      final fullDrift = await mirrorVisualSignature(frameBottomDrift);
      expect(fullA, isNot(fullDrift));

      final wrA = await mirrorVisualSignature(
        frameA,
        watchRegion: WatchRegion.topHalf,
      );
      final wrDrift = await mirrorVisualSignature(
        frameBottomDrift,
        watchRegion: WatchRegion.topHalf,
      );
      final wrTopChanged = await mirrorVisualSignature(
        frameTopChanged,
        watchRegion: WatchRegion.topHalf,
      );
      expect(wrA, wrDrift);
      expect(wrA, isNot(wrTopChanged));
    },
  );

  test('MirrorRule supports maxIntervalSeconds heartbeat and fullRefreshEvery promotion', () async {
    final persistence = _InMemoryRulePersistence();
    var nowMs = 500;
    final store = MirrorRuleStore(
      persistence: persistence,
      clockMs: () => nowMs,
    );
    await store.load();

    final rule = MirrorRule(
      id: MirrorRule.notificationId('com.dexcom.g7'),
      kind: MirrorRuleKind.notification,
      sourceId: 'com.dexcom.g7',
      label: 'Dexcom G7',
      targetDeviceKeys: const ['TAG-A'],
      minIntervalSeconds: 30,
      maxIntervalSeconds: 300,
      watchRegion: WatchRegion.topHalf,
      refreshMode: 'partial',
      fullRefreshEvery: 2,
    );
    await store.upsert(rule);

    // First send promotes to 'full' to establish a clean baseline, then two
    // partial sends promote the third to 'full' and reset the counter.
    expect(store.ruleForId(rule.id)!.effectiveRefreshModeFor('TAG-A'), 'full');
    await store.recordSent(
      rule.id,
      'TAG-A',
      500,
      contentKey: 'k0',
      usedFullRefresh: true,
    );
    expect(
      store.ruleForId(rule.id)!.effectiveRefreshModeFor('TAG-A'),
      'partial',
    );
    nowMs = 1000;
    await store.recordSent(
      rule.id,
      'TAG-A',
      1000,
      contentKey: 'k1',
      usedFullRefresh: false,
    );
    expect(
      store.ruleForId(rule.id)!.effectiveRefreshModeFor('TAG-A'),
      'partial',
    );
    nowMs = 35000;
    await store.recordSent(
      rule.id,
      'TAG-A',
      35000,
      contentKey: 'k2',
      usedFullRefresh: false,
    );
    expect(store.ruleForId(rule.id)!.effectiveRefreshModeFor('TAG-A'), 'full');
    nowMs = 70000;
    await store.recordSent(
      rule.id,
      'TAG-A',
      70000,
      contentKey: 'k3',
      usedFullRefresh: true,
    );
    expect(
      store.ruleForId(rule.id)!.effectiveRefreshModeFor('TAG-A'),
      'partial',
    );

    final live = store.ruleForId(rule.id)!;
    expect(live.isHeartbeatDue('TAG-A', 70000 + 299000), isFalse);
    expect(live.isHeartbeatDue('TAG-A', 70000 + 300000), isTrue);
    expect(live.remainingHeartbeatMs('TAG-A', 70000 + 100000), 200000);

    // Round-trip through JSON persistence.
    final reloaded = MirrorRuleStore(persistence: persistence);
    await reloaded.load();
    final r2 = reloaded.ruleForId(rule.id)!;
    expect(r2.maxIntervalSeconds, 300);
    expect(r2.watchRegion, WatchRegion.topHalf);
    expect(r2.fullRefreshEvery, 2);

    store.dispose();
    reloaded.dispose();
  });

  test(
    'CapturedNotification preserves expectsRemoteView from platform map',
    () {
      final n = CapturedNotification.fromMap(const {
        'key': 'k1',
        'packageName': 'com.dexcom.g7',
        'appLabel': 'Dexcom G7',
        'title': '',
        'text': '',
        'subText': '',
        'postTimeMs': 1234,
        'hasPicture': true,
        'hasRemoteView': false,
        'expectsRemoteView': true,
      });
      expect(n.expectsRemoteView, isTrue);
      expect(n.hasRemoteView, isFalse);
    },
  );

  testWidgets(
    'MirrorRuleConfigSheet exposes horizontal and vertical watch-region sliders',
    (tester) async {
      final rule = MirrorRule(
        id: MirrorRule.notificationId('com.dexcom.g7'),
        kind: MirrorRuleKind.notification,
        sourceId: 'com.dexcom.g7',
        label: 'Dexcom G7',
        targetDeviceKeys: const ['TAG-A'],
        minIntervalSeconds: 30,
        maxIntervalSeconds: 300,
        watchRegion: WatchRegion.topHalf,
      );

      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: MirrorRuleConfigSheet(
              rule: rule,
              targets: const [
                MirrorRuleTargetOption(
                  deviceKey: 'TAG-A',
                  friendlyName: 'OD-X4',
                ),
              ],
            ),
          ),
        ),
      );

      expect(
        find.byKey(const ValueKey('watch_region_x_slider')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('watch_region_y_slider')),
        findsOneWidget,
      );
      expect(find.text('0% – 100%'), findsOneWidget);
      expect(find.text('0% – 48%'), findsOneWidget);
    },
  );

  test('MirrorRule applies per-target failure backoff (2m -> 5m -> 15m) and clears on success', () async {
    final persistence = _InMemoryRulePersistence();
    var nowMs = 10000;
    final store = MirrorRuleStore(
      persistence: persistence,
      clockMs: () => nowMs,
    );
    await store.load();

    final rule = MirrorRule(
      id: MirrorRule.notificationId('com.dexcom.g7'),
      kind: MirrorRuleKind.notification,
      sourceId: 'com.dexcom.g7',
      label: 'Dexcom G7',
      targetDeviceKeys: const ['TAG-A', 'TAG-B'],
      minIntervalSeconds: 30,
    );
    await store.upsert(rule);

    // 1st failure on TAG-A -> 2m backoff; TAG-B stays due.
    await store.recordFailed(rule.id, 'TAG-A', 10000);
    var live = store.ruleForId(rule.id)!;
    expect(live.dueTargets(10000 + 60000), ['TAG-B']);
    expect(live.dueTargets(10000 + 120000), ['TAG-A', 'TAG-B']);

    // 2nd failure -> 5m backoff.
    nowMs = 200000;
    await store.recordFailed(rule.id, 'TAG-A', 200000);
    live = store.ruleForId(rule.id)!;
    expect(live.remainingBackoffMs('TAG-A', 200000 + 299000), 1000);
    expect(live.remainingBackoffMs('TAG-A', 200000 + 300000), 0);

    // 3rd failure -> 15m backoff (persisted across reload).
    nowMs = 600000;
    await store.recordFailed(rule.id, 'TAG-A', 600000);
    final reloaded = MirrorRuleStore(persistence: persistence);
    await reloaded.load();
    final r2 = reloaded.ruleForId(rule.id)!;
    expect(r2.remainingBackoffMs('TAG-A', 600000 + 899000), 1000);
    expect(r2.remainingBackoffMs('TAG-A', 600000 + 900000), 0);

    // Success clears backoff completely.
    await reloaded.recordSent(rule.id, 'TAG-A', 1600000, contentKey: 'ok');
    final r3 = reloaded.ruleForId(rule.id)!;
    expect(r3.failureCountByTarget, isEmpty);
    expect(r3.lastFailedByTargetMs, isEmpty);

    store.dispose();
    reloaded.dispose();
  });

  test('MirrorRuleConfigController fences async preview on dispose, handles error/retry, and clamps intervals', () async {
    final baseRule = MirrorRule(
      id: MirrorRule.notificationId('com.dexcom.g7'),
      kind: MirrorRuleKind.notification,
      sourceId: 'com.dexcom.g7',
      label: 'Dexcom G7',
      targetDeviceKeys: const ['TAG-A'],
      minIntervalSeconds: 600,
    );

    // 1) In-flight preview completion after dispose is ignored without throwing.
    final gate1 = Completer<Uint8List?>();
    var notifications1 = 0;
    final disposedCtrl = MirrorRuleConfigController(
      initialRule: baseRule,
      loadPreview: () => gate1.future,
    )..addListener(() => notifications1++);
    expect(disposedCtrl.previewState, isA<MirrorRulePreviewLoading>());
    disposedCtrl.dispose();
    gate1.complete(Uint8List.fromList([0x89, 0x50, 0x4E, 0x47]));
    await Future<void>.delayed(Duration.zero);
    expect(notifications1, 0);

    // 2) Error transitions to Failed, retry succeeds into Ready, and interval
    //    clamping enforces maxInterval >= minInterval.
    var attempt = 0;
    final ctrl = MirrorRuleConfigController(
      initialRule: baseRule,
      loadPreview: () async {
        attempt++;
        if (attempt == 1) throw StateError('transient decode error');
        return Uint8List.fromList([1, 2, 3, 4]);
      },
    );
    addTearDown(ctrl.dispose);
    await Future<void>.delayed(Duration.zero);
    expect(ctrl.previewState, isA<MirrorRulePreviewFailed>());

    await ctrl.fetchPreview();
    expect(ctrl.previewState, isA<MirrorRulePreviewReady>());
    expect(
      (ctrl.previewState as MirrorRulePreviewReady).pngBytes,
      Uint8List.fromList([1, 2, 3, 4]),
    );

    // Enabling watch region defaults to topHalf + 300s heartbeat, which is
    // clamped up to minIntervalSeconds (600s) on buildUpdatedRule().
    ctrl.enableWatchRegion();
    expect(ctrl.watchRegion, WatchRegion.topHalf);
    expect(ctrl.maxIntervalSeconds, 300);
    final updated = ctrl.buildUpdatedRule();
    expect(updated.watchRegion, WatchRegion.topHalf);
    expect(updated.maxIntervalSeconds, 600);

    // 3) Overlapping fetchPreview(force: true) supersedes in-flight load and
    //    drops stale completion; syncWidget preserves refreshed base rule.
    final firstGate = Completer<Uint8List?>();
    final secondGate = Completer<Uint8List?>();
    var callCount = 0;
    final raceCtrl = MirrorRuleConfigController(
      initialRule: baseRule,
      loadPreview: () =>
          ++callCount == 1 ? firstGate.future : secondGate.future,
    );
    addTearDown(raceCtrl.dispose);
    expect(raceCtrl.previewState, isA<MirrorRulePreviewLoading>());
    final secondFuture = raceCtrl.fetchPreview(force: true);
    secondGate.complete(Uint8List.fromList([9, 8, 7]));
    await secondFuture;
    firstGate.complete(Uint8List.fromList([1, 1, 1]));
    await Future<void>.delayed(Duration.zero);
    expect(raceCtrl.previewState, isA<MirrorRulePreviewReady>());
    expect(
      (raceCtrl.previewState as MirrorRulePreviewReady).pngBytes,
      Uint8List.fromList([9, 8, 7]),
    );

    raceCtrl.syncWidget(
      rule: baseRule.copyWith(lastSentByTargetMs: const {'TAG-A': 999_000}),
    );
    expect(raceCtrl.buildUpdatedRule().lastSentAtMs, 999_000);
  });
}
