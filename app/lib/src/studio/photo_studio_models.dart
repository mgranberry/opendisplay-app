import 'package:flutter/foundation.dart';

import '../gallery/gallery_settings.dart';
import '../mock/studio_mocks.dart';
import '../rust/api.dart' as frb;
import '../widgets/dither_loupe_controller.dart';
import 'smart_crop_models.dart';

/// Active step in the `< 768 px` mobile 2-step Photo Studio flow (`OD-130`).
enum PhotoStudioMobileStep { selectAndRotate, epaperFilter }

/// User-facing color palette selector in the mobile E-Paper Filter step.
enum PhotoStudioColorPalette {
  redAndBlack('Red & Black', 1, 'BWR', '1.2s'),
  classicBw('Classic Black & White', 0, 'Mono', '0.8s'),
  fullColor('Full Color E-Ink', 4, 'Spectra 6', '2.4s');

  const PhotoStudioColorPalette(
    this.label,
    this.colorSchemeWire,
    this.shortLabel,
    this.estimatedRefresh,
  );

  final String label;
  final int colorSchemeWire;
  final String shortLabel;
  final String estimatedRefresh;

  static PhotoStudioColorPalette fromColorSchemeWire(int wire) {
    return switch (wire) {
      0 || 5 || 6 => PhotoStudioColorPalette.classicBw,
      4 || 7 => PhotoStudioColorPalette.fullColor,
      _ => PhotoStudioColorPalette.redAndBlack,
    };
  }
}

/// Mobile 3-way plain-English dither pattern selector (`Smooth`, `Crisp`, `Retro`).
enum PhotoStudioMobileDitherPreset {
  smooth('Smooth', 'stucki'),
  crisp('Crisp (Floyd-Steinberg)', 'floyd_steinberg'),
  retro('Retro', 'ordered');

  const PhotoStudioMobileDitherPreset(this.label, this.algorithmId);

  final String label;
  final String algorithmId;

  static PhotoStudioMobileDitherPreset fromAlgorithm(String id) {
    return switch (id) {
      'stucki' => PhotoStudioMobileDitherPreset.smooth,
      'ordered' => PhotoStudioMobileDitherPreset.retro,
      _ => PhotoStudioMobileDitherPreset.crisp,
    };
  }
}

/// Selectable target panel profile shown in headers, dropdowns, and footer.
@immutable
class PhotoStudioPanelOption {
  const PhotoStudioPanelOption({
    required this.id,
    required this.name,
    required this.panelLabel,
    required this.width,
    required this.height,
    required this.colorSchemeWire,
    required this.batteryPct,
    required this.connected,
    this.paletteName,
    this.renderProfileLabel,
    this.supportsPipe = true,
  });

  factory PhotoStudioPanelOption.fromMock(MockTagProfile tag) {
    final profile = switch (tag.colorSchemeWire) {
      0 => 'Measured 2.9" Mono (1-Bit)',
      4 => 'Measured 7.3" Spectra 6 (OKLab)',
      _ => 'Measured 4.2" BWR (CIE L*a*b*)',
    };
    return PhotoStudioPanelOption(
      id: tag.id,
      name: tag.name,
      panelLabel: tag.panelLabel,
      width: tag.width,
      height: tag.height,
      colorSchemeWire: tag.colorSchemeWire,
      batteryPct: tag.batteryPct,
      connected: tag.connected,
      renderProfileLabel: profile,
    );
  }

  final String id;
  final String name;
  final String panelLabel;
  final int width;
  final int height;
  final int colorSchemeWire;
  final int batteryPct;
  final bool connected;
  final String? paletteName;
  final String? renderProfileLabel;
  final bool supportsPipe;

  String get contextPillLabel => '$name · $panelLabel';
  String get dropdownLabel => '$name ($panelLabel)';

  String get effectiveRenderProfile =>
      renderProfileLabel ??
      switch (colorSchemeWire) {
        0 => 'Measured Mono (1-Bit)',
        4 => 'Measured Spectra 6 (OKLab)',
        _ => 'Measured BWR (CIE L*a*b*)',
      };

  SmartCropTargetDevice toSmartCropTarget({int? colorSchemeOverride}) {
    return SmartCropTargetDevice(
      deviceId: id,
      displayName: name,
      panelWidth: width,
      panelHeight: height,
      colorSchemeWire: colorSchemeOverride ?? colorSchemeWire,
      paletteName: paletteName,
      supportsPipe: supportsPipe,
    );
  }
}

/// Algorithm explorer card descriptor matching the desktop right-column mockup.
@immutable
class PhotoStudioAlgorithmCardSpec {
  const PhotoStudioAlgorithmCardSpec({
    required this.id,
    required this.title,
    required this.shortName,
    required this.description,
  });

