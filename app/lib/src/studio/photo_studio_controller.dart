// ignore_for_file: prefer_initializing_formals
import 'dart:async';
import 'dart:math' as math;
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';

import '../bridge/studio_bridge.dart';
import '../gallery/gallery_settings.dart';
import '../mock/studio_mocks.dart';
import '../rust/api.dart' as frb;
import '../shell/preview_image_cache.dart';
import '../widgets/dither_loupe_controller.dart';
import 'smart_crop_controller.dart';
import 'smart_crop_engine.dart';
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

/// Generates deterministic offline sample RGBA8888 photos matching
/// [kMockSamplePhotos] so mock mode and widget tests render rich previews
/// without asset-bundle I/O.
List<PhotoStudioSampleAsset> buildDefaultStudioSampleAssets({
  int width = 96,
  int height = 72,
}) {
  Uint8List makePortrait() {
    final buf = Uint8List(width * height * 4);
    for (var y = 0; y < height; y++) {
      for (var x = 0; x < width; x++) {
        final nx = x / width;
        final ny = y / height;
        // Warm outdoor bokeh background + centered portrait subject + red scarf.
        final dx = nx - 0.5;
        final dy = ny - 0.55;
        final dist = math.sqrt(dx * dx + dy * dy);
        int r, g, b;
        if (dist < 0.24 && ny > 0.52 && ny < 0.78) {
          // Terracotta/crimson accent band (dog bandana / plaid shirt).
          r = 198;
          g = 52;
          b = 44;
        } else if (dist < 0.34) {
          // Warm golden subject tones.
          r = (224 - dist * 120).round().clamp(0, 255);
          g = (182 - dist * 130).round().clamp(0, 255);
          b = (138 - dist * 140).round().clamp(0, 255);
        } else {
          // Soft foliage gradient.
          r = (140 + (1 - ny) * 70 + math.sin(nx * 9) * 18).round().clamp(
            0,
            255,
          );
          g = (132 + (1 - ny) * 65 + math.cos(ny * 7) * 16).round().clamp(
            0,
            255,
          );
          b = (102 + (1 - ny) * 55).round().clamp(0, 255);
        }
        final i = (y * width + x) * 4;
        buf[i] = r;
        buf[i + 1] = g;
        buf[i + 2] = b;
        buf[i + 3] = 255;
      }
    }
    return buf;
  }

  Uint8List makeMountainDusk() {
    final buf = Uint8List(width * height * 4);
    for (var y = 0; y < height; y++) {
      for (var x = 0; x < width; x++) {
        final nx = x / width;
        final ny = y / height;
        final ridge = 0.52 + 0.14 * math.sin(nx * 6.5) - 0.08 * math.cos(nx * 13);
        int r, g, b;
        if (ny < ridge) {
          // Warm sunset sky.
          r = (232 - ny * 70).round().clamp(0, 255);
          g = (150 - ny * 90).round().clamp(0, 255);
          b = (118 + ny * 60).round().clamp(0, 255);
        } else {
          // Deep mountain silhouette.
          r = (48 + (ny - ridge) * 40).round().clamp(0, 255);
          g = (52 + (ny - ridge) * 35).round().clamp(0, 255);
          b = (64 + (ny - ridge) * 45).round().clamp(0, 255);
        }
        final i = (y * width + x) * 4;
        buf[i] = r;
        buf[i + 1] = g;
        buf[i + 2] = b;
        buf[i + 3] = 255;
      }
    }
    return buf;
  }

  Uint8List makeBotanical() {
    final buf = Uint8List(width * height * 4);
    for (var y = 0; y < height; y++) {
      for (var x = 0; x < width; x++) {
        final nx = x / width;
        final ny = y / height;
        final stem = (nx - 0.5).abs() < 0.025 && ny > 0.18 && ny < 0.88;
        final leaf =
            ((nx - 0.5).abs() < 0.28 * math.sin(ny * math.pi)) &&
            ((y ~/ 6 + x ~/ 6) % 2 == 0);
        int r, g, b;
        if (stem) {
          r = 40;
          g = 72;
          b = 46;
        } else if (leaf) {
          r = 68;
          g = 114;
          b = 74;
        } else {
          r = 242;
          g = 238;
          b = 228;
        }
        final i = (y * width + x) * 4;
        buf[i] = r;
        buf[i + 1] = g;
        buf[i + 2] = b;
        buf[i + 3] = 255;
      }
    }
    return buf;
  }

  Uint8List makeSketch() {
    final buf = Uint8List(width * height * 4);
    for (var y = 0; y < height; y++) {
      for (var x = 0; x < width; x++) {
        final diag = ((x + y) % 10 == 0) || ((x - y).abs() % 14 == 0);
        final border = x < 6 || x >= width - 6 || y < 6 || y >= height - 6;
        final v = (diag || border) ? 34 : 244;
        final i = (y * width + x) * 4;
        buf[i] = v;
        buf[i + 1] = v;
        buf[i + 2] = (v - 4).clamp(0, 255);
        buf[i + 3] = 255;
      }
    }
    return buf;
  }

  final generators = [
    (makePortrait(), 0xFFC46A3B),
    (makeMountainDusk(), 0xFF9E5834),
    (makeBotanical(), 0xFF3E6B48),
    (makeSketch(), 0xFF1F1D1A),
  ];

  return [
    for (var i = 0; i < kMockSamplePhotos.length; i++)
      PhotoStudioSampleAsset(
        id: kMockSamplePhotos[i].id,
        title: kMockSamplePhotos[i].title,
        subtitle: kMockSamplePhotos[i].subtitle,
        width: width,
        height: height,
        rgba: generators[i].$1,
        accentColorValue: generators[i].$2,
        recommendedAlgorithm: kMockSamplePhotos[i].recommendedAlgorithm,
      ),
  ];
}

