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
import '../widgets/transfer_status_panel.dart';
import '../widgets/transfer_status_view.dart';
import 'photo_editor_controller.dart';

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
          summaryMessage:
              'Sent ${payload.frame.width}×${payload.frame.height} to ${payload.device.displayName}',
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
        title: const Text('Smart Crop'),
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
        bottom: const PreferredSize(
          preferredSize: Size.fromHeight(1),
          child: Divider(height: 1),
        ),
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
