// ignore_for_file: deprecated_member_use
import 'dart:math' as math;

import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../providers/studio_providers.dart';
import '../theme/studio_theme.dart';
import '../widgets/display_badges.dart';
import 'fleet_models.dart';

/// Compact color-coded battery health bar matching the desktop mockup's
/// "Battery Health" right-rail cards.
class BatteryHealthBar extends StatelessWidget {
  const BatteryHealthBar({
    super.key,
    required this.label,
    this.batteryPercent,
    this.batteryMv,
    this.isStale = false,
  });

  final String label;
  final int? batteryPercent;
  final int? batteryMv;
  final bool isStale;

  static Color barColorForPercent(int? percent, {required bool isStale}) {
    if (isStale) return StudioColors.mutedInk;
    if (percent == null) return StudioColors.hairline;
    if (percent >= 50) return StudioColors.sageSuccess;
    if (percent >= 20) return StudioColors.terracottaBright;
    return StudioColors.crimsonAccent;
  }

  @override
  Widget build(BuildContext context) {
    final pct = batteryPercent?.clamp(0, 100);
    final fill = pct != null ? pct / 100.0 : 0.0;
    final barColor = barColorForPercent(pct, isStale: isStale);
    final readout = pct != null
        ? (batteryMv != null ? '$pct% · ${batteryMv}mV' : '$pct%')
        : (batteryMv != null ? '${batteryMv}mV' : '—');

    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Row(
          children: [
            Expanded(
              child: Text(
                label,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.w500,
                  color: StudioColors.charcoal,
                ),
              ),
            ),
            const SizedBox(width: 8),
            Text(
              isStale ? '$readout · Stale' : readout,
              style: TextStyle(
                fontSize: 11.5,
                fontWeight: FontWeight.w600,
                color: isStale
                    ? StudioColors.crimsonAccent
                    : StudioColors.mutedInk,
              ),
            ),
          ],
        ),
        const SizedBox(height: 5),
        ClipRRect(
          borderRadius: BorderRadius.circular(999),
          child: SizedBox(
            height: 7,
            child: Stack(
              fit: StackFit.expand,
              children: [
                const ColoredBox(color: StudioColors.pillSurface),
                FractionallySizedBox(
                  alignment: Alignment.centerLeft,
                  widthFactor: fill,
                  child: ColoredBox(color: barColor),
                ),
              ],
            ),
          ),
        ),
      ],
    );
  }
}

/// Splits chronological sample indices into contiguous sparkline segments,
/// breaking the path whenever the interval between consecutive samples exceeds
/// `gapMultiplier * expectedCadence` (where `expectedCadence` is the median
/// positive sample interval).
List<List<int>> splitSparklineSegments(
  List<int>? timestampsMs, {
  required int sampleCount,
  double gapMultiplier = 2.5,
}) {
  if (sampleCount <= 0) return const [];
  if (timestampsMs == null ||
      timestampsMs.length != sampleCount ||
      sampleCount < 3) {
    return [List<int>.generate(sampleCount, (i) => i, growable: false)];
  }
  final deltas = <int>[];
  for (var i = 1; i < timestampsMs.length; i++) {
    final dt = timestampsMs[i] - timestampsMs[i - 1];
    if (dt > 0) deltas.add(dt);
  }
  if (deltas.isEmpty) {
    return [List<int>.generate(sampleCount, (i) => i, growable: false)];
  }
  deltas.sort();
  final expectedCadence = deltas[deltas.length ~/ 2].toDouble();
  final gapThreshold = expectedCadence * gapMultiplier;

  final segments = <List<int>>[];
  var current = <int>[0];
  for (var i = 1; i < timestampsMs.length; i++) {
    final dt = timestampsMs[i] - timestampsMs[i - 1];
    if (dt > gapThreshold) {
      segments.add(current);
      current = <int>[i];
    } else {
      current.add(i);
    }
  }
  segments.add(current);
  return segments;
}

/// Summarizes the overall direction of a telemetry series for screen readers.
String describeTelemetryTrend(List<double> values) {
  if (values.isEmpty) return 'no data';
  if (values.length == 1) return 'steady';
  final delta = values.last - values.first;
  if (delta.abs() < 0.5) return 'steady';
  return delta > 0 ? 'rising' : 'falling';
}

/// Warm-paper telemetry line chart for Battery (mV / %) or Temperature (°C).
class TelemetryHistoryChart extends StatelessWidget {
  const TelemetryHistoryChart({
    super.key,
    required this.title,
    required this.unit,
    required this.values,
    required this.accentColor,
    this.timestampsMs,
    this.ageLabel,
    this.isStale = false,
    this.emptyLabel = 'No telemetry samples recorded yet',
  });

  final String title;
  final String unit;
  final List<double> values;
  final Color accentColor;
  final List<int>? timestampsMs;
  final String? ageLabel;
  final bool isStale;
  final String emptyLabel;

