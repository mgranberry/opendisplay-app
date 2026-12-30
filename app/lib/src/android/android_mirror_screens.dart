// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import '../widgets/error_formatter.dart';
import '../widgets/display_badges.dart';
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
                onAddPieceToBoard: _addNotificationPieceToActiveBoard,
              ),
            ],
          ),
          AndroidMirrorScreenMode.widgetsOnly => ListView(
            key: const ValueKey('widgets_view'),
            padding: const EdgeInsets.all(16),
            children: [
              _buildWidgetLayoutEditorCard(context),
              _buildInlineMirrorPreviewCard(),
              _buildWidgetStudioSection(context),
              const SizedBox(height: 12),
              _buildSavedMirrorRulesCard(context, mode: mode),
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
                  onAddPieceToBoard: _addNotificationPieceToActiveBoard,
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
          friendlyName: feature.ble.displayNameForKey(t.deviceKey),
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
      feature.onShowSnack(
        'Unable to list widgets: ${formatStudioError(wm.lastError!, context: 'mirror.listWidgets')}',
      );
      return;
    }
    if (providers.isEmpty) {
      final added = await wm.pickAndBindWidget();
      if (added != null) {
        feature.onShowSnack('Added widget: ${added.label}');
      } else if (wm.lastError != null) {
        feature.onShowSnack(
          'Widget picker failed: ${formatStudioError(wm.lastError!, context: 'mirror.pickWidget')}',
        );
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
      feature.onShowSnack(
        'Widget bind failed: ${formatStudioError(wm.lastError!, context: 'mirror.bindWidget')}',
      );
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
    final board = feature.activeLayoutBoard();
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

  Future<void> _addNotificationPieceToActiveBoard(
    CapturedNotification picked,
    NotificationPieceKind pieceKind,
  ) async {
    final layouts = feature.widgetLayouts;
    if (layouts == null) return;
    final board = feature.activeLayoutBoard();
    final offset = (board.items.length * 0.08).clamp(0.0, 0.45);
    final (w, h) = switch (pieceKind) {
      NotificationPieceKind.icon => (0.22, 0.25),
      NotificationPieceKind.text => (0.55, 0.35),
      NotificationPieceKind.image => (0.6, 0.5),
      NotificationPieceKind.fullCard => (0.6, 0.45),
    };
    final pieceLabel = switch (pieceKind) {
      NotificationPieceKind.fullCard => picked.appLabel,
      NotificationPieceKind.image => '${picked.appLabel} · Image',
      NotificationPieceKind.text => '${picked.appLabel} · Text',
      NotificationPieceKind.icon => '${picked.appLabel} · Icon',
    };
    final item = WidgetLayoutItem(
      id: 'n-${picked.packageName}-${pieceKind.name}-${DateTime.now().millisecondsSinceEpoch}',
      kind: LayoutItemKind.notification,
      sourceId: picked.packageName,
      label: pieceLabel,
      x: offset,
      y: offset,
      w: w,
      h: h,
      privacyFilter: feature.mocks.privacyFilter,
      pieceKind: pieceKind,
    );
    await feature.saveLayoutBoard(board.upsertItem(item));
    unawaited(feature.refreshLayoutPreviews());
    feature.onShowSnack('Added $pieceLabel to ${board.name}');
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
    await _addNotificationPieceToActiveBoard(
      picked,
      NotificationPieceKind.fullCard,
    );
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
      onConfigureRule: (rule) =>
          unawaited(_openMirrorRuleConfig(context, rule)),
      onToggleRule: (id, enabled) =>
          unawaited(feature.ruleStore.setEnabled(id, enabled)),
      onDeleteRule: (id) => unawaited(feature.ruleStore.remove(id)),
      onRunBackgroundNow: () => unawaited(feature.triggerBackgroundMirrorNow()),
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
    final board = feature.activeLayoutBoard();
    final metrics = feature.resolveMetricsForDevice(
      feature.activeLayoutDeviceKey,
    );
    final layoutRule = feature.ruleStore.ruleForId(
      MirrorRule.layoutId(board.id),
    );
    final tags = feature.ble.visibleTags;
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          if (tags.isNotEmpty) ...[
            _TargetDisplaySwitcherBar(
              feature: feature,
              activeDeviceKey: feature.activeLayoutDeviceKey,
              onSelectDevice: feature.setActiveLayoutDeviceKey,
              onCopyToDevice: (targetKey) =>
                  unawaited(feature.copyActiveLayoutToDevice(targetKey)),
            ),
            const SizedBox(height: 10),
          ],
          WidgetLayoutEditorCard(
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
            onSendLayout: () =>
                unawaited(feature.sendComposedLayout(board: board)),
            autoRuleEnabled: layoutRule?.enabled ?? false,
            onToggleAutoRule: (v) =>
                unawaited(feature.toggleLayoutAutoRule(v, board: board)),
            liveListenable: feature,
            liveBoardProvider: feature.activeLayoutBoard,
            liveItemPreviewsProvider: () => feature.layoutItemPreviews,
            liveRefreshingProvider: () => feature.layoutRefreshing,
            liveAutoRuleEnabledProvider: () {
              final currentBoard = feature.activeLayoutBoard();
              return feature.ruleStore
                      .ruleForId(MirrorRule.layoutId(currentBoard.id))
                      ?.enabled ??
                  false;
            },
          ),
        ],
      ),
    );
  }
}

class _TargetDisplaySwitcherBar extends StatelessWidget {
  const _TargetDisplaySwitcherBar({
    required this.feature,
    required this.activeDeviceKey,
    required this.onSelectDevice,
    required this.onCopyToDevice,
  });

  final AndroidMirrorFeature feature;
  final String? activeDeviceKey;
  final ValueChanged<String> onSelectDevice;
  final ValueChanged<String> onCopyToDevice;

