// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter/scheduler.dart';

import '../theme/studio_theme.dart';
import 'display_badges.dart';

/// Physical refresh waveform class matched to panel color scheme and refresh mode.
enum EpaperRefreshWaveform {
  idle(0.0, Duration.zero),
  fullMono(1.0, Duration(milliseconds: 1100)),
  fastPartial(2.0, Duration(milliseconds: 420)),
  multiColor(3.0, Duration(milliseconds: 2200));

  const EpaperRefreshWaveform(this.shaderCode, this.duration);

  final double shaderCode;
  final Duration duration;

  /// Map OpenDisplay `ColorScheme` wire value + refresh mode to a waveform sequence.
  static EpaperRefreshWaveform forScheme(
    int colorSchemeWire,
    String refreshMode,
  ) {
    final normalizedMode = refreshMode.toLowerCase();
    final isMonoOrGray =
        colorSchemeWire == 0 || colorSchemeWire == 5 || colorSchemeWire == 6;
    if (isMonoOrGray) {
      return (normalizedMode == 'fast' || normalizedMode == 'partial')
          ? EpaperRefreshWaveform.fastPartial
          : EpaperRefreshWaveform.fullMono;
    }
    return EpaperRefreshWaveform.multiColor;
  }
}

/// Active rendering backend used by [PhysicalEpaperPreview].
enum EpaperPreviewRenderBackend { shader, fallback }

/// Elevated physical e-paper tag bezel, `#E8E6DF` matte substrate, Impeller
/// fragment shader (with deterministic fallback), and waveform refresh animation.
class PhysicalEpaperPreview extends StatefulWidget {
  const PhysicalEpaperPreview({
    super.key,
    required this.image,
    required this.panelWidth,
    required this.panelHeight,
    required this.colorSchemeWire,
    this.algorithmLabel,
    this.paletteLabel,
    this.waveform = EpaperRefreshWaveform.fullMono,
    this.isRefreshing = false,
    this.grainStrength = 0.032,
    this.grainSeed = 0.0,
    this.refreshProgressOverride,
    this.preferFallback = false,
    this.maxHeight = 260,
    this.showCaption = true,
    this.emptyText = 'Preparing preview...',
    this.errorText,
  });

  final ui.Image? image;
  final int panelWidth;
  final int panelHeight;
  final int colorSchemeWire;
  final String? algorithmLabel;
  final String? paletteLabel;
  final EpaperRefreshWaveform waveform;
  final bool isRefreshing;
  final double grainStrength;
  final double grainSeed;
  final double? refreshProgressOverride;
  final bool preferFallback;
  final double maxHeight;
  final bool showCaption;
  final String emptyText;
  final String? errorText;

  static Future<ui.FragmentProgram?>? _cachedProgram;

  static Future<ui.FragmentProgram?> loadProgram() {
    final existing = _cachedProgram;
    if (existing != null) return existing;
    final future = ui.FragmentProgram.fromAsset('shaders/epaper_preview.frag')
        .then<ui.FragmentProgram?>((p) => p)
        .catchError((_) {
          _cachedProgram = null;
          return null;
        });
    _cachedProgram = future;
    return future;
  }

  @override
  State<PhysicalEpaperPreview> createState() => _PhysicalEpaperPreviewState();
}

