// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:math' as math;

import 'package:flutter/material.dart';

import '../studio/radial_rotation_dial.dart';
import '../theme/studio_theme.dart';
import '../widgets/physical_epaper_preview.dart';
import '../widgets/studio_primitives.dart';
import 'photo_editor_controller.dart';
import 'photo_editor_drawer.dart' show openInteractiveSmartCropRoute;

part 'photo_editor_desktop_preview.dart';
part 'photo_editor_desktop_explorer.dart';

/// `>= 768 px` Desktop & Web 3-column Photo Studio workbench (`OD-130`):
/// - Column 1 (`Source Photo & Adjustments`): `Import Photo` / `Browse Gallery`,
///   crop preview with white corner guides & translucent dark floating toolbar
///   (`Crop`, `4:3 / 16:9 / 1:1`, `Flip H/V`), `RadialRotationDial` + 4 rotation
///   buttons (`90° CCW`, `90° CW`, `180°`, `Straighten`), and 5 sliders
///   (`Contrast`, `Gamma / Midtones`, `Shadow Boost`, `Black Level Clip`,
///   `Red / Color Accent Threshold` with crimson track).
/// - Column 2 (`Live E-Paper Simulated Preview`): zoom dropdown (`100% (Fit)` /
///   `1:1 Pixel`), `Split Comparison View` switch (`OD-48`), `Render Profile`
///   dropdown, large physical-bezel e-paper canvas (`OD-47`), and bottom
///   metadata strip (`Size`, `Dither`, `Panel Color`, `Estimated Refresh`).
/// - Column 3 (`Dithering Algorithm & Preset Explorer`): 5 selectable algorithm
///   cards each showing a live Rust mini-dithered thumbnail of the current
///   photo, collapsible `Deep Notification & Widget Overlay` toggle/preview,
///   and sticky footer (`Ready to update ... · Battery`, `Send to Connected Tag`,
///   `Save Preset`).
class PhotoEditorDesktopWorkbench extends StatefulWidget {
  const PhotoEditorDesktopWorkbench({
    super.key,
    required this.controller,
    required this.canSend,
  });

  final PhotoEditorController controller;
  final bool canSend;

  @override
  State<PhotoEditorDesktopWorkbench> createState() =>
      _PhotoEditorDesktopWorkbenchState();
}

