// ignore_for_file: deprecated_member_use
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../android/mirror_rules.dart';
import '../theme/studio_theme.dart';

@immutable
class MirrorRuleTargetOption {
  const MirrorRuleTargetOption({
    required this.deviceKey,
    required this.friendlyName,
  });

  final String deviceKey;
  final String friendlyName;
}

String formatMirrorInterval(int seconds) {
  if (seconds >= 3600 && seconds % 3600 == 0) {
    return '${seconds ~/ 3600}h';
  }
  final mins = seconds ~/ 60;
  return mins >= 1 ? '${mins}m' : '${seconds}s';
}

String formatMirrorLastSent(int? lastSentAtMs, {int? nowMs}) {
  if (lastSentAtMs == null) return 'Not sent yet';
  final now = nowMs ?? DateTime.now().millisecondsSinceEpoch;
  final deltaSec = ((now - lastSentAtMs) / 1000).floor().clamp(0, 86400 * 30);
  if (deltaSec < 60) return 'Sent ${deltaSec}s ago';
  final mins = deltaSec ~/ 60;
  if (mins < 60) return 'Sent ${mins}m ago';
  return 'Sent ${mins ~/ 60}h ago';
}

String formatRuleStatusLine(MirrorRule rule, {int? nowMs}) {
  final parts = <String>[
    rule.watchRegion != null
        ? 'Watch region'
        : (rule.onlyOnUpdate ? 'On change' : 'Always'),
    'Min ${formatMirrorInterval(rule.minIntervalSeconds)}',
    if (rule.maxIntervalSeconds != null)
      'Heartbeat ${formatMirrorInterval(rule.maxIntervalSeconds!)}',
    rule.refreshMode != 'full' && rule.fullRefreshEvery > 0
        ? '${rule.refreshMode} (full/${rule.fullRefreshEvery})'
        : rule.refreshMode,
    formatMirrorLastSent(rule.lastSentAtMs, nowMs: nowMs),
  ];
  return parts.join(' · ');
}

/// Shows the modal configuration sheet for a [MirrorRule] and returns the
/// updated rule if the user tapped Save, or `null` if cancelled.
Future<MirrorRule?> showMirrorRuleConfigSheet({
  required BuildContext context,
  required MirrorRule rule,
  required List<MirrorRuleTargetOption> targets,
  Uint8List? previewPng,
  Future<Uint8List?> Function()? loadPreview,
  double previewAspectRatio = 800 / 480,
}) {
  return showModalBottomSheet<MirrorRule>(
    context: context,
    isScrollControlled: true,
    useSafeArea: true,
    backgroundColor: StudioColors.surfaceCard,
    shape: const RoundedRectangleBorder(
      borderRadius: BorderRadius.vertical(top: Radius.circular(20)),
    ),
    builder: (ctx) => MirrorRuleConfigSheet(
      rule: rule,
      targets: targets,
      previewPng: previewPng,
      loadPreview: loadPreview,
      previewAspectRatio: previewAspectRatio,
    ),
  );
}

class MirrorRuleConfigSheet extends StatefulWidget {
  const MirrorRuleConfigSheet({
    super.key,
    required this.rule,
    required this.targets,
    this.previewPng,
    this.loadPreview,
    this.previewAspectRatio = 800 / 480,
  });

  final MirrorRule rule;
  final List<MirrorRuleTargetOption> targets;
  final Uint8List? previewPng;
  final Future<Uint8List?> Function()? loadPreview;
  final double previewAspectRatio;

  @override
  State<MirrorRuleConfigSheet> createState() => _MirrorRuleConfigSheetState();
}

class _MirrorRuleConfigSheetState extends State<MirrorRuleConfigSheet> {
  late Set<String> _selectedTargets;
  late int _minIntervalSeconds;
  late int? _maxIntervalSeconds;
  late WatchRegion? _watchRegion;
  late String _refreshMode;
  late int _fullRefreshEvery;
  Uint8List? _previewPng;
  bool _loadingPreview = false;

