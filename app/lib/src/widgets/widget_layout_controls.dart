// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../android/widget_layout_composer.dart';
import '../theme/studio_theme.dart';

/// Top header toolbar for [WidgetLayoutEditorCard] with grid preset cycle,
/// snap-to-grid toggle, and full-screen stage trigger.
class WidgetLayoutHeaderBar extends StatelessWidget {
  const WidgetLayoutHeaderBar({
    super.key,
    required this.metrics,
    required this.snapToGrid,
    required this.onCycleGridPreset,
    required this.onToggleSnap,
    required this.onExpandFullScreen,
    this.rotationDeg = 0,
    this.onRotateBoard,
  });

  final DisplayMetricsSpec metrics;
  final bool snapToGrid;
  final VoidCallback onCycleGridPreset;
  final ValueChanged<bool> onToggleSnap;
  final VoidCallback onExpandFullScreen;
  final int rotationDeg;
  final VoidCallback? onRotateBoard;

  @override
  Widget build(BuildContext context) {
    return Row(
      children: [
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              const Text(
                'Widget Canvas',
                style: TextStyle(
                  fontSize: 15,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.charcoal,
                ),
              ),
              const SizedBox(height: 2),
              Text(
                rotationDeg == 0
                    ? metrics.summaryLabel
                    : '${metrics.summaryLabel} · $rotationDeg°',
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  fontSize: 12,
                  color: StudioColors.mutedInk,
                ),
              ),
            ],
          ),
        ),
        if (onRotateBoard != null)
          IconButton(
            key: const ValueKey('widget_canvas_rotate_btn'),
            tooltip: 'Rotate canvas ($rotationDeg°)',
            icon: const Icon(Icons.rotate_right, size: 19),
            visualDensity: VisualDensity.compact,
            onPressed: onRotateBoard,
          ),
        ActionChip(
          label: Text(
            '${metrics.gridColumns}×${metrics.gridRows}',
            style: const TextStyle(fontSize: 11),
          ),
          visualDensity: VisualDensity.compact,
          onPressed: onCycleGridPreset,
        ),
        const SizedBox(width: 4),
        FilterChip(
          label: const Text('Snap', style: TextStyle(fontSize: 11)),
          selected: snapToGrid,
          visualDensity: VisualDensity.compact,
          onSelected: onToggleSnap,
        ),
        IconButton(
          tooltip: 'Expand full-screen editor',
          icon: const Icon(Icons.fullscreen, size: 20),
          visualDensity: VisualDensity.compact,
          onPressed: onExpandFullScreen,
        ),
      ],
    );
  }
}

/// Selected-item control panel (scale, z-order, remove, and quick layout
/// presets).
class SelectedLayoutItemControls extends StatelessWidget {
  const SelectedLayoutItemControls({
    super.key,
    required this.item,
    required this.metrics,
    required this.onAdjustScale,
    required this.onBringToFront,
    required this.onSendToBack,
    required this.onRemove,
    required this.onApplyPreset,
    this.onChangePieceKind,
    this.onChangeTextSlice,
    this.onChangeWidgetTheme,
  });

  final WidgetLayoutItem item;
  final DisplayMetricsSpec metrics;
  final ValueChanged<double> onAdjustScale;
  final VoidCallback onBringToFront;
  final VoidCallback onSendToBack;
  final VoidCallback onRemove;
  final void Function(double x, double y, double w, double h) onApplyPreset;
  final ValueChanged<NotificationPieceKind>? onChangePieceKind;
  final ValueChanged<NotificationTextSlice>? onChangeTextSlice;
  final ValueChanged<WidgetThemeMode>? onChangeWidgetTheme;

