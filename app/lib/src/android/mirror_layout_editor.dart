import 'dart:typed_data';

import '../ble/universal_ble_adapter.dart';
import '../mock/studio_mocks.dart';
import '../widgets/mirror_rule_sheet.dart';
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

  Future<void> sendComposedLayout() async {
    final layouts = widgetLayouts();
    if (isDisposed() || layouts == null) return;
    final dims = resolveDimensions();
    final Uint8List? png = await previews.renderLayoutPng(
      layouts.defaultBoard,
      width: dims.width,
      height: dims.height,
      updatePreviewCache: true,
    );
    if (isDisposed() || png == null || png.isEmpty) {
      onShowSnack('Could not render layout items');
      return;
    }
    previews.setComposedLayoutPreview(
      png: png,
      id: 'layout-${clock().millisecondsSinceEpoch}',
      width: dims.width,
      height: dims.height,
    );
    onShowSnack('Composed layout ready (${dims.width}×${dims.height} px)');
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
    final rule = (existing ??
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
    final rule = (existing ??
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

  Future<void> toggleLayoutAutoRule(bool enable) async {
    final layouts = widgetLayouts();
    if (layouts == null) return;
    final board = layouts.defaultBoard;
    final id = MirrorRule.layoutId(board.id);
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
    final rule = (existing ??
            MirrorRule(
              id: id,
              kind: MirrorRuleKind.layout,
              sourceId: board.id,
              label: board.name,
              targetDeviceKeys: seedTargets,
              minIntervalSeconds: 300,
              autoContrast: false,
            ))
        .copyWith(
          label: board.name,
          targetDeviceKeys: seedTargets,
          enabled: true,
        );
    await layouts.saveBoard(board);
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