  static const _minOptions = [30, 60, 120, 300, 900, 1800];
  static const _heartbeatOptions = <int?>[null, 300, 900, 1800, 3600];
  static const _refreshModes = ['full', 'fast', 'partial'];
  static const _fullEveryOptions = [0, 5, 10, 20];

  @override
  void initState() {
    super.initState();
    _selectedTargets = Set<String>.of(widget.rule.targetDeviceKeys);
    _minIntervalSeconds = widget.rule.minIntervalSeconds;
    _maxIntervalSeconds = widget.rule.maxIntervalSeconds;
    _watchRegion = widget.rule.watchRegion;
    _refreshMode = widget.rule.refreshMode;
    _fullRefreshEvery = widget.rule.fullRefreshEvery;
    _previewPng = widget.previewPng;
    if (_previewPng == null && widget.loadPreview != null) {
      _fetchPreview();
    }
  }

  Future<void> _fetchPreview() async {
    final loader = widget.loadPreview;
    if (loader == null || _loadingPreview) return;
    setState(() => _loadingPreview = true);
    try {
      final png = await loader();
      if (!mounted) return;
      setState(() {
        _previewPng = png;
        _loadingPreview = false;
      });
    } catch (_) {
      if (!mounted) return;
      setState(() => _loadingPreview = false);
    }
  }

  void _save() {
    final targetList = _selectedTargets.toList(growable: false);
    final effectiveMax = (_maxIntervalSeconds != null &&
            _maxIntervalSeconds! < _minIntervalSeconds)
        ? _minIntervalSeconds
        : _maxIntervalSeconds;
    final updated = widget.rule.copyWith(
      targetDeviceKeys: targetList,
      enabled: targetList.isNotEmpty ? widget.rule.enabled : false,
      minIntervalSeconds: _minIntervalSeconds,
      maxIntervalSeconds: effectiveMax,
      clearMaxInterval: effectiveMax == null,
      watchRegion: _watchRegion,
      clearWatchRegion: _watchRegion == null,
      onlyOnUpdate: true,
      refreshMode: _refreshMode,
      fullRefreshEvery: _refreshMode == 'full' ? 0 : _fullRefreshEvery,
    );
    Navigator.of(context).pop(updated);
  }

