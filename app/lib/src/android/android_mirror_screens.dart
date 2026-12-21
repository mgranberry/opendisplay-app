// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../mock/studio_mocks.dart';
import '../theme/studio_theme.dart';
import '../widgets/mirror_rule_sheet.dart';
import '../widgets/studio_primitives.dart';
import '../widgets/widget_layout_editor.dart';
import 'android_mirror_feature.dart';
import 'mirror_rules.dart';
import 'notification_mirror_bridge.dart';
import 'widget_layout_composer.dart';
import 'widget_mirror_bridge.dart';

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
              _buildInlineMirrorPreviewCard(context),
              _buildNotificationMirrorSection(context),
            ],
          ),
          AndroidMirrorScreenMode.widgetsOnly => ListView(
            key: const ValueKey('widgets_view'),
            padding: const EdgeInsets.all(16),
            children: [
              _buildSavedMirrorRulesCard(context, mode: mode),
              _buildInlineMirrorPreviewCard(context),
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
              _buildInlineMirrorPreviewCard(context),
              if (feature.capabilities.notificationMirror)
                _buildNotificationMirrorSection(context),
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
    Uint8List? effectivePreview = previewPng;
    final notif = feature.notificationMirror;
    if (effectivePreview == null &&
        rule.kind == MirrorRuleKind.notification &&
        notif != null) {
      final match = CapturedNotification.selectBestForPackage(
        notif.notifications,
        rule.sourceId,
      );
      if (match != null) {
        effectivePreview = feature.cachedNotifPreview(match);
      }
    }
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

    final selectedProvider = await showModalBottomSheet<String?>(
      context: context,
      isScrollControlled: true,
      builder: (ctx) {
        var query = '';
        return StatefulBuilder(
          builder: (ctx, setSheetState) {
            final needle = query.trim().toLowerCase();
            final filtered = needle.isEmpty
                ? providers
                : providers
                      .where(
                        (p) =>
                            p.label.toLowerCase().contains(needle) ||
                            p.packageName.toLowerCase().contains(needle),
                      )
                      .toList(growable: false);
            final maxHeight = (MediaQuery.sizeOf(ctx).height -
                    MediaQuery.viewInsetsOf(ctx).bottom -
                    16)
                .clamp(120.0, 460.0);
            return SafeArea(
              child: Padding(
                padding: EdgeInsets.only(
                  bottom: MediaQuery.viewInsetsOf(ctx).bottom,
                ),
                child: ConstrainedBox(
                  constraints: BoxConstraints(maxHeight: maxHeight),
                  child: SingleChildScrollView(
                    child: Column(
                      mainAxisSize: MainAxisSize.min,
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Padding(
                          padding: const EdgeInsets.fromLTRB(16, 12, 16, 6),
                          child: Row(
                            children: [
                              const Expanded(
                                child: Text(
                                  'Choose Android Widget',
                                  style: TextStyle(
                                    fontSize: 16,
                                    fontWeight: FontWeight.w700,
                                  ),
                                ),
                              ),
                              TextButton(
                                onPressed: () => Navigator.of(ctx).pop(''),
                                child: const Text('System picker'),
                              ),
                            ],
                          ),
                        ),
                        Padding(
                          padding: const EdgeInsets.fromLTRB(16, 0, 16, 8),
                          child: TextField(
                            decoration: const InputDecoration(
                              hintText: 'Search widgets or apps…',
                              prefixIcon: Icon(Icons.search, size: 20),
                              isDense: true,
                              border: OutlineInputBorder(),
                            ),
                            onChanged: (v) => setSheetState(() => query = v),
                          ),
                        ),
                        const Divider(height: 1),
                        if (filtered.isEmpty)
                          const Padding(
                            padding: EdgeInsets.all(24),
                            child: Center(
                              child: Text(
                                'No matching widgets found',
                                style: TextStyle(color: StudioColors.mutedInk),
                              ),
                            ),
                          )
                        else
                          ListView.separated(
                            shrinkWrap: true,
                            physics: const NeverScrollableScrollPhysics(),
                            itemCount: filtered.length,
                            separatorBuilder: (_, _) =>
                                const Divider(height: 1),
                            itemBuilder: (_, index) {
                              final p = filtered[index];
                              return ListTile(
                                leading: const Icon(
                                  Icons.widgets_outlined,
                                  color: StudioColors.terracotta,
                                ),
                                title: Text(p.label),
                                subtitle: Text(
                                  '${p.packageName} · ${p.minWidth}×${p.minHeight} dp',
                                  maxLines: 1,
                                  overflow: TextOverflow.ellipsis,
                                ),
                                onTap: () =>
                                    Navigator.of(ctx).pop(p.provider),
                              );
                            },
                          ),
                      ],
                    ),
                  ),
                ),
              ),
            );
          },
        );
      },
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
    final picked = await showDialog<BoundAndroidWidget>(
      context: context,
      builder: (ctx) => SimpleDialog(
        title: const Text('Add Widget to Layout'),
        children: [
          for (final w in bound)
            SimpleDialogOption(
              onPressed: () => Navigator.of(ctx).pop(w),
              child: Text(w.label),
            ),
          SimpleDialogOption(
            onPressed: () {
              Navigator.of(ctx).pop();
              unawaited(_pickAndBindAndroidWidget(context));
            },
            child: const Text(
              '+ Bind another Android widget…',
              style: TextStyle(color: StudioColors.terracotta),
            ),
          ),
        ],
      ),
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
    final picked = await showDialog<CapturedNotification>(
      context: context,
      builder: (ctx) => SimpleDialog(
        title: const Text('Add Notification to Layout'),
        children: [
          for (final n in notifs)
            SimpleDialogOption(
              onPressed: () => Navigator.of(ctx).pop(n),
              child: Text(
                n.title.isNotEmpty ? '${n.appLabel}: ${n.title}' : n.appLabel,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
              ),
            ),
        ],
      ),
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

  Widget _buildInlineMirrorPreviewCard(BuildContext context) {
    final png = feature.lastMirrorPreviewPng;
    final id = feature.lastMirrorPreviewId;
    if (png == null || id == null) return const SizedBox.shrink();
    final capW = feature.lastMirrorPreviewWidth;
    final capH = feature.lastMirrorPreviewHeight;
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: StudioCardSection(
        title: feature.lastMirrorPreviewLabel ?? 'Live Preview',
        subtitle: capW > 0 && capH > 0
            ? 'Rendered at $capW×$capH px'
            : 'Draft preview',
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            ClipRRect(
              borderRadius: BorderRadius.circular(10),
              child: Container(
                decoration: BoxDecoration(
                  color: Colors.white,
                  border: Border.all(color: StudioColors.hairline),
                  borderRadius: BorderRadius.circular(10),
                ),
                child: Image.memory(
                  png,
                  fit: BoxFit.contain,
                  height: 180,
                  cacheWidth: 600,
                  gaplessPlayback: true,
                ),
              ),
            ),
            const SizedBox(height: 10),
            Row(
              children: [
                Expanded(
                  child: FilledButton.icon(
                    onPressed: () => unawaited(onOpenPreviewInStudio(png, id)),
                    icon: const Icon(Icons.send_outlined, size: 18),
                    label: const Text('Open in Studio'),
                  ),
                ),
                const SizedBox(width: 8),
                OutlinedButton(
                  onPressed: feature.clearMirrorPreview,
                  child: const Text('Clear'),
                ),
              ],
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildSavedMirrorRulesCard(
    BuildContext context, {
    required AndroidMirrorScreenMode mode,
  }) {
    final rules = feature.ruleStore.rules
        .where((r) {
          return switch (mode) {
            AndroidMirrorScreenMode.notificationsOnly =>
              r.kind == MirrorRuleKind.notification,
            AndroidMirrorScreenMode.widgetsOnly =>
              r.kind == MirrorRuleKind.widget ||
                  r.kind == MirrorRuleKind.layout,
            AndroidMirrorScreenMode.grouped =>
              (r.kind == MirrorRuleKind.notification &&
                      feature.capabilities.notificationMirror) ||
                  ((r.kind == MirrorRuleKind.widget ||
                          r.kind == MirrorRuleKind.layout) &&
                      feature.capabilities.widgetMirror),
          };
        })
        .toList(growable: false);
    if (rules.isEmpty) return const SizedBox.shrink();
    final bg = feature.bgMirrorStatus;
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: StudioCardSection(
        title: 'Saved Auto-Mirror Rules',
        subtitle: 'Remembered across restarts with per-target debounce',
        child: Column(
          children: [
            for (final rule in rules) ...[
              Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Row(
                    children: [
                      Icon(
                        switch (rule.kind) {
                          MirrorRuleKind.notification =>
                            Icons.notifications_active_outlined,
                          MirrorRuleKind.layout => Icons.dashboard_outlined,
                          MirrorRuleKind.widget => Icons.widgets_outlined,
                        },
                        size: 18,
                        color: rule.enabled
                            ? StudioColors.terracotta
                            : StudioColors.mutedInk,
                      ),
                      const SizedBox(width: 8),
                      Expanded(
                        child: Column(
                          crossAxisAlignment: CrossAxisAlignment.start,
                          children: [
                            Text(
                              rule.label,
                              style: const TextStyle(
                                fontSize: 13,
                                fontWeight: FontWeight.w600,
                              ),
                            ),
                            Text(
                              '${rule.targetDeviceKeys.length} tag(s) · ${formatRuleStatusLine(rule)}',
                              style: const TextStyle(
                                fontSize: 11,
                                color: StudioColors.mutedInk,
                              ),
                            ),
                          ],
                        ),
                      ),
                      IconButton(
                        tooltip: 'Configure rule',
                        icon: const Icon(Icons.tune, size: 18),
                        onPressed: () =>
                            unawaited(_openMirrorRuleConfig(context, rule)),
                      ),
                      Switch(
                        value: rule.enabled,
                        onChanged: (v) =>
                            unawaited(feature.ruleStore.setEnabled(rule.id, v)),
                      ),
                      IconButton(
                        tooltip: 'Delete rule',
                        icon: const Icon(Icons.close, size: 16),
                        onPressed: () =>
                            unawaited(feature.ruleStore.remove(rule.id)),
                      ),
                    ],
                  ),
                ],
              ),
              if (rule != rules.last) const Divider(height: 12),
            ],
            const Divider(height: 16),
            Row(
              children: [
                const Icon(
                  Icons.bolt_outlined,
                  size: 16,
                  color: StudioColors.mutedInk,
                ),
                const SizedBox(width: 6),
                Expanded(
                  child: Text(
                    bg['periodicScheduled'] == true
                        ? 'Screen-off background sync active · ${bg['lastStatus'] ?? 'idle'}'
                        : 'Screen-off background sync idle',
                    style: const TextStyle(
                      fontSize: 11,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                ),
                TextButton(
                  onPressed: () =>
                      unawaited(feature.triggerBackgroundMirrorNow()),
                  child: const Text('Run Now', style: TextStyle(fontSize: 11)),
                ),
              ],
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildNotificationMirrorSection(BuildContext context) {
    final notif = feature.notificationMirror;
    if (notif == null) return const SizedBox.shrink();
    final captured = feature.dedupedCapturedNotifications();
    final mocks = feature.mocks;

    return Column(
      children: [
        StudioCardSection(
          title: 'Mirror Notifications',
          subtitle: 'Show incoming phone alerts on your selected tag',
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: const Text(
                  'Enable Notification Mirror',
                  style: TextStyle(fontSize: 14, fontWeight: FontWeight.w500),
                ),
                value: mocks.mirrorNotificationsEnabled,
                onChanged: feature.setNotificationsEnabled,
              ),
              const SizedBox(height: 4),
              Row(
                children: [
                  Icon(
                    notif.accessEnabled
                        ? Icons.verified_user_outlined
                        : Icons.lock_open_outlined,
                    size: 18,
                    color: notif.accessEnabled
                        ? StudioColors.terracotta
                        : StudioColors.mutedInk,
                  ),
                  const SizedBox(width: 8),
                  Expanded(
                    child: Text(
                      notif.accessEnabled
                          ? 'Notification access granted (${captured.length} captured)'
                          : 'Notification access required to capture live alerts',
                      style: const TextStyle(fontSize: 12),
                    ),
                  ),
                  if (notif.accessEnabled &&
                      mocks.mirrorNotificationsEnabled) ...[
                    IconButton(
                      tooltip: 'Refresh notifications',
                      icon: const Icon(Icons.refresh, size: 18),
                      onPressed: () => unawaited(notif.refresh()),
                    ),
                    if (captured.isNotEmpty)
                      IconButton(
                        tooltip: 'Clear captured notifications',
                        icon: const Icon(Icons.clear_all, size: 18),
                        onPressed: () {
                          feature.clearMirrorPreview(onlyNotification: true);
                          unawaited(notif.clear());
                        },
                      ),
                  ] else
                    OutlinedButton(
                      onPressed: () => unawaited(notif.openAccessSettings()),
                      child: const Text('Grant Access'),
                    ),
                ],
              ),
              const SizedBox(height: 8),
              const Text(
                'Privacy Filter',
                style: TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.mutedInk,
                ),
              ),
              const SizedBox(height: 6),
              StudioSegmentedPill<MirrorPrivacyFilter>(
                options: const [
                  (value: MirrorPrivacyFilter.full, label: 'Show full alert'),
                  (value: MirrorPrivacyFilter.sender, label: 'Sender only'),
                  (value: MirrorPrivacyFilter.icon, label: 'App icon only'),
                ],
                selected: mocks.privacyFilter,
                onChanged: feature.setPrivacyFilter,
              ),
            ],
          ),
        ),
        if (notif.accessEnabled && mocks.mirrorNotificationsEnabled) ...[
          const SizedBox(height: 12),
          StudioCardSection(
            title: 'Live Captured Notifications',
            subtitle: 'Live e-paper previews · toggle to auto-send updates',
            child: captured.isEmpty
                ? const Padding(
                    padding: EdgeInsets.symmetric(vertical: 8),
                    child: Text(
                      'No notifications captured yet. Post a notification and tap refresh.',
                      style: TextStyle(
                        fontSize: 12,
                        color: StudioColors.mutedInk,
                      ),
                    ),
                  )
                : Column(
                    children: [
                      for (final item in captured) ...[
                        Builder(
                          builder: (ctx) {
                            feature.ensureNotifCardPreview(item);
                            final previewPng = feature.cachedNotifPreview(item);
                            final dims = feature.resolveDimensions();
                            final aspect = (dims.width /
                                    dims.height.clamp(1, 10000))
                                .clamp(0.6, 2.6);
                            final rule = feature.ruleStore.ruleForNotification(
                              item.packageName,
                            );
                            final autoOn = rule?.enabled ?? false;
                            return Container(
                              padding: const EdgeInsets.all(10),
                              decoration: BoxDecoration(
                                color: StudioColors.canvas,
                                borderRadius: BorderRadius.circular(12),
                                border: Border.all(
                                  color: autoOn
                                      ? StudioColors.terracotta.withValues(
                                          alpha: 0.65,
                                        )
                                      : StudioColors.hairline,
                                  width: autoOn ? 1.5 : 1,
                                ),
                              ),
                              child: Column(
                                crossAxisAlignment: CrossAxisAlignment.stretch,
                                children: [
                                  Row(
                                    children: [
                                      Expanded(
                                        child: Text(
                                          item.appLabel,
                                          maxLines: 1,
                                          overflow: TextOverflow.ellipsis,
                                          style: const TextStyle(
                                            fontSize: 13,
                                            fontWeight: FontWeight.w600,
                                          ),
                                        ),
                                      ),
                                      const Text(
                                        'Auto',
                                        style: TextStyle(
                                          fontSize: 11,
                                          color: StudioColors.mutedInk,
                                        ),
                                      ),
                                      Switch(
                                        value: autoOn,
                                        onChanged: (v) => unawaited(
                                          feature.toggleNotificationAutoRule(
                                            item,
                                            v,
                                          ),
                                        ),
                                      ),
                                    ],
                                  ),
                                  const SizedBox(height: 4),
                                  GestureDetector(
                                    onTap: () => unawaited(
                                      feature.previewCapturedNotification(item),
                                    ),
                                    child: Container(
                                      padding: const EdgeInsets.all(6),
                                      decoration: BoxDecoration(
                                        color: const Color(0xFF1F1D1B),
                                        borderRadius: BorderRadius.circular(10),
                                      ),
                                      child: AspectRatio(
                                        aspectRatio: aspect,
                                        child: ClipRRect(
                                          borderRadius: BorderRadius.circular(
                                            4,
                                          ),
                                          child: Container(
                                            color: Colors.white,
                                            child: previewPng != null
                                                ? Image.memory(
                                                    previewPng,
                                                    fit: BoxFit.contain,
                                                    gaplessPlayback: true,
                                                  )
                                                : const Center(
                                                    child: Icon(
                                                      Icons
                                                          .notifications_outlined,
                                                      size: 22,
                                                      color: StudioColors
                                                          .mutedInk,
                                                    ),
                                                  ),
                                          ),
                                        ),
                                      ),
                                    ),
                                  ),
                                  const SizedBox(height: 6),
                                  Row(
                                    children: [
                                      if (rule != null && autoOn) ...[
                                        Expanded(
                                          child: Text(
                                            '${rule.targetDeviceKeys.length} tag(s) · ${formatRuleStatusLine(rule)}',
                                            maxLines: 2,
                                            overflow: TextOverflow.ellipsis,
                                            style: const TextStyle(
                                              fontSize: 11,
                                              color: StudioColors.mutedInk,
                                            ),
                                          ),
                                        ),
                                        const SizedBox(width: 6),
                                        FilledButton.tonalIcon(
                                          onPressed: () => unawaited(
                                            _openMirrorRuleConfig(
                                              ctx,
                                              rule,
                                              previewPng: previewPng,
                                            ),
                                          ),
                                          icon: const Icon(
                                            Icons.tune,
                                            size: 15,
                                          ),
                                          label: const Text(
                                            'Configure',
                                            style: TextStyle(fontSize: 12),
                                          ),
                                        ),
                                      ] else
                                        TextButton.icon(
                                          onPressed: () => unawaited(
                                            feature.previewCapturedNotification(
                                              item,
                                            ),
                                          ),
                                          icon: const Icon(
                                            Icons.send_outlined,
                                            size: 15,
                                          ),
                                          label: const Text(
                                            'Send to Tag',
                                            style: TextStyle(fontSize: 12),
                                          ),
                                        ),
                                    ],
                                  ),
                                ],
                              ),
                            );
                          },
                        ),
                        if (item != captured.last) const SizedBox(height: 10),
                      ],
                    ],
                  ),
          ),
        ],
      ],
    );
  }

  Widget _buildWidgetStudioSection(BuildContext context) {
    final wm = feature.widgetMirror;
    if (wm == null) return const SizedBox.shrink();
    final mocks = feature.mocks;
    final widgetFixture = kMockMirrorFixtures.firstWhere(
      (f) => f.id == 'calendar-widget',
    );
    final boundWidgets = wm.boundWidgets;
    final dims = feature.resolveDimensions();
    return Column(
      children: [
        StudioCardSection(
          title: 'Android Widget Mirroring',
          subtitle: 'Cast home-screen widgets to your e-paper tags',
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: const Text(
                  'Enable Widget Mirroring',
                  style: TextStyle(fontSize: 14, fontWeight: FontWeight.w600),
                ),
                value: mocks.widgetMirrorEnabled,
                onChanged: feature.setWidgetsEnabled,
              ),
              const SizedBox(height: 4),
              Wrap(
                spacing: 8,
                runSpacing: 8,
                crossAxisAlignment: WrapCrossAlignment.center,
                children: [
                  FilledButton.icon(
                    onPressed: () =>
                        unawaited(_pickAndBindAndroidWidget(context)),
                    icon: const Icon(Icons.add_box_outlined, size: 18),
                    label: const Text('Add Widget...'),
                  ),
                  Text(
                    'Target snapshot: ${dims.width}×${dims.height} px',
                    style: const TextStyle(
                      fontSize: 12,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                ],
              ),
              if (boundWidgets.isNotEmpty) ...[
                const Divider(height: 16),
                for (final bound in boundWidgets) ...[
                  Builder(
                    builder: (ctx) {
                      final rule = feature.ruleStore.ruleForWidget(
                        bound.appWidgetId,
                      );
                      final autoOn = rule?.enabled ?? false;
                      return Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          ListTile(
                            contentPadding: EdgeInsets.zero,
                            leading: const Icon(
                              Icons.widgets_outlined,
                              color: StudioColors.terracotta,
                            ),
                            title: Text(
                              bound.label,
                              style: const TextStyle(
                                fontSize: 14,
                                fontWeight: FontWeight.w600,
                              ),
                            ),
                            subtitle: Text(
                              bound.packageName,
                              style: const TextStyle(fontSize: 12),
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                            ),
                            trailing: Wrap(
                              spacing: 4,
                              children: [
                                FilledButton.tonal(
                                  onPressed:
                                      (!mocks.widgetMirrorEnabled ||
                                          wm.isCapturing)
                                      ? null
                                      : () => unawaited(
                                          feature.snapshotAndroidWidget(bound),
                                        ),
                                  child: const Text('Snapshot'),
                                ),
                                IconButton(
                                  tooltip: 'Remove widget',
                                  icon: const Icon(
                                    Icons.delete_outline,
                                    size: 18,
                                  ),
                                  onPressed: () => unawaited(
                                    feature.removeBoundWidget(
                                      bound.appWidgetId,
                                    ),
                                  ),
                                ),
                              ],
                            ),
                          ),
                          Row(
                            children: [
                              const Text(
                                'Auto-update',
                                style: TextStyle(
                                  fontSize: 12,
                                  color: StudioColors.mutedInk,
                                ),
                              ),
                              Switch(
                                value: autoOn,
                                onChanged: (v) => unawaited(
                                  feature.toggleWidgetAutoRule(bound, v),
                                ),
                              ),
                              if (rule != null && autoOn)
                                ActionChip(
                                  avatar: const Icon(Icons.tune, size: 14),
                                  label: Text(
                                    'Every ${formatMirrorInterval(rule.minIntervalSeconds)}',
                                    style: const TextStyle(fontSize: 11),
                                  ),
                                  onPressed: () => unawaited(
                                    _openMirrorRuleConfig(ctx, rule),
                                  ),
                                ),
                            ],
                          ),
                        ],
                      );
                    },
                  ),
                  if (bound != boundWidgets.last) const Divider(height: 8),
                ],
              ],
              const Divider(height: 12),
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: Text(
                  widgetFixture.title,
                  style: const TextStyle(
                    fontSize: 14,
                    fontWeight: FontWeight.w600,
                  ),
                ),
                subtitle: Text(
                  '${widgetFixture.headline} · ${widgetFixture.detail}',
                  style: const TextStyle(fontSize: 12),
                ),
                value: mocks.isFixtureActive(widgetFixture.id),
                onChanged: (v) => mocks.toggleFixture(widgetFixture.id, v),
              ),
            ],
          ),
        ),
        const SizedBox(height: 12),
        StudioCardSection(
          title: 'Rendering Controls',
          subtitle: 'E-paper contrast & highlight tuning',
          child: Column(
            children: [
              StudioLabeledSlider(
                label: 'Contrast',
                valueLabel: '${(mocks.contrast * 100).round()}%',
                value: mocks.contrast,
                min: 0.4,
                max: 1.0,
                divisions: 12,
                onChanged: mocks.setContrast,
              ),
              StudioLabeledSlider(
                label: 'Gamma / Midtones',
                valueLabel: mocks.gamma.toStringAsFixed(2),
                value: mocks.gamma,
                min: 0.8,
                max: 1.5,
                divisions: 14,
                onChanged: mocks.setGamma,
              ),
              StudioLabeledSlider(
                label: 'Red / Color Accent Threshold',
                valueLabel: '${(mocks.redAccentThreshold * 100).round()}%',
                value: mocks.redAccentThreshold,
                min: 0.2,
                max: 1.0,
                divisions: 16,
                activeTrackColor: StudioColors.crimsonAccent,
                onChanged: mocks.setRedAccentThreshold,
              ),
            ],
          ),
        ),
      ],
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

enum AndroidMirrorScreenMode {
  notificationsOnly,
  widgetsOnly,
  grouped,
}
