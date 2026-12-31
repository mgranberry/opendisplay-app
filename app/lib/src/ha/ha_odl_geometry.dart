import 'dart:math' as math;

import 'package:flutter/foundation.dart';

import 'ha_odl_composer_models.dart';
import 'ha_rest_client.dart';

/// 1-tap alignment / snapping actions for the selected ODL element.
enum HaElementAlignment {
  left('Left'),
  centerH('Center H'),
  right('Right'),
  top('Top'),
  centerV('Center V'),
  bottom('Bottom'),
  fullWidth('Full W');

  const HaElementAlignment(this.label);

  final String label;
}

/// Axis-aligned bounding rectangle of an [HaOdlElement] in panel pixel coords.
@immutable
class HaOdlElementRect {
  const HaOdlElementRect({
    required this.left,
    required this.top,
    required this.right,
    required this.bottom,
  });

  final double left;
  final double top;
  final double right;
  final double bottom;

  double get width => math.max(0, right - left);
  double get height => math.max(0, bottom - top);
}

/// Pure geometry calculations for hit-testing, dragging, resizing, snapping,
/// and aligning [HaOdlElement]s inside a panel canvas (`[0..panelW, 0..panelH]`).
abstract final class HaOdlElementGeometry {
  static const int gridStep = 8;
  static const int edgeMargin = 8;

  static int snapValue(int value, {required bool enabled}) {
    if (!enabled) return value;
    return ((value / gridStep).round()) * gridStep;
  }

  /// Computes the visual/interactive bounding box of [el] in panel pixels.
  static HaOdlElementRect boundsOf(
    HaOdlElement el,
    Map<String, HaEntityState> liveStates, {
    required int panelWidth,
    required int panelHeight,
  }) {
    switch (el.type) {
      case HaOdlElementType.rectangle:
      case HaOdlElementType.progressBar:
      case HaOdlElementType.plot:
      case HaOdlElementType.dlimg:
        final defaultW = switch (el.type) {
          HaOdlElementType.progressBar => 180,
          HaOdlElementType.plot => 260,
          HaOdlElementType.dlimg => 180,
          _ => 100,
        };
        final defaultH = switch (el.type) {
          HaOdlElementType.progressBar => 20,
          HaOdlElementType.plot => 110,
          HaOdlElementType.dlimg => 120,
          _ => 44,
        };
        final x2 = el.xEnd ?? (el.x + defaultW);
        final y2 = el.yEnd ?? (el.y + defaultH);
        return HaOdlElementRect(
          left: math.min(el.x, x2).toDouble(),
          top: math.min(el.y, y2).toDouble(),
          right: math.max(el.x, x2).toDouble(),
          bottom: math.max(el.y, y2).toDouble(),
        );

      case HaOdlElementType.line:
        final x2 = el.xEnd ?? (el.x + 200);
        final y2 = el.yEnd ?? el.y;
        final pad = math.max(8, el.strokeWidth + 4).toDouble();
        return HaOdlElementRect(
          left: math.min(el.x, x2).toDouble(),
          top: (math.min(el.y, y2) - pad).clamp(0, panelHeight.toDouble()),
          right: math.max(el.x, x2).toDouble(),
          bottom: (math.max(el.y, y2) + pad).clamp(0, panelHeight.toDouble()),
        );

      case HaOdlElementType.circle:
        final r = el.radius.clamp(6, 240).toDouble();
        return HaOdlElementRect(
          left: el.x - r,
          top: el.y - r,
          right: el.x + r,
          bottom: el.y + r,
        );

      case HaOdlElementType.icon:
        final s = el.size.clamp(12, 240).toDouble();
        return _anchoredRect(el.x.toDouble(), el.y.toDouble(), s, s, el.anchor);

      case HaOdlElementType.qrcode:
        final s = el.size.clamp(32, 160).toDouble();
        return HaOdlElementRect(
          left: el.x.toDouble(),
          top: el.y.toDouble(),
          right: el.x + s,
          bottom: el.y + s,
        );

      case HaOdlElementType.text:
        final preview = el.resolvePreviewText(liveStates);
        final charCount = math.max(preview.length, 3);
        final estW = (charCount * el.size * 0.58)
            .clamp(math.max(el.size * 1.5, 36.0), panelWidth.toDouble())
            .toDouble();
        final estH = math.max(el.size * 1.25, 18.0);
        return _anchoredRect(
          el.x.toDouble(),
          el.y.toDouble(),
          estW,
          estH,
          el.anchor,
        );

      case HaOdlElementType.multiline:
        final preview = el.resolvePreviewText(liveStates);
        final lines = preview.isEmpty ? const ['Text'] : preview.split('\n');
        var maxChars = 4;
        for (final line in lines) {
          if (line.length > maxChars) maxChars = line.length;
        }
        final estW = (maxChars * el.size * 0.58)
            .clamp(math.max(el.size * 2.0, 48.0), panelWidth.toDouble())
            .toDouble();
        final estH = math.max(lines.length * (el.size + 6).toDouble(), 24.0);
        return _anchoredRect(
          el.x.toDouble(),
          el.y.toDouble(),
          estW,
          estH,
          el.anchor,
        );
    }
  }

