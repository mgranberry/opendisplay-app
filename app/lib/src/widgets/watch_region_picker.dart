// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../android/mirror_rules.dart';
import '../theme/studio_theme.dart';
import 'mirror_rule_config_controller.dart';

enum _DragHandle { move, topLeft, topRight, bottomLeft, bottomRight }

/// Interactive normalized rectangle picker overlaid on an optional rule
/// preview image.
class WatchRegionPicker extends StatefulWidget {
  const WatchRegionPicker({
    super.key,
    required this.region,
    required this.previewState,
    required this.aspectRatio,
    required this.onChanged,
  });

  final WatchRegion region;
  final MirrorRulePreviewState previewState;
  final double aspectRatio;
  final ValueChanged<WatchRegion> onChanged;

  @override
  State<WatchRegionPicker> createState() => _WatchRegionPickerState();
}

class _WatchRegionPickerState extends State<WatchRegionPicker> {
  _DragHandle? _activeHandle;
  Offset? _startPos;
  WatchRegion? _startRegion;

  static const _minSpan = 0.05;

  _DragHandle _hitTest(Offset p, Size size, WatchRegion r) {
    final l = r.left * size.width;
    final t = r.top * size.height;
    final ri = r.right * size.width;
    final b = r.bottom * size.height;
    const hit = 26.0;
    if ((p - Offset(l, t)).distance <= hit) return _DragHandle.topLeft;
    if ((p - Offset(ri, t)).distance <= hit) return _DragHandle.topRight;
    if ((p - Offset(l, b)).distance <= hit) return _DragHandle.bottomLeft;
    if ((p - Offset(ri, b)).distance <= hit) return _DragHandle.bottomRight;
    return _DragHandle.move;
  }

  void _onPointerMove(Offset p, Size size) {
    final handle = _activeHandle;
    final start = _startPos;
    final sr = _startRegion;
    if (handle == null || start == null || sr == null) return;
    if (size.width <= 0 || size.height <= 0) return;

    final dx = (p.dx - start.dx) / size.width;
    final dy = (p.dy - start.dy) / size.height;
    final next = switch (handle) {
      _DragHandle.move => () {
        final w = sr.right - sr.left;
        final h = sr.bottom - sr.top;
        final nl = (sr.left + dx).clamp(0.0, 1.0 - w);
        final nt = (sr.top + dy).clamp(0.0, 1.0 - h);
        return WatchRegion(left: nl, top: nt, right: nl + w, bottom: nt + h);
      }(),
      _DragHandle.topLeft => WatchRegion(
        left: (sr.left + dx).clamp(0.0, sr.right - _minSpan),
        top: (sr.top + dy).clamp(0.0, sr.bottom - _minSpan),
        right: sr.right,
        bottom: sr.bottom,
      ),
      _DragHandle.topRight => WatchRegion(
        left: sr.left,
        top: (sr.top + dy).clamp(0.0, sr.bottom - _minSpan),
        right: (sr.right + dx).clamp(sr.left + _minSpan, 1.0),
        bottom: sr.bottom,
      ),
      _DragHandle.bottomLeft => WatchRegion(
        left: (sr.left + dx).clamp(0.0, sr.right - _minSpan),
        top: sr.top,
        right: sr.right,
        bottom: (sr.bottom + dy).clamp(sr.top + _minSpan, 1.0),
      ),
      _DragHandle.bottomRight => WatchRegion(
        left: sr.left,
        top: sr.top,
        right: (sr.right + dx).clamp(sr.left + _minSpan, 1.0),
        bottom: (sr.bottom + dy).clamp(sr.top + _minSpan, 1.0),
      ),
    };
    widget.onChanged(next.normalized());
  }

  void _updateHorizontal(RangeValues v, WatchRegion r) {
    var start = v.start.clamp(0.0, 1.0 - _minSpan);
    var end = v.end.clamp(_minSpan, 1.0);
    if (end - start < _minSpan) {
      if ((start - r.left).abs() > (end - r.right).abs()) {
        start = (end - _minSpan).clamp(0.0, 1.0 - _minSpan);
      } else {
        end = (start + _minSpan).clamp(_minSpan, 1.0);
      }
    }
    widget.onChanged(
      WatchRegion(
        left: start,
        top: r.top,
        right: end,
        bottom: r.bottom,
      ).normalized(),
    );
  }

  void _updateVertical(RangeValues v, WatchRegion r) {
    var start = v.start.clamp(0.0, 1.0 - _minSpan);
    var end = v.end.clamp(_minSpan, 1.0);
    if (end - start < _minSpan) {
      if ((start - r.top).abs() > (end - r.bottom).abs()) {
        start = (end - _minSpan).clamp(0.0, 1.0 - _minSpan);
      } else {
        end = (start + _minSpan).clamp(_minSpan, 1.0);
      }
    }
    widget.onChanged(
      WatchRegion(
        left: r.left,
        top: start,
        right: r.right,
        bottom: end,
      ).normalized(),
    );
  }

  void _clearDragState() {
    _activeHandle = null;
    _startPos = null;
    _startRegion = null;
  }

