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

part 'photo_editor_mobile_filter.dart';

/// `< 768 px` Mobile 2-step Photo Studio flow (`OD-130`):
/// 1. `Select & Rotate`: dark-backed crop viewport with white corner handles,
///    3-column rotation/framing grid (`Rotate 90°`, `Rotate 180°` | radial
///    `-180°..+180°` dial | `Fit to Screen`, `Crop 4:3`), horizontal `Gallery
///    quick-picker` strip (`Show All`), and terracotta `Customize E-Paper ->`.
/// 2. `E-Paper Filter`: `PhysicalEpaperPreview` card at top (`OD-47`), `Panel
///    Type` dropdown, `Color Palette` 3-way segmented pills, `Contrast` /
///    `Lightness` / `Detail Sharpening` sliders (+ expandable fine Guy-Sie tone
///    & kernels), `Dither Pattern` 3-way pills, and terracotta `Send to Tag`.
class PhotoEditorMobileFlow extends StatefulWidget {
  const PhotoEditorMobileFlow({
    super.key,
    required this.controller,
    required this.canSend,
  });

  final PhotoEditorController controller;
  final bool canSend;

  @override
  State<PhotoEditorMobileFlow> createState() => _PhotoEditorMobileFlowState();
}

class _PhotoEditorMobileFlowState extends State<PhotoEditorMobileFlow> {
  bool _fineToneExpanded = false;

  PhotoEditorController get _c => widget.controller;

  void _openStep2({bool expandFineControls = false}) {
    if (expandFineControls && !_fineToneExpanded) {
      setState(() => _fineToneExpanded = true);
    }
    _c.setMobileStep(PhotoEditorMobileStep.epaperFilter);
  }

  void _toggleFineToneExpanded() {
    setState(() => _fineToneExpanded = !_fineToneExpanded);
  }

  @override
  Widget build(BuildContext context) {
    final isStep1 = _c.mobileStep == PhotoEditorMobileStep.selectAndRotate;
    return Material(
      key: const ValueKey('photo_studio_mobile_flow'),
      color: StudioColors.canvas,
      child: Column(
        children: [
          _buildStepBar(isStep1),
          const Divider(height: 1),
          Expanded(
            child: isStep1
                ? _buildStep1SelectAndRotate(context)
                : _buildStep2EpaperFilter(context),
          ),
          _buildStickyBottomCta(isStep1),
        ],
      ),
    );
  }

  Widget _buildStepBar(bool isStep1) {
    return Container(
      color: StudioColors.surfaceCard,
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
      child: Row(
        children: [
          Expanded(
            child: _StepTabPill(
              key: const ValueKey('editor_tab_crop'),
              label: '1. Select & Rotate',
              selected: isStep1,
              onTap: () =>
                  _c.setMobileStep(PhotoEditorMobileStep.selectAndRotate),
            ),
          ),
          const SizedBox(width: 8),
          Expanded(
            child: _StepTabPill(
              key: const ValueKey('editor_tab_presets'),
              label: '2. E-Paper Filter',
              selected: !isStep1,
              onTap: () => _openStep2(),
            ),
          ),
          const SizedBox(width: 6),
          _MiniJumpChip(
            key: const ValueKey('editor_tab_tone'),
            label: 'Tone',
            active: !isStep1 && _fineToneExpanded,
            onTap: () => _openStep2(expandFineControls: true),
          ),
          const SizedBox(width: 4),
          _MiniJumpChip(
            key: const ValueKey('editor_tab_dither'),
            label: 'Dither',
            active: !isStep1 && _fineToneExpanded,
            onTap: () => _openStep2(expandFineControls: true),
          ),
        ],
      ),
    );
  }