  static HaOdlElementRect _anchoredRect(
    double x,
    double y,
    double w,
    double h,
    String anchor,
  ) {
    final hAlign = anchor.isNotEmpty ? anchor[0] : 'l';
    final vAlign = anchor.length >= 2 ? anchor[1] : 't';
    final left = switch (hAlign) {
      'm' => x - w / 2,
      'r' => x - w,
      _ => x,
    };
    final top = switch (vAlign) {
      'm' => y - h / 2,
      'b' || 'd' || 's' => y - h,
      _ => y,
    };
    return HaOdlElementRect(
      left: left,
      top: top,
      right: left + w,
      bottom: top + h,
    );
  }

  /// Translates [el] by `(dx, dy)` in panel pixels while keeping it inside the
  /// panel bounds.
  static HaOdlElement move(
    HaOdlElement el, {
    required int dx,
    required int dy,
    required int panelWidth,
    required int panelHeight,
    bool snapToGrid = false,
  }) {
    if (dx == 0 && dy == 0) return el;

    switch (el.type) {
      case HaOdlElementType.rectangle:
      case HaOdlElementType.progressBar:
      case HaOdlElementType.plot:
      case HaOdlElementType.dlimg:
      case HaOdlElementType.line:
        final x2 = el.xEnd ?? (el.x + _defaultWidth(el.type));
        final y2 = el.yEnd ?? (el.y + _defaultHeight(el.type));
        final w = (x2 - el.x).abs();
        final h = (y2 - el.y).abs();
        final maxX = math.max(0, panelWidth - w);
        final maxY = math.max(0, panelHeight - h);
        final nextX = snapValue(
          (el.x + dx).clamp(0, maxX),
          enabled: snapToGrid,
        ).clamp(0, maxX);
        final nextY = snapValue(
          (el.y + dy).clamp(0, maxY),
          enabled: snapToGrid,
        ).clamp(0, maxY);
        final shiftX = nextX - el.x;
        final shiftY = nextY - el.y;
        return el.copyWith(
          x: nextX,
          y: nextY,
          xEnd: (x2 + shiftX).clamp(0, panelWidth),
          yEnd: (y2 + shiftY).clamp(0, panelHeight),
        );

      case HaOdlElementType.circle:
        final r = el.radius.clamp(6, 240);
        final minX = math.min(r, panelWidth);
        final maxX = math.max(minX, panelWidth - r);
        final minY = math.min(r, panelHeight);
        final maxY = math.max(minY, panelHeight - r);
        final nextX = snapValue(
          (el.x + dx).clamp(minX, maxX),
          enabled: snapToGrid,
        ).clamp(minX, maxX);
        final nextY = snapValue(
          (el.y + dy).clamp(minY, maxY),
          enabled: snapToGrid,
        ).clamp(minY, maxY);
        return el.copyWith(x: nextX, y: nextY);

      case HaOdlElementType.text:
      case HaOdlElementType.multiline:
      case HaOdlElementType.icon:
      case HaOdlElementType.qrcode:
        final maxX = math.max(0, panelWidth - 8);
        final maxY = math.max(0, panelHeight - 8);
        final nextX = snapValue(
          (el.x + dx).clamp(0, maxX),
          enabled: snapToGrid,
        ).clamp(0, maxX);
        final nextY = snapValue(
          (el.y + dy).clamp(0, maxY),
          enabled: snapToGrid,
        ).clamp(0, maxY);
        return el.copyWith(x: nextX, y: nextY);
    }
  }