class _PhotoEditorDesktopWorkbenchState
    extends State<PhotoEditorDesktopWorkbench> {
  bool _overlaySectionOpen = true;

  PhotoEditorController get _c => widget.controller;

  static const List<String> _kAspectCycle = ['panel', '4:3', '16:9', '1:1'];

  void _cycleAspectPreset() {
    final idx = _kAspectCycle.indexOf(_c.aspectPreset);
    final next = _kAspectCycle[(idx + 1) % _kAspectCycle.length];
    unawaited(_c.setGeometry(aspectPreset: next));
  }

  void _toggleOverlaySectionOpen() {
    setState(() => _overlaySectionOpen = !_overlaySectionOpen);
  }

  @override
  Widget build(BuildContext context) {
    return Row(
      key: const ValueKey('photo_studio_desktop_workbench'),
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Expanded(flex: 4, child: _buildLeftSourceColumn(context)),
        const VerticalDivider(width: 1),
        Expanded(flex: 5, child: _buildCenterPreviewColumn(context)),
        const VerticalDivider(width: 1),
        Expanded(flex: 4, child: _buildRightExplorerColumn(context)),
      ],
    );
  }

  // ---------------------------------------------------------------------------
  // Column 1 — Source Photo & Adjustments
  // ---------------------------------------------------------------------------

  Widget _buildLeftSourceColumn(BuildContext context) {
    final panel = _c.selectedPanel;
    final aspect = (panel.width / math.max(1, panel.height)).clamp(0.6, 2.0);
    final srcImg = _c.sourceImage ?? _c.previewImage;
    final isMono = _c.isEffectiveMonochrome;

    return Material(
      key: const ValueKey('desktop_col_source'),
      color: StudioColors.canvas,
      child: ListView(
        padding: const EdgeInsets.all(14),
        children: [
          Row(
            children: [
              const Expanded(
                child: Text(
                  'Source Photo & Adjustments',
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: TextStyle(
                    fontSize: 14,
                    fontWeight: FontWeight.w700,
                    color: StudioColors.charcoal,
                  ),
                ),
              ),
              InkWell(
                key: const ValueKey('editor_tab_crop'),
                onTap: () {},
                borderRadius: BorderRadius.circular(999),
                child: Container(
                  padding: const EdgeInsets.symmetric(
                    horizontal: 8,
                    vertical: 3,
                  ),
                  decoration: BoxDecoration(
                    color: StudioColors.pillSurface,
                    borderRadius: BorderRadius.circular(999),
                    border: Border.all(color: StudioColors.hairline),
                  ),
                  child: const Text(
                    'Framing',
                    style: TextStyle(
                      fontSize: 10.5,
                      fontWeight: FontWeight.w600,
                      color: StudioColors.charcoal,
                    ),
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 10),
          Wrap(
            spacing: 8,
            runSpacing: 8,
            children: [
              OutlinedButton(
                key: const ValueKey('editor_pick_photo_button'),
                style: OutlinedButton.styleFrom(
                  visualDensity: VisualDensity.compact,
                  padding: const EdgeInsets.symmetric(
                    horizontal: 10,
                    vertical: 8,
                  ),
                ),
                onPressed: () => unawaited(_c.pickPhoto()),
                child: const Row(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    Icon(Icons.file_upload_outlined, size: 15),
                    SizedBox(width: 6),
                    Flexible(
                      child: Text(
                        'Import Photo',
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: TextStyle(fontSize: 12),
                      ),
                    ),
                  ],
                ),
              ),
              OutlinedButton(
                key: const ValueKey('desktop_browse_gallery_button'),
                style: OutlinedButton.styleFrom(
                  visualDensity: VisualDensity.compact,
                  padding: const EdgeInsets.symmetric(
                    horizontal: 10,
                    vertical: 8,
                  ),
                ),
                onPressed: () => unawaited(_c.browseGallery()),
                child: const Row(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    Icon(Icons.collections_outlined, size: 15),
                    SizedBox(width: 6),
                    Flexible(
                      child: Text(
                        'Browse Gallery',
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: TextStyle(fontSize: 12),
                      ),
                    ),
                  ],
                ),
              ),
            ],
          ),
          const SizedBox(height: 10),
          Container(
            height: 168,
            padding: const EdgeInsets.all(10),
            decoration: BoxDecoration(
              color: StudioColors.charcoal,
              borderRadius: BorderRadius.circular(12),
            ),
            child: Stack(
              fit: StackFit.expand,
              children: [
                Center(
                  child: AspectRatio(
                    aspectRatio: aspect,
                    child: CustomPaint(
                      foregroundPainter: const _DesktopCornerGuidesPainter(),
                      child: Container(
                        decoration: BoxDecoration(
                          color: StudioColors.epaperSubstrate,
                          borderRadius: BorderRadius.circular(6),
                        ),
                        clipBehavior: Clip.antiAlias,
                        child: !_c.hasPhoto
                            ? InkWell(
                                key: const ValueKey('editor_empty_pick_area'),
                                onTap: () => unawaited(_c.pickPhoto()),
                                child: const Center(
                                  child: Text(
                                    'Click Import Photo',
                                    style: TextStyle(
                                      fontSize: 12,
                                      fontWeight: FontWeight.w600,
                                      color: StudioColors.charcoal,
                                    ),
                                  ),
                                ),
                              )
                            : (srcImg != null
                                  ? RawImage(
                                      image: srcImg,
                                      fit: _c.fitMode == 'contain'
                                          ? BoxFit.contain
                                          : BoxFit.cover,
                                    )
                                  : const Center(
                                      child: CircularProgressIndicator(
                                        strokeWidth: 2,
                                        color: StudioColors.terracotta,
                                      ),
                                    )),
                      ),
                    ),
                  ),
                ),
                Positioned(
                  left: 4,
                  right: 4,
                  bottom: 2,
                  child: Center(
                    child: Container(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 8,
                        vertical: 4,
                      ),
                      decoration: BoxDecoration(
                        color: Colors.black.withValues(alpha: 0.68),
                        borderRadius: BorderRadius.circular(999),
                      ),
                      child: Wrap(
                        spacing: 6,
                        runSpacing: 4,
                        alignment: WrapAlignment.center,
                        children: [
                          _TranslucentToolbarChip(
                            key: const ValueKey('crop_open_interactive_sheet'),
                            icon: Icons.crop_rounded,
                            label: 'Crop',
                            active: _c.manualCropRect != null,
                            onTap: _c.hasPhoto
                                ? () => unawaited(
                                    openInteractiveSmartCropRoute(context, _c),
                                  )
                                : null,
                          ),
                          _TranslucentToolbarChip(
                            key: const ValueKey('desktop_aspect_cycle_chip'),
                            icon: Icons.aspect_ratio_rounded,
                            label: _c.aspectPreset == 'panel'
                                ? '4:3 / 16:9 / 1:1'
                                : _c.aspectPreset,
                            active: _c.aspectPreset != 'panel',
                            onTap: _cycleAspectPreset,
                          ),
                          _TranslucentToolbarChip(
                            key: const ValueKey('crop_flip_h'),
                            icon: Icons.flip_rounded,
                            label: 'Flip H/V',
                            active: _c.flipHorizontal || _c.flipVertical,
                            onTap: () {
                              if (!_c.flipHorizontal && !_c.flipVertical) {
                                unawaited(_c.setGeometry(flipHorizontal: true));
                              } else if (_c.flipHorizontal && !_c.flipVertical) {
                                unawaited(
                                  _c.setGeometry(
                                    flipHorizontal: false,
                                    flipVertical: true,
                                  ),
                                );
                              } else {
                                unawaited(
                                  _c.setGeometry(
                                    flipHorizontal: false,
                                    flipVertical: false,
                                  ),
                                );
                              }
                            },
                          ),
                        ],
                      ),
                    ),
                  ),
                ),
              ],
            ),
          ),
          const SizedBox(height: 12),
          const Text(
            'Rotation Controls',
            style: TextStyle(
              fontSize: 12,
              fontWeight: FontWeight.w600,
              color: StudioColors.mutedInk,
            ),
          ),
          const SizedBox(height: 8),
          Wrap(
            spacing: 10,
            runSpacing: 8,
            crossAxisAlignment: WrapCrossAlignment.center,
            children: [
              (ModalRoute.of(context)?.isCurrent ?? true)
                  ? RadialRotationDial(
                      size: 104,
                      angleDeg: _c.userRotationDeg,
                      onChanged: (deg) => unawaited(
                        _c.setGeometry(userRotationDeg: deg, immediate: false),
                      ),
                    )
                  : const SizedBox.square(dimension: 104),
              SizedBox(
                width: 132,
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    _CompactRotBtn(
                      key: const ValueKey('desktop_rotate_90_ccw'),
                      icon: Icons.rotate_left_rounded,
                      label: '90° CCW',
                      onTap: () => unawaited(
                        _c.setGeometry(
                          rotationDeg: (_c.rotationDeg + 270) % 360,
                        ),
                      ),
                    ),
                    const SizedBox(height: 4),
                    _CompactRotBtn(
                      key: const ValueKey('crop_rotate_90'),
                      icon: Icons.rotate_right_rounded,
                      label: '90° CW',
                      onTap: () => unawaited(
                        _c.setGeometry(
                          rotationDeg: (_c.rotationDeg + 90) % 360,
                        ),
                      ),
                    ),
                    const SizedBox(height: 4),
                    _CompactRotBtn(
                      key: const ValueKey('crop_rotate_180'),
                      icon: Icons.screen_rotation_alt_rounded,
                      label: 'Rotate 180°',
                      onTap: () => unawaited(
                        _c.setGeometry(
                          rotationDeg: (_c.rotationDeg + 180) % 360,
                        ),
                      ),
                    ),
                    const SizedBox(height: 4),
                    _CompactRotBtn(
                      key: const ValueKey('desktop_straighten_reset'),
                      icon: Icons.straighten_rounded,
                      label: 'Straighten',
                      onTap: () => unawaited(
                        _c.setGeometry(userRotationDeg: 0.0),
                      ),
                    ),
                  ],
                ),
              ),
            ],
          ),
          const SizedBox(height: 8),
          Wrap(
            spacing: 6,
            runSpacing: 6,
            children: [
              ChoiceChip(
                key: const ValueKey('crop_fit_cover'),
                label: const Text('Fill'),
                selected: _c.fitMode == 'cover',
                onSelected: (_) => unawaited(_c.setGeometry(fitMode: 'cover')),
              ),
              ChoiceChip(
                key: const ValueKey('crop_fit_contain'),
                label: const Text('Fit'),
                selected: _c.fitMode == 'contain',
                onSelected: (_) =>
                    unawaited(_c.setGeometry(fitMode: 'contain')),
              ),
              FilterChip(
                key: const ValueKey('crop_smart_frame'),
                label: const Text('Smart Frame'),
                selected: _c.saliencyFraming,
                onSelected: (v) =>
                    unawaited(_c.setGeometry(saliencyFraming: v)),
              ),
            ],
          ),
          const SizedBox(height: 12),
          _DesktopSlider(
            sliderKey: const ValueKey('tone_contrast_slider'),
            label: 'Contrast',
            valueLabel: '${((_c.contrast / 2.0) * 100).round()}%',
            value: _c.contrast,
            min: 0.5,
            max: 2.0,
            onChanged: (v) => unawaited(_c.setTone(contrast: v)),
          ),
          _DesktopSlider(
            sliderKey: const ValueKey('tone_gamma_slider'),
            label: 'Gamma / Midtones',
            valueLabel: _c.gamma.toStringAsFixed(2),
            value: _c.gamma,
            min: 0.5,
            max: 2.2,
            onChanged: (v) => unawaited(_c.setTone(gamma: v)),
          ),
          _DesktopSlider(
            sliderKey: const ValueKey('tone_shadow_boost_slider'),
            label: 'Shadow Boost',
            valueLabel: '${(((_c.shadowBoost + 1.0) / 2.0) * 100).round()}%',
            value: _c.shadowBoost,
            min: -1.0,
            max: 1.0,
            onChanged: (v) => unawaited(_c.setTone(shadowBoost: v)),
          ),
          _DesktopSlider(
            sliderKey: const ValueKey('tone_highlight_compress_slider'),
            label: 'Black Level Clip',
            valueLabel: '${(_c.highlightCompress * 100).round()}%',
            value: _c.highlightCompress,
            min: 0.0,
            max: 1.0,
            activeTrackColor: StudioColors.charcoal,
            onChanged: (v) => unawaited(_c.setTone(highlightCompress: v)),
          ),
          if (!isMono)
            _DesktopSlider(
              sliderKey: const ValueKey('tone_vibrance_slider'),
              label: 'Red / Color Accent Threshold',
              valueLabel: '${(((_c.vibrance + 1.0) / 2.5) * 100).round()}%',
              value: _c.vibrance,
              min: -1.0,
              max: 1.5,
              activeTrackColor: StudioColors.crimsonAccent,
              onChanged: (v) => unawaited(_c.setTone(vibrance: v)),
            )
          else
            const Padding(
              padding: EdgeInsets.only(top: 4),
              child: Text(
                'Monochrome panel selected — color accent threshold inactive.',
                style: TextStyle(fontSize: 11, color: StudioColors.mutedInk),
              ),
            ),
        ],
      ),
    );
  }
}

