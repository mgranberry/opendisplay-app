// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../rust/ble.dart' as frb_ble;
import '../theme/studio_theme.dart';

/// Subtle animated terracotta pulse dot shown while BLE scanning is active.
class ScanningPulseIndicator extends StatefulWidget {
  const ScanningPulseIndicator({super.key, required this.active});

  final bool active;

  @override
  State<ScanningPulseIndicator> createState() => _ScanningPulseIndicatorState();
}

class _ScanningPulseIndicatorState extends State<ScanningPulseIndicator>
    with SingleTickerProviderStateMixin {
  late final AnimationController _pulse = AnimationController(
    vsync: this,
    duration: const Duration(milliseconds: 1100),
  );

  @override
  void initState() {
    super.initState();
    if (widget.active) {
      _pulse.repeat(reverse: true);
    }
  }

  @override
  void didUpdateWidget(covariant ScanningPulseIndicator oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (widget.active && !_pulse.isAnimating) {
      _pulse.repeat(reverse: true);
    } else if (!widget.active && _pulse.isAnimating) {
      _pulse.stop();
      _pulse.value = 0;
    }
  }

  @override
  void dispose() {
    _pulse.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    if (!widget.active) return const SizedBox.shrink();
    return AnimatedBuilder(
      animation: _pulse,
      builder: (context, _) {
        final scale = 0.85 + _pulse.value * 0.45;
        final alpha = 0.45 + (1.0 - _pulse.value) * 0.45;
        return SizedBox(
          width: 18,
          height: 18,
          child: Center(
            child: Container(
              width: 10 * scale,
              height: 10 * scale,
              decoration: BoxDecoration(
                shape: BoxShape.circle,
                color: StudioColors.terracotta.withValues(alpha: alpha),
              ),
            ),
          ),
        );
      },
    );
  }
}

/// Warm-paper animated 5-stage progress display for BLE e-paper uploads.
class TransferProgressCard extends StatefulWidget {
  const TransferProgressCard({
    super.key,
    required this.progress,
    required this.isUploading,
    required this.report,
  });

  final frb_ble.TransferProgressEvent? progress;
  final bool isUploading;
  final frb_ble.TransferSessionReport? report;

  @override
  State<TransferProgressCard> createState() => _TransferProgressCardState();
}