  @override
  Widget build(BuildContext context) {
    final px = item.pixelRect(metrics.panelWidth, metrics.panelHeight);
    final cell = item.gridCell(metrics.gridColumns, metrics.gridRows);

    return Container(
      padding: const EdgeInsets.all(10),
      decoration: BoxDecoration(
        color: StudioColors.canvas,
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: StudioColors.hairline),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      item.label,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: const TextStyle(
                        fontSize: 13,
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                    Text(
                      '${cell.colSpan}×${cell.rowSpan} cells · ${px.width}×${px.height} px · ${(item.scaleFactor * 100).round()}% scale',
                      style: const TextStyle(
                        fontSize: 11,
                        color: StudioColors.secondaryInk,
                      ),
                    ),
                    if (item.kind == LayoutItemKind.widget &&
                        onChangeWidgetTheme != null) ...[
                      const SizedBox(height: 6),
                      Wrap(
                        spacing: 4,
                        runSpacing: 4,
                        children: [
                          for (final mode in WidgetThemeMode.values)
                            ChoiceChip(
                              label: Text(switch (mode) {
                                WidgetThemeMode.light => 'Light',
                                WidgetThemeMode.dark => 'Dark',
                                WidgetThemeMode.system => 'System',
                              }, style: const TextStyle(fontSize: 11)),
                              selected: item.themeMode == mode,
                              visualDensity: VisualDensity.compact,
                              onSelected: (_) => onChangeWidgetTheme!(mode),
                            ),
                        ],
                      ),
                    ],
                    if (item.kind == LayoutItemKind.notification &&
                        onChangePieceKind != null) ...[
                      const SizedBox(height: 6),
                      Wrap(
                        spacing: 4,
                        runSpacing: 4,
                        children: [
                          for (final piece in NotificationPieceKind.values)
                            ChoiceChip(
                              label: Text(switch (piece) {
                                NotificationPieceKind.fullCard => 'Full Card',
                                NotificationPieceKind.image => 'Image',
                                NotificationPieceKind.text => 'Text',
                                NotificationPieceKind.icon => 'Icon',
                              }, style: const TextStyle(fontSize: 11)),
                              selected: item.pieceKind == piece,
                              visualDensity: VisualDensity.compact,
                              onSelected: (_) => onChangePieceKind!(piece),
                            ),
                        ],
                      ),
                      if (item.pieceKind == NotificationPieceKind.text &&
                          onChangeTextSlice != null) ...[
                        const SizedBox(height: 6),
                        Wrap(
                          spacing: 4,
                          runSpacing: 4,
                          children: [
                            for (final slice in NotificationTextSlice.values)
                              ChoiceChip(
                                label: Text(switch (slice) {
                                  NotificationTextSlice.titleAndBody =>
                                    'Title + Body',
                                  NotificationTextSlice.titleOnly =>
                                    'Title Only',
                                  NotificationTextSlice.bodyOnly => 'Body Only',
                                }, style: const TextStyle(fontSize: 11)),
                                selected: item.textSlice == slice,
                                visualDensity: VisualDensity.compact,
                                onSelected: (_) => onChangeTextSlice!(slice),
                              ),
                          ],
                        ),
                      ],
                    ],
                  ],
                ),
              ),
              IconButton(
                tooltip: 'Smaller text/widget scale',
                icon: const Icon(Icons.remove_circle_outline, size: 18),
                visualDensity: VisualDensity.compact,
                onPressed: () => onAdjustScale(-0.1),
              ),
              IconButton(
                tooltip: 'Larger text/widget scale',
                icon: const Icon(Icons.add_circle_outline, size: 18),
                visualDensity: VisualDensity.compact,
                onPressed: () => onAdjustScale(0.1),
              ),
              IconButton(
                tooltip: 'Bring to front',
                icon: const Icon(Icons.flip_to_front, size: 18),
                visualDensity: VisualDensity.compact,
                onPressed: onBringToFront,
              ),
              IconButton(
                tooltip: 'Send to back',
                icon: const Icon(Icons.flip_to_back, size: 18),
                visualDensity: VisualDensity.compact,
                onPressed: onSendToBack,
              ),
              IconButton(
                tooltip: 'Remove from layout',
                icon: const Icon(Icons.delete_outline, size: 18),
                visualDensity: VisualDensity.compact,
                onPressed: onRemove,
              ),
            ],
          ),
          const SizedBox(height: 6),
          Wrap(
            spacing: 6,
            runSpacing: 4,
            children: [
              _PresetChip(
                label: 'Full',
                onTap: () => onApplyPreset(0, 0, 1, 1),
              ),
              _PresetChip(
                label: 'Left ½',
                onTap: () => onApplyPreset(0, 0, 0.5, 1),
              ),
              _PresetChip(
                label: 'Right ½',
                onTap: () => onApplyPreset(0.5, 0, 0.5, 1),
              ),
              _PresetChip(
                label: 'Top ½',
                onTap: () => onApplyPreset(0, 0, 1, 0.5),
              ),
              _PresetChip(
                label: 'Bottom ½',
                onTap: () => onApplyPreset(0, 0.5, 1, 0.5),
              ),
              _PresetChip(
                label: 'Quarter',
                onTap: () => onApplyPreset(item.x, item.y, 0.5, 0.5),
              ),
              _PresetChip(
                label: 'Center',
                onTap: () => onApplyPreset(
                  ((1.0 - item.w) / 2).clamp(0.0, 1.0),
                  ((1.0 - item.h) / 2).clamp(0.0, 1.0),
                  item.w,
                  item.h,
                ),
              ),
            ],
          ),
        ],
      ),
    );
  }
}

