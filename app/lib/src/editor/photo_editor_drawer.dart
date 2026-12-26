// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../bridge/studio_bridge.dart';
import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../studio/smart_crop_controller.dart';
import '../studio/smart_crop_models.dart';
import '../studio/smart_crop_viewport.dart';
import '../theme/studio_theme.dart';
import '../widgets/display_badges.dart';
import '../widgets/transfer_status_panel.dart';
import '../widgets/transfer_status_view.dart';
import 'photo_editor_controller.dart';

/// Compact 4-tab drawer below the Photo Editor canvas & action strip:
/// 1. Presets (dynamic from Rust `listTonePresets()`)
/// 2. Tone (Auto Contrast, Shadows, Highlights, Gamma, Contrast, Exposure,
///    Sharpen, and Vibrance auto-hidden on B&W Mono panels)
/// 3. Dither (standard dithering algorithms, DBS Refine,
///    Gallery Matte border)
/// 4. Crop (real Rust `od-photo::crop`: Fit/Fill, Rotate 90°/180°, Flip,
///    Straighten, Smart Frame)
class PhotoEditorDrawer extends StatelessWidget {
  const PhotoEditorDrawer({super.key, required this.controller});

  final PhotoEditorController controller;

  @override
  Widget build(BuildContext context) {
    return DefaultTabController(
      length: 4,
      child: Column(
        children: [
          const Material(
            color: StudioColors.surfaceCard,
            child: TabBar(
              labelColor: StudioColors.terracotta,
              unselectedLabelColor: StudioColors.mutedInk,
              indicatorColor: StudioColors.terracotta,
              labelStyle: TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600),
              tabs: [
                Tab(key: ValueKey('editor_tab_presets'), text: 'Presets'),
                Tab(key: ValueKey('editor_tab_tone'), text: 'Tone'),
                Tab(key: ValueKey('editor_tab_dither'), text: 'Dither'),
                Tab(key: ValueKey('editor_tab_crop'), text: 'Crop'),
              ],
            ),
          ),
          const Divider(height: 1),
          Expanded(
            child: TabBarView(
              children: [
                _PresetsTab(controller: controller),
                _ToneTab(controller: controller),
                _DitherTab(controller: controller),
                _CropTab(controller: controller),
              ],
            ),
          ),
        ],
      ),
    );
  }
}

class _PresetsTab extends StatelessWidget {
  const _PresetsTab({required this.controller});

  final PhotoEditorController controller;

  @override
  Widget build(BuildContext context) {
    final presets = controller.presets;
    if (presets.isEmpty) {
      return const Center(
        child: Text(
          'Loading presets from Rust…',
          style: TextStyle(fontSize: 12.5, color: StudioColors.mutedInk),
        ),
      );
    }
    return ListView(
      key: const ValueKey('editor_presets_list'),
      padding: const EdgeInsets.all(14),
      children: [
        Wrap(
          spacing: 8,
          runSpacing: 8,
          children: [
            for (final preset in presets)
              ChoiceChip(
                key: ValueKey('tone_preset_${preset.id}'),
                label: Text(preset.name),
                selected: controller.activePresetId == preset.id,
                onSelected: (_) => unawaited(controller.applyPreset(preset)),
              ),
          ],
        ),
        const SizedBox(height: 12),
        if (controller.activePresetId != null)
          for (final p in presets)
            if (p.id == controller.activePresetId)
              Text(
                p.summary,
                style: const TextStyle(
                  fontSize: 12.5,
                  color: StudioColors.mutedInk,
                ),
              ),
      ],
    );
  }
}

class _ToneTab extends StatelessWidget {
  const _ToneTab({required this.controller});

  final PhotoEditorController controller;

