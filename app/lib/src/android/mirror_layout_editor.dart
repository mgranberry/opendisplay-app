import 'dart:typed_data';

import '../ble/universal_ble_adapter.dart';
import '../mock/studio_mocks.dart';
import '../widgets/mirror_rule_sheet.dart';
import 'mirror_dispatcher.dart' show MirrorRenderProfile;
import 'mirror_preview_cache.dart';
import 'mirror_rules.dart';
import 'notification_mirror_bridge.dart';
import 'widget_layout_composer.dart';
import 'widget_mirror_bridge.dart';

/// Single owner of Studio layout persistence, composed layout actions, and
/// auto-mirror rule creation/toggling (`OD-161` item 2).
class MirrorLayoutEditor {
  MirrorLayoutEditor({
    required this.ble,
    required this.mocks,
    required this.ruleStore,
    required this.previews,
    required this.widgetLayouts,
    required this.resolveDimensions,
    required this.onShowSnack,
    required this.onScheduleMirrorWork,
    required this.isDisposed,
    this.isMirrorBusy,
    this.setMirrorBusy,
    required this.clock,
  });

  final BleBridgeController ble;
  final StudioMockStore mocks;
  final MirrorRuleStore ruleStore;
  final MirrorPreviewCache previews;
  final WidgetLayoutStore? Function() widgetLayouts;
  final ({int width, int height}) Function() resolveDimensions;
  final void Function(String message) onShowSnack;
  final void Function(Duration delay) onScheduleMirrorWork;
  final bool Function() isDisposed;
  final bool Function()? isMirrorBusy;
  final void Function(bool busy)? setMirrorBusy;
  final DateTime Function() clock;

  Future<WidgetLayoutBoard?> saveLayoutBoard(WidgetLayoutBoard board) async {
    final layouts = widgetLayouts();
    if (isDisposed() || layouts == null) return null;
    previews.invalidateLayoutCache();
    try {
      return await layouts.saveBoard(board);
    } catch (_) {
      if (!isDisposed()) {
        await layouts.load();
      }
      return null;
    }
  }

  Future<void> sendComposedLayout({WidgetLayoutBoard? board}) async {
    final layouts = widgetLayouts();
    if (isDisposed() || layouts == null) return;
    final targetBoard = board ?? layouts.defaultBoard;
    final fallbackDims = resolveDimensions();
    final canvasDims = targetBoard.canvasDimensions(
      targetBoard.targetWidth ?? fallbackDims.width,
      targetBoard.targetHeight ?? fallbackDims.height,
    );
    final width = canvasDims.width;
    final height = canvasDims.height;
    final Uint8List? png = await previews.renderLayoutPng(
      targetBoard,
      width: width,
      height: height,
      updatePreviewCache: true,
    );
    if (isDisposed() || png == null || png.isEmpty) {
      onShowSnack('Could not render layout items');
      return;
    }
    previews.setComposedLayoutPreview(
      png: png,
      id: 'layout-${clock().millisecondsSinceEpoch}',
      width: width,
      height: height,
    );
    await _sendRenderedPngToTarget(
      png: png,
      label: targetBoard.name,
      explicitTargetKey: targetBoard.targetDeviceKey,
      fallbackMessage: 'Composed layout ready ($width×$height px)',
      trigger: 'manual_layout_send',
      rotationDeg: targetBoard.rotationDeg,
    );
  }

  Future<void> sendCapturedNotification(
    CapturedNotification notification,
  ) async {
    if (isDisposed()) return;
    final png = await previews.previewCapturedNotification(notification);
    if (isDisposed() || png == null || png.isEmpty) return;
    final rule = ruleStore.ruleForNotification(notification.packageName);
    final explicitKey = rule != null && rule.targetDeviceKeys.isNotEmpty
        ? rule.targetDeviceKeys.first
        : null;
    await _sendRenderedPngToTarget(
      png: png,
      label: notification.appLabel,
      explicitTargetKey: explicitKey,
      fallbackMessage: 'Preview updated for ${notification.appLabel}',
      trigger: 'manual_notification_send',
    );
  }