class _TranslucentToolbarChip extends StatelessWidget {
  const _TranslucentToolbarChip({
    super.key,
    required this.icon,
    required this.label,
    required this.active,
    required this.onTap,
  });

  final IconData icon;
  final String label;
  final bool active;
  final VoidCallback? onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(999),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 3),
        decoration: BoxDecoration(
          color: active
              ? StudioColors.terracotta
              : Colors.white.withValues(alpha: 0.14),
          borderRadius: BorderRadius.circular(999),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(icon, size: 12, color: Colors.white),
            const SizedBox(width: 3),
            Flexible(
              child: Text(
                label,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  fontSize: 10.5,
                  fontWeight: FontWeight.w600,
                  color: Colors.white,
                ),
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class _CompactRotBtn extends StatelessWidget {
  const _CompactRotBtn({
    super.key,
    required this.icon,
    required this.label,
    required this.onTap,
  });

  final IconData icon;
  final String label;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return OutlinedButton(
      onPressed: onTap,
      style: OutlinedButton.styleFrom(
        visualDensity: VisualDensity.compact,
        padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 4),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Icon(icon, size: 14),
          const SizedBox(width: 4),
          Flexible(
            child: Text(
              label,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: const TextStyle(fontSize: 11),
            ),
          ),
        ],
      ),
    );
  }
}