/// Deterministic offline fallback renderer used when no Rust FFI bridge is
/// provided (e.g., widget tests or pure-UI previews). Produces a quantized
/// e-paper RGBA preview matching the requested algorithm & color scheme.
Future<frb.PreviewResponse> defaultOfflinePhotoStudioRenderer(
  frb.PreviewRequest req,
) async {
  final w = req.width;
  final h = req.height;
  final out = Uint8List(w * h * 4);
  final canonical = Uint8List(w * h);
  final src = req.rgba;
  final exposure = req.exposure;
  final contrast = req.contrast;
  final saturation = req.saturation;
  final isOrdered = req.algorithm == 'ordered';
  final isAtkinson = req.algorithm == 'atkinson';
  final isStucki = req.algorithm == 'stucki';
  final isBurkes = req.algorithm == 'burkes';
  final isMono =
      req.colorSchemeWire == 0 ||
      req.colorSchemeWire == 5 ||
      req.colorSchemeWire == 6;

  const bayer4 = <int>[
    0, 8, 2, 10,
    12, 4, 14, 6,
    3, 11, 1, 9,
    15, 7, 13, 5,
  ];

  for (var y = 0; y < h; y++) {
    for (var x = 0; x < w; x++) {
      final idx = (y * w + x) * 4;
      final r0 = idx < src.length ? src[idx] : 232;
      final g0 = idx + 1 < src.length ? src[idx + 1] : 230;
      final b0 = idx + 2 < src.length ? src[idx + 2] : 223;

      final lumRaw = (0.299 * r0 + 0.587 * g0 + 0.114 * b0) / 255.0;
      final knee = req.toneMapKnee ?? 0.0;
      final lumAdj =
          (((lumRaw * exposure - 0.5) * contrast + 0.5) + knee * 0.08)
              .clamp(0.0, 1.0);

      final threshold = isOrdered
          ? (bayer4[(y & 3) * 4 + (x & 3)] + 0.5) / 16.0
          : isAtkinson
          ? 0.54
          : isStucki
          ? 0.46
          : isBurkes
          ? 0.50
          : 0.48;

      final redDominance = ((r0 - math.max(g0, b0)) / 255.0) * saturation;

      int rOut, gOut, bOut, cIdx;
      if (!isMono && redDominance > 0.28) {
        rOut = 186;
        gOut = 48;
        bOut = 42;
        cIdx = 2;
      } else if (lumAdj < threshold) {
        rOut = 32;
        gOut = 30;
        bOut = 28;
        cIdx = 0;
      } else {
        rOut = 232;
        gOut = 230;
        bOut = 223;
        cIdx = 1;
      }

      out[idx] = rOut;
      out[idx + 1] = gOut;
      out[idx + 2] = bOut;
      out[idx + 3] = 255;
      canonical[y * w + x] = cIdx;
    }
  }

  return frb.PreviewResponse(
    generation: req.generation,
    width: w,
    height: h,
    paletteId: req.paletteName ?? 'offline-${req.colorSchemeWire}',
    previewRgba: out,
    canonicalPixels: canonical,
    fingerprintHex: 'offline-${req.generation}-${req.algorithm}',
    colorSchemeWire: req.colorSchemeWire,
  );
}

