// ignore_for_file: deprecated_member_use
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../android/widget_layout_composer.dart';
import '../theme/studio_theme.dart';

/// Interactive e-paper bezel canvas for arranging, dragging, resizing, and
/// previewing multiple Android AppWidgets and mirrored notifications together.
class WidgetLayoutEditorCard extends StatefulWidget {
  const WidgetLayoutEditorCard({
    super.key,
    required this.board,
    required this.panelWidth,
    required this.panelHeight,
    required this.itemPreviews,
    required this.onBoardChanged,
    required this.onAddWidget,
    required this.onAddNotification,
    required this.onRefreshPreviews,
    required this.onSendLayout,
    required this.autoRuleEnabled,
    required this.onToggleAutoRule,
    this.isRefreshing = false,
  });

  final WidgetLayoutBoard board;
  final int panelWidth;
  final int panelHeight;
  final Map<String, Uint8List> itemPreviews;
  final ValueChanged<WidgetLayoutBoard> onBoardChanged;
  final VoidCallback onAddWidget;
  final VoidCallback onAddNotification;
  final VoidCallback onRefreshPreviews;
  final VoidCallback onSendLayout;
  final bool autoRuleEnabled;
  final ValueChanged<bool> onToggleAutoRule;
  final bool isRefreshing;

  @override
  State<WidgetLayoutEditorCard> createState() => _WidgetLayoutEditorCardState();
}

class _WidgetLayoutEditorCardState extends State<WidgetLayoutEditorCard> {
  String? _selectedItemId;
  bool _snapToGrid = true;

  WidgetLayoutItem? _itemById(String id) {
    for (final item in widget.board.items) {
      if (item.id == id) return item;
    }
    return null;
  }

  WidgetLayoutItem? get _selectedItem =>
      _selectedItemId == null ? null : _itemById(_selectedItemId!);

  void _updateItem(WidgetLayoutItem updated) {
    widget.onBoardChanged(widget.board.upsertItem(updated));
  }

  void _applyPreset(WidgetLayoutItem item, double x, double y, double w, double h) {
    _updateItem(item.copyWith(x: x, y: y, w: w, h: h).normalized());
  }

