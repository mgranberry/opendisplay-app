// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:math' as math;

import 'package:flutter/material.dart';

import '../studio/radial_rotation_dial.dart';
import '../theme/studio_theme.dart';
import '../widgets/physical_epaper_preview.dart';
import '../widgets/studio_primitives.dart';
import '../widgets/transfer_status_panel.dart';
import '../widgets/transfer_status_view.dart';
import 'photo_editor_controller.dart';
import 'photo_editor_drawer.dart' show openInteractiveSmartCropRoute;

part 'photo_editor_mobile_filter.dart';

enum _MobileTuneTab { style, crop, tone }

/// `< 768 px` Instant Single-Flow Mobile Photo Studio:
///
/// Opens directly onto the live auto-smart-cropped [PhysicalEpaperPreview]
/// inside the canonical warm-paper bezel, with:
/// - Inline `Preview` / `Compare` split-curtain toggle & `Change` photo pill
/// - 1-row quick actions (`Rotate 90°`, `Fill / Fit`, `Smart Frame`, `Tune`)
/// - Collapsible `Tune` drawer (`Style` | `Crop` | `Tone`) tucked cleanly out
///   of the way until tapped
/// - ONE sticky bottom [StudioSendActionStage] that morphs in-place into live
///   transfer progress (zero split top-bar + icon-spinner weirdness).
class PhotoEditorMobileFlow extends StatefulWidget {
  const PhotoEditorMobileFlow({
    super.key,
    required this.controller,
    required this.canSend,
    this.transferSnapshot = TransferStatusSnapshot.idle,
    this.isDeviceRefreshing = false,
    this.onCancelUpload,
    this.onDismissReport,
    this.onSelectTargetDisplay,
  });

  final PhotoEditorController controller;
  final bool canSend;
  final TransferStatusSnapshot transferSnapshot;
  final bool isDeviceRefreshing;
  final VoidCallback? onCancelUpload;
  final VoidCallback? onDismissReport;
  final VoidCallback? onSelectTargetDisplay;

  @override
  State<PhotoEditorMobileFlow> createState() => _PhotoEditorMobileFlowState();
}

class _PhotoEditorMobileFlowState extends State<PhotoEditorMobileFlow> {
  bool _tuneExpanded = false;
  _MobileTuneTab _tuneTab = _MobileTuneTab.style;
  bool _advancedDitherExpanded = false;

  PhotoEditorController get _c => widget.controller;

  void _toggleTune({_MobileTuneTab? tab}) {
    setState(() {
      if (tab != null) {
        if (_tuneExpanded && _tuneTab == tab) {
          _tuneExpanded = false;
        } else {
          _tuneExpanded = true;
          _tuneTab = tab;
        }
      } else {
        _tuneExpanded = !_tuneExpanded;
      }
    });
  }

  void _toggleAdvancedDither() {
    setState(() => _advancedDitherExpanded = !_advancedDitherExpanded);
  }