  @override
  Widget build(BuildContext context) {
    final latest = values.isNotEmpty ? values.last : null;
    final minVal = values.isNotEmpty ? values.reduce(math.min) : null;
    final maxVal = values.isNotEmpty ? values.reduce(math.max) : null;
    final latestFormatted = latest != null
        ? '${latest.toStringAsFixed(0)}$unit'
        : emptyLabel;
    final trendLabel = describeTelemetryTrend(values);
    final resolvedAge = (ageLabel != null && ageLabel!.isNotEmpty)
        ? ageLabel!
        : (isStale ? 'stale' : 'unknown');
    final semanticsLabel =
        '$title: $latestFormatted, $trendLabel, updated $resolvedAge';

    return Semantics(
      container: true,
      label: semanticsLabel,
      child: Container(
        padding: const EdgeInsets.all(12),
        decoration: BoxDecoration(
          color: StudioColors.canvas,
          borderRadius: BorderRadius.circular(StudioRadii.control),
          border: Border.all(
            color: isStale
                ? StudioColors.crimsonAccent.withValues(alpha: 0.45)
                : StudioColors.hairline,
          ),
        ),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                Expanded(
                  child: Text(
                    title,
                    style: const TextStyle(
                      fontSize: 12.5,
                      fontWeight: FontWeight.w600,
                      color: StudioColors.charcoal,
                    ),
                  ),
                ),
                if (latest != null)
                  Text(
                    '${latest.toStringAsFixed(0)}$unit',
                    style: TextStyle(
                      fontSize: 13,
                      fontWeight: FontWeight.w700,
                      color: isStale ? StudioColors.mutedInk : accentColor,
                    ),
                  ),
              ],
            ),
            const SizedBox(height: 8),
            SizedBox(
              height: 76,
              width: double.infinity,
              child: values.isEmpty
                  ? Center(
                      child: Text(
                        emptyLabel,
                        style: const TextStyle(
                          fontSize: 11.5,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                    )
                  : CustomPaint(
                      painter: _SparklinePainter(
                        values: values,
                        timestampsMs: timestampsMs,
                        lineColor: isStale
                            ? StudioColors.mutedInk
                            : accentColor,
                      ),
                    ),
            ),
            if (minVal != null && maxVal != null) ...[
              const SizedBox(height: 6),
              Row(
                mainAxisAlignment: MainAxisAlignment.spaceBetween,
                children: [
                  Text(
                    'Min ${minVal.toStringAsFixed(0)}$unit',
                    style: const TextStyle(
                      fontSize: 10.5,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                  const SizedBox(width: 6),
                  Flexible(
                    child: Text(
                      '${values.length} samples${isStale ? ' · Stale' : ''}',
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                        fontSize: 10.5,
                        color: isStale
                            ? StudioColors.crimsonAccent
                            : StudioColors.mutedInk,
                        fontWeight: isStale ? FontWeight.w600 : FontWeight.w400,
                      ),
                    ),
                  ),
                  const SizedBox(width: 6),
                  Text(
                    'Max ${maxVal.toStringAsFixed(0)}$unit',
                    style: const TextStyle(
                      fontSize: 10.5,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                ],
              ),
            ],
          ],
        ),
      ),
    );
  }
}

/// Side-by-side or stacked Battery & Temperature history charts for a device.
class DeviceTelemetryChartsPanel extends StatelessWidget {
  const DeviceTelemetryChartsPanel({
    super.key,
    required this.telemetry,
    this.countryCodeOverride,
  });

  final FleetTelemetryState telemetry;
  final String? countryCodeOverride;

  @override
  Widget build(BuildContext context) {
    final hasScope =
        context.findAncestorWidgetOfExactType<UncontrolledProviderScope>() !=
        null;
    if (hasScope) {
      return Consumer(
        builder: (context, ref, _) {
          final showCharts = ref.watch(
            studioAppPrefsProvider.select((p) => p.showTelemetryCharts),
          );
          if (!showCharts) return const SizedBox.shrink();
          final tempPref = ref.watch(
            studioAppPrefsProvider.select((p) => p.temperatureUnit),
          );
          return _buildCharts(tempPref);
        },
      );
    }
    return ValueListenableBuilder<bool>(
      valueListenable: studioShowTelemetryCharts,
      builder: (context, showCharts, _) {
        if (!showCharts) return const SizedBox.shrink();
        return ValueListenableBuilder<String>(
          valueListenable: studioTemperatureUnit,
          builder: (context, tempPref, _) => _buildCharts(tempPref),
        );
      },
    );
  }