/// Single authoritative owner for the Photo Studio workbench (`OD-130`).
///
/// Composes [SmartCropController] (`OD-56`) and [DitherLoupeController] (`OD-48`)
/// without duplicating crop or dither logic, debounces rapid slider/dial edits
/// (~50 ms) with monotonic stale-render cancellation, renders live mini-dithered
/// algorithm thumbnails, and delegates tag sends & preset saves through injected
/// callbacks (no BLE sessions or background timers in the workbench).
class PhotoStudioController extends ChangeNotifier {
  PhotoStudioController({
    List<PhotoStudioPanelOption>? panels,
    List<PhotoStudioSampleAsset>? sampleAssets,
    PhotoStudioAdjustments initialAdjustments = const PhotoStudioAdjustments(),
    String initialAlgorithm = 'floyd_steinberg',
    bool initialSplitComparison = false,
    Duration debounce = const Duration(milliseconds: 50),
    StudioBridge? bridge,
    RgbaPreviewRenderer? renderRgba,
    RgbaPreviewDecoder? imageDecoder,
    this.onSendToTag,
    this.onSavePreset,
    this.onImportPhoto,
    this.onBrowseGallery,
    this.onShowAllGallery,
    bool autoLoadInitialSample = true,
  }) : _panels = (panels != null && panels.isNotEmpty)
           ? List<PhotoStudioPanelOption>.unmodifiable(panels)
           : List<PhotoStudioPanelOption>.unmodifiable(
               kMockTags.map(PhotoStudioPanelOption.fromMock),
             ),
       _sampleAssets = (sampleAssets != null && sampleAssets.isNotEmpty)
           ? List<PhotoStudioSampleAsset>.unmodifiable(sampleAssets)
           : List<PhotoStudioSampleAsset>.unmodifiable(
               buildDefaultStudioSampleAssets(),
             ),
       _adjustments = initialAdjustments,
       _debounce = debounce,
       _renderRgba =
           renderRgba ??
           (bridge != null
               ? bridge.renderPreviewRgba
               : defaultOfflinePhotoStudioRenderer),
       _imageDecoder = imageDecoder ?? _defaultRgbaDecode {
    final active = _panels.first;
    _selectedPanelId = active.id;
    _palette = PhotoStudioColorPalette.fromColorSchemeWire(
      active.colorSchemeWire,
    );
    _renderProfile = active.effectiveRenderProfile;
    _selectedSampleId = _sampleAssets.first.id;

    final initialLoupeParams = _adjustments.toDitherLoupeParams(
      algorithm: initialAlgorithm,
      rotationDeg: 0,
      fitMode: SmartCropFitMode.cover.wireName,
    );

    smartCrop = SmartCropController(
      initialDevice: active.toSmartCropTarget(
        colorSchemeOverride: _palette.colorSchemeWire,
      ),
      algorithm: initialAlgorithm,
      exposure: initialLoupeParams.exposure,
      contrast: initialLoupeParams.contrast,
      saturation: initialLoupeParams.saturation,
      toneMapKnee: initialLoupeParams.toneMapKnee,
      renderRgba: _renderRgba,
      imageDecoder: _imageDecoder,
    );

    loupe = DitherLoupeController(
      panelWidth: active.width,
      panelHeight: active.height,
      colorSchemeWire: _palette.colorSchemeWire,
      paletteName: active.paletteName,
      initialParams: initialLoupeParams,
      initialSplitComparison: initialSplitComparison,
      debounce: _debounce,
      renderRgba: _renderRgba,
      imageDecoder: _imageDecoder,
    );

    for (final spec in kPhotoStudioAlgorithmCards) {
      _algoThumbSlots[spec.id] = PreviewImageSlot(
        onUpdated: _safeNotify,
        decoder: _imageDecoder,
      );
    }

    smartCrop.addListener(_onSmartCropChanged);
    loupe.addListener(_onLoupeChanged);

    if (autoLoadInitialSample && _sampleAssets.isNotEmpty) {
      unawaited(selectSampleAsset(_sampleAssets.first.id));
    }
  }