class _DesktopSlider extends StatelessWidget {
  const _DesktopSlider({
    required this.sliderKey,
    required this.label,
    required this.valueLabel,
    required this.value,
    required this.min,
    required this.max,
    this.divisions,
    this.activeTrackColor,
    required this.onChanged,
  });

  final Key sliderKey;
  final String label;
  final String valueLabel;
  final double value;
  final double min;
  final double max;
  final int? divisions;
  final Color? activeTrackColor;
  final ValueChanged<double> onChanged;

  @override
  Widget build(BuildContext context) {
    final track = activeTrackColor ?? StudioColors.terracotta;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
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
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
              decoration: BoxDecoration(
                color: StudioColors.surfaceCard,
                borderRadius: BorderRadius.circular(6),
                border: Border.all(color: StudioColors.hairline),
              ),
              child: Text(
                valueLabel,
                style: const TextStyle(
                  fontSize: 11,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.charcoal,
                ),
              ),
            ),
          ],
        ),
        SliderTheme(
          data: SliderTheme.of(context).copyWith(
            activeTrackColor: track,
            thumbColor: track,
          ),
          child: Slider(
            key: sliderKey,
            value: value.clamp(min, max),
            min: min,
            max: max,
            divisions: divisions,
            onChanged: onChanged,
          ),
        ),
      ],
    );
  }
}

class _DesktopCornerGuidesPainter extends CustomPainter {
  const _DesktopCornerGuidesPainter();

  @override
  void paint(Canvas canvas, Size size) {
    final paint = Paint()
      ..color = Colors.white
      ..strokeWidth = 2.2
      ..style = PaintingStyle.stroke;
    const arm = 14.0;
    final w = size.width;
    final h = size.height;
    canvas.drawLine(const Offset(0, arm), Offset.zero, paint);
    canvas.drawLine(Offset.zero, const Offset(arm, 0), paint);
    canvas.drawLine(Offset(w - arm, 0), Offset(w, 0), paint);
    canvas.drawLine(Offset(w, 0), Offset(w, arm), paint);
    canvas.drawLine(Offset(0, h - arm), Offset(0, h), paint);
    canvas.drawLine(Offset(0, h), Offset(arm, h), paint);
    canvas.drawLine(Offset(w - arm, h), Offset(w, h), paint);
    canvas.drawLine(Offset(w, h - arm), Offset(w, h), paint);
  }

  @override
  bool shouldRepaint(covariant _DesktopCornerGuidesPainter oldDelegate) =>
      false;
}
