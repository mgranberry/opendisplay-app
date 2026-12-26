// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../widgets/mirror_rule_sheet.dart';
import '../widgets/widget_layout_editor.dart';
import 'android_mirror_feature.dart';
import 'android_widget_picker_sheet.dart';
import 'android_widget_studio_section.dart';
import 'captured_notification_card.dart';
import 'mirror_rules.dart';
import 'notification_mirror_bridge.dart';
import 'saved_mirror_rules_card.dart';
import 'widget_layout_composer.dart';

/// Optional Android Notification Mirror and Widget Studio screens (`OD-147`).
///
/// Only rendered when the corresponding capability is enabled.
class AndroidMirrorScreenHost extends StatelessWidget {
  const AndroidMirrorScreenHost({
    super.key,
    required this.feature,
    required this.mode,
    required this.onOpenPreviewInStudio,
  });

  final AndroidMirrorFeature feature;
  final AndroidMirrorScreenMode mode;
  final Future<void> Function(Uint8List png, String id) onOpenPreviewInStudio;

  @override
  Widget build(BuildContext context) {
    return ListenableBuilder(
      listenable: feature,
      builder: (context, _) {
        return switch (mode) {
          AndroidMirrorScreenMode.notificationsOnly => ListView(
            key: const ValueKey('mirror_view'),
            padding: const EdgeInsets.all(16),
            children: [
              _buildSavedMirrorRulesCard(context, mode: mode),
              _buildInlineMirrorPreviewCard(),
              AndroidNotificationMirrorSection(
                feature: feature,
                onConfigureRule: _openMirrorRuleConfig,
              ),
            ],
          ),
          AndroidMirrorScreenMode.widgetsOnly => ListView(
            key: const ValueKey('widgets_view'),
            padding: const EdgeInsets.all(16),
            children: [
              _buildSavedMirrorRulesCard(context, mode: mode),
              _buildInlineMirrorPreviewCard(),
              _buildWidgetStudioSection(context),
              const SizedBox(height: 12),
              _buildWidgetLayoutEditorCard(context),
            ],
          ),
          AndroidMirrorScreenMode.grouped => ListView(
            key: const ValueKey('widgets_and_mirror_view'),
            padding: const EdgeInsets.all(16),
            children: [
              _buildSavedMirrorRulesCard(context, mode: mode),
              _buildInlineMirrorPreviewCard(),
              if (feature.capabilities.notificationMirror)
                AndroidNotificationMirrorSection(
                  feature: feature,
                  onConfigureRule: _openMirrorRuleConfig,
                ),
              if (feature.capabilities.hasBothMirrorSources)
                const SizedBox(height: 12),
              if (feature.capabilities.widgetMirror) ...[
                _buildWidgetStudioSection(context),
                const SizedBox(height: 12),
                _buildWidgetLayoutEditorCard(context),
              ],
            ],
          ),
        };
      },
    );
  }

  Future<void> _openMirrorRuleConfig(
    BuildContext context,
    MirrorRule rule, {
    Uint8List? previewPng,
  }) async {
    final dims = feature.resolveDimensions();
    final aspect = (dims.width / dims.height.clamp(1, 10000)).clamp(0.6, 2.6);
    final effectivePreview = previewPng ?? _cachedNotificationPreviewFor(rule);
    final targets = [
      for (final t in feature.ble.visibleTags)
        MirrorRuleTargetOption(
          deviceKey: t.deviceKey,
          friendlyName:
              feature.ble.cachedConfigFor(t.deviceKey)?.friendlyName ??
              ((t.localName ?? '').isNotEmpty ? t.localName! : t.deviceKey),
        ),
    ];
    final updated = await showMirrorRuleConfigSheet(
      context: context,
      rule: rule,
      targets: targets,
      previewPng: effectivePreview,
      loadPreview: effectivePreview != null
          ? null
          : () => feature.renderRulePreviewOnDemand(rule),
      previewAspectRatio: aspect,
    );
    if (updated == null || !context.mounted) return;
    await feature.ruleStore.upsert(updated);
    feature.scheduleMirrorWork(const Duration(milliseconds: 500));
  }