  final String id;
  final String title;
  final String shortName;
  final String description;
}

const List<PhotoStudioAlgorithmCardSpec> kPhotoStudioAlgorithmCards = [
  PhotoStudioAlgorithmCardSpec(
    id: 'floyd_steinberg',
    title: 'Floyd-Steinberg (Balanced)',
    shortName: 'Floyd-Steinberg',
    description: 'Default smooth error diffusion, natural gradients',
  ),
  PhotoStudioAlgorithmCardSpec(
    id: 'atkinson',
    title: 'Atkinson (High Contrast)',
    shortName: 'Atkinson',
    description: 'Sharp details, clean edges, great for text & lines',
  ),
  PhotoStudioAlgorithmCardSpec(
    id: 'ordered',
    title: 'Bayer 4x4 Ordered',
    shortName: 'Bayer 4x4',
    description: 'Retro halftone pattern, fast transfer, high legibility',
  ),
  PhotoStudioAlgorithmCardSpec(
    id: 'stucki',
    title: 'Stucki (Ultra Smooth)',
    shortName: 'Stucki',
    description: 'Reduced grain, best for portrait faces',
  ),
  PhotoStudioAlgorithmCardSpec(
    id: 'burkes',
    title: 'Error Diffusion (Sharp 1-Bit)',
    shortName: 'Error Diffusion',
    description: 'Pure black/white high-frequency detail',
  ),
];

/// Available measured panel color profiles in the desktop center toolbar.
const List<String> kPhotoStudioRenderProfiles = [
  'Measured 4.2" BWR (CIE L*a*b*)',
  'Measured 7.3" Spectra 6 (OKLab)',
  'Measured 2.9" Mono (1-Bit)',
];

/// Immutable workbench tone/adjustment state shared across mobile and desktop.
@immutable
class PhotoStudioAdjustments {
  const PhotoStudioAdjustments({
    this.contrastPct = 72,
    this.gammaMidtones = 1.15,
    this.shadowBoostPct = 48,
    this.blackLevelClipPct = 15,
    this.redAccentPct = 62,
  });

  /// `0..100` (`50` is neutral `1.0` contrast).
  final int contrastPct;

  /// `0.50..2.00` (`1.00` is neutral exposure/lightness).
  final double gammaMidtones;

  /// `0..100` (mapped to `toneMapKnee` `0.0..1.0` and mobile sharpening).
  final int shadowBoostPct;

  /// `0..50` (deep shadow clip percentage, folded into contrast boost).
  final int blackLevelClipPct;

  /// `0..100` (mapped to `saturation` `0.0..2.0` for red/color accent pop).
  final int redAccentPct;

  /// Mobile `Lightness` readout (`0..100%`) derived from [gammaMidtones].
  int get lightnessPct =>
      (((gammaMidtones - 0.5) / 1.5) * 100.0).round().clamp(0, 100);

  /// Mobile `Detail Sharpening` readout (`0..100%`) derived from [shadowBoostPct].
  int get detailSharpeningPct => shadowBoostPct.clamp(0, 100);

  /// Projects UI adjustments into Rust-bound [DitherLoupeParams].
  DitherLoupeParams toDitherLoupeParams({
    required String algorithm,
    required int rotationDeg,
    required String fitMode,
    bool autoContrast = false,
  }) {
    final baseContrast = 0.5 + (contrastPct.clamp(0, 100) / 100.0) * 1.5;
    final clipBoost = (blackLevelClipPct.clamp(0, 50) / 50.0) * 0.18;
    final contrast = (baseContrast + clipBoost).clamp(
      DitherLoupeParams.minContrast,
      DitherLoupeParams.maxContrast,
    );
    final exposure = (0.5 + ((gammaMidtones - 0.5) / 1.5) * 1.0).clamp(
      DitherLoupeParams.minExposure,
      DitherLoupeParams.maxExposure,
    );
    final saturation = ((redAccentPct.clamp(0, 100) / 100.0) * 2.0).clamp(
      DitherLoupeParams.minSaturation,
      DitherLoupeParams.maxSaturation,
    );
    final knee = (shadowBoostPct.clamp(0, 100) / 100.0).clamp(
      DitherLoupeParams.minToneMapKnee,
      DitherLoupeParams.maxToneMapKnee,
    );

    return DitherLoupeParams(
      exposure: exposure,
      contrast: contrast,
      saturation: saturation,
      toneMapKnee: knee,
      algorithm: algorithm,
      autoContrast: autoContrast,
      rotationDeg: rotationDeg,
      fitMode: fitMode,
    );
  }