class _PhysicalEpaperPreviewState extends State<PhysicalEpaperPreview>
    with SingleTickerProviderStateMixin {
  ui.FragmentProgram? _program;
  ui.FragmentShader? _shader;
  bool _shaderAttempted = false;
  late final AnimationController _anim = AnimationController(
    vsync: this,
    duration: widget.waveform.duration > Duration.zero
        ? widget.waveform.duration
        : const Duration(milliseconds: 900),
  );
  bool _replaying = false;
  double? _lastFrameMs;
  bool _timingsHooked = false;

  EpaperPreviewRenderBackend get _backend =>
      (!widget.preferFallback && _program != null)
      ? EpaperPreviewRenderBackend.shader
      : EpaperPreviewRenderBackend.fallback;

  @override
  void initState() {
    super.initState();
    _initShader();
    _syncAnimation(wasRefreshing: false);
  }

  Future<void> _initShader() async {
    if (widget.preferFallback) {
      if (mounted) setState(() => _shaderAttempted = true);
      return;
    }
    final prog = await PhysicalEpaperPreview.loadProgram();
    if (!mounted) return;
    setState(() {
      _program = prog;
      _shader?.dispose();
      _shader = prog?.fragmentShader();
      _shaderAttempted = true;
    });
  }

  @override
  void didUpdateWidget(covariant PhysicalEpaperPreview oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.preferFallback != widget.preferFallback &&
        !widget.preferFallback &&
        _program == null) {
      unawaited(_initShader());
    }
    final nextDuration = widget.waveform.duration > Duration.zero
        ? widget.waveform.duration
        : const Duration(milliseconds: 900);
    if (_anim.duration != nextDuration) {
      _anim.duration = nextDuration;
    }
    _syncAnimation(wasRefreshing: oldWidget.isRefreshing);
  }

  void _syncAnimation({required bool wasRefreshing}) {
    if (widget.refreshProgressOverride != null) {
      _stopTimings();
      _anim.stop();
      return;
    }
    if (widget.isRefreshing && !wasRefreshing) {
      _replaying = false;
      _startTimings();
      _anim.repeat();
    } else if (!widget.isRefreshing && wasRefreshing && !_replaying) {
      _anim.stop();
      _anim.value = 0;
      _stopTimings();
    }
  }

  void _replayWaveform() {
    if (widget.image == null ||
        widget.isRefreshing ||
        widget.refreshProgressOverride != null) {
      return;
    }
    _replaying = true;
    _startTimings();
    _anim.forward(from: 0.0).whenComplete(() {
      if (!mounted) return;
      _replaying = false;
      if (!widget.isRefreshing) {
        _anim.value = 0.0;
        _stopTimings();
      }
      setState(() {});
    });
    setState(() {});
  }

  void _onTimings(List<FrameTiming> timings) {
    if (!mounted || timings.isEmpty) return;
    final latest = timings.last;
    final totalMs = latest.totalSpan.inMicroseconds / 1000.0;
    if (_lastFrameMs == null || (totalMs - _lastFrameMs!).abs() > 0.2) {
      setState(() => _lastFrameMs = totalMs);
    }
  }

  void _startTimings() {
    if (_timingsHooked) return;
    _timingsHooked = true;
    SchedulerBinding.instance.addTimingsCallback(_onTimings);
  }

  void _stopTimings() {
    if (!_timingsHooked) return;
    _timingsHooked = false;
    SchedulerBinding.instance.removeTimingsCallback(_onTimings);
  }

  @override
  void dispose() {
    _stopTimings();
    _shader?.dispose();
    _shader = null;
    _anim.dispose();
    super.dispose();
  }

  double get _effectiveProgress {
    if (widget.refreshProgressOverride != null) {
      return widget.refreshProgressOverride!.clamp(0.0, 1.0);
    }
    if (widget.isRefreshing || _replaying) {
      return _anim.value;
    }
    return 0.0;
  }

  String _schemeLabel(int wire) => colorSchemeLabel(wire);

  @override
  Widget build(BuildContext context) {
    final w = widget.panelWidth > 0 ? widget.panelWidth : 800;
    final h = widget.panelHeight > 0 ? widget.panelHeight : 480;
    final aspect = w / h;
    final img = widget.image;
    final backendLabel = _backend == EpaperPreviewRenderBackend.shader
        ? 'Impeller'
        : (_shaderAttempted ? 'Fallback' : 'Paper');

    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Center(
          child: RepaintBoundary(
            child: Container(
              padding: const EdgeInsets.all(10),
              decoration: BoxDecoration(
                color: StudioColors.paperMat,
                borderRadius: BorderRadius.circular(14),
                border: Border.all(color: StudioColors.paperMatBorder),
                boxShadow: [
                  BoxShadow(
                    color: StudioColors.charcoal.withValues(alpha: 0.14),
                    blurRadius: 18,
                    offset: const Offset(0, 8),
                  ),
                  BoxShadow(
                    color: StudioColors.charcoal.withValues(alpha: 0.06),
                    blurRadius: 4,
                    offset: const Offset(0, 2),
                  ),
                ],
              ),
              child: ConstrainedBox(
                constraints: BoxConstraints(maxHeight: widget.maxHeight),
                child: AspectRatio(
                  aspectRatio: aspect,
                  child: Container(
                    decoration: BoxDecoration(
                      color: StudioColors.epaperSubstrate,
                      borderRadius: BorderRadius.circular(4),
                      border: Border.all(
                        color: StudioColors.epaperInnerBorder,
                        width: 1.2,
                      ),
                    ),
                    clipBehavior: Clip.antiAlias,
                    child: img == null
                        ? Center(
                            child: Padding(
                              padding: const EdgeInsets.all(12),
                              child: Text(
                                widget.errorText ?? widget.emptyText,
                                textAlign: TextAlign.center,
                                style: const TextStyle(
                                  color: StudioColors.mutedInk,
                                  fontSize: 13,
                                ),
                              ),
                            ),
                          )
                        : AnimatedBuilder(
                            animation: _anim,
                            builder: (context, _) {
                              final progress = _effectiveProgress;
                              if (_backend ==
                                      EpaperPreviewRenderBackend.shader &&
                                  _shader != null) {
                                return RepaintBoundary(
                                  child: CustomPaint(
                                    painter: _EpaperShaderPainter(
                                      shader: _shader!,
                                      image: img,
                                      panelWidth: w.toDouble(),
                                      panelHeight: h.toDouble(),
                                      grainStrength: widget.grainStrength,
                                      grainSeed: widget.grainSeed,
                                      refreshProgress: progress,
                                      waveformKind: widget.waveform.shaderCode,
                                    ),
                                    child: const SizedBox.expand(),
                                  ),
                                );
                              }
                              return _FallbackEpaperSurface(
                                image: img,
                                refreshProgress: progress,
                                waveform: widget.waveform,
                              );
                            },
                          ),
                  ),
                ),
              ),
            ),
          ),
        ),
        if (widget.showCaption) ...[
          const SizedBox(height: 8),
          Row(
            children: [
              Expanded(
                child: Text(
                  [
                    '$w×$h px',
                    _schemeLabel(widget.colorSchemeWire),
                    if (widget.algorithmLabel != null) widget.algorithmLabel!,
                    if (widget.paletteLabel != null) widget.paletteLabel!,
                    backendLabel,
                    if (_lastFrameMs != null)
                      '${_lastFrameMs!.toStringAsFixed(1)}ms',
                  ].join(' · '),
                  style: const TextStyle(
                    fontSize: 11,
                    color: StudioColors.mutedInk,
                  ),
                  overflow: TextOverflow.ellipsis,
                ),
              ),
              IconButton(
                tooltip: 'Replay refresh waveform',
                visualDensity: VisualDensity.compact,
                iconSize: 16,
                onPressed: (img == null || widget.isRefreshing)
                    ? null
                    : _replayWaveform,
                icon: const Icon(Icons.replay_rounded),
              ),
            ],
          ),
        ],
      ],
    );
  }
}