  @override
  Widget build(BuildContext context) {
    final isMono = controller.isEffectiveMonochrome;
    return ListView(
      key: const ValueKey('editor_tone_list'),
      padding: const EdgeInsets.fromLTRB(14, 10, 14, 16),
      children: [
        Row(
          children: [
            FilterChip(
              key: const ValueKey('tone_auto_contrast_chip'),
              label: const Text('Auto Contrast'),
              selected: controller.autoContrast,
              onSelected: (v) =>
                  unawaited(controller.setTone(autoContrast: v, immediate: true)),
            ),
            const Spacer(),
            TextButton(
              onPressed: () => unawaited(
                controller.setTone(
                  autoContrast: true,
                  shadowBoost: 0.0,
                  highlightCompress: 0.0,
                  gamma: 1.0,
                  contrast: 1.0,
                  exposure: 1.0,
                  sharpen: 0.0,
                  vibrance: 0.0,
                  immediate: true,
                ),
              ),
              child: const Text('Reset'),
            ),
          ],
        ),
        _CompactSlider(
          sliderKey: const ValueKey('tone_shadow_boost_slider'),
          label: 'Shadows',
          value: controller.shadowBoost,
          min: -1.0,
          max: 1.0,
          valueLabel: controller.shadowBoost.toStringAsFixed(2),
          onChanged: (v) => unawaited(controller.setTone(shadowBoost: v)),
        ),
        _CompactSlider(
          sliderKey: const ValueKey('tone_highlight_compress_slider'),
          label: 'Highlights',
          value: controller.highlightCompress,
          min: 0.0,
          max: 1.0,
          valueLabel: controller.highlightCompress.toStringAsFixed(2),
          onChanged: (v) => unawaited(controller.setTone(highlightCompress: v)),
        ),
        _CompactSlider(
          sliderKey: const ValueKey('tone_gamma_slider'),
          label: 'Gamma',
          value: controller.gamma,
          min: 0.5,
          max: 2.2,
          valueLabel: controller.gamma.toStringAsFixed(2),
          onChanged: (v) => unawaited(controller.setTone(gamma: v)),
        ),
        _CompactSlider(
          sliderKey: const ValueKey('tone_contrast_slider'),
          label: 'Contrast',
          value: controller.contrast,
          min: 0.5,
          max: 2.0,
          valueLabel: controller.contrast.toStringAsFixed(2),
          onChanged: (v) => unawaited(controller.setTone(contrast: v)),
        ),
        _CompactSlider(
          sliderKey: const ValueKey('tone_exposure_slider'),
          label: 'Exposure',
          value: controller.exposure,
          min: 0.5,
          max: 1.8,
          valueLabel: controller.exposure.toStringAsFixed(2),
          onChanged: (v) => unawaited(controller.setTone(exposure: v)),
        ),
        _CompactSlider(
          sliderKey: const ValueKey('tone_sharpen_slider'),
          label: 'Sharpen',
          value: controller.sharpen,
          min: 0.0,
          max: 2.0,
          valueLabel: controller.sharpen.toStringAsFixed(2),
          onChanged: (v) => unawaited(controller.setTone(sharpen: v)),
        ),
        if (!isMono)
          _CompactSlider(
            sliderKey: const ValueKey('tone_vibrance_slider'),
            label: 'Vibrance',
            value: controller.vibrance,
            min: -1.0,
            max: 1.5,
            valueLabel: controller.vibrance.toStringAsFixed(2),
            onChanged: (v) => unawaited(controller.setTone(vibrance: v)),
          ),
      ],
    );
  }
}

class _DitherTab extends StatelessWidget {
  const _DitherTab({required this.controller});

  final PhotoEditorController controller;