  @override
  Widget build(BuildContext context) {
    final maxH = MediaQuery.sizeOf(context).height * 0.88;
    final knownTargets = <MirrorRuleTargetOption>[
      ...widget.targets,
      for (final key in _selectedTargets)
        if (!widget.targets.any((t) => t.deviceKey == key))
          MirrorRuleTargetOption(deviceKey: key, friendlyName: key),
    ];

    return ConstrainedBox(
      constraints: BoxConstraints(maxHeight: maxH),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          Padding(
            padding: const EdgeInsets.fromLTRB(20, 14, 12, 8),
            child: Row(
              children: [
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(
                        widget.rule.label,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 16,
                          fontWeight: FontWeight.w700,
                        ),
                      ),
                      const Text(
                        'Auto-mirror schedule & change detection',
                        style: TextStyle(
                          fontSize: 12,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                    ],
                  ),
                ),
                IconButton(
                  tooltip: 'Close',
                  icon: const Icon(Icons.close),
                  onPressed: () => Navigator.of(context).pop(),
                ),
              ],
            ),
          ),
          const Divider(height: 1),
          Flexible(
            child: SingleChildScrollView(
              padding: const EdgeInsets.fromLTRB(20, 14, 20, 16),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  const _SectionLabel('Target Displays'),
                  const SizedBox(height: 6),
                  if (knownTargets.isEmpty)
                    const Text(
                      'No e-paper tags discovered yet.',
                      style: TextStyle(
                        fontSize: 12,
                        color: StudioColors.mutedInk,
                      ),
                    )
                  else
                    Wrap(
                      spacing: 8,
                      runSpacing: 6,
                      children: [
                        for (final t in knownTargets)
                          FilterChip(
                            label: Text(
                              t.friendlyName,
                              style: const TextStyle(fontSize: 12),
                            ),
                            selected: _selectedTargets.contains(t.deviceKey),
                            onSelected: (checked) {
                              setState(() {
                                if (checked) {
                                  _selectedTargets.add(t.deviceKey);
                                } else {
                                  _selectedTargets.remove(t.deviceKey);
                                }
                              });
                            },
                          ),
                      ],
                    ),
                  const SizedBox(height: 16),
                  const _SectionLabel('Update Trigger'),
                  const SizedBox(height: 6),
                  Wrap(
                    spacing: 8,
                    runSpacing: 6,
                    children: [
                      ChoiceChip(
                        label: const Text(
                          'Any change',
                          style: TextStyle(fontSize: 12),
                        ),
                        selected: _watchRegion == null,
                        onSelected: (_) => setState(() => _watchRegion = null),
                      ),
                      ChoiceChip(
                        label: const Text(
                          'Watch region (Header / Box)',
                          style: TextStyle(fontSize: 12),
                        ),
                        selected: _watchRegion != null,
                        onSelected: (_) => setState(() {
                          _watchRegion ??= WatchRegion.topHalf;
                          // Pair watch region with a sensible 5m heartbeat by
                          // default so scrolling graphs still refresh cleanly.
                          _maxIntervalSeconds ??= 300;
                        }),
                      ),
                    ],
                  ),
                  if (_watchRegion != null) ...[
                    const SizedBox(height: 10),
                    Wrap(
                      spacing: 6,
                      runSpacing: 4,
                      children: [
                        ActionChip(
                          label: const Text(
                            'Top half (Header)',
                            style: TextStyle(fontSize: 11),
                          ),
                          visualDensity: VisualDensity.compact,
                          onPressed: () => setState(
                            () => _watchRegion = WatchRegion.topHalf,
                          ),
                        ),
                        ActionChip(
                          label: const Text(
                            'Top third',
                            style: TextStyle(fontSize: 11),
                          ),
                          visualDensity: VisualDensity.compact,
                          onPressed: () => setState(
                            () => _watchRegion = WatchRegion.topThird,
                          ),
                        ),
                        ActionChip(
                          label: const Text(
                            'Bottom half',
                            style: TextStyle(fontSize: 11),
                          ),
                          visualDensity: VisualDensity.compact,
                          onPressed: () => setState(
                            () => _watchRegion = const WatchRegion(
                              left: 0.0,
                              top: 0.5,
                              right: 1.0,
                              bottom: 1.0,
                            ),
                          ),
                        ),
                        ActionChip(
                          label: const Text(
                            'Full',
                            style: TextStyle(fontSize: 11),
                          ),
                          visualDensity: VisualDensity.compact,
                          onPressed: () => setState(
                            () => _watchRegion = const WatchRegion(
                              left: 0.0,
                              top: 0.0,
                              right: 1.0,
                              bottom: 1.0,
                            ),
                          ),
                        ),
                      ],
                    ),
                    const SizedBox(height: 8),
                    _WatchRegionPicker(
                      region: _watchRegion!,
                      previewPng: _previewPng,
                      isLoading: _loadingPreview,
                      aspectRatio: widget.previewAspectRatio,
                      onChanged: (next) => setState(() => _watchRegion = next),
                    ),
                    const SizedBox(height: 4),
                    const Text(
                      'Use the sliders or drag the box to select any rectangle. Updates fire immediately when pixels inside this box change, ignoring scrolling outside.',
                      style: TextStyle(
                        fontSize: 11,
                        color: StudioColors.mutedInk,
                      ),
                    ),
                  ],
                  const SizedBox(height: 16),
                  const _SectionLabel('Minimum Refresh Interval'),
                  const SizedBox(height: 4),
                  const Text(
                    'Coalesces rapid updates and sends the latest frame once this cooldown elapses.',
                    style: TextStyle(
                      fontSize: 11,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                  const SizedBox(height: 6),
                  Wrap(
                    spacing: 6,
                    runSpacing: 6,
                    children: [
                      for (final sec in _minOptions)
                        ChoiceChip(
                          label: Text(
                            formatMirrorInterval(sec),
                            style: const TextStyle(fontSize: 12),
                          ),
                          selected: _minIntervalSeconds == sec,
                          onSelected: (_) =>
                              setState(() => _minIntervalSeconds = sec),
                        ),
                    ],
                  ),
                  const SizedBox(height: 16),
                  const _SectionLabel('Max-Age Heartbeat'),
                  const SizedBox(height: 4),
                  const Text(
                    'Optionally refresh the full card even if the watched region stays steady.',
                    style: TextStyle(
                      fontSize: 11,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                  const SizedBox(height: 6),
                  Wrap(
                    spacing: 6,
                    runSpacing: 6,
                    children: [
                      for (final sec in _heartbeatOptions)
                        ChoiceChip(
                          label: Text(
                            sec == null ? 'Off' : formatMirrorInterval(sec),
                            style: const TextStyle(fontSize: 12),
                          ),
                          selected: _maxIntervalSeconds == sec,
                          onSelected: (_) =>
                              setState(() => _maxIntervalSeconds = sec),
                        ),
                    ],
                  ),
                  const SizedBox(height: 16),
                  const _SectionLabel('E-Paper Refresh Style'),
                  const SizedBox(height: 6),
                  Wrap(
                    spacing: 6,
                    runSpacing: 6,
                    children: [
                      for (final mode in _refreshModes)
                        ChoiceChip(
                          label: Text(
                            mode[0].toUpperCase() + mode.substring(1),
                            style: const TextStyle(fontSize: 12),
                          ),
                          selected: _refreshMode == mode,
                          onSelected: (_) =>
                              setState(() => _refreshMode = mode),
                        ),
                    ],
                  ),
                  if (_refreshMode != 'full') ...[
                    const SizedBox(height: 10),
                    const Text(
                      'Full refresh every N updates (clears ghosting)',
                      style: TextStyle(
                        fontSize: 11,
                        color: StudioColors.mutedInk,
                      ),
                    ),
                    const SizedBox(height: 6),
                    Wrap(
                      spacing: 6,
                      runSpacing: 6,
                      children: [
                        for (final n in _fullEveryOptions)
                          ChoiceChip(
                            label: Text(
                              n == 0 ? 'Off' : 'Every $n',
                              style: const TextStyle(fontSize: 11),
                            ),
                            selected: _fullRefreshEvery == n,
                            onSelected: (_) =>
                                setState(() => _fullRefreshEvery = n),
                          ),
                      ],
                    ),
                  ],
                ],
              ),
            ),
          ),
          const Divider(height: 1),
          Padding(
            padding: const EdgeInsets.fromLTRB(20, 10, 20, 14),
            child: Row(
              children: [
                Expanded(
                  child: FilledButton(
                    onPressed: _save,
                    child: const Text('Save Rule'),
                  ),
                ),
              ],
            ),
          ),
        ],
      ),
    );
  }
}

