// ignore_for_file: deprecated_member_use
import 'dart:ui' as ui;

import '../android/mirror_dispatcher.dart';
import '../android/widget_layout_composer.dart';
import '../ble/universal_ble_adapter.dart';
import '../intake/image_intake.dart';
import '../rust/api.dart' as frb;
import '../widgets/studio_primitives.dart';
import 'last_sent_preview_store.dart';
import 'preview_image_cache.dart';

typedef ResolvedBleTarget = ({int width, int height, int colorSchemeWire});

/// Resolves the active BLE/LAN target's panel geometry and color scheme from
/// cached device config or the latest matching transfer report.
ResolvedBleTarget? resolveStudioBleTarget(BleBridgeController ble) {
  final cfg = ble.selectedTagConfig;
  if (cfg != null && cfg.panelWidth > 0 && cfg.panelHeight > 0) {
    return (
      width: cfg.panelWidth,
      height: cfg.panelHeight,
      colorSchemeWire: cfg.colorSchemeWire,
    );
  }
  final report = ble.lastReport;
  final selectedKey = ble.selectedTag?.deviceKey;
  if (report != null &&
      report.panelWidth > 0 &&
      report.panelHeight > 0 &&
      (selectedKey == null || report.deviceKey == selectedKey)) {
    return (
      width: report.panelWidth,
      height: report.panelHeight,
      colorSchemeWire: report.colorSchemeWire,
    );
  }
  return null;
}

/// Resolves target dimensions for Android mirroring with fallback defaults.
({int width, int height}) resolveActiveMirrorDimensions(
  BleBridgeController ble,
) {
  final target = resolveStudioBleTarget(ble);
  if (target != null && target.width > 0 && target.height > 0) {
    return (width: target.width, height: target.height);
  }
  return (
    width: MirrorRenderProfile.fallbackWidth,
    height: MirrorRenderProfile.fallbackHeight,
  );
}

/// Resolves physical + pixel [DisplayMetricsSpec] for the active display.
DisplayMetricsSpec resolveActiveDisplayMetrics(BleBridgeController ble) {
  final cfg = ble.selectedTagConfig;
  final dims = resolveActiveMirrorDimensions(ble);
  return DisplayMetricsSpec(
    panelWidth: dims.width,
    panelHeight: dims.height,
    activeWidthMm: cfg?.activeWidthMm ?? 0,
    activeHeightMm: cfg?.activeHeightMm ?? 0,
    screenDiagonalTenthsInch: cfg?.screenDiagonalTenthsInch ?? 0,
  );
}

/// Dispatches the currently selected intake photo to the active tag and records
/// the hot preview in [lastSentStore] when the transfer completes.
Future<bool> dispatchStudioSendToSelectedTag({
  required BleBridgeController ble,
  required ImageIntakeController intake,
  required PreviewImageSlot blePreviewSlot,
  required LastSentPreviewStore lastSentStore,
  required int colorModeWire,
  required int? selectedDriveMode,
  String trigger = 'foreground',
  String refreshModeOverride = 'full',
}) async {
  final photo = intake.selectedBytes;
  final tag = ble.selectedTag;
  if (photo == null || tag == null) return false;

  final request = PreparedStudioSendRequest(
    deviceKey: tag.deviceKey,
    encodedImage: photo,
    refreshMode: refreshModeOverride,
    algorithm: intake.algorithm,
    colorSchemeWire: colorModeWire,
    driveMode: selectedDriveMode,
    rotationDeg: intake.rotationDeg,
    fitMode: intake.fitMode,
    contrast: intake.contrast,
    exposure: intake.exposure,
    saturation: intake.saturation,
    toneMapKnee: intake.toneMapKnee,
    autoContrast: intake.autoContrast,
    trigger: trigger,
  );
  final currentPreview = intake.preview;
  final matchingPreview =
      (currentPreview != null &&
          currentPreview.generation == intake.previewGeneration)
      ? currentPreview
      : null;
  final matchingImage =
      (matchingPreview != null &&
          blePreviewSlot.generation == matchingPreview.generation)
      ? blePreviewSlot.image?.clone()
      : null;

  return _sendPreparedRequest(
    ble: ble,
    lastSentStore: lastSentStore,
    request: request,
    capturedPreview: matchingPreview,
    capturedImage: matchingImage,
    fallbackTarget: resolveStudioBleTarget(ble),
  );
}

Future<bool> _sendPreparedRequest({
  required BleBridgeController ble,
  required LastSentPreviewStore lastSentStore,
  required PreparedStudioSendRequest request,
  frb.PreviewResponse? capturedPreview,
  ui.Image? capturedImage,
  ResolvedBleTarget? fallbackTarget,
}) async {
  try {
    final report = await ble.sendTestPattern(
      deviceKeyOverride: request.deviceKey,
      refreshMode: request.refreshMode,
      algorithm: request.algorithm,
      colorSchemeWire: request.colorSchemeWire,
      driveMode: request.driveMode,
      encodedImage: request.encodedImage,
      rotationDeg: request.rotationDeg,
      fitMode: request.fitMode,
      contrast: request.contrast,
      exposure: request.exposure,
      saturation: request.saturation,
      toneMapKnee: request.toneMapKnee,
      autoContrast: request.autoContrast,
      trigger: request.trigger,
    );
    final completed = report != null && report.outcome == 'completed';
    if (completed) {
      await lastSentStore.recordSent(
        deviceKey: request.deviceKey,
        width:
            capturedPreview?.width ??
            (report.panelWidth > 0
                ? report.panelWidth
                : fallbackTarget?.width ?? 800),
        height:
            capturedPreview?.height ??
            (report.panelHeight > 0
                ? report.panelHeight
                : fallbackTarget?.height ?? 480),
        colorSchemeWire:
            capturedPreview?.colorSchemeWire ?? report.colorSchemeWire,
        algorithm: request.algorithm,
        paletteId:
            capturedPreview?.paletteId ??
            colorSchemeLabel(report.colorSchemeWire),
        fingerprintHex: capturedPreview?.fingerprintHex ?? '',
        previewRgba: capturedPreview?.previewRgba,
        decodedImage: capturedImage,
      );
    } else {
      capturedImage?.dispose();
    }
    return completed;
  } catch (_) {
    capturedImage?.dispose();
    return false;
  }
}