class _PresetChip extends StatelessWidget {
  const _PresetChip({required this.label, required this.onTap});

  final String label;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return ActionChip(
      label: Text(label, style: const TextStyle(fontSize: 11)),
      visualDensity: VisualDensity.compact,
      onPressed: onTap,
    );
  }
}

/// Footer status row, Add/Send actions, and auto-update toggle for
/// [WidgetLayoutEditorCard].
class WidgetLayoutFooterSection extends StatelessWidget {
  const WidgetLayoutFooterSection({
    super.key,
    required this.itemCount,
    required this.metrics,
    required this.isRefreshing,
    required this.autoRuleEnabled,
    required this.onRefreshPreviews,
    required this.onAddWidget,
    required this.onAddNotification,
    required this.onSendLayout,
    required this.onToggleAutoRule,
    this.selectedControls,
  });

  final int itemCount;
  final DisplayMetricsSpec metrics;
  final bool isRefreshing;
  final bool autoRuleEnabled;
  final VoidCallback onRefreshPreviews;
  final VoidCallback onAddWidget;
  final VoidCallback? onAddNotification;
  final VoidCallback onSendLayout;
  final ValueChanged<bool> onToggleAutoRule;
  final Widget? selectedControls;

  @override
  Widget build(BuildContext context) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Row(
          children: [
            Expanded(
              child: Text(
                '$itemCount item(s) · ${metrics.effectiveDensity.toStringAsFixed(2)}× native scale',
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  fontSize: 11,
                  color: StudioColors.mutedInk,
                ),
              ),
            ),
            TextButton.icon(
              onPressed: isRefreshing ? null : onRefreshPreviews,
              icon: isRefreshing
                  ? const SizedBox(
                      width: 14,
                      height: 14,
                      child: CircularProgressIndicator(strokeWidth: 2),
                    )
                  : const Icon(Icons.refresh, size: 16),
              label: const Text(
                'Refresh Previews',
                style: TextStyle(fontSize: 12),
              ),
            ),
          ],
        ),
        if (selectedControls != null) ...[
          const SizedBox(height: 6),
          selectedControls!,
        ],
        const SizedBox(height: 10),
        Wrap(
          spacing: 8,
          runSpacing: 8,
          children: [
            OutlinedButton.icon(
              onPressed: onAddWidget,
              icon: const Icon(Icons.widgets_outlined, size: 16),
              label: const Text('Add Widget'),
            ),
            if (onAddNotification != null)
              OutlinedButton.icon(
                onPressed: onAddNotification,
                icon: const Icon(Icons.notifications_outlined, size: 16),
                label: const Text('Add Notification'),
              ),
            FilledButton.icon(
              onPressed: itemCount == 0 ? null : onSendLayout,
              icon: const Icon(Icons.send_outlined, size: 16),
              label: const Text('Preview & Send'),
            ),
          ],
        ),
        if (itemCount > 0) ...[
          const SizedBox(height: 6),
          SwitchListTile(
            contentPadding: EdgeInsets.zero,
            dense: true,
            title: const Text(
              'Auto-update composed layout',
              style: TextStyle(fontSize: 13, fontWeight: FontWeight.w500),
            ),
            subtitle: const Text(
              'Runs on schedule & when the app is closed',
              style: TextStyle(fontSize: 11),
            ),
            value: autoRuleEnabled,
            onChanged: onToggleAutoRule,
          ),
        ],
      ],
    );
  }
}