  static void _defaultRgbaDecode(
    Uint8List pixels,
    int width,
    int height,
    void Function(ui.Image image) onDecoded,
  ) {
    ui.decodeImageFromPixels(
      pixels,
      width,
      height,
      ui.PixelFormat.rgba8888,
      onDecoded,
    );
  }

  static const int _thumbWidth = 64;
  static const int _thumbHeight = 48;

  final List<PhotoStudioPanelOption> _panels;
  final List<PhotoStudioSampleAsset> _sampleAssets;
  final Duration _debounce;
  final RgbaPreviewRenderer _renderRgba;
  final RgbaPreviewDecoder _imageDecoder;

  final PhotoStudioSendCallback? onSendToTag;
  final PhotoStudioSavePresetCallback? onSavePreset;
  final VoidCallback? onImportPhoto;
  final VoidCallback? onBrowseGallery;
  final VoidCallback? onShowAllGallery;

  late final SmartCropController smartCrop;
  late final DitherLoupeController loupe;

  final Map<String, PreviewImageSlot> _algoThumbSlots = {};
  final Map<String, BigInt> _algoThumbGens = {};
  BigInt _thumbBatchGeneration = BigInt.zero;

  PhotoStudioMobileStep _mobileStep = PhotoStudioMobileStep.selectAndRotate;
  late String _selectedPanelId;
  late PhotoStudioColorPalette _palette;
  late String _renderProfile;
  late String _selectedSampleId;
  PhotoStudioAdjustments _adjustments;

  bool _overlaySectionExpanded = true;
  bool _overlayHeaderEnabled = false;
  bool _sending = false;
  String? _lastSendSummary;
  String? _sendError;
  String? _lastPresetSaved;

  Timer? _dialDebounceTimer;
  Timer? _cropSyncTimer;
  int _cropSyncGeneration = 0;
  int _lastSyncedCropFrameGen = -1;
  double _pendingDialAngleDeg = 0.0;
  bool _hasPendingDialAngle = false;
  bool _disposed = false;

  bool get isDisposed => _disposed;
  Duration get debounce => _debounce;
  List<PhotoStudioPanelOption> get panels => _panels;
  List<PhotoStudioSampleAsset> get sampleAssets => _sampleAssets;

  PhotoStudioMobileStep get mobileStep => _mobileStep;
  PhotoStudioPanelOption get selectedPanel => _panels.firstWhere(
    (p) => p.id == _selectedPanelId,
    orElse: () => _panels.first,
  );
  PhotoStudioColorPalette get palette => _palette;
  String get renderProfile => _renderProfile;
  String get selectedSampleId => _selectedSampleId;
  PhotoStudioSampleAsset get selectedSample => _sampleAssets.firstWhere(
    (s) => s.id == _selectedSampleId,
    orElse: () => _sampleAssets.first,
  );
  PhotoStudioAdjustments get adjustments => _adjustments;
  String get selectedAlgorithm => loupe.params.algorithm;
  bool get autoContrast => loupe.params.autoContrast;
  PhotoStudioMobileDitherPreset get mobileDitherPreset =>
      PhotoStudioMobileDitherPreset.fromAlgorithm(selectedAlgorithm);