  Widget _buildCharts(String tempPref) {
    final batteryValues = <double>[];
    final batteryTimestamps = <int>[];
    for (final s in telemetry.samples) {
      if (s.batteryPercent != null) {
        batteryValues.add(s.batteryPercent!.toDouble());
        batteryTimestamps.add(s.timestampMs);
      } else if (s.batteryMv != null) {
        batteryValues.add(s.batteryMv!.toDouble());
        batteryTimestamps.add(s.timestampMs);
      }
    }
    final usesPercent = telemetry.samples.any((s) => s.batteryPercent != null);
    final tempUnit = temperatureUnitLabel(
      countryCodeOverride: countryCodeOverride,
      temperatureUnitOverride: tempPref,
    );
    final tempValues = <double>[];
    final tempTimestamps = <int>[];
    for (final s in telemetry.samples) {
      if (s.temperatureC != null) {
        tempValues.add(
          convertTemperatureFromCelsius(
            s.temperatureC!.toDouble(),
            countryCodeOverride: countryCodeOverride,
            temperatureUnitOverride: tempPref,
          ),
        );
        tempTimestamps.add(s.timestampMs);
      }
    }

    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        TelemetryHistoryChart(
          key: ValueKey('battery_chart_${telemetry.hardwareKey}'),
          title: usesPercent ? 'Battery History (%)' : 'Battery Voltage (mV)',
          unit: usesPercent ? '%' : 'mV',
          values: batteryValues,
          timestampsMs: batteryTimestamps,
          ageLabel: telemetry.ageLabel,
          accentColor: StudioColors.sageSuccess,
          isStale: telemetry.isStale,
          emptyLabel: 'No battery readings yet',
        ),
        const SizedBox(height: 10),
        TelemetryHistoryChart(
          key: ValueKey('temp_chart_${telemetry.hardwareKey}'),
          title: 'Temperature History',
          unit: tempUnit,
          values: tempValues,
          timestampsMs: tempTimestamps,
          ageLabel: telemetry.ageLabel,
          accentColor: StudioColors.terracotta,
          isStale: telemetry.isStale,
          emptyLabel: 'No temperature readings yet',
        ),
      ],
    );
  }
}

class _SparklinePainter extends CustomPainter {
  const _SparklinePainter({
    required this.values,
    required this.lineColor,
    this.timestampsMs,
  });

  final List<double> values;
  final List<int>? timestampsMs;
  final Color lineColor;

  @override
  void paint(Canvas canvas, Size size) {
    if (values.isEmpty || size.width <= 0 || size.height <= 0) return;

    // Subtle horizontal guide lines.
    final gridPaint = Paint()
      ..color = StudioColors.hairline
      ..strokeWidth = 1;
    canvas.drawLine(
      Offset(0, size.height * 0.25),
      Offset(size.width, size.height * 0.25),
      gridPaint,
    );
    canvas.drawLine(
      Offset(0, size.height * 0.75),
      Offset(size.width, size.height * 0.75),
      gridPaint,
    );

    final minV = values.reduce(math.min);
    final maxV = values.reduce(math.max);
    final span = (maxV - minV).abs() < 0.001 ? 1.0 : (maxV - minV);
    const padY = 8.0;
    final usableH = math.max(1.0, size.height - padY * 2);

    Offset pointAt(int idx) {
      final x = values.length == 1
          ? size.width / 2
          : (idx / (values.length - 1)) * size.width;
      final norm = (values[idx] - minV) / span;
      final y = size.height - padY - norm * usableH;
      return Offset(x, y);
    }

    final fillPaint = Paint()
      ..color = lineColor.withValues(alpha: 0.14)
      ..style = PaintingStyle.fill;

    final strokePaint = Paint()
      ..color = lineColor
      ..strokeWidth = 2.0
      ..style = PaintingStyle.stroke
      ..strokeCap = StrokeCap.round
      ..strokeJoin = StrokeJoin.round;

    final segments = splitSparklineSegments(
      timestampsMs,
      sampleCount: values.length,
    );
    for (final segment in segments) {
      if (segment.isEmpty) continue;
      if (segment.length == 1) {
        canvas.drawCircle(
          pointAt(segment.first),
          3.0,
          Paint()..color = lineColor,
        );
        continue;
      }
      final linePath = Path();
      final fillPath = Path();
      for (var i = 0; i < segment.length; i++) {
        final p = pointAt(segment[i]);
        if (i == 0) {
          linePath.moveTo(p.dx, p.dy);
          fillPath.moveTo(p.dx, size.height);
          fillPath.lineTo(p.dx, p.dy);
        } else {
          linePath.lineTo(p.dx, p.dy);
          fillPath.lineTo(p.dx, p.dy);
        }
      }
      final segLast = pointAt(segment.last);
      fillPath.lineTo(segLast.dx, size.height);
      fillPath.close();
      canvas.drawPath(fillPath, fillPaint);
      canvas.drawPath(linePath, strokePaint);
    }

    // Terminal point marker.
    final last = pointAt(values.length - 1);
    canvas.drawCircle(last, 3.5, Paint()..color = lineColor);
  }

  @override
  bool shouldRepaint(covariant _SparklinePainter oldDelegate) {
    return oldDelegate.lineColor != lineColor ||
        oldDelegate.values.length != values.length ||
        oldDelegate.timestampsMs?.length != timestampsMs?.length ||
        (values.isNotEmpty &&
            oldDelegate.values.isNotEmpty &&
            oldDelegate.values.last != values.last);
  }
}