  Widget _buildStep1SelectAndRotate(BuildContext context) {
    final panel = _c.selectedPanel;
    final aspect = (panel.width / math.max(1, panel.height)).clamp(0.55, 2.2);
    final is4x3 = _c.aspectPreset == '4:3';

    return ListView(
      key: const ValueKey('mobile_step1_select_rotate'),
      padding: const EdgeInsets.fromLTRB(14, 12, 14, 16),
      children: [
        _DarkCropViewportBox(
          controller: _c,
          aspectRatio: aspect,
          height: 224,
        ),
        const SizedBox(height: 14),
        // 3-column rotation & framing grid matching Mockup 3 Screen 1.
        Row(
          crossAxisAlignment: CrossAxisAlignment.center,
          children: [
            Expanded(
              child: Column(
                children: [
                  _FramingGridCard(
                    key: const ValueKey('crop_rotate_90'),
                    icon: Icons.rotate_right_rounded,
                    label: 'Rotate 90°',
                    active: _c.rotationDeg != 0 && _c.rotationDeg != 180,
                    onTap: () => unawaited(
                      _c.setGeometry(rotationDeg: (_c.rotationDeg + 90) % 360),
                    ),
                  ),
                  const SizedBox(height: 8),
                  _FramingGridCard(
                    key: const ValueKey('crop_rotate_180'),
                    icon: Icons.screen_rotation_alt_rounded,
                    label: 'Rotate 180°',
                    active: _c.rotationDeg == 180,
                    onTap: () => unawaited(
                      _c.setGeometry(rotationDeg: (_c.rotationDeg + 180) % 360),
                    ),
                  ),
                ],
              ),
            ),
            Padding(
              padding: const EdgeInsets.symmetric(horizontal: 6),
              child: (ModalRoute.of(context)?.isCurrent ?? true)
                  ? RadialRotationDial(
                      size: 112,
                      angleDeg: _c.userRotationDeg,
                      onChanged: (deg) => unawaited(
                        _c.setGeometry(userRotationDeg: deg, immediate: false),
                      ),
                    )
                  : const SizedBox.square(dimension: 112),
            ),
            Expanded(
              child: Column(
                children: [
                  _FramingGridCard(
                    key: const ValueKey('crop_fit_contain'),
                    icon: Icons.fit_screen_outlined,
                    label: 'Fit to Screen',
                    active: _c.fitMode == 'contain',
                    onTap: () => unawaited(
                      _c.setGeometry(
                        fitMode: _c.fitMode == 'contain' ? 'cover' : 'contain',
                      ),
                    ),
                  ),
                  const SizedBox(height: 8),
                  _FramingGridCard(
                    key: const ValueKey('mobile_crop_4x3_button'),
                    icon: Icons.crop_rounded,
                    label: 'Crop 4:3',
                    active: is4x3,
                    onTap: () => unawaited(
                      _c.setGeometry(aspectPreset: is4x3 ? 'panel' : '4:3'),
                    ),
                  ),
                ],
              ),
            ),
          ],
        ),
        const SizedBox(height: 10),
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
            FilterChip(
              key: const ValueKey('crop_flip_h'),
              label: const Text('Flip H'),
              selected: _c.flipHorizontal,
              onSelected: (v) =>
                  unawaited(_c.setGeometry(flipHorizontal: v)),
            ),
            FilterChip(
              key: const ValueKey('crop_flip_v'),
              label: const Text('Flip V'),
              selected: _c.flipVertical,
              onSelected: (v) => unawaited(_c.setGeometry(flipVertical: v)),
            ),
            FilterChip(
              key: const ValueKey('crop_smart_frame'),
              avatar: const Icon(Icons.auto_fix_high_rounded, size: 14),
              label: const Text('Smart Frame'),
              selected: _c.saliencyFraming,
              onSelected: (v) => unawaited(_c.setGeometry(saliencyFraming: v)),
            ),
            ActionChip(
              key: const ValueKey('crop_open_interactive_sheet'),
              avatar: const Icon(Icons.crop_rotate_rounded, size: 14),
              label: const Text('Interactive Crop'),
              onPressed: _c.hasPhoto
                  ? () =>
                        unawaited(openInteractiveSmartCropRoute(context, _c))
                  : null,
            ),
            ActionChip(
              key: const ValueKey('crop_reset_button'),
              label: const Text('Reset'),
              onPressed: () => unawaited(_c.resetGeometry()),
            ),
          ],
        ),
        const SizedBox(height: 8),
        StudioLabeledSlider(
          key: const ValueKey('crop_straighten_slider'),
          label: 'Straighten',
          valueLabel: '${_c.userRotationDeg.toStringAsFixed(1)}°',
          value: _c.userRotationDeg.clamp(-45.0, 45.0),
          min: -45.0,
          max: 45.0,
          onChanged: (v) => unawaited(
            _c.setGeometry(userRotationDeg: v, immediate: false),
          ),
        ),
        const SizedBox(height: 10),
        _buildGalleryQuickPicker(),
      ],
    );
  }

  Widget _buildGalleryQuickPicker() {
    final items = _c.intake.items;
    final selectedIdx = _c.intake.selectedIndex;

    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Row(
          children: [
            const Expanded(
              child: Text(
                'Gallery quick-picker',
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.charcoal,
                ),
              ),
            ),
            TextButton(
              key: const ValueKey('mobile_gallery_show_all'),
              style: TextButton.styleFrom(
                visualDensity: VisualDensity.compact,
                foregroundColor: StudioColors.terracotta,
              ),
              onPressed: () => unawaited(_c.browseGallery()),
              child: const Text(
                'Show All',
                style: TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600),
              ),
            ),
          ],
        ),
        SizedBox(
          height: 62,
          child: ListView(
            key: const ValueKey('mobile_gallery_quick_picker_strip'),
            scrollDirection: Axis.horizontal,
            children: [
              InkWell(
                key: const ValueKey('editor_pick_photo_button'),
                onTap: () => unawaited(_c.pickPhoto()),
                borderRadius: BorderRadius.circular(10),
                child: Container(
                  width: 68,
                  padding: const EdgeInsets.all(6),
                  decoration: BoxDecoration(
                    color: StudioColors.surfaceCard,
                    borderRadius: BorderRadius.circular(10),
                    border: Border.all(color: StudioColors.hairline),
                  ),
                  child: const Column(
                    mainAxisAlignment: MainAxisAlignment.center,
                    children: [
                      Icon(
                        Icons.add_photo_alternate_outlined,
                        size: 20,
                        color: StudioColors.terracotta,
                      ),
                      SizedBox(height: 2),
                      Text(
                        'Pick',
                        style: TextStyle(
                          fontSize: 11,
                          fontWeight: FontWeight.w600,
                          color: StudioColors.charcoal,
                        ),
                      ),
                    ],
                  ),
                ),
              ),
              for (var i = 0; i < items.length; i++) ...[
                const SizedBox(width: 8),
                InkWell(
                  key: ValueKey('mobile_gallery_item_$i'),
                  onTap: () => unawaited(_c.selectGalleryItem(i)),
                  borderRadius: BorderRadius.circular(10),
                  child: Container(
                    width: 62,
                    decoration: BoxDecoration(
                      color: StudioColors.epaperSubstrate,
                      borderRadius: BorderRadius.circular(10),
                      border: Border.all(
                        color: i == selectedIdx
                            ? StudioColors.terracotta
                            : StudioColors.hairline,
                        width: i == selectedIdx ? 2.0 : 1.0,
                      ),
                    ),
                    clipBehavior: Clip.antiAlias,
                    child: items[i].inlineBytes != null
                        ? Image.memory(
                            items[i].inlineBytes!,
                            fit: BoxFit.cover,
                            errorBuilder: (_, _, _) => const Icon(
                              Icons.image_outlined,
                              size: 20,
                              color: StudioColors.mutedInk,
                            ),
                          )
                        : Center(
                            child: Text(
                              '#${i + 1}',
                              style: const TextStyle(
                                fontSize: 11.5,
                                fontWeight: FontWeight.w600,
                              ),
                            ),
                          ),
                  ),
                ),
              ],
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildStickyBottomCta(bool isStep1) {
    return Container(
      color: StudioColors.surfaceCard,
      padding: const EdgeInsets.fromLTRB(14, 10, 14, 12),
      child: SafeArea(
        top: false,
        child: isStep1
            ? StudioPrimaryButton(
                key: const ValueKey('mobile_customize_epaper_cta'),
                label: 'Customize E-Paper ->',
                icon: Icons.arrow_forward_rounded,
                onPressed: () => _openStep2(),
              )
            : StudioPrimaryButton(
                key: const ValueKey('editor_send_button'),
                label: _c.isSending ? 'Sending…' : 'Send to Tag',
                icon: Icons.send_rounded,
                busy: _c.isSending,
                onPressed: widget.canSend ? () => unawaited(_c.send()) : null,
              ),
      ),
    );
  }
}

class _DarkCropViewportBox extends StatelessWidget {
  const _DarkCropViewportBox({
    required this.controller,
    required this.aspectRatio,
    required this.height,
  });

  final PhotoEditorController controller;
  final double aspectRatio;
  final double height;

  @override
  Widget build(BuildContext context) {
    final img = controller.sourceImage ?? controller.previewImage;

    return Container(
      key: const ValueKey('mobile_crop_viewport'),
      height: height,
      padding: const EdgeInsets.all(14),
      decoration: BoxDecoration(
        color: StudioColors.charcoal,
        borderRadius: BorderRadius.circular(14),
      ),
      child: Stack(
        fit: StackFit.expand,
        children: [
          Center(
            child: AspectRatio(
              aspectRatio: aspectRatio,
              child: CustomPaint(
                foregroundPainter: const _WhiteCornerGuidesPainter(),
                child: Container(
                  decoration: BoxDecoration(
                    color: StudioColors.epaperSubstrate,
                    borderRadius: BorderRadius.circular(6),
                  ),
                  clipBehavior: Clip.antiAlias,
                  child: !controller.hasPhoto
                      ? InkWell(
                          key: const ValueKey('editor_empty_pick_area'),
                          onTap: () => unawaited(controller.pickPhoto()),
                          child: const Center(
                            child: Column(
                              mainAxisSize: MainAxisSize.min,
                              children: [
                                Icon(
                                  Icons.add_photo_alternate_outlined,
                                  size: 28,
                                  color: StudioColors.terracotta,
                                ),
                                SizedBox(height: 6),
                                Text(
                                  'Tap to pick a photo',
                                  style: TextStyle(
                                    fontSize: 12.5,
                                    fontWeight: FontWeight.w600,
                                    color: StudioColors.charcoal,
                                  ),
                                ),
                              ],
                            ),
                          ),
                        )
                      : (img != null
                            ? Transform(
                                alignment: Alignment.center,
                                transform: Matrix4.identity()
                                  ..scale(
                                    controller.pendingFlipHorizontalDelta
                                        ? -1.0
                                        : 1.0,
                                    controller.pendingFlipVerticalDelta
                                        ? -1.0
                                        : 1.0,
                                  )
                                  ..rotateZ(
                                    controller.pendingRotationDeltaDeg *
                                        math.pi /
                                        180.0,
                                  ),
                                child: RawImage(
                                  image: img,
                                  fit: controller.fitMode == 'contain'
                                      ? BoxFit.contain
                                      : BoxFit.cover,
                                ),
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
            right: 4,
            bottom: 4,
            child: InkWell(
              onTap: () => unawaited(controller.pickPhoto()),
              borderRadius: BorderRadius.circular(999),
              child: Container(
                padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 4),
                decoration: BoxDecoration(
                  color: Colors.black.withValues(alpha: 0.65),
                  borderRadius: BorderRadius.circular(999),
                ),
                child: const Row(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    Icon(Icons.photo_outlined, size: 13, color: Colors.white),
                    SizedBox(width: 4),
                    Text(
                      'Photo',
                      style: TextStyle(
                        fontSize: 10.5,
                        fontWeight: FontWeight.w600,
                        color: Colors.white,
                      ),
                    ),
                  ],
                ),
              ),
            ),
          ),
        ],
      ),
    );
  }
}

class _WhiteCornerGuidesPainter extends CustomPainter {
  const _WhiteCornerGuidesPainter();

  @override
  void paint(Canvas canvas, Size size) {
    final paint = Paint()
      ..color = Colors.white
      ..strokeWidth = 2.4
      ..style = PaintingStyle.stroke
      ..strokeCap = StrokeCap.square;
    const arm = 16.0;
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
  bool shouldRepaint(covariant _WhiteCornerGuidesPainter oldDelegate) => false;
}

class _FramingGridCard extends StatelessWidget {
  const _FramingGridCard({
    super.key,
    required this.icon,
    required this.label,
    required this.active,
    required this.onTap,
  });

  final IconData icon;
  final String label;
  final bool active;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(12),
      child: Container(
        width: double.infinity,
        padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 10),
        decoration: BoxDecoration(
          color: active
              ? StudioColors.terracottaSoft
              : StudioColors.surfaceCard,
          borderRadius: BorderRadius.circular(12),
          border: Border.all(
            color: active ? StudioColors.terracotta : StudioColors.hairline,
          ),
        ),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(
              icon,
              size: 19,
              color: active ? StudioColors.terracotta : StudioColors.charcoal,
            ),
            const SizedBox(height: 4),
            Text(
              label,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                fontSize: 11,
                fontWeight: FontWeight.w600,
                color: active ? StudioColors.terracotta : StudioColors.charcoal,
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class _StepTabPill extends StatelessWidget {
  const _StepTabPill({
    super.key,
    required this.label,
    required this.selected,
    required this.onTap,
  });

  final String label;
  final bool selected;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(999),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 7),
        decoration: BoxDecoration(
          color: selected ? StudioColors.terracottaSoft : StudioColors.canvas,
          borderRadius: BorderRadius.circular(999),
          border: Border.all(
            color: selected ? StudioColors.terracotta : StudioColors.hairline,
          ),
        ),
        child: Text(
          label,
          textAlign: TextAlign.center,
          maxLines: 1,
          overflow: TextOverflow.ellipsis,
          style: TextStyle(
            fontSize: 11.5,
            fontWeight: FontWeight.w600,
            color: selected ? StudioColors.terracotta : StudioColors.mutedInk,
          ),
        ),
      ),
    );
  }
}

class _MiniJumpChip extends StatelessWidget {
  const _MiniJumpChip({
    super.key,
    required this.label,
    required this.active,
    required this.onTap,
  });

  final String label;
  final bool active;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(8),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 6),
        decoration: BoxDecoration(
          color: active ? StudioColors.terracottaSoft : StudioColors.canvas,
          borderRadius: BorderRadius.circular(8),
          border: Border.all(color: StudioColors.hairline),
        ),
        child: Text(
          label,
          style: TextStyle(
            fontSize: 10.5,
            fontWeight: FontWeight.w600,
            color: active ? StudioColors.terracotta : StudioColors.mutedInk,
          ),
        ),
      ),
    );
  }
}