  Future<void> _sendRenderedPngToTarget({
    required Uint8List png,
    required String label,
    required String? explicitTargetKey,
    required String fallbackMessage,
    required String trigger,
    int rotationDeg = MirrorRenderProfile.rotationDeg,
  }) async {
    final targetKey = _resolveDirectSendTargetKey(explicitTargetKey);
    if (targetKey == null) {
      onShowSnack(fallbackMessage);
      return;
    }
    if (ble.isUploadingDevice(targetKey) || (isMirrorBusy?.call() ?? false)) {
      onShowSnack('Transfer already in progress');
      return;
    }
    setMirrorBusy?.call(true);
    try {
      final displayName = ble.displayNameForKey(targetKey);
      onShowSnack('Sending $label to $displayName…');
      final cfg = ble.cachedConfigFor(targetKey);
      final colorSchemeWire = cfg?.colorSchemeWire ?? 0;
      final report = await ble.sendTestPattern(
        deviceKeyOverride: targetKey,
        refreshMode: 'full',
        algorithm: 'floyd_steinberg',
        colorSchemeWire: colorSchemeWire,
        encodedImage: png,
        rotationDeg: rotationDeg,
        fitMode: MirrorRenderProfile.fitMode,
        contrast: MirrorRenderProfile.contrast,
        autoContrast: false,
        trigger: trigger,
      );
      if (isDisposed()) return;
      final ok =
          report != null &&
          report.outcome == 'completed' &&
          report.deviceKey == targetKey;
      if (ok) {
        onShowSnack('Sent $label to $displayName');
      } else {
        final err = report?.error;
        onShowSnack(
          err != null && err.isNotEmpty
              ? 'Send failed ($displayName): $err'
              : 'Send failed ($displayName)',
        );
      }
    } finally {
      setMirrorBusy?.call(false);
    }
  }

  String? _resolveDirectSendTargetKey(String? explicitTargetKey) {
    final visible = ble.visibleTags;
    if (visible.isEmpty) return null;
    if (explicitTargetKey != null &&
        explicitTargetKey.isNotEmpty &&
        visible.any((t) => t.deviceKey == explicitTargetKey)) {
      return explicitTargetKey;
    }
    final selected = ble.selectedTag?.deviceKey;
    if (selected != null && visible.any((t) => t.deviceKey == selected)) {
      return selected;
    }
    return visible.first.deviceKey;
  }

  Future<void> toggleNotificationAutoRule(
    CapturedNotification item,
    bool enable,
  ) async {
    final id = MirrorRule.notificationId(item.packageName);
    if (!enable) {
      await ruleStore.setEnabled(id, false);
      return;
    }
    final seedTargets = _resolveSeedTargets(id);
    if (seedTargets.isEmpty) {
      onShowSnack('Select a target e-paper tag first');
      return;
    }
    final existing = ruleStore.ruleForId(id);
    final rule =
        (existing ??
                MirrorRule(
                  id: id,
                  kind: MirrorRuleKind.notification,
                  sourceId: item.packageName,
                  label: item.appLabel,
                  targetDeviceKeys: seedTargets,
                  minIntervalSeconds: 60,
                  privacyFilter: mocks.privacyFilter,
                  autoContrast: false,
                ))
            .copyWith(
              label: item.appLabel,
              targetDeviceKeys: seedTargets,
              enabled: true,
              privacyFilter: mocks.privacyFilter,
            );
    await _detachCompetingAutoRules(rule.id, rule.targetDeviceKeys);
    await ruleStore.upsert(rule);
    if (ruleStore.isFailedClosed) {
      onShowSnack('Mirror store unavailable');
      return;
    }
    onShowSnack(
      'Auto-updating ${item.appLabel} → ${rule.targetDeviceKeys.length} tag(s) every ${formatMirrorInterval(rule.minIntervalSeconds)}',
    );
    onScheduleMirrorWork(const Duration(milliseconds: 250));
  }

