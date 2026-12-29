// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';

/// Subtle animated terracotta pulse dot shown while BLE scanning is active.
/// Honors [MediaQuery.disableAnimationsOf] by halting the repeating ticker
/// and rendering a static dot when reduced motion is enabled.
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
  bool _reducedMotion = false;

  void _syncAnimation() {
    final shouldAnimate = widget.active && !_reducedMotion;
    if (shouldAnimate && !_pulse.isAnimating) {
      _pulse.repeat(reverse: true);
    } else if (!shouldAnimate && _pulse.isAnimating) {
      _pulse.stop();
      _pulse.value = 0;
    }
  }

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    _reducedMotion = MediaQuery.disableAnimationsOf(context);
    _syncAnimation();
  }

  @override
  void didUpdateWidget(covariant ScanningPulseIndicator oldWidget) {
    super.didUpdateWidget(oldWidget);
    _syncAnimation();
  }

  @override
  void dispose() {
    _pulse.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    if (!widget.active) return const SizedBox.shrink();
    if (_reducedMotion) {
      return Semantics(
        label: 'Scanning for displays',
        child: SizedBox(
          width: 18,
          height: 18,
          child: Center(
            child: Container(
              width: 10,
              height: 10,
              decoration: BoxDecoration(
                shape: BoxShape.circle,
                color: StudioColors.terracotta.withValues(alpha: 0.85),
              ),
            ),
          ),
        ),
      );
    }
    return Semantics(
      label: 'Scanning for displays',
      child: AnimatedBuilder(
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
      ),
    );
  }
}

/// Shared animated dual-layer progress bar rendering acknowledged bytes (solid)
/// and sent-but-pending bytes (translucent) across all transports (BLE, LAN/TCP,
/// and future routes). Honors [MediaQuery.disableAnimationsOf].
class TransferProgressBar extends StatefulWidget {
  const TransferProgressBar({
    super.key,
    required this.ackedFraction,
    required this.sentFraction,
    required this.active,
    this.completed = false,
    this.refreshing = false,
    this.height = 10,
    this.trackColor = StudioColors.epaperSubstrate,
  });

  final double ackedFraction;
  final double sentFraction;
  final bool active;
  final bool completed;
  final bool refreshing;
  final double height;
  final Color trackColor;

  @override
  State<TransferProgressBar> createState() => _TransferProgressBarState();
}

class _TransferProgressBarState extends State<TransferProgressBar>
    with SingleTickerProviderStateMixin {
  late final AnimationController _shimmer = AnimationController(
    vsync: this,
    duration: const Duration(milliseconds: 1200),
  );
  bool _reducedMotion = false;

  void _syncShimmer() {
    final shouldAnimate = widget.refreshing && !_reducedMotion;
    if (shouldAnimate && !_shimmer.isAnimating) {
      _shimmer.repeat();
    } else if (!shouldAnimate && _shimmer.isAnimating) {
      _shimmer.stop();
      _shimmer.value = 0;
    }
  }

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    _reducedMotion = MediaQuery.disableAnimationsOf(context);
    _syncShimmer();
  }

  @override
  void didUpdateWidget(covariant TransferProgressBar oldWidget) {
    super.didUpdateWidget(oldWidget);
    _syncShimmer();
  }

  @override
  void dispose() {
    _shimmer.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final fillColor = widget.completed
        ? StudioColors.sageSuccess
        : StudioColors.terracotta;
    final acked = widget.ackedFraction.clamp(0.0, 1.0);
    final sent = widget.sentFraction.clamp(acked, 1.0);
    final tweenDuration = _reducedMotion
        ? Duration.zero
        : const Duration(milliseconds: 180);

    return Semantics(
      label: widget.refreshing
          ? 'Refreshing display'
          : (widget.completed ? 'Transfer complete' : 'Transfer progress'),
      value: '${(acked * 100).round()}%',
      child: ClipRRect(
        borderRadius: BorderRadius.circular(widget.height / 2 + 1),
        child: SizedBox(
          height: widget.height,
          child: Stack(
            fit: StackFit.expand,
            children: [
              ColoredBox(color: widget.trackColor),
              TweenAnimationBuilder<double>(
                tween: Tween<double>(begin: 0, end: sent),
                duration: tweenDuration,
                curve: Curves.easeOutCubic,
                builder: (context, sentVal, _) => FractionallySizedBox(
                  alignment: Alignment.centerLeft,
                  widthFactor: sentVal.clamp(0.0, 1.0),
                  child: ColoredBox(color: fillColor.withValues(alpha: 0.30)),
                ),
              ),
              TweenAnimationBuilder<double>(
                tween: Tween<double>(begin: 0, end: acked),
                duration: tweenDuration,
                curve: Curves.easeOutCubic,
                builder: (context, ackedVal, _) => FractionallySizedBox(
                  alignment: Alignment.centerLeft,
                  widthFactor: ackedVal.clamp(0.0, 1.0),
                  child: ColoredBox(color: fillColor),
                ),
              ),
              if (widget.refreshing && !_reducedMotion)
                AnimatedBuilder(
                  animation: _shimmer,
                  builder: (context, _) => FractionallySizedBox(
                    alignment: Alignment(-1.0 + _shimmer.value * 2.0, 0.0),
                    widthFactor: 0.28,
                    child: ColoredBox(
                      color: Colors.white.withValues(alpha: 0.45),
                    ),
                  ),
                ),
            ],
          ),
        ),
      ),
    );
  }
}