  double get displayedRotationDeg =>
      _hasPendingDialAngle ? _pendingDialAngleDeg : smartCrop.transform.rotationDeg;

  bool get overlaySectionExpanded => _overlaySectionExpanded;
  bool get overlayHeaderEnabled => _overlayHeaderEnabled;
  bool get isSending => _sending;
  String? get lastSendSummary => _lastSendSummary;
  String? get sendError => _sendError;
  String? get lastPresetSaved => _lastPresetSaved;

  String get defaultPresetName => _palette == PhotoStudioColorPalette.redAndBlack
      ? 'Family Red-Black'
      : _palette == PhotoStudioColorPalette.classicBw
      ? 'Classic Crisp Mono'
      : 'Full Color Gallery';

  PhotoStudioAlgorithmCardSpec get selectedAlgorithmSpec =>
      kPhotoStudioAlgorithmCards.firstWhere(
        (c) => c.id == selectedAlgorithm,
        orElse: () => kPhotoStudioAlgorithmCards.first,
      );

  ui.Image? algorithmThumbnail(String algorithmId) =>
      _algoThumbSlots[algorithmId]?.image;

  void _onSmartCropChanged() {
    if (_disposed) return;
    final frame = smartCrop.renderedFrame;
    if (frame != null && frame.generation != _lastSyncedCropFrameGen) {
      _lastSyncedCropFrameGen = frame.generation;
      _scheduleCropToLoupeSync(frame, immediate: false);
    }
    _safeNotify();
  }

  void _onLoupeChanged() {
    if (_disposed) return;
    _safeNotify();
  }

  void setMobileStep(PhotoStudioMobileStep step) {
    if (_disposed || _mobileStep == step) return;
    _mobileStep = step;
    _safeNotify();
  }

  void goToEpaperFilterStep() => setMobileStep(PhotoStudioMobileStep.epaperFilter);

  void goToSelectAndRotateStep() =>
      setMobileStep(PhotoStudioMobileStep.selectAndRotate);

  /// Select one of the gallery quick-picker sample photos and render previews.
  Future<void> selectSampleAsset(String sampleId) async {
    if (_disposed) return;
    final asset = _sampleAssets.firstWhere(
      (s) => s.id == sampleId,
      orElse: () => _sampleAssets.first,
    );
    _selectedSampleId = asset.id;
    _lastSendSummary = null;
    _sendError = null;
    _safeNotify();

    await loadSourceRgba(
      width: asset.width,
      height: asset.height,
      rgba: asset.rgba,
    );
  }

  /// Load an arbitrary RGBA8888 photo (e.g., from gallery/picker import).
  Future<void> loadSourceRgba({
    required int width,
    required int height,
    required Uint8List rgba,
    int exifOrientation = 1,
  }) async {
    if (_disposed) return;
    await smartCrop.loadSourceRgba(
      width: width,
      height: height,
      rgba: rgba,
      exifOrientation: exifOrientation,
    );
    final frame = smartCrop.renderedFrame;
    if (frame != null) {
      _lastSyncedCropFrameGen = frame.generation;
      await _syncFrameToLoupeNow(frame);
    }
  }

  Future<void> selectPanel(String panelId) async {
    if (_disposed || _selectedPanelId == panelId) return;
    final next = _panels.firstWhere(
      (p) => p.id == panelId,
      orElse: () => _panels.first,
    );
    _selectedPanelId = next.id;
    _palette = PhotoStudioColorPalette.fromColorSchemeWire(next.colorSchemeWire);
    _renderProfile = next.effectiveRenderProfile;
    _safeNotify();

    await smartCrop.setTargetDevice(
      next.toSmartCropTarget(colorSchemeOverride: _palette.colorSchemeWire),
    );
    final frame = smartCrop.renderedFrame;
    if (frame != null) {
      _lastSyncedCropFrameGen = frame.generation;
      await _syncFrameToLoupeNow(frame);
    } else {
      await loupe.setTarget(
        panelWidth: next.width,
        panelHeight: next.height,
        colorSchemeWire: _palette.colorSchemeWire,
        paletteName: next.paletteName,
      );
    }
  }