class _TransferProgressCardState extends State<TransferProgressCard>
    with SingleTickerProviderStateMixin {
  static const _stages = [
    ('connecting', 'Connect'),
    ('probing', 'Config'),
    ('dithering', 'Dither'),
    ('uploading', 'Transfer'),
    ('refreshing', 'Refresh'),
  ];

  late final AnimationController _loop = AnimationController(
    vsync: this,
    duration: const Duration(milliseconds: 1200),
  );

  bool get _completedReport =>
      !widget.isUploading && widget.report?.outcome == 'completed';

  bool get _isActive =>
      !_completedReport &&
      (widget.isUploading ||
          const {
            'connecting',
            'probing',
            'dithering',
            'uploading',
            'refreshing',
          }.contains(widget.progress?.stage));

  @override
  void initState() {
    super.initState();
    if (_isActive) {
      _loop.repeat();
    }
  }

  @override
  void didUpdateWidget(covariant TransferProgressCard oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (_isActive && !_loop.isAnimating) {
      _loop.repeat();
    } else if (!_isActive && _loop.isAnimating) {
      _loop.stop();
    }
  }

  @override
  void dispose() {
    _loop.dispose();
    super.dispose();
  }

  int _activeStageIndex(String? stage) {
    return switch (stage) {
      'connecting' => 0,
      'probing' => 1,
      'dithering' => 2,
      'uploading' => 3,
      'refreshing' => 4,
      'completed' => 5,
      _ => -1,
    };
  }

  @override
  Widget build(BuildContext context) {
    final prog = widget.progress;
    final report = widget.report;
    final completedReport =
        !widget.isUploading && report != null && report.outcome == 'completed';
    final stage = completedReport
        ? 'completed'
        : (prog?.stage ?? (widget.isUploading ? 'connecting' : 'idle'));
    final activeIdx = _activeStageIndex(stage);
    final targetFraction = completedReport
        ? 1.0
        : (prog?.fraction ?? (widget.isUploading ? 0.05 : 0.0)).clamp(0.0, 1.0);
    final isRefreshing = stage == 'refreshing';

    final bytesSent = prog?.bytesSent.toInt() ?? 0;
    final bytesAcked = prog?.bytesAcked.toInt() ?? 0;
    final totalBytes = prog?.totalBytes.toInt() ?? 0;
    final double sentFraction;
    if (stage == 'uploading' && totalBytes > 0) {
      final rawSent = 0.25 + (bytesSent / totalBytes).clamp(0.0, 1.0) * 0.67;
      sentFraction = rawSent.clamp(targetFraction, 0.92);
    } else {
      sentFraction = targetFraction;
    }
    final elapsedMs = prog?.elapsedMs.toInt() ?? 0;
    final writes = prog?.writes.toInt() ?? 0;
    final kbps = (elapsedMs > 0 && bytesSent > 0)
        ? (bytesSent / 1024.0) / (elapsedMs / 1000.0)
        : 0.0;

    return Card(
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              mainAxisAlignment: MainAxisAlignment.spaceBetween,
              children: [
                Text(
                  _stageHeadline(stage),
                  style: const TextStyle(
                    fontWeight: FontWeight.w600,
                    fontSize: 14,
                  ),
                ),
                Text(
                  '${(targetFraction * 100).round()}%',
                  style: const TextStyle(
                    fontWeight: FontWeight.w700,
                    fontSize: 13,
                    color: StudioColors.terracotta,
                  ),
                ),
              ],
            ),
            const SizedBox(height: 12),
            Row(
              children: [
                for (var i = 0; i < _stages.length; i++) ...[
                  Expanded(
                    child: _StepNode(
                      label: _stages[i].$2,
                      done: activeIdx > i,
                      active: _isActive && activeIdx == i,
                      pulse: _loop,
                    ),
                  ),
                  if (i < _stages.length - 1)
                    Expanded(
                      flex: 0,
                      child: Container(
                        width: 14,
                        height: 2,
                        margin: const EdgeInsets.only(bottom: 16),
                        color: activeIdx > i
                            ? StudioColors.sageSuccess
                            : StudioColors.hairline,
                      ),
                    ),
                ],
              ],
            ),
            const SizedBox(height: 12),
            ClipRRect(
              borderRadius: BorderRadius.circular(6),
              child: SizedBox(
                height: 10,
                child: Stack(
                  fit: StackFit.expand,
                  children: [
                    Container(color: StudioColors.epaperSubstrate),
                    TweenAnimationBuilder<double>(
                      tween: Tween<double>(begin: 0, end: sentFraction),
                      duration: const Duration(milliseconds: 90),
                      curve: Curves.linear,
                      builder: (context, sentVal, _) {
                        return FractionallySizedBox(
                          alignment: Alignment.centerLeft,
                          widthFactor: sentVal.clamp(0.0, 1.0),
                          child: Container(
                            color: stage == 'completed'
                                ? StudioColors.sageSuccess.withValues(
                                    alpha: 0.30,
                                  )
                                : StudioColors.terracotta.withValues(
                                    alpha: 0.30,
                                  ),
                          ),
                        );
                      },
                    ),
                    TweenAnimationBuilder<double>(
                      tween: Tween<double>(begin: 0, end: targetFraction),
                      duration: const Duration(milliseconds: 90),
                      curve: Curves.linear,
                      builder: (context, ackedVal, _) {
                        return FractionallySizedBox(
                          alignment: Alignment.centerLeft,
                          widthFactor: ackedVal.clamp(0.0, 1.0),
                          child: Container(
                            color: stage == 'completed'
                                ? StudioColors.sageSuccess
                                : StudioColors.terracotta,
                          ),
                        );
                      },
                    ),
                    if (isRefreshing)
                      AnimatedBuilder(
                        animation: _loop,
                        builder: (context, _) {
                          return FractionallySizedBox(
                            alignment: Alignment(-1.0 + _loop.value * 2.0, 0.0),
                            widthFactor: 0.28,
                            child: Container(
                              color: Colors.white.withValues(alpha: 0.45),
                            ),
                          );
                        },
                      ),
                  ],
                ),
              ),
            ),
            const SizedBox(height: 8),
            Text(
              totalBytes > 0
                  ? '$bytesAcked / $totalBytes B  •  $writes writes  •  ${kbps.toStringAsFixed(1)} KB/s  •  ${(elapsedMs / 1000).toStringAsFixed(1)}s'
                  : (elapsedMs > 0
                        ? 'Elapsed: ${(elapsedMs / 1000).toStringAsFixed(1)}s'
                        : 'Ready to transfer'),
              style: const TextStyle(
                fontSize: 12,
                color: StudioColors.mutedInk,
                fontFeatures: [FontFeature.tabularFigures()],
              ),
            ),
            AnimatedSwitcher(
              duration: const Duration(milliseconds: 220),
              child: report == null
                  ? const SizedBox.shrink()
                  : Padding(
                      key: ValueKey('${report.jobId}-${report.outcome}'),
                      padding: const EdgeInsets.only(top: 12),
                      child: Container(
                        width: double.infinity,
                        padding: const EdgeInsets.all(10),
                        decoration: BoxDecoration(
                          color: report.outcome == 'completed'
                              ? StudioColors.sageSuccess.withValues(alpha: 0.10)
                              : StudioColors.canvas,
                          borderRadius: BorderRadius.circular(10),
                          border: Border.all(
                            color: report.outcome == 'completed'
                                ? StudioColors.sageSuccess
                                : StudioColors.hairline,
                          ),
                        ),
                        child: Text(
                          '${report.simulated ? "Simulated" : "Physical"} • ${report.outcome.toUpperCase()} '
                          '• ${report.compressedUpload ? "zlib" : "raw"} '
                          '(${report.panelWidth}×${report.panelHeight}, MTU ${report.attMtu ?? "?"})\n'
                          'writes: ${report.writes}  raw: ${report.rawBytes}B  encoded: ${report.encodedBytes}B  '
                          'e2e: ${(report.e2EUs.toInt() / 1000.0).toStringAsFixed(0)} ms',
                          style: const TextStyle(
                            fontSize: 12,
                            color: StudioColors.charcoal,
                          ),
                        ),
                      ),
                    ),
            ),
          ],
        ),
      ),
    );
  }

  String _stageHeadline(String stage) {
    return switch (stage) {
      'connecting' => 'Connecting over BLE...',
      'probing' => 'Reading tag config...',
      'dithering' => 'Dithering frame...',
      'uploading' => 'Streaming image data...',
      'refreshing' => 'Refreshing e-paper panel...',
      'completed' => 'Frame committed',
      'cancelled' => 'Transfer cancelled',
      'error' => 'Transfer failed',
      _ => 'Idle',
    };
  }
}