class _SectionLabel extends StatelessWidget {
  const _SectionLabel(this.text);

  final String text;

  @override
  Widget build(BuildContext context) {
    return Text(
      text,
      style: const TextStyle(
        fontSize: 12,
        fontWeight: FontWeight.w700,
        color: StudioColors.charcoal,
      ),
    );
  }
}

enum _DragHandle { move, topLeft, topRight, bottomLeft, bottomRight }

class _WatchRegionPicker extends StatefulWidget {
  const _WatchRegionPicker({
    required this.region,
    required this.previewPng,
    required this.aspectRatio,
    required this.onChanged,
    this.isLoading = false,
  });

  final WatchRegion region;
  final Uint8List? previewPng;
  final bool isLoading;
  final double aspectRatio;
  final ValueChanged<WatchRegion> onChanged;

  @override
  State<_WatchRegionPicker> createState() => _WatchRegionPickerState();
}

class _WatchRegionPickerState extends State<_WatchRegionPicker> {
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
    WatchRegion next;
    switch (handle) {
      case _DragHandle.move:
        final w = sr.right - sr.left;
        final h = sr.bottom - sr.top;
        final nl = (sr.left + dx).clamp(0.0, 1.0 - w);
        final nt = (sr.top + dy).clamp(0.0, 1.0 - h);
        next = WatchRegion(left: nl, top: nt, right: nl + w, bottom: nt + h);
      case _DragHandle.topLeft:
        final nl = (sr.left + dx).clamp(0.0, sr.right - _minSpan);
        final nt = (sr.top + dy).clamp(0.0, sr.bottom - _minSpan);
        next = WatchRegion(left: nl, top: nt, right: sr.right, bottom: sr.bottom);
      case _DragHandle.topRight:
        final nr = (sr.right + dx).clamp(sr.left + _minSpan, 1.0);
        final nt = (sr.top + dy).clamp(0.0, sr.bottom - _minSpan);
        next = WatchRegion(left: sr.left, top: nt, right: nr, bottom: sr.bottom);
      case _DragHandle.bottomLeft:
        final nl = (sr.left + dx).clamp(0.0, sr.right - _minSpan);
        final nb = (sr.bottom + dy).clamp(sr.top + _minSpan, 1.0);
        next = WatchRegion(left: nl, top: sr.top, right: sr.right, bottom: nb);
      case _DragHandle.bottomRight:
        final nr = (sr.right + dx).clamp(sr.left + _minSpan, 1.0);
        final nb = (sr.bottom + dy).clamp(sr.top + _minSpan, 1.0);
        next = WatchRegion(left: sr.left, top: sr.top, right: nr, bottom: nb);
    }
    widget.onChanged(next.normalized());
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
                    onPanEnd: (_) {
                      _activeHandle = null;
                      _startPos = null;
                      _startRegion = null;
                    },
                    child: Stack(
                      fit: StackFit.expand,
                      children: [
                        Container(
                          color: Colors.white,
                          child: widget.previewPng != null
                              ? Image.memory(
                                  widget.previewPng!,
                                  fit: BoxFit.contain,
                                  gaplessPlayback: true,
                                )
                              : Center(
                                  child: widget.isLoading
                                      ? const SizedBox(
                                          width: 22,
                                          height: 22,
                                          child: CircularProgressIndicator(
                                            strokeWidth: 2,
                                          ),
                                        )
                                      : const Text(
                                          'No live preview available',
                                          style: TextStyle(
                                            fontSize: 12,
                                            color: StudioColors.mutedInk,
                                          ),
                                        ),
                                ),
                        ),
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
          onChanged: (v) {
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
          },
        ),
        _RegionRangeRow(
          key: const ValueKey('watch_region_y_slider'),
          label: 'Vertical',
          values: RangeValues(r.top, r.bottom),
          onChanged: (v) {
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
          },
        ),
      ],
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

    // Dim everything outside the watched box.
    final fullPath = Path()..addRect(Offset.zero & size);
    final holePath = Path()..addRect(rect);
    final scrimPath = Path.combine(PathOperation.difference, fullPath, holePath);
    canvas.drawPath(
      scrimPath,
      Paint()..color = const Color(0x73000000),
    );

    // Terracotta border around watched box.
    canvas.drawRect(
      rect,
      Paint()
        ..color = StudioColors.terracotta
        ..style = PaintingStyle.stroke
        ..strokeWidth = 2.0,
    );

    // Corner handles.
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