class _EpaperShaderPainter extends CustomPainter {
  _EpaperShaderPainter({
    required this.shader,
    required this.image,
    required this.panelWidth,
    required this.panelHeight,
    required this.grainStrength,
    required this.grainSeed,
    required this.refreshProgress,
    required this.waveformKind,
  });

  final ui.FragmentShader shader;
  final ui.Image image;
  final double panelWidth;
  final double panelHeight;
  final double grainStrength;
  final double grainSeed;
  final double refreshProgress;
  final double waveformKind;

  @override
  void paint(Canvas canvas, Size size) {
    if (size.isEmpty) return;
    shader
      ..setFloat(0, size.width)
      ..setFloat(1, size.height)
      ..setFloat(2, panelWidth)
      ..setFloat(3, panelHeight)
      ..setFloat(4, 0xE8 / 255.0)
      ..setFloat(5, 0xE6 / 255.0)
      ..setFloat(6, 0xDF / 255.0)
      ..setFloat(7, grainStrength)
      ..setFloat(8, grainSeed)
      ..setFloat(9, refreshProgress)
      ..setFloat(10, waveformKind)
      ..setImageSampler(0, image);

    final paint = Paint()..shader = shader;
    canvas.drawRect(Offset.zero & size, paint);
  }

  @override
  bool shouldRepaint(covariant _EpaperShaderPainter oldDelegate) {
    return oldDelegate.shader != shader ||
        oldDelegate.image != image ||
        oldDelegate.panelWidth != panelWidth ||
        oldDelegate.panelHeight != panelHeight ||
        oldDelegate.grainStrength != grainStrength ||
        oldDelegate.grainSeed != grainSeed ||
        oldDelegate.refreshProgress != refreshProgress ||
        oldDelegate.waveformKind != waveformKind;
  }
}

class _FallbackEpaperSurface extends StatelessWidget {
  const _FallbackEpaperSurface({
    required this.image,
    required this.refreshProgress,
    required this.waveform,
  });

  final ui.Image image;
  final double refreshProgress;
  final EpaperRefreshWaveform waveform;

  @override
  Widget build(BuildContext context) {
    final p = refreshProgress.clamp(0.0, 1.0);
    double flashAlpha = 0.0;
    Color flashColor = StudioColors.epaperSubstrate;
    if (p > 0.0 && p < 1.0 && waveform != EpaperRefreshWaveform.idle) {
      if (waveform == EpaperRefreshWaveform.fastPartial) {
        flashAlpha = 0.18 * (1.0 - (2.0 * p - 1.0).abs());
        flashColor = StudioColors.epaperSubstrate;
      } else if (waveform == EpaperRefreshWaveform.fullMono) {
        if (p < 0.35) {
          flashAlpha = 0.72;
          flashColor = StudioColors.charcoal;
        } else if (p < 0.70) {
          flashAlpha = 0.75;
          flashColor = StudioColors.epaperSubstrate;
        } else {
          flashAlpha = 0.35 * (1.0 - (p - 0.70) / 0.30);
          flashColor = StudioColors.epaperSubstrate;
        }
      } else {
        if (p < 0.45) {
          flashAlpha = 0.65;
          flashColor = StudioColors.charcoal;
        } else {
          flashAlpha = 0.60 * (1.0 - (p - 0.45) / 0.55);
          flashColor = const Color(0xFFD9D2BE);
        }
      }
    }

    return Stack(
      fit: StackFit.expand,
      children: [
        ColorFiltered(
          colorFilter: const ColorFilter.mode(
            StudioColors.epaperSubstrate,
            BlendMode.multiply,
          ),
          child: RawImage(
            image: image,
            fit: BoxFit.fill,
            filterQuality: FilterQuality.none,
          ),
        ),
        if (flashAlpha > 0.01)
          ColoredBox(color: flashColor.withValues(alpha: flashAlpha)),
      ],
    );
  }
}