  @override
  Widget build(BuildContext context) {
    final aspect = (widget.panelWidth / widget.panelHeight.clamp(1, 10000))
        .clamp(0.4, 3.0);
    final selected = _selectedItem;

    return Card(
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                const Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(
                        'Editable Device Layout',
                        style: TextStyle(
                          fontSize: 15,
                          fontWeight: FontWeight.w600,
                        ),
                      ),
                      SizedBox(height: 2),
                      Text(
                        'Drag widgets to arrange and pull the corner handle to resize',
                        style: TextStyle(
                          fontSize: 12,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                    ],
                  ),
                ),
                FilterChip(
                  label: const Text('Grid', style: TextStyle(fontSize: 11)),
                  selected: _snapToGrid,
                  visualDensity: VisualDensity.compact,
                  onSelected: (v) => setState(() => _snapToGrid = v),
                ),
              ],
            ),
            const SizedBox(height: 10),
            Container(
              padding: const EdgeInsets.all(10),
              decoration: BoxDecoration(
                color: const Color(0xFF1F1D1B),
                borderRadius: BorderRadius.circular(14),
                border: Border.all(color: StudioColors.hairline),
              ),
              child: AspectRatio(
                aspectRatio: aspect,
                child: LayoutBuilder(
                  builder: (context, constraints) {
                    final cw = constraints.maxWidth;
                    final ch = constraints.maxHeight;
                    return GestureDetector(
                      onTap: () => setState(() => _selectedItemId = null),
                      child: ClipRRect(
                        borderRadius: BorderRadius.circular(6),
                        child: Container(
                          color: Colors.white,
                          child: Stack(
                            children: [
                              if (_snapToGrid)
                                Positioned.fill(
                                  child: CustomPaint(painter: _GridPainter()),
                                ),
                              if (widget.board.items.isEmpty)
                                const Center(
                                  child: Padding(
                                    padding: EdgeInsets.all(16),
                                    child: Text(
                                      'Add widgets or notifications below\nto compose your e-paper screen',
                                      textAlign: TextAlign.center,
                                      style: TextStyle(
                                        fontSize: 12,
                                        color: StudioColors.mutedInk,
                                      ),
                                    ),
                                  ),
                                ),
                              for (final item in widget.board.items)
                                _buildDraggableItem(item, cw, ch),
                            ],
                          ),
                        ),
                      ),
                    );
                  },
                ),
              ),
            ),
            const SizedBox(height: 6),
            Row(
              children: [
                Expanded(
                  child: Text(
                    '${widget.panelWidth}×${widget.panelHeight} px · ${widget.board.items.length} item(s)',
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(
                      fontSize: 11,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                ),
                TextButton.icon(
                  onPressed: widget.isRefreshing ? null : widget.onRefreshPreviews,
                  icon: widget.isRefreshing
                      ? const SizedBox(
                          width: 14,
                          height: 14,
                          child: CircularProgressIndicator(strokeWidth: 2),
                        )
                      : const Icon(Icons.refresh, size: 16),
                  label: const Text('Refresh Previews', style: TextStyle(fontSize: 12)),
                ),
              ],
            ),
            if (selected != null) ...[
              const Divider(height: 12),
              _buildSelectedControls(selected),
            ],
            const SizedBox(height: 8),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                OutlinedButton.icon(
                  onPressed: widget.onAddWidget,
                  icon: const Icon(Icons.widgets_outlined, size: 16),
                  label: const Text('Add Widget'),
                ),
                OutlinedButton.icon(
                  onPressed: widget.onAddNotification,
                  icon: const Icon(Icons.notifications_outlined, size: 16),
                  label: const Text('Add Alert'),
                ),
                FilledButton.icon(
                  onPressed:
                      widget.board.items.isEmpty ? null : widget.onSendLayout,
                  icon: const Icon(Icons.send_outlined, size: 16),
                  label: const Text('Preview & Send'),
                ),
              ],
            ),
            if (widget.board.items.isNotEmpty) ...[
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
                value: widget.autoRuleEnabled,
                onChanged: widget.onToggleAutoRule,
              ),
            ],
          ],
        ),
      ),
    );
  }

  Widget _buildDraggableItem(WidgetLayoutItem item, double cw, double ch) {
    final isSelected = item.id == _selectedItemId;
    final left = item.x * cw;
    final top = item.y * ch;
    final w = item.w * cw;
    final h = item.h * ch;
    final preview = widget.itemPreviews[item.id];
    final px = item.pixelRect(widget.panelWidth, widget.panelHeight);

    return Positioned(
      left: left,
      top: top,
      width: w,
      height: h,
      child: Stack(
        children: [
          Positioned.fill(
            child: GestureDetector(
              behavior: HitTestBehavior.opaque,
              onTap: () => setState(() => _selectedItemId = item.id),
              onPanStart: (_) => setState(() => _selectedItemId = item.id),
              onPanUpdate: (details) {
                final current = _itemById(item.id) ?? item;
                final dx = details.delta.dx / cw;
                final dy = details.delta.dy / ch;
                _updateItem(current.moveBy(dx, dy, snap: false));
              },
              onPanEnd: (_) {
                if (_snapToGrid) {
                  final current = _itemById(item.id) ?? item;
                  _updateItem(current.moveBy(0, 0, snap: true));
                }
              },
              child: Container(
                decoration: BoxDecoration(
                  color: Colors.white,
                  border: Border.all(
                    color: isSelected
                        ? StudioColors.terracotta
                        : const Color(0x66000000),
                    width: isSelected ? 2 : 1,
                  ),
                ),
                child: preview != null
                    ? Image.memory(
                        preview,
                        fit: BoxFit.contain,
                        gaplessPlayback: true,
                      )
                    : Center(
                        child: Padding(
                          padding: const EdgeInsets.all(4),
                          child: Column(
                            mainAxisSize: MainAxisSize.min,
                            children: [
                              Icon(
                                item.kind == LayoutItemKind.notification
                                    ? Icons.notifications_active_outlined
                                    : Icons.widgets_outlined,
                                size: 16,
                                color: StudioColors.mutedInk,
                              ),
                              const SizedBox(height: 2),
                              Text(
                                item.label,
                                maxLines: 1,
                                overflow: TextOverflow.ellipsis,
                                textAlign: TextAlign.center,
                                style: const TextStyle(
                                  fontSize: 10,
                                  fontWeight: FontWeight.w600,
                                  color: Colors.black87,
                                ),
                              ),
                              Text(
                                '${px.width}×${px.height}',
                                style: const TextStyle(
                                  fontSize: 9,
                                  color: StudioColors.mutedInk,
                                ),
                              ),
                            ],
                          ),
                        ),
                      ),
              ),
            ),
          ),
          // Resize handle at bottom-right corner (sibling so it never fights move pan).
          Positioned(
            right: 0,
            bottom: 0,
            child: GestureDetector(
              key: ValueKey('resize-${item.id}'),
              behavior: HitTestBehavior.opaque,
              onPanStart: (_) => setState(() => _selectedItemId = item.id),
              onPanUpdate: (details) {
                final current = _itemById(item.id) ?? item;
                final dw = details.delta.dx / cw;
                final dh = details.delta.dy / ch;
                _updateItem(current.resizeBy(dw, dh, snap: false));
              },
              onPanEnd: (_) {
                if (_snapToGrid) {
                  final current = _itemById(item.id) ?? item;
                  _updateItem(current.resizeBy(0, 0, snap: true));
                }
              },
              child: Container(
                width: 24,
                height: 24,
                alignment: Alignment.bottomRight,
                padding: const EdgeInsets.all(3),
                decoration: BoxDecoration(
                  color: isSelected
                      ? StudioColors.terracotta
                      : const Color(0xAA333333),
                  borderRadius: const BorderRadius.only(
                    topLeft: Radius.circular(6),
                  ),
                ),
                child: const Icon(
                  Icons.open_in_full,
                  size: 12,
                  color: Colors.white,
                ),
              ),
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildSelectedControls(WidgetLayoutItem item) {
    final px = item.pixelRect(widget.panelWidth, widget.panelHeight);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Row(
          children: [
            Expanded(
              child: Text(
                '${item.label} · ${px.width}×${px.height} px',
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.w600,
                ),
              ),
            ),
            IconButton(
              tooltip: 'Bring to front',
              icon: const Icon(Icons.flip_to_front, size: 18),
              visualDensity: VisualDensity.compact,
              onPressed: () =>
                  widget.onBoardChanged(widget.board.bringToFront(item.id)),
            ),
            IconButton(
              tooltip: 'Send to back',
              icon: const Icon(Icons.flip_to_back, size: 18),
              visualDensity: VisualDensity.compact,
              onPressed: () =>
                  widget.onBoardChanged(widget.board.sendToBack(item.id)),
            ),
            IconButton(
              tooltip: 'Remove from layout',
              icon: const Icon(Icons.delete_outline, size: 18),
              visualDensity: VisualDensity.compact,
              onPressed: () {
                setState(() => _selectedItemId = null);
                widget.onBoardChanged(widget.board.removeItem(item.id));
              },
            ),
          ],
        ),
        Wrap(
          spacing: 6,
          runSpacing: 4,
          children: [
            ActionChip(
              label: const Text('Full', style: TextStyle(fontSize: 11)),
              visualDensity: VisualDensity.compact,
              onPressed: () => _applyPreset(item, 0, 0, 1, 1),
            ),
            ActionChip(
              label: const Text('Left ½', style: TextStyle(fontSize: 11)),
              visualDensity: VisualDensity.compact,
              onPressed: () => _applyPreset(item, 0, 0, 0.5, 1),
            ),
            ActionChip(
              label: const Text('Right ½', style: TextStyle(fontSize: 11)),
              visualDensity: VisualDensity.compact,
              onPressed: () => _applyPreset(item, 0.5, 0, 0.5, 1),
            ),
            ActionChip(
              label: const Text('Top ½', style: TextStyle(fontSize: 11)),
              visualDensity: VisualDensity.compact,
              onPressed: () => _applyPreset(item, 0, 0, 1, 0.5),
            ),
            ActionChip(
              label: const Text('Bottom ½', style: TextStyle(fontSize: 11)),
              visualDensity: VisualDensity.compact,
              onPressed: () => _applyPreset(item, 0, 0.5, 1, 0.5),
            ),
            ActionChip(
              label: const Text('Quarter', style: TextStyle(fontSize: 11)),
              visualDensity: VisualDensity.compact,
              onPressed: () => _applyPreset(item, item.x, item.y, 0.5, 0.5),
            ),
          ],
        ),
      ],
    );
  }
}

class _GridPainter extends CustomPainter {
  @override
  void paint(Canvas canvas, Size size) {
    final paint = Paint()
      ..color = const Color(0x18000000)
      ..strokeWidth = 0.75;
    for (int i = 1; i < 4; i++) {
      final dx = size.width * (i / 4);
      final dy = size.height * (i / 4);
      canvas.drawLine(Offset(dx, 0), Offset(dx, size.height), paint);
      canvas.drawLine(Offset(0, dy), Offset(size.width, dy), paint);
    }
  }

  @override
  bool shouldRepaint(covariant CustomPainter oldDelegate) => false;
}