  /// Exports current workbench settings into `OD-150` [ImageRenderOverrides]
  /// so gallery persistence & playlists reuse the exact same settings model.
  ImageRenderOverrides toGalleryOverrides({
    required String algorithm,
    required SmartCropTransformState transform,
  }) {
    final loupe = toDitherLoupeParams(
      algorithm: algorithm,
      rotationDeg: transform.rotationDeg.round(),
      fitMode: transform.fitMode.wireName,
    );
    return ImageRenderOverrides(
      fitMode: transform.fitMode.wireName,
      rotationDeg: transform.rotationDeg.round(),
      crop: CropRect(
        left: transform.cropRect.x.clamp(0.0, 1.0),
        top: transform.cropRect.y.clamp(0.0, 1.0),
        width: transform.cropRect.width.clamp(0.01, 1.0),
        height: transform.cropRect.height.clamp(0.01, 1.0),
      ),
      algorithm: algorithm,
      contrast: loupe.contrast,
      exposure: loupe.exposure,
      saturation: loupe.saturation,
      toneMapKnee: loupe.toneMapKnee,
    );
  }

  PhotoStudioAdjustments copyWith({
    int? contrastPct,
    double? gammaMidtones,
    int? shadowBoostPct,
    int? blackLevelClipPct,
    int? redAccentPct,
  }) {
    return PhotoStudioAdjustments(
      contrastPct: (contrastPct ?? this.contrastPct).clamp(0, 100),
      gammaMidtones: (gammaMidtones ?? this.gammaMidtones).clamp(0.50, 2.00),
      shadowBoostPct: (shadowBoostPct ?? this.shadowBoostPct).clamp(0, 100),
      blackLevelClipPct: (blackLevelClipPct ?? this.blackLevelClipPct).clamp(
        0,
        50,
      ),
      redAccentPct: (redAccentPct ?? this.redAccentPct).clamp(0, 100),
    );
  }

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is PhotoStudioAdjustments &&
          contrastPct == other.contrastPct &&
          (gammaMidtones - other.gammaMidtones).abs() < 1e-4 &&
          shadowBoostPct == other.shadowBoostPct &&
          blackLevelClipPct == other.blackLevelClipPct &&
          redAccentPct == other.redAccentPct;

  @override
  int get hashCode => Object.hash(
    contrastPct,
    (gammaMidtones * 100).round(),
    shadowBoostPct,
    blackLevelClipPct,
    redAccentPct,
  );
}

/// Photo item displayed in the mobile Gallery quick-picker strip and loaded
/// into the workbench.
@immutable
class PhotoStudioSampleAsset {
  const PhotoStudioSampleAsset({
    required this.id,
    required this.title,
    required this.subtitle,
    required this.width,
    required this.height,
    required this.rgba,
    required this.accentColorValue,
    this.recommendedAlgorithm = 'floyd_steinberg',
  });

  final String id;
  final String title;
  final String subtitle;
  final int width;
  final int height;
  final Uint8List rgba;
  final int accentColorValue;
  final String recommendedAlgorithm;
}

/// Request handed to an external send handler (no BLE sessions in workbench).
@immutable
class PhotoStudioSendRequest {
  const PhotoStudioSendRequest({
    required this.panel,
    required this.palette,
    required this.algorithm,
    required this.adjustments,
    required this.overlayHeaderEnabled,
    required this.renderedFrame,
    required this.loupeResponse,
    required this.galleryOverrides,
  });

  final PhotoStudioPanelOption panel;
  final PhotoStudioColorPalette palette;
  final String algorithm;
  final PhotoStudioAdjustments adjustments;
  final bool overlayHeaderEnabled;
  final SmartCropRenderedFrame? renderedFrame;
  final frb.PreviewResponse? loupeResponse;
  final ImageRenderOverrides galleryOverrides;
}

/// Result returned by an external send callback.
@immutable
class PhotoStudioSendResult {
  const PhotoStudioSendResult({required this.summaryMessage});

  final String summaryMessage;
}

/// Request handed to an external preset persistence callback.
@immutable
class PhotoStudioSavePresetRequest {
  const PhotoStudioSavePresetRequest({
    required this.presetName,
    required this.panel,
    required this.palette,
    required this.algorithm,
    required this.adjustments,
    required this.galleryOverrides,
  });

  final String presetName;
  final PhotoStudioPanelOption panel;
  final PhotoStudioColorPalette palette;
  final String algorithm;
  final PhotoStudioAdjustments adjustments;
  final ImageRenderOverrides galleryOverrides;
}

typedef PhotoStudioSendCallback =
    Future<PhotoStudioSendResult> Function(PhotoStudioSendRequest request);

typedef PhotoStudioSavePresetCallback =
    Future<void> Function(PhotoStudioSavePresetRequest request);