  Future<void> setPalette(PhotoStudioColorPalette nextPalette) async {
    if (_disposed || _palette == nextPalette) return;
    _palette = nextPalette;
    _safeNotify();

    final panel = selectedPanel;
    await smartCrop.setTargetDevice(
      panel.toSmartCropTarget(colorSchemeOverride: _palette.colorSchemeWire),
    );
    final frame = smartCrop.renderedFrame;
    if (frame != null) {
      _lastSyncedCropFrameGen = frame.generation;
      await _syncFrameToLoupeNow(frame);
    } else {
      await loupe.setTarget(
        panelWidth: panel.width,
        panelHeight: panel.height,
        colorSchemeWire: _palette.colorSchemeWire,
        paletteName: panel.paletteName,
      );
    }
  }

  void setRenderProfile(String profile) {
    if (_disposed || _renderProfile == profile) return;
    _renderProfile = profile;
    if (profile.contains('Mono')) {
      unawaited(setPalette(PhotoStudioColorPalette.classicBw));
    } else if (profile.contains('Spectra')) {
      unawaited(setPalette(PhotoStudioColorPalette.fullColor));
    } else {
      unawaited(setPalette(PhotoStudioColorPalette.redAndBlack));
    }
    _safeNotify();
  }

  /// Debounced radial dial update (~50 ms) so rapid dragging stays smooth and
  /// cancels stale in-flight renders.
  void setRadialRotationDebounced(double degrees) {
    if (_disposed) return;
    final clamped = degrees.clamp(
      SmartCropTransformState.minRotationDeg,
      SmartCropTransformState.maxRotationDeg,
    );
    _pendingDialAngleDeg = clamped;
    _hasPendingDialAngle = true;
    _dialDebounceTimer?.cancel();
    _safeNotify();

    if (_debounce <= Duration.zero) {
      _hasPendingDialAngle = false;
      unawaited(smartCrop.setRotationDeg(clamped));
      return;
    }

    _dialDebounceTimer = Timer(_debounce, () {
      if (_disposed) return;
      final target = _pendingDialAngleDeg;
      _hasPendingDialAngle = false;
      unawaited(smartCrop.setRotationDeg(target));
    });
  }

  Future<void> rotateBy90({bool clockwise = true}) async {
    _dialDebounceTimer?.cancel();
    _hasPendingDialAngle = false;
    await smartCrop.rotateBy90(clockwise: clockwise);
  }

  Future<void> rotate180() async {
    _dialDebounceTimer?.cancel();
    _hasPendingDialAngle = false;
    await smartCrop.rotate180();
  }

  Future<void> straighten() async {
    _dialDebounceTimer?.cancel();
    _hasPendingDialAngle = false;
    await smartCrop.straighten();
  }

  /// Update any subset of tone/adjustment sliders. Routes through
  /// [DitherLoupeController] with 50 ms debounce and monotonic generation
  /// fencing so stale in-flight renders are dropped.
  Future<void> updateAdjustments(
    PhotoStudioAdjustments next, {
    bool immediate = false,
  }) async {
    if (_disposed || next == _adjustments) return;
    _adjustments = next;
    _safeNotify();

    final params = _adjustments.toDitherLoupeParams(
      algorithm: selectedAlgorithm,
      rotationDeg: smartCrop.transform.rotationDeg.round(),
      fitMode: smartCrop.transform.fitMode.wireName,
      autoContrast: loupe.params.autoContrast,
    );
    await loupe.updateParams(params, immediate: immediate);
    _scheduleThumbnailRefresh();
  }

  Future<void> setAutoContrast(bool enabled) async {
    if (_disposed || loupe.params.autoContrast == enabled) return;
    await loupe.setAutoContrast(enabled);
    _scheduleThumbnailRefresh();
    _safeNotify();
  }