  Uint8List? _cachedNotificationPreviewFor(MirrorRule rule) {
    final notif = feature.notificationMirror;
    if (rule.kind != MirrorRuleKind.notification || notif == null) return null;
    final match = CapturedNotification.selectBestForPackage(
      notif.notifications,
      rule.sourceId,
    );
    return match != null ? feature.cachedNotifPreview(match) : null;
  }

  Future<void> _pickAndBindAndroidWidget(BuildContext context) async {
    final wm = feature.widgetMirror;
    if (wm == null) return;
    final providers = await wm.listInstalledWidgets();
    if (!context.mounted) return;
    if (providers.isEmpty && wm.lastError != null) {
      feature.onShowSnack('Unable to list widgets: ${wm.lastError}');
      return;
    }
    if (providers.isEmpty) {
      final added = await wm.pickAndBindWidget();
      if (added != null) {
        feature.onShowSnack('Added widget: ${added.label}');
      } else if (wm.lastError != null) {
        feature.onShowSnack('Widget picker failed: ${wm.lastError}');
      }
      return;
    }

    final selectedProvider = await showAndroidWidgetPickerSheet(
      context: context,
      providers: providers,
    );
    if (selectedProvider == null || !context.mounted) return;
    final added = await wm.pickAndBindWidget(
      provider: selectedProvider.isEmpty ? null : selectedProvider,
    );
    if (added != null) {
      feature.onShowSnack('Added widget: ${added.label}');
    } else if (wm.lastError != null) {
      feature.onShowSnack('Widget bind failed: ${wm.lastError}');
    }
  }

  Future<void> _addWidgetToLayout(BuildContext context) async {
    final wm = feature.widgetMirror;
    final layouts = feature.widgetLayouts;
    if (wm == null || layouts == null) return;
    final bound = wm.boundWidgets;
    if (bound.isEmpty) {
      await _pickAndBindAndroidWidget(context);
      return;
    }
    final picked = await showAddWidgetToLayoutDialog(
      context: context,
      boundWidgets: bound,
      onBindAnother: () => unawaited(_pickAndBindAndroidWidget(context)),
    );
    if (picked == null) return;
    final board = layouts.defaultBoard;
    final offset = (board.items.length * 0.08).clamp(0.0, 0.45);
    final item = WidgetLayoutItem(
      id: 'w-${picked.appWidgetId}-${DateTime.now().millisecondsSinceEpoch}',
      kind: LayoutItemKind.widget,
      sourceId: picked.appWidgetId.toString(),
      label: picked.label,
      x: offset,
      y: offset,
      w: 0.5,
      h: 0.5,
    );
    await feature.saveLayoutBoard(board.upsertItem(item));
    unawaited(feature.refreshLayoutPreviews());
  }

  Future<void> _addNotificationToLayout(BuildContext context) async {
    final notif = feature.notificationMirror;
    final layouts = feature.widgetLayouts;
    if (notif == null || layouts == null) return;
    final notifs = notif.notifications;
    if (notifs.isEmpty) {
      feature.onShowSnack('No captured notifications yet');
      return;
    }
    final picked = await showAddNotificationToLayoutDialog(
      context: context,
      notifications: notifs,
    );
    if (picked == null) return;
    final board = layouts.defaultBoard;
    final offset = (board.items.length * 0.08).clamp(0.0, 0.45);
    final item = WidgetLayoutItem(
      id: 'n-${picked.packageName}-${DateTime.now().millisecondsSinceEpoch}',
      kind: LayoutItemKind.notification,
      sourceId: picked.packageName,
      label: picked.appLabel,
      x: offset,
      y: offset,
      w: 0.6,
      h: 0.45,
      privacyFilter: feature.mocks.privacyFilter,
    );
    await feature.saveLayoutBoard(board.upsertItem(item));
    unawaited(feature.refreshLayoutPreviews());
  }