class _StepNode extends StatelessWidget {
  const _StepNode({
    required this.label,
    required this.done,
    required this.active,
    required this.pulse,
  });

  final String label;
  final bool done;
  final bool active;
  final Animation<double> pulse;

  @override
  Widget build(BuildContext context) {
    return Column(
      mainAxisSize: MainAxisSize.min,
      children: [
        SizedBox(
          width: 26,
          height: 26,
          child: Center(
            child: active
                ? AnimatedBuilder(
                    animation: pulse,
                    builder: (context, _) {
                      final halo = 18.0 + pulse.value * 7.0;
                      return Stack(
                        alignment: Alignment.center,
                        children: [
                          Container(
                            width: halo,
                            height: halo,
                            decoration: BoxDecoration(
                              shape: BoxShape.circle,
                              color: StudioColors.terracotta.withValues(
                                alpha: 0.28 * (1.0 - pulse.value),
                              ),
                            ),
                          ),
                          Container(
                            width: 14,
                            height: 14,
                            decoration: const BoxDecoration(
                              shape: BoxShape.circle,
                              color: StudioColors.terracotta,
                            ),
                          ),
                        ],
                      );
                    },
                  )
                : Container(
                    width: 18,
                    height: 18,
                    decoration: BoxDecoration(
                      shape: BoxShape.circle,
                      color: done
                          ? StudioColors.sageSuccess
                          : StudioColors.epaperSubstrate,
                      border: Border.all(
                        color: done
                            ? StudioColors.sageSuccess
                            : StudioColors.hairline,
                      ),
                    ),
                    child: done
                        ? const Icon(Icons.check, size: 12, color: Colors.white)
                        : null,
                  ),
          ),
        ),
        const SizedBox(height: 4),
        Text(
          label,
          overflow: TextOverflow.ellipsis,
          style: TextStyle(
            fontSize: 11,
            fontWeight: active ? FontWeight.w600 : FontWeight.w400,
            color: active || done
                ? StudioColors.charcoal
                : StudioColors.mutedInk,
          ),
        ),
      ],
    );
  }
}