  Future<void> toggleWidgetAutoRule(
    BoundAndroidWidget bound,
    bool enable,
  ) async {
    final id = MirrorRule.widgetId(bound.appWidgetId);
    if (!enable) {
      await ruleStore.setEnabled(id, false);
      return;
    }
    final seedTargets = _resolveSeedTargets(id);
    if (seedTargets.isEmpty) {
      onShowSnack('Select a target e-paper tag first');
      return;
    }
    final existing = ruleStore.ruleForId(id);
    final rule =
        (existing ??
                MirrorRule(
                  id: id,
                  kind: MirrorRuleKind.widget,
                  sourceId: bound.appWidgetId.toString(),
                  label: bound.label,
                  targetDeviceKeys: seedTargets,
                  minIntervalSeconds: 300,
                  autoContrast: false,
                ))
            .copyWith(
              label: bound.label,
              targetDeviceKeys: seedTargets,
              enabled: true,
            );
    await _detachCompetingAutoRules(rule.id, rule.targetDeviceKeys);
    await ruleStore.upsert(rule);
    if (ruleStore.isFailedClosed) {
      onShowSnack('Mirror store unavailable');
      return;
    }
    onShowSnack(
      'Auto-updating ${bound.label} → ${rule.targetDeviceKeys.length} tag(s) every ${formatMirrorInterval(rule.minIntervalSeconds)}',
    );
    onScheduleMirrorWork(const Duration(milliseconds: 250));
  }

  Future<void> toggleLayoutAutoRule(
    bool enable, {
    WidgetLayoutBoard? board,
  }) async {
    final layouts = widgetLayouts();
    if (layouts == null) return;
    final targetBoard = board ?? layouts.defaultBoard;
    final id = MirrorRule.layoutId(targetBoard.id);
    if (!enable) {
      await ruleStore.setEnabled(id, false);
      return;
    }
    final explicitTarget = targetBoard.targetDeviceKey;
    final seedTargets = (explicitTarget != null && explicitTarget.isNotEmpty)
        ? [explicitTarget]
        : _resolveSeedTargets(id);
    if (seedTargets.isEmpty) {
      onShowSnack('Select a target e-paper tag first');
      return;
    }
    final existing = ruleStore.ruleForId(id);
    final rule =
        (existing ??
                MirrorRule(
                  id: id,
                  kind: MirrorRuleKind.layout,
                  sourceId: targetBoard.id,
                  label: targetBoard.name,
                  targetDeviceKeys: seedTargets,
                  minIntervalSeconds: 300,
                  autoContrast: false,
                ))
            .copyWith(
              label: targetBoard.name,
              targetDeviceKeys: seedTargets,
              enabled: true,
            );
    await layouts.saveBoard(targetBoard);
    await _detachCompetingAutoRules(rule.id, rule.targetDeviceKeys);
    await ruleStore.upsert(rule);
    if (ruleStore.isFailedClosed) {
      onShowSnack('Mirror store unavailable');
      return;
    }
    onShowSnack(
      'Auto-updating layout → ${rule.targetDeviceKeys.length} tag(s) every ${formatMirrorInterval(rule.minIntervalSeconds)}',
    );
    onScheduleMirrorWork(const Duration(milliseconds: 250));
  }

  /// Ensures one authoritative auto-mirror source per display: when [activeRuleId]
  /// is enabled for [targetDeviceKeys], detaches those displays from any other
  /// enabled auto-mirror rule so standalone widgets/notifications and composed
  /// layouts never overwrite each other on the same panel.
  Future<void> _detachCompetingAutoRules(
    String activeRuleId,
    List<String> targetDeviceKeys,
  ) async {
    if (targetDeviceKeys.isEmpty) return;
    final targetSet = targetDeviceKeys.toSet();
    final snapshot = List<MirrorRule>.of(ruleStore.rules);
    for (final other in snapshot) {
      if (other.id == activeRuleId || !other.enabled) continue;
      final overlap = other.targetDeviceKeys.any(targetSet.contains);
      if (!overlap) continue;
      final remaining = other.targetDeviceKeys
          .where((k) => !targetSet.contains(k))
          .toList(growable: false);
      if (remaining.isEmpty) {
        await ruleStore.setEnabled(other.id, false);
      } else {
        await ruleStore.upsert(other.copyWith(targetDeviceKeys: remaining));
      }
    }
  }

  List<String> _resolveSeedTargets(String ruleId) {
    final existing = ruleStore.ruleForId(ruleId);
    if (existing != null && existing.targetDeviceKeys.isNotEmpty) {
      return existing.targetDeviceKeys;
    }
    return ble.selectedTag != null
        ? [ble.selectedTag!.deviceKey]
        : const <String>[];
  }
}