  @override
  Widget build(BuildContext context) {
    final tags = feature.ble.visibleTags;
    final layouts = feature.widgetLayouts;
    return Container(
      key: const ValueKey('target_display_switcher_bar'),
      padding: const EdgeInsets.all(12),
      decoration: BoxDecoration(
        color: StudioColors.surfaceCard,
        borderRadius: BorderRadius.circular(StudioRadii.card),
        border: Border.all(color: StudioColors.hairline),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              const Icon(
                Icons.devices_outlined,
                size: 16,
                color: StudioColors.terracotta,
              ),
              const SizedBox(width: 6),
              const Expanded(
                child: Text(
                  'Choose Display',
                  style: TextStyle(
                    fontSize: 13.5,
                    fontWeight: FontWeight.w700,
                    color: StudioColors.charcoal,
                  ),
                ),
              ),
              if (tags.length > 1)
                PopupMenuButton<String>(
                  tooltip: 'Copy layout to another display',
                  onSelected: onCopyToDevice,
                  itemBuilder: (context) => [
                    for (final tag in tags)
                      if (tag.deviceKey != activeDeviceKey)
                        PopupMenuItem(
                          value: tag.deviceKey,
                          child: Text(
                            feature.ble.displayNameForKey(tag.deviceKey),
                          ),
                        ),
                  ],
                  child: Container(
                    padding: const EdgeInsets.symmetric(
                      horizontal: 9,
                      vertical: 5,
                    ),
                    decoration: BoxDecoration(
                      color: StudioColors.pillSurface,
                      borderRadius: BorderRadius.circular(StudioRadii.pill),
                      border: Border.all(color: StudioColors.hairline),
                    ),
                    child: const Row(
                      mainAxisSize: MainAxisSize.min,
                      children: [
                        Icon(
                          Icons.copy_all_outlined,
                          size: 14,
                          color: StudioColors.terracotta,
                        ),
                        SizedBox(width: 4),
                        Text(
                          'Copy to…',
                          style: TextStyle(
                            fontSize: 11.5,
                            fontWeight: FontWeight.w600,
                            color: StudioColors.charcoal,
                          ),
                        ),
                      ],
                    ),
                  ),
                ),
            ],
          ),
          const SizedBox(height: 10),
          SingleChildScrollView(
            scrollDirection: Axis.horizontal,
            child: Row(
              children: [
                for (var i = 0; i < tags.length; i++) ...[
                  if (i > 0) const SizedBox(width: 8),
                  Builder(
                    builder: (context) {
                      final tag = tags[i];
                      final cfg = feature.ble.cachedConfigFor(tag.deviceKey);
                      final name = feature.ble.displayNameForKey(tag.deviceKey);
                      final metrics = feature.resolveMetricsForDevice(
                        tag.deviceKey,
                      );
                      final boardId = WidgetLayoutBoard.boardIdForDevice(
                        tag.deviceKey,
                      );
                      final itemCount =
                          layouts?.boardForId(boardId)?.items.length ?? 0;
                      final schemeTag = cfg != null
                          ? ' · ${colorSchemeLabel(cfg.colorSchemeWire)}'
                          : '';
                      final selected = tag.deviceKey == activeDeviceKey;
                      return InkWell(
                        onTap: () => onSelectDevice(tag.deviceKey),
                        borderRadius: BorderRadius.circular(12),
                        child: AnimatedContainer(
                          duration: const Duration(milliseconds: 160),
                          padding: const EdgeInsets.symmetric(
                            horizontal: 12,
                            vertical: 9,
                          ),
                          decoration: BoxDecoration(
                            color: selected
                                ? StudioColors.terracottaSoft
                                : StudioColors.canvas,
                            borderRadius: BorderRadius.circular(12),
                            border: Border.all(
                              color: selected
                                  ? StudioColors.terracotta
                                  : StudioColors.hairline,
                              width: selected ? 1.5 : 1.0,
                            ),
                          ),
                          child: Column(
                            crossAxisAlignment: CrossAxisAlignment.start,
                            mainAxisSize: MainAxisSize.min,
                            children: [
                              Row(
                                mainAxisSize: MainAxisSize.min,
                                children: [
                                  Text(
                                    name,
                                    style: TextStyle(
                                      fontSize: 12.5,
                                      fontWeight: FontWeight.w700,
                                      color: selected
                                          ? StudioColors.terracotta
                                          : StudioColors.charcoal,
                                    ),
                                  ),
                                  const SizedBox(width: 6),
                                  Container(
                                    padding: const EdgeInsets.symmetric(
                                      horizontal: 6,
                                      vertical: 1,
                                    ),
                                    decoration: BoxDecoration(
                                      color: StudioColors.surfaceCard,
                                      borderRadius: BorderRadius.circular(
                                        StudioRadii.pill,
                                      ),
                                      border: Border.all(
                                        color: StudioColors.hairline,
                                      ),
                                    ),
                                    child: Text(
                                      '$itemCount items',
                                      style: const TextStyle(
                                        fontSize: 10.5,
                                        fontWeight: FontWeight.w600,
                                        color: StudioColors.mutedInk,
                                      ),
                                    ),
                                  ),
                                ],
                              ),
                              const SizedBox(height: 2),
                              Text(
                                '${metrics.panelWidth}×${metrics.panelHeight}$schemeTag',
                                style: const TextStyle(
                                  fontSize: 11,
                                  color: StudioColors.mutedInk,
                                ),
                              ),
                            ],
                          ),
                        ),
                      );
                    },
                  ),
                ],
              ],
            ),
          ),
        ],
      ),
    );
  }
}

enum AndroidMirrorScreenMode { notificationsOnly, widgetsOnly, grouped }