  Widget _buildInlineMirrorPreviewCard() {
    final png = feature.lastMirrorPreviewPng;
    final id = feature.lastMirrorPreviewId;
    if (png == null || id == null) return const SizedBox.shrink();
    return InlineMirrorPreviewCard(
      png: png,
      previewId: id,
      label: feature.lastMirrorPreviewLabel,
      width: feature.lastMirrorPreviewWidth,
      height: feature.lastMirrorPreviewHeight,
      onOpenInStudio: onOpenPreviewInStudio,
      onClear: feature.clearMirrorPreview,
    );
  }

  Widget _buildSavedMirrorRulesCard(
    BuildContext context, {
    required AndroidMirrorScreenMode mode,
  }) {
    final rules = feature.ruleStore.rules
        .where((r) => _ruleMatchesMode(r, mode))
        .toList(growable: false);
    return SavedMirrorRulesCard(
      rules: rules,
      backgroundStatus: feature.bgMirrorStatus,
      onConfigureRule: (rule) => unawaited(_openMirrorRuleConfig(context, rule)),
      onToggleRule: (id, enabled) =>
          unawaited(feature.ruleStore.setEnabled(id, enabled)),
      onDeleteRule: (id) => unawaited(feature.ruleStore.remove(id)),
      onRunBackgroundNow: () =>
          unawaited(feature.triggerBackgroundMirrorNow()),
    );
  }

  bool _ruleMatchesMode(MirrorRule rule, AndroidMirrorScreenMode mode) {
    final isWidgetKind =
        rule.kind == MirrorRuleKind.widget ||
        rule.kind == MirrorRuleKind.layout;
    return switch (mode) {
      AndroidMirrorScreenMode.notificationsOnly =>
        rule.kind == MirrorRuleKind.notification,
      AndroidMirrorScreenMode.widgetsOnly => isWidgetKind,
      AndroidMirrorScreenMode.grouped =>
        (rule.kind == MirrorRuleKind.notification &&
                feature.capabilities.notificationMirror) ||
            (isWidgetKind && feature.capabilities.widgetMirror),
    };
  }

  Widget _buildWidgetStudioSection(BuildContext context) {
    return AndroidWidgetStudioSection(
      feature: feature,
      onAddWidget: () => unawaited(_pickAndBindAndroidWidget(context)),
      onConfigureRule: (ctx, rule) =>
          unawaited(_openMirrorRuleConfig(ctx, rule)),
    );
  }

  Widget _buildWidgetLayoutEditorCard(BuildContext context) {
    final layouts = feature.widgetLayouts;
    if (layouts == null) return const SizedBox.shrink();
    final board = layouts.defaultBoard;
    final metrics = feature.resolveDisplayMetrics();
    final layoutRule = feature.ruleStore.ruleForId(
      MirrorRule.layoutId(board.id),
    );
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: WidgetLayoutEditorCard(
        board: board,
        panelWidth: metrics.panelWidth,
        panelHeight: metrics.panelHeight,
        metrics: metrics,
        itemPreviews: feature.layoutItemPreviews,
        isRefreshing: feature.layoutRefreshing,
        onBoardChanged: (next) => unawaited(feature.saveLayoutBoard(next)),
        onCommitBoard: feature.saveLayoutBoard,
        onItemResized: (item) =>
            unawaited(feature.refreshSingleLayoutItem(item)),
        onAddWidget: () => unawaited(_addWidgetToLayout(context)),
        onAddNotification: feature.capabilities.notificationMirror
            ? () => unawaited(_addNotificationToLayout(context))
            : null,
        onRefreshPreviews: () => unawaited(feature.refreshLayoutPreviews()),
        onSendLayout: () => unawaited(feature.sendComposedLayout()),
        autoRuleEnabled: layoutRule?.enabled ?? false,
        onToggleAutoRule: (v) => unawaited(feature.toggleLayoutAutoRule(v)),
      ),
    );
  }
}

enum AndroidMirrorScreenMode { notificationsOnly, widgetsOnly, grouped }
