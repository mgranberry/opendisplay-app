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

  Future<void> sendComposedLayout({WidgetLayoutBoard? board}) async {
    final layouts = widgetLayouts();
    if (isDisposed() || layouts == null) return;
    final targetBoard = board ?? layouts.defaultBoard;
    final fallbackDims = resolveDimensions();
    final width = targetBoard.targetWidth ?? fallbackDims.width;
    final height = targetBoard.targetHeight ?? fallbackDims.height;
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
    );
  }

  Future<void> sendCapturedNotification(
    CapturedNotification notification,
  ) async {
    if (isDisposed()) return;
    await previews.previewCapturedNotification(notification);
    if (isDisposed()) return;
    final png = previews.lastMirrorPreviewPng;
    if (png == null || png.isEmpty) return;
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
  }) async {
    final targetKey = _resolveDirectSendTargetKey(explicitTargetKey);
    if (targetKey == null) {
      onShowSnack(fallbackMessage);
      return;
    }
    if (ble.isUploadingDevice(targetKey)) {
      onShowSnack('Transfer already in progress');
      return;
    }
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
      rotationDeg: MirrorRenderProfile.rotationDeg,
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