  @override
  Widget build(BuildContext context) {
    final panel = _c.selectedPanel;
    final hasLiveTarget = panel.deviceKey != null;

    return Material(
      key: const ValueKey('photo_studio_mobile_flow'),
      color: StudioColors.canvas,
      child: Column(
        children: [
          // Flush-to-top pinned e-paper stage — stays fixed while controls glide underneath.
          _buildHeroPreviewCard(context),
          const Divider(height: 1),
          Expanded(
            child: ListView(
              key: const ValueKey('mobile_single_flow_scroll'),
              padding: const EdgeInsets.fromLTRB(12, 8, 12, 12),
              children: [
                _buildQuickActionStrip(),
                if (_c.presets.isNotEmpty && !_tuneExpanded) ...[
                  const SizedBox(height: 8),
                  _buildCuratedLookStrip(),
                ],
                if (_c.intake.items.length > 1) ...[
                  const SizedBox(height: 8),
                  _buildGalleryQuickPicker(),
                ],
                AnimatedSize(
                  duration: const Duration(milliseconds: 200),
                  curve: Curves.easeOutCubic,
                  alignment: Alignment.topCenter,
                  child: _tuneExpanded
                      ? Padding(
                          padding: const EdgeInsets.only(top: 8),
                          child: _buildTunePanel(context),
                        )
                      : const SizedBox.shrink(),
                ),
              ],
            ),
          ),
          const Divider(height: 1),
          Container(
            color: StudioColors.surfaceCard,
            padding: const EdgeInsets.fromLTRB(12, 8, 12, 10),
            child: SafeArea(
              top: false,
              child: StudioSendActionStage(
                buttonKey: const ValueKey('editor_send_button'),
                snapshot: widget.transferSnapshot,
                isLocalBusy: _c.isSending,
                buttonLabel: hasLiveTarget
                    ? 'Send to ${panel.name}'
                    : 'Choose Display to Send',
                buttonIcon: hasLiveTarget
                    ? Icons.send_rounded
                    : Icons.devices_outlined,
                onSend: hasLiveTarget
                    ? (widget.canSend ? () => unawaited(_c.send()) : null)
                    : widget.onSelectTargetDisplay,
                onCancel: widget.onCancelUpload,
                onDismiss: widget.onDismissReport,
              ),
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildHeroPreviewCard(BuildContext context) {
    final panel = _c.selectedPanel;
    final aspect = (panel.width / math.max(1, panel.height)).clamp(0.55, 2.2);
    final canCompare =
        _c.hasPhoto && _c.previewImage != null && _c.sourceImage != null;

    final previewMaxHeight = _tuneExpanded ? 168.0 : 228.0;

    return Container(
      key: const ValueKey('mobile_hero_preview_card'),
      color: StudioColors.surfaceCard,
      padding: const EdgeInsets.fromLTRB(12, 6, 12, 10),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        mainAxisSize: MainAxisSize.min,
        children: [
          Row(
            children: [
              _HeroModePill(
                key: const ValueKey('mobile_mode_preview'),
                label: 'Preview',
                selected: !_c.splitEnabled,
                onTap: () => _c.setSplitEnabled(false),
              ),
              const SizedBox(width: 6),
              _HeroModePill(
                key: const ValueKey('mobile_mode_compare'),
                label: 'Compare',
                selected: _c.splitEnabled,
                onTap: canCompare
                    ? () => _c.setSplitEnabled(!_c.splitEnabled)
                    : null,
              ),
              const Spacer(),
              Flexible(
                child: InkWell(
                  key: const ValueKey('editor_pick_photo_button'),
                  onTap: () => unawaited(_c.pickPhoto()),
                  borderRadius: BorderRadius.circular(StudioRadii.pill),
                  child: Container(
                    padding: const EdgeInsets.symmetric(
                      horizontal: 10,
                      vertical: 5,
                    ),
                    decoration: BoxDecoration(
                      color: StudioColors.pillSurface,
                      borderRadius: BorderRadius.circular(StudioRadii.pill),
                      border: Border.all(color: StudioColors.hairline),
                    ),
                    child: Row(
                      mainAxisSize: MainAxisSize.min,
                      children: [
                        const Icon(
                          Icons.photo_library_outlined,
                          size: 14,
                          color: StudioColors.terracotta,
                        ),
                        const SizedBox(width: 4),
                        Flexible(
                          child: Text(
                            _c.hasPhoto ? 'Change' : 'Pick Photo',
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: const TextStyle(
                              fontSize: 11.5,
                              fontWeight: FontWeight.w600,
                              color: StudioColors.charcoal,
                            ),
                          ),
                        ),
                      ],
                    ),
                  ),
                ),
              ),
            ],
          ),
            const SizedBox(height: 8),
            if (!_c.hasPhoto)
              InkWell(
                key: const ValueKey('editor_empty_pick_area'),
                onTap: () => unawaited(_c.pickPhoto()),
                borderRadius: BorderRadius.circular(12),
                child: Container(
                  height: previewMaxHeight,
                  decoration: BoxDecoration(
                    color: StudioColors.paperMat,
                    borderRadius: BorderRadius.circular(12),
                    border: Border.all(color: StudioColors.paperMatBorder),
                  ),
                  child: const Center(
                    child: Column(
                      mainAxisSize: MainAxisSize.min,
                      children: [
                        Icon(
                          Icons.add_photo_alternate_outlined,
                          size: 32,
                          color: StudioColors.terracotta,
                        ),
                        SizedBox(height: 8),
                        Text(
                          'Tap to pick a photo',
                          style: TextStyle(
                            fontSize: 14,
                            fontWeight: FontWeight.w600,
                            color: StudioColors.charcoal,
                          ),
                        ),
                        SizedBox(height: 2),
                        Text(
                          'Auto-cropped & dithered for your display',
                          style: TextStyle(
                            fontSize: 12,
                            color: StudioColors.mutedInk,
                          ),
                        ),
                      ],
                    ),
                  ),
                ),
              )
            else if (_c.splitEnabled && canCompare)
              _MobileInlineSplitPreview(
                controller: _c,
                aspectRatio: aspect,
                maxHeight: previewMaxHeight,
              )
            else
              PhysicalEpaperPreview(
                key: const ValueKey('mobile_physical_epaper_preview'),
                image: _c.previewImage,
                panelWidth: panel.width,
                panelHeight: panel.height,
                colorSchemeWire: _c.effectiveColorSchemeWire,
                algorithmLabel: friendlyDitherMethodLabel(_c.ditherMethodId),
                paletteLabel: _c.paletteId ?? _c.effectiveSchemeLabel,
                waveform: EpaperRefreshWaveform.forScheme(
                  _c.effectiveColorSchemeWire,
                  _c.effectiveRefreshMode,
                ),
                isRefreshing: _c.isRendering || widget.isDeviceRefreshing,
                preferFallback: true,
                showCaption: false,
                maxHeight: previewMaxHeight,
                emptyText: 'Preparing e-paper preview…',
                errorText: _c.renderError,
              ),
        ],
      ),
    );
  }

  Widget _buildQuickActionStrip() {
    final isContain = _c.fitMode == 'contain';
    return Wrap(
      spacing: 6,
      runSpacing: 6,
      crossAxisAlignment: WrapCrossAlignment.center,
      children: [
        ChoiceChip(
          key: const ValueKey('editor_tune_toggle'),
          visualDensity: VisualDensity.compact,
          avatar: Icon(
            _tuneExpanded ? Icons.expand_less_rounded : Icons.tune_rounded,
            size: 15,
            color: _tuneExpanded
                ? StudioColors.terracotta
                : StudioColors.charcoal,
          ),
          label: Text(_tuneExpanded ? 'Hide Customize' : 'Customize'),
          selected: _tuneExpanded,
          onSelected: (_) => _toggleTune(),
        ),
        ActionChip(
          key: const ValueKey('crop_rotate_90'),
          visualDensity: VisualDensity.compact,
          avatar: const Icon(Icons.rotate_right_rounded, size: 15),
          label: const Text('Rotate'),
          onPressed: () => unawaited(
            _c.setGeometry(rotationDeg: (_c.rotationDeg + 90) % 360),
          ),
        ),
        ChoiceChip(
          key: const ValueKey('crop_fit_contain'),
          visualDensity: VisualDensity.compact,
          label: Text(isContain ? 'Fit' : 'Fill'),
          selected: isContain,
          onSelected: (_) => unawaited(
            _c.setGeometry(fitMode: isContain ? 'cover' : 'contain'),
          ),
        ),
        FilterChip(
          key: const ValueKey('crop_smart_frame'),
          visualDensity: VisualDensity.compact,
          avatar: const Icon(Icons.auto_fix_high_rounded, size: 14),
          label: const Text('Auto Frame'),
          selected: _c.saliencyFraming,
          onSelected: (v) => unawaited(_c.setGeometry(saliencyFraming: v)),
        ),
      ],
    );
  }

  Widget _buildCuratedLookStrip() {
    return SingleChildScrollView(
      key: const ValueKey('mobile_curated_look_strip'),
      scrollDirection: Axis.horizontal,
      child: Row(
        children: [
          for (var i = 0; i < _c.presets.length; i++) ...[
            if (i > 0) const SizedBox(width: 6),
            ChoiceChip(
              key: ValueKey('quick_look_${_c.presets[i].id}'),
              visualDensity: VisualDensity.compact,
              label: Text(_c.presets[i].name),
              selected: _c.activePresetId == _c.presets[i].id,
              onSelected: (_) => unawaited(_c.applyPreset(_c.presets[i])),
            ),
          ],
        ],
      ),
    );
  }

  Widget _buildTunePanel(BuildContext context) {
    return Card(
      key: const ValueKey('mobile_tune_panel'),
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Row(
              children: [
                Expanded(
                  child: _TuneTabPill(
                    key: const ValueKey('editor_tab_presets'),
                    label: 'Look & Dither',
                    selected: _tuneTab == _MobileTuneTab.style,
                    onTap: () =>
                        setState(() => _tuneTab = _MobileTuneTab.style),
                  ),
                ),
                const SizedBox(width: 6),
                Expanded(
                  child: _TuneTabPill(
                    key: const ValueKey('editor_tab_crop'),
                    label: 'Crop & Frame',
                    selected: _tuneTab == _MobileTuneTab.crop,
                    onTap: () => setState(() => _tuneTab = _MobileTuneTab.crop),
                  ),
                ),
                const SizedBox(width: 6),
                Expanded(
                  child: _TuneTabPill(
                    key: const ValueKey('editor_tab_tone'),
                    label: 'Fine Tune',
                    selected: _tuneTab == _MobileTuneTab.tone,
                    onTap: () => setState(() => _tuneTab = _MobileTuneTab.tone),
                  ),
                ),
              ],
            ),
            const SizedBox(height: 12),
            switch (_tuneTab) {
              _MobileTuneTab.style => _buildStyleTuneTab(context),
              _MobileTuneTab.crop => _buildCropTuneTab(context),
              _MobileTuneTab.tone => _buildToneTuneTab(context),
            },
          ],
        ),
      ),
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
                'Selected photos',
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: TextStyle(
                  fontSize: 12.5,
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
                'Pick More',
                style: TextStyle(fontSize: 12, fontWeight: FontWeight.w600),
              ),
            ),
          ],
        ),
        SizedBox(
          height: 58,
          child: ListView(
            key: const ValueKey('mobile_gallery_quick_picker_strip'),
            scrollDirection: Axis.horizontal,
            children: [
              for (var i = 0; i < items.length; i++) ...[
                if (i > 0) const SizedBox(width: 8),
                InkWell(
                  key: ValueKey('mobile_gallery_item_$i'),
                  onTap: () => unawaited(_c.selectGalleryItem(i)),
                  borderRadius: BorderRadius.circular(10),
                  child: Container(
                    width: 58,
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
}

class _MobileInlineSplitPreview extends StatelessWidget {
  const _MobileInlineSplitPreview({
    required this.controller,
    required this.aspectRatio,
    this.maxHeight = 220,
  });

  final PhotoEditorController controller;
  final double aspectRatio;
  final double maxHeight;

  @override
  Widget build(BuildContext context) {
    final preview = controller.previewImage!;
    final source = controller.sourceImage!;

    return Container(
      padding: const EdgeInsets.all(8),
      decoration: BoxDecoration(
        color: StudioColors.paperMat,
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: StudioColors.paperMatBorder),
      ),
      child: ConstrainedBox(
        constraints: BoxConstraints(maxHeight: maxHeight),
        child: AspectRatio(
          aspectRatio: aspectRatio,
          child: LayoutBuilder(
            builder: (context, constraints) {
              final w = constraints.maxWidth;
              final splitX = (w * controller.curtainPosition).clamp(0.0, w);
              return GestureDetector(
                key: const ValueKey('mobile_split_curtain_viewport'),
                behavior: HitTestBehavior.opaque,
                onHorizontalDragUpdate: (d) {
                  if (w > 0) {
                    controller.setCurtainPosition(d.localPosition.dx / w);
                  }
                },
                child: Container(
                  decoration: BoxDecoration(
                    color: StudioColors.epaperSubstrate,
                    borderRadius: BorderRadius.circular(4),
                    border: Border.all(color: StudioColors.epaperInnerBorder),
                  ),
                  clipBehavior: Clip.antiAlias,
                  child: Stack(
                    fit: StackFit.expand,
                    children: [
                      RawImage(
                        image: preview,
                        fit: BoxFit.contain,
                        filterQuality: FilterQuality.none,
                      ),
                      ClipRect(
                        clipper: _MobileSplitClipper(
                          controller.curtainPosition,
                        ),
                        child: RawImage(
                          image: source,
                          fit: BoxFit.contain,
                          filterQuality: FilterQuality.low,
                        ),
                      ),
                      Positioned(
                        left: splitX - 1,
                        top: 0,
                        bottom: 0,
                        child: Container(width: 2, color: Colors.white),
                      ),
                      Positioned(
                        left: (splitX - 15).clamp(0.0, math.max(0.0, w - 30)),
                        top: (constraints.maxHeight / 2) - 15,
                        child: Container(
                          width: 30,
                          height: 30,
                          decoration: BoxDecoration(
                            color: StudioColors.surfaceCard,
                            shape: BoxShape.circle,
                            border: Border.all(
                              color: StudioColors.terracotta,
                              width: 2,
                            ),
                          ),
                          child: const Icon(
                            Icons.compare_arrows_rounded,
                            size: 16,
                            color: StudioColors.terracotta,
                          ),
                        ),
                      ),
                    ],
                  ),
                ),
              );
            },
          ),
        ),
      ),
    );
  }
}

class _MobileSplitClipper extends CustomClipper<Rect> {
  const _MobileSplitClipper(this.fraction);

  final double fraction;

  @override
  Rect getClip(Size size) =>
      Rect.fromLTWH(0, 0, size.width * fraction.clamp(0.0, 1.0), size.height);

  @override
  bool shouldReclip(covariant _MobileSplitClipper oldClipper) =>
      oldClipper.fraction != fraction;
}

class _HeroModePill extends StatelessWidget {
  const _HeroModePill({
    super.key,
    required this.label,
    required this.selected,
    required this.onTap,
  });

  final String label;
  final bool selected;
  final VoidCallback? onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(StudioRadii.pill),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 5),
        decoration: BoxDecoration(
          color: selected ? StudioColors.terracottaSoft : StudioColors.canvas,
          borderRadius: BorderRadius.circular(StudioRadii.pill),
          border: Border.all(
            color: selected ? StudioColors.terracotta : StudioColors.hairline,
          ),
        ),
        child: Text(
          label,
          style: TextStyle(
            fontSize: 11.5,
            fontWeight: FontWeight.w600,
            color: onTap == null
                ? StudioColors.mutedInk.withValues(alpha: 0.5)
                : (selected ? StudioColors.terracotta : StudioColors.charcoal),
          ),
        ),
      ),
    );
  }
}

class _TuneTabPill extends StatelessWidget {
  const _TuneTabPill({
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
      borderRadius: BorderRadius.circular(StudioRadii.control),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
        decoration: BoxDecoration(
          color: selected ? StudioColors.terracottaSoft : StudioColors.canvas,
          borderRadius: BorderRadius.circular(StudioRadii.control),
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
            fontSize: 12,
            fontWeight: FontWeight.w600,
            color: selected ? StudioColors.terracotta : StudioColors.mutedInk,
          ),
        ),
      ),
    );
  }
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
