// ignore_for_file: deprecated_member_use
import 'dart:math' as math;

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';

/// Tactile circular `-180°..+180°` radial rotation dial matching OpenDisplay
/// Studio's Mobile (`Select & Rotate`) and Desktop (`Rotation Controls`)
/// visual reference mockups (`OD-56`).
class RadialRotationDial extends StatelessWidget {
  const RadialRotationDial({
    super.key,
    required this.angleDeg,
    required this.onChanged,
    this.size = 124,
  });

  final double angleDeg;
  final ValueChanged<double> onChanged;
  final double size;

  void _updateFromLocalPosition(Offset local, Size boxSize) {
    final center = Offset(boxSize.width * 0.5, boxSize.height * 0.5);
    final dx = local.dx - center.dx;
    final dy = local.dy - center.dy;
    if (dx * dx + dy * dy < 16) return;
    // 0 deg at 12 o'clock, positive clockwise (+180 at 6 o'clock), negative CCW.
    final rawRad = math.atan2(dx, -dy);
    final deg = (rawRad * 180.0 / math.pi).clamp(-180.0, 180.0);
    onChanged((deg * 2.0).round() / 2.0);
  }

  @override
  Widget build(BuildContext context) {
    final displayDeg = angleDeg.abs() < 0.05 ? 0 : angleDeg.round();
    final labelText = displayDeg > 0 ? '+$displayDeg°' : '$displayDeg°';

    return Semantics(
      label: 'Radial rotation dial',
      value: labelText,
      child: SizedBox(
        width: size,
        height: size,
        child: GestureDetector(
          key: const ValueKey('radial_rotation_dial'),
          behavior: HitTestBehavior.opaque,
          onPanStart: (d) =>
              _updateFromLocalPosition(d.localPosition, Size.square(size)),
          onPanUpdate: (d) =>
              _updateFromLocalPosition(d.localPosition, Size.square(size)),
          onTapDown: (d) =>
              _updateFromLocalPosition(d.localPosition, Size.square(size)),
          child: CustomPaint(
            painter: _RadialDialPainter(angleDeg: angleDeg),
            child: Center(
              child: Container(
                padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 3),
                decoration: BoxDecoration(
                  color: StudioColors.surfaceCard,
                  borderRadius: BorderRadius.circular(StudioRadii.pill),
                  border: Border.all(color: StudioColors.hairline),
                ),
                child: Text(
                  labelText,
                  key: const ValueKey('radial_rotation_readout'),
                  style: const TextStyle(
                    fontSize: 11.5,
                    fontWeight: FontWeight.w600,
                    color: StudioColors.charcoal,
                    fontFeatures: [FontFeature.tabularFigures()],
                  ),
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }
}

class _RadialDialPainter extends CustomPainter {
  _RadialDialPainter({required this.angleDeg});

  final double angleDeg;

  @override
  void paint(Canvas canvas, Size size) {
    final center = Offset(size.width * 0.5, size.height * 0.5);
    final outerRadius = math.min(size.width, size.height) * 0.5 - 14;
    final faceRadius = outerRadius - 6;

    // Dial face fill + warm taupe hairline border.
    final facePaint = Paint()
      ..color = const Color(0xFFEEECE6)
      ..style = PaintingStyle.fill;
    final borderPaint = Paint()
      ..color = StudioColors.hairline
      ..style = PaintingStyle.stroke
      ..strokeWidth = 1.2;
    canvas.drawCircle(center, faceRadius, facePaint);
    canvas.drawCircle(center, faceRadius, borderPaint);

    // 36 tick marks around the perimeter (major ticks every 45 deg).
    final majorTickPaint = Paint()
      ..color = StudioColors.mutedInk.withValues(alpha: 0.75)
      ..strokeWidth = 1.4
      ..strokeCap = StrokeCap.round;
    final minorTickPaint = Paint()
      ..color = StudioColors.mutedInk.withValues(alpha: 0.35)
      ..strokeWidth = 1.0
      ..strokeCap = StrokeCap.round;

    for (var i = 0; i < 36; i++) {
      final deg = i * 10.0;
      final rad = (deg - 90.0) * math.pi / 180.0;
      final isMajor = i % 9 == 0;
      final r0 = faceRadius + 2;
      final r1 = faceRadius + (isMajor ? 7 : 4.5);
      canvas.drawLine(
        Offset(center.dx + r0 * math.cos(rad), center.dy + r0 * math.sin(rad)),
        Offset(center.dx + r1 * math.cos(rad), center.dy + r1 * math.sin(rad)),
        isMajor ? majorTickPaint : minorTickPaint,
      );
    }

    // Active arc from 0° to angleDeg in terracotta.
    if (angleDeg.abs() > 0.5) {
      final arcPaint = Paint()
        ..color = StudioColors.terracottaBright.withValues(alpha: 0.65)
        ..style = PaintingStyle.stroke
        ..strokeWidth = 3.0
        ..strokeCap = StrokeCap.round;
      canvas.drawArc(
        Rect.fromCircle(center: center, radius: faceRadius - 4),
        -math.pi / 2,
        angleDeg * math.pi / 180.0,
        false,
        arcPaint,
      );
    }

    // Pointer dot on the dial face at `angleDeg` (0° = 12 o'clock).
    final pointerRad = (angleDeg - 90.0) * math.pi / 180.0;
    final dotDist = faceRadius - 9;
    final dotPos = Offset(
      center.dx + dotDist * math.cos(pointerRad),
      center.dy + dotDist * math.sin(pointerRad),
    );
    canvas.drawCircle(
      dotPos,
      4.5,
      Paint()..color = StudioColors.terracottaBright,
    );

    // Cardinal degree labels (`0°`, `-180°`, `+180°`).
    _drawLabel(canvas, '0°', Offset(center.dx, center.dy - outerRadius - 6));
    _drawLabel(
      canvas,
      '-180°',
      Offset(center.dx - outerRadius - 10, center.dy),
    );
    _drawLabel(
      canvas,
      '+180°',
      Offset(center.dx + outerRadius + 10, center.dy),
    );
  }

  void _drawLabel(Canvas canvas, String text, Offset centerPos) {
    final tp = TextPainter(
      text: TextSpan(
        text: text,
        style: const TextStyle(
          fontSize: 9.5,
          fontWeight: FontWeight.w500,
          color: StudioColors.mutedInk,
        ),
      ),
      textDirection: TextDirection.ltr,
    )..layout();
    tp.paint(
      canvas,
      Offset(centerPos.dx - tp.width * 0.5, centerPos.dy - tp.height * 0.5),
    );
  }

  @override
  bool shouldRepaint(covariant _RadialDialPainter oldDelegate) =>
      (oldDelegate.angleDeg - angleDeg).abs() > 0.05;
}