  Future<void> setContrastPct(int pct) =>
      updateAdjustments(_adjustments.copyWith(contrastPct: pct));

  Future<void> setGammaMidtones(double gamma) =>
      updateAdjustments(_adjustments.copyWith(gammaMidtones: gamma));

  Future<void> setLightnessPct(int pct) {
    final gamma = 0.5 + (pct.clamp(0, 100) / 100.0) * 1.5;
    return setGammaMidtones(gamma);
  }

  Future<void> setShadowBoostPct(int pct) =>
      updateAdjustments(_adjustments.copyWith(shadowBoostPct: pct));

  Future<void> setDetailSharpeningPct(int pct) => setShadowBoostPct(pct);

  Future<void> setBlackLevelClipPct(int pct) =>
      updateAdjustments(_adjustments.copyWith(blackLevelClipPct: pct));

  Future<void> setRedAccentPct(int pct) =>
      updateAdjustments(_adjustments.copyWith(redAccentPct: pct));

  Future<void> setAlgorithm(String algorithmId) async {
    if (_disposed || selectedAlgorithm == algorithmId) return;
    await loupe.setAlgorithm(algorithmId);
    _safeNotify();
  }

  Future<void> setMobileDitherPreset(PhotoStudioMobileDitherPreset preset) =>
      setAlgorithm(preset.algorithmId);

  void setSplitComparisonEnabled(bool enabled) {
    if (_disposed) return;
    loupe.setSplitComparisonEnabled(enabled);
  }

  void setOverlaySectionExpanded(bool expanded) {
    if (_disposed || _overlaySectionExpanded == expanded) return;
    _overlaySectionExpanded = expanded;
    _safeNotify();
  }

  void setOverlayHeaderEnabled(bool enabled) {
    if (_disposed || _overlayHeaderEnabled == enabled) return;
    _overlayHeaderEnabled = enabled;
    _safeNotify();
  }

  /// Trigger the Send CTA. Delegates to [onSendToTag] without owning any BLE
  /// session or transport timer inside the workbench.
  Future<PhotoStudioSendResult?> sendToTag() async {
    if (_disposed || _sending) return null;
    _sending = true;
    _sendError = null;
    _lastSendSummary = null;
    _safeNotify();

    final panel = selectedPanel;
    final req = PhotoStudioSendRequest(
      panel: panel,
      palette: _palette,
      algorithm: selectedAlgorithm,
      adjustments: _adjustments,
      overlayHeaderEnabled: _overlayHeaderEnabled,
      renderedFrame: smartCrop.renderedFrame,
      loupeResponse: loupe.latestResponse,
      galleryOverrides: _adjustments.toGalleryOverrides(
        algorithm: selectedAlgorithm,
        transform: smartCrop.transform,
      ),
    );

    try {
      final result = onSendToTag != null
          ? await onSendToTag!(req)
          : PhotoStudioSendResult(
              summaryMessage:
                  'Queued ${panel.width}×${panel.height} ${_palette.shortLabel} render for ${panel.name}',
            );
      if (_disposed) return null;
      _sending = false;
      _lastSendSummary = result.summaryMessage;
      _safeNotify();
      return result;
    } catch (err) {
      if (_disposed) return null;
      _sending = false;
      _sendError = err.toString();
      _safeNotify();
      return null;
    }
  }

  /// Trigger the desktop `Save Preset` action.
  Future<void> savePreset({String? name}) async {
    if (_disposed) return;
    final presetName = name ?? defaultPresetName;
    final req = PhotoStudioSavePresetRequest(
      presetName: presetName,
      panel: selectedPanel,
      palette: _palette,
      algorithm: selectedAlgorithm,
      adjustments: _adjustments,
      galleryOverrides: _adjustments.toGalleryOverrides(
        algorithm: selectedAlgorithm,
        transform: smartCrop.transform,
      ),
    );
    if (onSavePreset != null) {
      await onSavePreset!(req);
    }
    if (_disposed) return;
    _lastPresetSaved = presetName;
    _safeNotify();
  }