  @override
  Widget build(BuildContext context) {
    final panel = controller.selectedPanel;
    final driveModes = panel.driveModes;
    return ListView(
      key: const ValueKey('editor_dither_list'),
      padding: const EdgeInsets.fromLTRB(14, 10, 14, 16),
      children: [
        if (driveModes.isNotEmpty) ...[
          const Text(
            'Write Mode',
            style: TextStyle(
              fontSize: 11.5,
              fontWeight: FontWeight.w600,
              color: StudioColors.mutedInk,
            ),
          ),
          const SizedBox(height: 6),
          Wrap(
            spacing: 6,
            runSpacing: 6,
            children: [
              ChoiceChip(
                key: const ValueKey('editor_drive_mode_default'),
                label: Text('Default (${panel.schemeLabel})'),
                selected: controller.selectedDriveMode == null,
                onSelected: (_) => unawaited(controller.selectDriveMode(null)),
              ),
              for (final mode in driveModes)
                ChoiceChip(
                  key: ValueKey('editor_drive_mode_${mode.modeIndex}'),
                  label: Text(_formatDriveModeLabel(mode, panel.colorSchemeWire)),
                  selected: controller.selectedDriveMode == mode.modeIndex,
                  onSelected: mode.supported
                      ? (_) =>
                            unawaited(controller.selectDriveMode(mode.modeIndex))
                      : null,
                ),
            ],
          ),
          const SizedBox(height: 12),
        ],
        const Text(
          'Algorithm',
          style: TextStyle(
            fontSize: 11.5,
            fontWeight: FontWeight.w600,
            color: StudioColors.mutedInk,
          ),
        ),
        const SizedBox(height: 6),
        Wrap(
          spacing: 6,
          runSpacing: 6,
          children: [
            for (final alg in kStandardDitherMethods)
              ChoiceChip(
                key: ValueKey('dither_std_${alg.id}'),
                label: Text(alg.name),
                selected: controller.ditherMethodId == alg.id,
                onSelected: (_) =>
                    unawaited(controller.selectDitherMethod(alg.id)),
              ),
          ],
        ),
        const SizedBox(height: 10),
        SwitchListTile(
          key: const ValueKey('dither_dbs_toggle'),
          contentPadding: EdgeInsets.zero,
          dense: true,
          title: const Text(
            'DBS Refine',
            style: TextStyle(fontSize: 13, fontWeight: FontWeight.w600),
          ),
          subtitle: Text(
            controller.refineDithering
                ? '${controller.dbsPasses} refinement passes'
                : 'Off (fastest interactive preview)',
            style: const TextStyle(fontSize: 11.5),
          ),
          value: controller.refineDithering,
          onChanged: (v) =>
              unawaited(controller.setDbs(enabled: v, immediate: true)),
        ),
        if (controller.refineDithering)
          _CompactSlider(
            sliderKey: const ValueKey('dither_dbs_passes_slider'),
            label: 'DBS Passes',
            value: controller.dbsPasses.toDouble(),
            min: 1,
            max: 10,
            divisions: 9,
            valueLabel: '${controller.dbsPasses}',
            onChanged: (v) => unawaited(controller.setDbs(passes: v.round())),
          ),
        _CompactSlider(
          sliderKey: const ValueKey('dither_matte_slider'),
          label: 'Gallery Matte',
          value: controller.mattePx.toDouble(),
          min: 0,
          max: 48,
          divisions: 24,
          valueLabel: '${controller.mattePx} px',
          onChanged: (v) => unawaited(controller.setMattePx(v.round())),
        ),
      ],
    );
  }
}

class _CropTab extends StatelessWidget {
  const _CropTab({required this.controller});

  final PhotoEditorController controller;

  @override
  Widget build(BuildContext context) {
    return ListView(
      key: const ValueKey('editor_crop_list'),
      padding: const EdgeInsets.fromLTRB(14, 12, 14, 16),
      children: [
        Wrap(
          spacing: 8,
          runSpacing: 8,
          children: [
            ChoiceChip(
              key: const ValueKey('crop_fit_cover'),
              label: const Text('Fill'),
              selected: controller.fitMode == 'cover',
              onSelected: (_) =>
                  unawaited(controller.setGeometry(fitMode: 'cover')),
            ),
            ChoiceChip(
              key: const ValueKey('crop_fit_contain'),
              label: const Text('Fit'),
              selected: controller.fitMode == 'contain',
              onSelected: (_) =>
                  unawaited(controller.setGeometry(fitMode: 'contain')),
            ),
            ActionChip(
              key: const ValueKey('crop_rotate_90'),
              avatar: const Icon(Icons.rotate_right, size: 16),
              label: Text('90° (${controller.rotationDeg}°)'),
              onPressed: () => unawaited(
                controller.setGeometry(
                  rotationDeg: (controller.rotationDeg + 90) % 360,
                ),
              ),
            ),
            ActionChip(
              key: const ValueKey('crop_rotate_180'),
              avatar: const Icon(Icons.screen_rotation_alt, size: 16),
              label: const Text('180°'),
              onPressed: () => unawaited(
                controller.setGeometry(
                  rotationDeg: (controller.rotationDeg + 180) % 360,
                ),
              ),
            ),
            FilterChip(
              key: const ValueKey('crop_flip_h'),
              label: const Text('Flip H'),
              selected: controller.flipHorizontal,
              onSelected: (v) =>
                  unawaited(controller.setGeometry(flipHorizontal: v)),
            ),
            FilterChip(
              key: const ValueKey('crop_flip_v'),
              label: const Text('Flip V'),
              selected: controller.flipVertical,
              onSelected: (v) =>
                  unawaited(controller.setGeometry(flipVertical: v)),
            ),
            FilterChip(
              key: const ValueKey('crop_smart_frame'),
              avatar: const Icon(Icons.auto_fix_high_rounded, size: 15),
              label: const Text('Smart Frame'),
              selected: controller.saliencyFraming,
              onSelected: (v) =>
                  unawaited(controller.setGeometry(saliencyFraming: v)),
            ),
          ],
        ),
        const SizedBox(height: 10),
        _CompactSlider(
          sliderKey: const ValueKey('crop_straighten_slider'),
          label: 'Straighten',
          value: controller.userRotationDeg.clamp(-45.0, 45.0),
          min: -45.0,
          max: 45.0,
          valueLabel: '${controller.userRotationDeg.toStringAsFixed(1)}°',
          onChanged: (v) => unawaited(
            controller.setGeometry(userRotationDeg: v, immediate: false),
          ),
        ),
        const SizedBox(height: 8),
        Row(
          children: [
            Expanded(
              child: OutlinedButton.icon(
                key: const ValueKey('crop_open_interactive_sheet'),
                onPressed: controller.hasPhoto
                    ? () => unawaited(_openInteractiveCropScreen(context))
                    : null,
                icon: const Icon(Icons.crop_rotate_rounded, size: 16),
                label: const Text('Interactive Crop, Dial & Flick Send'),
              ),
            ),
            const SizedBox(width: 8),
            TextButton(
              key: const ValueKey('crop_reset_button'),
              onPressed: () => unawaited(controller.resetGeometry()),
              child: const Text('Reset Framing'),
            ),
          ],
        ),
      ],
    );
  }