  /// Resizes [el] from its bottom-right handle by `(dx, dy)` in panel pixels.
  static HaOdlElement resize(
    HaOdlElement el, {
    required int dx,
    required int dy,
    required int panelWidth,
    required int panelHeight,
    bool snapToGrid = false,
  }) {
    if (dx == 0 && dy == 0) return el;

    switch (el.type) {
      case HaOdlElementType.rectangle:
      case HaOdlElementType.progressBar:
      case HaOdlElementType.plot:
      case HaOdlElementType.dlimg:
        final minW = el.type == HaOdlElementType.plot
            ? 48
            : (el.type == HaOdlElementType.dlimg ? 32 : 24);
        final minH = el.type == HaOdlElementType.plot
            ? 32
            : (el.type == HaOdlElementType.dlimg ? 32 : 12);
        final curX2 = el.xEnd ?? (el.x + _defaultWidth(el.type));
        final curY2 = el.yEnd ?? (el.y + _defaultHeight(el.type));
        final nextX2 = snapValue(
          (curX2 + dx).clamp(el.x + minW, panelWidth),
          enabled: snapToGrid,
        ).clamp(el.x + minW, panelWidth);
        final nextY2 = snapValue(
          (curY2 + dy).clamp(el.y + minH, panelHeight),
          enabled: snapToGrid,
        ).clamp(el.y + minH, panelHeight);
        return el.copyWith(xEnd: nextX2, yEnd: nextY2);

      case HaOdlElementType.line:
        final curX2 = el.xEnd ?? (el.x + 200);
        final curY2 = el.yEnd ?? el.y;
        final nextX2 = snapValue(
          (curX2 + dx).clamp(0, panelWidth),
          enabled: snapToGrid,
        ).clamp(0, panelWidth);
        final nextY2 = snapValue(
          (curY2 + dy).clamp(0, panelHeight),
          enabled: snapToGrid,
        ).clamp(0, panelHeight);
        // Prevent zero-length line collapse.
        if ((nextX2 - el.x).abs() < 8 && (nextY2 - el.y).abs() < 8) {
          return el;
        }
        return el.copyWith(xEnd: nextX2, yEnd: nextY2);

      case HaOdlElementType.circle:
        final delta = dx.abs() >= dy.abs() ? dx : dy;
        final maxR = math.min(240, math.min(panelWidth, panelHeight) ~/ 2);
        final nextR = snapValue(
          (el.radius + delta).clamp(6, maxR),
          enabled: snapToGrid,
        ).clamp(6, maxR);
        return el.copyWith(radius: nextR);

      case HaOdlElementType.qrcode:
        final delta = dx.abs() >= dy.abs() ? dx : dy;
        final nextSize = snapValue(
          (el.size + delta).clamp(32, 160),
          enabled: snapToGrid,
        ).clamp(32, 160);
        return el.copyWith(size: nextSize);

      case HaOdlElementType.text:
      case HaOdlElementType.multiline:
      case HaOdlElementType.icon:
        final delta = dy.abs() >= dx.abs() ? dy : dx;
        final nextSize = snapValue(
          (el.size + delta).clamp(8, 240),
          enabled: snapToGrid,
        ).clamp(8, 240);
        return el.copyWith(size: nextSize);
    }
  }

  /// Applies a 1-tap [alignment] to [el] within `(panelWidth, panelHeight)`.
  static HaOdlElement align(
    HaOdlElement el, {
    required HaElementAlignment alignment,
    required Map<String, HaEntityState> liveStates,
    required int panelWidth,
    required int panelHeight,
  }) {
    if (alignment == HaElementAlignment.fullWidth) {
      if (el.type == HaOdlElementType.rectangle ||
          el.type == HaOdlElementType.progressBar ||
          el.type == HaOdlElementType.plot ||
          el.type == HaOdlElementType.dlimg ||
          el.type == HaOdlElementType.line) {
        return el.copyWith(
          x: edgeMargin,
          xEnd: math.max(edgeMargin + 24, panelWidth - edgeMargin),
        );
      }
      // For point elements, center horizontally.
      return align(
        el,
        alignment: HaElementAlignment.centerH,
        liveStates: liveStates,
        panelWidth: panelWidth,
        panelHeight: panelHeight,
      );
    }

    final rect = boundsOf(
      el,
      liveStates,
      panelWidth: panelWidth,
      panelHeight: panelHeight,
    );
    var dx = 0;
    var dy = 0;
    switch (alignment) {
      case HaElementAlignment.left:
        dx = (edgeMargin - rect.left).round();
      case HaElementAlignment.centerH:
        dx = (((panelWidth - rect.width) / 2) - rect.left).round();
      case HaElementAlignment.right:
        dx = ((panelWidth - edgeMargin - rect.width) - rect.left).round();
      case HaElementAlignment.top:
        dy = (edgeMargin - rect.top).round();
      case HaElementAlignment.centerV:
        dy = (((panelHeight - rect.height) / 2) - rect.top).round();
      case HaElementAlignment.bottom:
        dy = ((panelHeight - edgeMargin - rect.height) - rect.top).round();
      case HaElementAlignment.fullWidth:
        break;
    }

    return move(
      el,
      dx: dx,
      dy: dy,
      panelWidth: panelWidth,
      panelHeight: panelHeight,
    );
  }

  static int _defaultWidth(HaOdlElementType type) => switch (type) {
    HaOdlElementType.progressBar => 180,
    HaOdlElementType.plot => 260,
    HaOdlElementType.dlimg => 180,
    HaOdlElementType.line => 200,
    _ => 100,
  };

  static int _defaultHeight(HaOdlElementType type) => switch (type) {
    HaOdlElementType.progressBar => 20,
    HaOdlElementType.plot => 110,
    HaOdlElementType.dlimg => 120,
    HaOdlElementType.line => 0,
    _ => 44,
  };
}