  void _scheduleCropToLoupeSync(
    SmartCropRenderedFrame frame, {
    required bool immediate,
  }) {
    _cropSyncTimer?.cancel();
    _cropSyncGeneration += 1;
    final syncGen = _cropSyncGeneration;

    if (immediate || _debounce <= Duration.zero) {
      unawaited(_syncFrameToLoupeNow(frame));
      return;
    }

    _cropSyncTimer = Timer(_debounce, () {
      if (_disposed || syncGen != _cropSyncGeneration) return;
      unawaited(_syncFrameToLoupeNow(frame));
    });
  }

  Future<void> _syncFrameToLoupeNow(SmartCropRenderedFrame frame) async {
    if (_disposed) return;
    final panel = selectedPanel;
    await loupe.setSourceRgba(
      frame.croppedRgba,
      width: frame.width,
      height: frame.height,
      colorSchemeWire: _palette.colorSchemeWire,
      paletteName: panel.paletteName,
    );
    _scheduleThumbnailRefresh();
  }

  void _scheduleThumbnailRefresh() {
    if (_disposed) return;
    final frame = smartCrop.renderedFrame;
    if (frame == null) return;

    _thumbBatchGeneration = _thumbBatchGeneration + BigInt.one;
    final batchGen = _thumbBatchGeneration;
    final thumbRgba = SmartCropEngine.cropAndResizeToExactPanel(
      srcWidth: frame.width,
      srcHeight: frame.height,
      srcRgba: frame.croppedRgba,
      cropRect: SmartCropRect.full,
      fitMode: SmartCropFitMode.stretch,
      targetWidth: _thumbWidth,
      targetHeight: _thumbHeight,
    );
    final params = _adjustments.toDitherLoupeParams(
      algorithm: selectedAlgorithm,
      rotationDeg: 0,
      fitMode: 'cover',
      autoContrast: loupe.params.autoContrast,
    );
    final panel = selectedPanel;

    for (final spec in kPhotoStudioAlgorithmCards) {
      _algoThumbGens[spec.id] = batchGen;
      unawaited(
        _renderAlgorithmThumbnail(
          algorithmId: spec.id,
          batchGen: batchGen,
          thumbRgba: thumbRgba,
          colorSchemeWire: _palette.colorSchemeWire,
          paletteName: panel.paletteName,
          params: params,
        ),
      );
    }
  }

  Future<void> _renderAlgorithmThumbnail({
    required String algorithmId,
    required BigInt batchGen,
    required Uint8List thumbRgba,
    required int colorSchemeWire,
    required String? paletteName,
    required DitherLoupeParams params,
  }) async {
    try {
      final resp = await _renderRgba(
        frb.PreviewRequest(
          generation: batchGen,
          width: _thumbWidth,
          height: _thumbHeight,
          rgba: thumbRgba,
          colorSchemeWire: colorSchemeWire,
          paletteName: paletteName,
          algorithm: algorithmId,
          contrast: params.contrast,
          exposure: params.exposure,
          saturation: params.saturation,
          autoContrast: params.autoContrast,
          toneMapKnee: params.toneMapKnee,
          refineDithering: false,
        ),
      );
      if (_disposed || _algoThumbGens[algorithmId] != batchGen) return;
      _algoThumbSlots[algorithmId]?.update(
        pixels: resp.previewRgba,
        width: resp.width,
        height: resp.height,
        generation: batchGen,
        currentSourceGeneration: () => _algoThumbGens[algorithmId] ?? BigInt.zero,
      );
    } catch (_) {
      // Non-fatal: explorer cards fall back to warm paper placeholder.
    }
  }

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  @override
  void dispose() {
    if (_disposed) return;
    _disposed = true;
    _dialDebounceTimer?.cancel();
    _cropSyncTimer?.cancel();
    smartCrop.removeListener(_onSmartCropChanged);
    loupe.removeListener(_onLoupeChanged);
    for (final slot in _algoThumbSlots.values) {
      slot.dispose();
    }
    _algoThumbSlots.clear();
    smartCrop.dispose();
    loupe.dispose();
    super.dispose();
  }
}