  Future<void> _openInteractiveCropScreen(BuildContext context) async {
    final encoded = controller.encodedBytes;
    if (encoded == null || encoded.isEmpty) return;
    await openInteractiveSmartCropRoute(context, controller);
  }
}

/// Pushes the full `OD-56` interactive smart-crop, radial dial, and upward
/// flick-to-send sheet backed by [PhotoEditorController].
Future<void> openInteractiveSmartCropRoute(
  BuildContext context,
  PhotoEditorController controller,
) async {
  final encoded = controller.encodedBytes;
  if (encoded == null || encoded.isEmpty) return;
  await Navigator.of(context).push(
    MaterialPageRoute<void>(
      builder: (_) => _InteractiveSmartCropRoute(
        editorController: controller,
        encodedBytes: encoded,
      ),
    ),
  );
}

class _InteractiveSmartCropRoute extends StatefulWidget {
  const _InteractiveSmartCropRoute({
    required this.editorController,
    required this.encodedBytes,
  });

  final PhotoEditorController editorController;
  final Uint8List encodedBytes;

  @override
  State<_InteractiveSmartCropRoute> createState() =>
      _InteractiveSmartCropRouteState();
}

class _InteractiveSmartCropRouteState
    extends State<_InteractiveSmartCropRoute> {
  late final SmartCropController _cropController;
  bool _scrollLocked = false;
  final Map<String, frb_ble.TransferSessionReport> _dismissedReports = {};
  final Set<String> _seededDevices = {};
  final Map<String, TransferStatusSnapshot> _lastActiveByDevice = {};

  @override
  void initState() {
    super.initState();
    final ed = widget.editorController;
    final panel = ed.selectedPanel;
    final target = SmartCropTargetDevice(
      deviceId: panel.deviceKey ?? panel.id,
      displayName: panel.name,
      panelWidth: panel.width,
      panelHeight: panel.height,
      colorSchemeWire: ed.effectiveColorSchemeWire,
      supportsPipe: true,
      deviceRotationDeg: ed.rotationDeg,
    );
    final preset = SmartCropAspectPreset.values.firstWhere(
      (p) =>
          p.name == ed.aspectPreset ||
          p.label.toLowerCase() == ed.aspectPreset.toLowerCase(),
      orElse: () => SmartCropAspectPreset.panel,
    );
    final fit = ed.fitMode == 'contain'
        ? SmartCropFitMode.contain
        : SmartCropFitMode.cover;
    _cropController = SmartCropController(
      initialDevice: target,
      initialTransform: SmartCropTransformState(
        rotationDeg: ed.userRotationDeg,
        flipHorizontal: ed.flipHorizontal,
        flipVertical: ed.flipVertical,
        fitMode: fit,
        aspectPreset: preset,
        cropRect: ed.manualCropRect ?? SmartCropRect.full,
        saliencyEnabled: ed.saliencyFraming,
        isManualCrop: ed.manualCropRect != null,
      ),
      algorithm: ed.ditherMethodId,
      exposure: ed.exposure,
      contrast: ed.contrast,
      saturation: ed.saturation,
      autoContrast: ed.autoContrast,
      onSend: (payload, onProgress) async {
        final report = await ed.sendPreCroppedFrame(
          width: payload.frame.width,
          height: payload.frame.height,
          croppedRgba: payload.frame.croppedRgba,
          previewRgba: payload.frame.previewRgba,
          fingerprintHex: payload.frame.fingerprintHex,
          refreshModeOverride: payload.refreshIntent,
        );
        if (report == null) {
          final latest = panel.deviceKey != null
              ? ed.ble.reportForDevice(panel.deviceKey!)
              : null;
          if (latest?.outcome == 'cancelled') {
            return SmartCropUploadOutcome(
              usedPipe: payload.preferPipe,
              downgradedNotice: payload.downgradeReason,
              summaryMessage: 'Upload cancelled',
            );
          }
          throw StateError('Upload failed');
        }
        if (report.outcome == 'cancelled') {
          return SmartCropUploadOutcome(
            usedPipe: payload.preferPipe,
            downgradedNotice: payload.downgradeReason,
            summaryMessage: 'Upload cancelled',
          );
        }
        if (report.outcome != 'completed') {
          throw StateError(report.error ?? 'Upload ${report.outcome}');
        }
        return SmartCropUploadOutcome(
          usedPipe: payload.preferPipe,
          downgradedNotice: payload.downgradeReason,
          summaryMessage: 'Sent ${payload.frame.width}×${payload.frame.height} to ${payload.device.displayName}',
        );
      },
    );
    unawaited(_decodeAndLoadSource());
  }

  Future<void> _decodeAndLoadSource() async {
    try {
      await ensureRustLibInitialized();
      final decoded = await frb.decodeImageToRgba(bytes: widget.encodedBytes);
      if (!mounted) return;
      await _cropController.loadSourceRgba(
        width: decoded.width,
        height: decoded.height,
        rgba: decoded.rgba,
      );
    } catch (_) {
      final fallback = widget.editorController.latestSourceRgba;
      final panel = widget.editorController.selectedPanel;
      if (mounted &&
          fallback != null &&
          fallback.length == panel.width * panel.height * 4) {
        await _cropController.loadSourceRgba(
          width: panel.width,
          height: panel.height,
          rgba: fallback,
        );
      }
    }
  }

  Future<void> _applyAndClose() async {
    await _cropController.commitDraftRotationDeg();
    if (!mounted) return;
    final t = _cropController.transform;
    final presetStr = switch (t.aspectPreset) {
      SmartCropAspectPreset.panel => 'panel',
      SmartCropAspectPreset.ratio4x3 => '4:3',
      SmartCropAspectPreset.ratio16x9 => '16:9',
      SmartCropAspectPreset.ratio1x1 => '1:1',
      SmartCropAspectPreset.free => 'free',
    };
    await widget.editorController.setGeometry(
      fitMode: t.fitMode.wireName,
      userRotationDeg: t.rotationDeg,
      flipHorizontal: t.flipHorizontal,
      flipVertical: t.flipVertical,
      saliencyFraming: t.saliencyEnabled && !t.isManualCrop,
      aspectPreset: presetStr,
      manualCropRect: t.isManualCrop ? t.cropRect : null,
      clearManualCrop: !t.isManualCrop,
      immediate: true,
    );
    if (mounted) Navigator.of(context).pop();
  }

  @override
  void dispose() {
    _cropController.dispose();
    super.dispose();
  }

  void _handlePointerDragStateChanged(bool dragging) {
    if (_scrollLocked == dragging || !mounted) return;
    setState(() => _scrollLocked = dragging);
  }

  Widget _buildTransferStatus() {
    final ble = widget.editorController.ble;
    return ListenableBuilder(
      listenable: Listenable.merge([ble, _cropController]),
      builder: (context, _) {
        final panel = widget.editorController.selectedPanel;
        final deviceKey = panel.deviceKey;
        if (deviceKey != null) {
          if (_seededDevices.add(deviceKey)) {
            final existing = ble.reportForDevice(deviceKey);
            if (existing != null && existing.outcome != 'uncertain') {
              _dismissedReports[deviceKey] = existing;
            }
          }
          final isUploading = ble.isUploadingDevice(deviceKey);
          final rawReport = ble.reportForDevice(deviceKey);
          final report =
              (rawReport != null &&
                  identical(rawReport, _dismissedReports[deviceKey]))
              ? null
              : rawReport;
          final previous = isUploading ? _lastActiveByDevice[deviceKey] : null;
          final snapshot = TransferStatusSnapshot.fromBle(
            progress: ble.progressForDevice(deviceKey),
            isUploading: isUploading,
            report: report,
            displayName: panel.name,
            previous: previous,
          );
          if (isUploading) {
            _lastActiveByDevice[deviceKey] = snapshot;
          } else {
            _lastActiveByDevice.remove(deviceKey);
          }
          if (!snapshot.isIdle) {
            return Padding(
              padding: const EdgeInsets.only(top: 8),
              child: TransferStatusPanel.compactInline(
                snapshot: snapshot,
                onCancel: isUploading
                    ? () => unawaited(ble.cancelUpload(deviceKey: deviceKey))
                    : null,
                onDismiss: !isUploading && report != null
                    ? () {
                        if (report.outcome == 'uncertain') {
                          ble.acknowledgeUncertainUpload(deviceKey);
                        }
                        setState(() => _dismissedReports[deviceKey] = report);
                      }
                    : null,
              ),
            );
          }
        }

        final sendError = _cropController.sendError;
        if (sendError != null && sendError.isNotEmpty) {
          return Padding(
            padding: const EdgeInsets.only(top: 8),
            child: TransferStatusPanel.compactInline(
              snapshot: TransferStatusSnapshot.failed(message: sendError),
              onDismiss: _cropController.clearSendError,
            ),
          );
        }
        return const SizedBox.shrink();
      },
    );
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      key: const ValueKey('smart_crop_studio_screen'),
      backgroundColor: StudioColors.canvas,
      appBar: AppBar(
        title: const Text('Smart Crop & Flick Send'),
        actions: [
          Padding(
            padding: const EdgeInsets.only(right: 12),
            child: FilledButton(
              key: const ValueKey('smart_crop_apply_button'),
              onPressed: () => unawaited(_applyAndClose()),
              child: const Text('Apply'),
            ),
          ),
        ],
      ),
      body: SingleChildScrollView(
        key: const ValueKey('smart_crop_route_scroll'),
        physics: _scrollLocked ? const NeverScrollableScrollPhysics() : null,
        padding: const EdgeInsets.all(16),
        child: SmartCropStudioPanel(
          controller: _cropController,
          onPointerDragStateChanged: _handlePointerDragStateChanged,
          transferStatusWidget: _buildTransferStatus(),
        ),
      ),
    );
  }
}