  @override
  Widget build(BuildContext context) {
    final r = widget.region.normalized();
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Container(
          padding: const EdgeInsets.all(6),
          decoration: BoxDecoration(
            color: const Color(0xFF1F1D1B),
            borderRadius: BorderRadius.circular(12),
          ),
          child: AspectRatio(
            aspectRatio: widget.aspectRatio.clamp(0.7, 2.4),
            child: LayoutBuilder(
              builder: (context, constraints) {
                final size = constraints.biggest;
                return ClipRRect(
                  borderRadius: BorderRadius.circular(6),
                  child: GestureDetector(
                    behavior: HitTestBehavior.opaque,
                    onPanStart: (d) {
                      _activeHandle = _hitTest(d.localPosition, size, r);
                      _startPos = d.localPosition;
                      _startRegion = r;
                    },
                    onPanUpdate: (d) => _onPointerMove(d.localPosition, size),
                    onPanEnd: (_) => _clearDragState(),
                    onPanCancel: _clearDragState,
                    child: Stack(
                      fit: StackFit.expand,
                      children: [
                        _PreviewBackdrop(previewState: widget.previewState),
                        CustomPaint(
                          painter: _WatchRegionOverlayPainter(region: r),
                        ),
                      ],
                    ),
                  ),
                );
              },
            ),
          ),
        ),
        const SizedBox(height: 8),
        _RegionRangeRow(
          key: const ValueKey('watch_region_x_slider'),
          label: 'Horizontal',
          values: RangeValues(r.left, r.right),
          onChanged: (v) => _updateHorizontal(v, r),
        ),
        _RegionRangeRow(
          key: const ValueKey('watch_region_y_slider'),
          label: 'Vertical',
          values: RangeValues(r.top, r.bottom),
          onChanged: (v) => _updateVertical(v, r),
        ),
      ],
    );
  }
}

class _PreviewBackdrop extends StatelessWidget {
  const _PreviewBackdrop({required this.previewState});

  final MirrorRulePreviewState previewState;

  @override
  Widget build(BuildContext context) {
    return Container(
      color: Colors.white,
      child: switch (previewState) {
        MirrorRulePreviewReady(:final pngBytes) => Image.memory(
          pngBytes,
          fit: BoxFit.contain,
          gaplessPlayback: true,
        ),
        MirrorRulePreviewLoading() => const Center(
          child: SizedBox(
            width: 22,
            height: 22,
            child: CircularProgressIndicator(strokeWidth: 2),
          ),
        ),
        MirrorRulePreviewIdle() || MirrorRulePreviewFailed() => const Center(
          child: Text(
            'No live preview available',
            style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
          ),
        ),
      },
    );
  }
}

class _RegionRangeRow extends StatelessWidget {
  const _RegionRangeRow({
    super.key,
    required this.label,
    required this.values,
    required this.onChanged,
  });

  final String label;
  final RangeValues values;
  final ValueChanged<RangeValues> onChanged;

  @override
  Widget build(BuildContext context) {
    final startPct = (values.start * 100).round();
    final endPct = (values.end * 100).round();
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Row(
          children: [
            Text(
              label,
              style: const TextStyle(
                fontSize: 11,
                fontWeight: FontWeight.w600,
                color: StudioColors.charcoal,
              ),
            ),
            const Spacer(),
            Text(
              '$startPct% – $endPct%',
              style: const TextStyle(
                fontSize: 11,
                color: StudioColors.mutedInk,
                fontFeatures: [FontFeature.tabularFigures()],
              ),
            ),
          ],
        ),
        SliderTheme(
          data: SliderTheme.of(context).copyWith(
            activeTrackColor: StudioColors.terracotta,
            inactiveTrackColor: StudioColors.hairline,
            thumbColor: StudioColors.terracotta,
            overlayColor: StudioColors.terracotta.withValues(alpha: 0.16),
            trackHeight: 4,
            rangeThumbShape: const RoundRangeSliderThumbShape(
              enabledThumbRadius: 8,
            ),
          ),
          child: RangeSlider(
            values: values,
            min: 0.0,
            max: 1.0,
            divisions: 100,
            onChanged: onChanged,
          ),
        ),
      ],
    );
  }
}

class _WatchRegionOverlayPainter extends CustomPainter {
  const _WatchRegionOverlayPainter({required this.region});

  final WatchRegion region;

  @override
  void paint(Canvas canvas, Size size) {
    final rect = Rect.fromLTRB(
      region.left * size.width,
      region.top * size.height,
      region.right * size.width,
      region.bottom * size.height,
    );

    final fullPath = Path()..addRect(Offset.zero & size);
    final holePath = Path()..addRect(rect);
    final scrimPath = Path.combine(
      PathOperation.difference,
      fullPath,
      holePath,
    );
    canvas.drawPath(scrimPath, Paint()..color = const Color(0x73000000));

    canvas.drawRect(
      rect,
      Paint()
        ..color = StudioColors.terracotta
        ..style = PaintingStyle.stroke
        ..strokeWidth = 2.0,
    );

    final handleFill = Paint()..color = StudioColors.terracotta;
    final handleRing = Paint()
      ..color = Colors.white
      ..style = PaintingStyle.stroke
      ..strokeWidth = 1.5;
    for (final corner in [
      rect.topLeft,
      rect.topRight,
      rect.bottomLeft,
      rect.bottomRight,
    ]) {
      canvas.drawCircle(corner, 6.5, handleFill);
      canvas.drawCircle(corner, 6.5, handleRing);
    }
  }

  @override
  bool shouldRepaint(covariant _WatchRegionOverlayPainter oldDelegate) =>
      oldDelegate.region != region;
}