class _CompactSlider extends StatelessWidget {
  const _CompactSlider({
    this.sliderKey,
    required this.label,
    required this.value,
    required this.min,
    required this.max,
    required this.valueLabel,
    required this.onChanged,
    this.divisions,
  });

  final Key? sliderKey;
  final String label;
  final double value;
  final double min;
  final double max;
  final int? divisions;
  final String valueLabel;
  final ValueChanged<double> onChanged;

  @override
  Widget build(BuildContext context) {
    return Row(
      children: [
        SizedBox(
          width: 82,
          child: Text(
            label,
            style: const TextStyle(
              fontSize: 12,
              fontWeight: FontWeight.w600,
              color: StudioColors.charcoal,
            ),
          ),
        ),
        Expanded(
          child: SliderTheme(
            data: SliderTheme.of(context).copyWith(
              trackHeight: 3,
              thumbShape: const RoundSliderThumbShape(enabledThumbRadius: 7),
              overlayShape: const RoundSliderOverlayShape(overlayRadius: 14),
            ),
            child: Slider(
              key: sliderKey,
              value: value.clamp(min, max),
              min: min,
              max: max,
              divisions: divisions,
              activeColor: StudioColors.terracotta,
              onChanged: onChanged,
            ),
          ),
        ),
        SizedBox(
          width: 44,
          child: Text(
            valueLabel,
            textAlign: TextAlign.end,
            style: const TextStyle(
              fontSize: 11.5,
              color: StudioColors.mutedInk,
            ),
          ),
        ),
      ],
    );
  }
}

String _formatDriveModeLabel(
  frb_ble.DisplayDriveMode mode,
  int panelSchemeWire,
) {
  final raw = mode.name.trim();
  final pretty = raw.isEmpty
      ? 'Mode ${mode.modeIndex}'
      : raw
            .split('_')
            .where((part) => part.isNotEmpty)
            .map((part) => '${part[0].toUpperCase()}${part.substring(1)}')
            .join(' ');
  final suffix = mode.colorSchemeWire != panelSchemeWire
      ? ' (${colorSchemeLabel(mode.colorSchemeWire)})'
      : '';
  return mode.supported ? '$pretty$suffix' : '$pretty$suffix · soon';
}
