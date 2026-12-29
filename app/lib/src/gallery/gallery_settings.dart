import 'package:flutter/foundation.dart';

/// Normalized crop rectangle (`0.0..1.0` in source image coordinates).
@immutable
class CropRect {
  const CropRect({
    required this.left,
    required this.top,
    required this.width,
    required this.height,
  }) : assert(left >= 0.0 && left <= 1.0),
       assert(top >= 0.0 && top <= 1.0),
       assert(width > 0.0 && width <= 1.0),
       assert(height > 0.0 && height <= 1.0);

  static const CropRect full = CropRect(
    left: 0.0,
    top: 0.0,
    width: 1.0,
    height: 1.0,
  );

  final double left;
  final double top;
  final double width;
  final double height;

  Map<String, Object?> toJson() => {
    'left': left,
    'top': top,
    'width': width,
    'height': height,
  };

  factory CropRect.fromJson(Map<String, Object?> json) => CropRect(
    left: (json['left'] as num).toDouble(),
    top: (json['top'] as num).toDouble(),
    width: (json['width'] as num).toDouble(),
    height: (json['height'] as num).toDouble(),
  );

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is CropRect &&
          left == other.left &&
          top == other.top &&
          width == other.width &&
          height == other.height;

  @override
  int get hashCode => Object.hash(left, top, width, height);

  @override
  String toString() =>
      'CropRect(left: $left, top: $top, width: $width, height: $height)';
}

/// Complete display-level default image rendering settings (`OD-150`).
@immutable
class ImageRenderDefaults {
  const ImageRenderDefaults({
    this.fitMode = 'cover',
    this.rotationDeg = 0,
    this.crop = CropRect.full,
    this.algorithm = 'burkes',
    this.autoContrast = true,
    this.contrast = 1.0,
    this.exposure = 1.0,
    this.saturation = 1.0,
    this.toneMapKnee = 0.0,
    this.refreshMode = 'full',
  });

  final String fitMode;
  final int rotationDeg;
  final CropRect crop;
  final String algorithm;
  final bool autoContrast;
  final double contrast;
  final double exposure;
  final double saturation;
  final double toneMapKnee;
  final String refreshMode;

  Map<String, Object?> toJson() => {
    'fitMode': fitMode,
    'rotationDeg': rotationDeg,
    'crop': crop.toJson(),
    'algorithm': algorithm,
    'autoContrast': autoContrast,
    'contrast': contrast,
    'exposure': exposure,
    'saturation': saturation,
    'toneMapKnee': toneMapKnee,
    'refreshMode': refreshMode,
  };

  factory ImageRenderDefaults.fromJson(Map<String, Object?> json) =>
      ImageRenderDefaults(
        fitMode: json['fitMode'] as String? ?? 'cover',
        rotationDeg: (json['rotationDeg'] as num?)?.toInt() ?? 0,
        crop: json['crop'] is Map<String, Object?>
            ? CropRect.fromJson(json['crop']! as Map<String, Object?>)
            : CropRect.full,
        algorithm: json['algorithm'] as String? ?? 'burkes',
        autoContrast: json['autoContrast'] as bool? ?? true,
        contrast: (json['contrast'] as num?)?.toDouble() ?? 1.0,
        exposure: (json['exposure'] as num?)?.toDouble() ?? 1.0,
        saturation: (json['saturation'] as num?)?.toDouble() ?? 1.0,
        toneMapKnee: (json['toneMapKnee'] as num?)?.toDouble() ?? 0.0,
        refreshMode: json['refreshMode'] as String? ?? 'full',
      );

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is ImageRenderDefaults &&
          fitMode == other.fitMode &&
          rotationDeg == other.rotationDeg &&
          crop == other.crop &&
          algorithm == other.algorithm &&
          autoContrast == other.autoContrast &&
          contrast == other.contrast &&
          exposure == other.exposure &&
          saturation == other.saturation &&
          toneMapKnee == other.toneMapKnee &&
          refreshMode == other.refreshMode;

  @override
  int get hashCode => Object.hash(
    fitMode,
    rotationDeg,
    crop,
    algorithm,
    autoContrast,
    contrast,
    exposure,
    saturation,
    toneMapKnee,
    refreshMode,
  );
}

/// Sparse per-group or per-image overrides (`OD-150`).
///
/// Any `null` field inherits from the next layer down (image override ->
/// group settings -> display defaults). Non-null values, including explicit
/// `autoContrast: false`, override lower layers.
@immutable
class ImageRenderOverrides {
  const ImageRenderOverrides({
    this.fitMode,
    this.rotationDeg,
    this.crop,
    this.algorithm,
    this.autoContrast,
    this.contrast,
    this.exposure,
    this.saturation,
    this.toneMapKnee,
    this.refreshMode,
  });

  static const ImageRenderOverrides empty = ImageRenderOverrides();

  final String? fitMode;
  final int? rotationDeg;
  final CropRect? crop;
  final String? algorithm;
  final bool? autoContrast;
  final double? contrast;
  final double? exposure;
  final double? saturation;
  final double? toneMapKnee;
  final String? refreshMode;

  bool get isEmpty =>
      fitMode == null &&
      rotationDeg == null &&
      crop == null &&
      algorithm == null &&
      autoContrast == null &&
      contrast == null &&
      exposure == null &&
      saturation == null &&
      toneMapKnee == null &&
      refreshMode == null;

  /// Returns a copy with updated overrides. Setting a `clear*` flag to `true`
  /// resets that field back to inherited (`null`).
  ImageRenderOverrides copyWith({
    String? fitMode,
    bool clearFitMode = false,
    int? rotationDeg,
    bool clearRotationDeg = false,
    CropRect? crop,
    bool clearCrop = false,
    String? algorithm,
    bool clearAlgorithm = false,
    bool? autoContrast,
    bool clearAutoContrast = false,
    double? contrast,
    bool clearContrast = false,
    double? exposure,
    bool clearExposure = false,
    double? saturation,
    bool clearSaturation = false,
    double? toneMapKnee,
    bool clearToneMapKnee = false,
    String? refreshMode,
    bool clearRefreshMode = false,
  }) => ImageRenderOverrides(
    fitMode: clearFitMode ? null : (fitMode ?? this.fitMode),
    rotationDeg: clearRotationDeg ? null : (rotationDeg ?? this.rotationDeg),
    crop: clearCrop ? null : (crop ?? this.crop),
    algorithm: clearAlgorithm ? null : (algorithm ?? this.algorithm),
    autoContrast: clearAutoContrast
        ? null
        : (autoContrast ?? this.autoContrast),
    contrast: clearContrast ? null : (contrast ?? this.contrast),
    exposure: clearExposure ? null : (exposure ?? this.exposure),
    saturation: clearSaturation ? null : (saturation ?? this.saturation),
    toneMapKnee: clearToneMapKnee ? null : (toneMapKnee ?? this.toneMapKnee),
    refreshMode: clearRefreshMode ? null : (refreshMode ?? this.refreshMode),
  );

  Map<String, Object?> toJson() => {
    if (fitMode != null) 'fitMode': fitMode,
    if (rotationDeg != null) 'rotationDeg': rotationDeg,
    if (crop != null) 'crop': crop!.toJson(),
    if (algorithm != null) 'algorithm': algorithm,
    if (autoContrast != null) 'autoContrast': autoContrast,
    if (contrast != null) 'contrast': contrast,
    if (exposure != null) 'exposure': exposure,
    if (saturation != null) 'saturation': saturation,
    if (toneMapKnee != null) 'toneMapKnee': toneMapKnee,
    if (refreshMode != null) 'refreshMode': refreshMode,
  };

  factory ImageRenderOverrides.fromJson(Map<String, Object?> json) =>
      ImageRenderOverrides(
        fitMode: json['fitMode'] as String?,
        rotationDeg: (json['rotationDeg'] as num?)?.toInt(),
        crop: json['crop'] is Map<String, Object?>
            ? CropRect.fromJson(json['crop']! as Map<String, Object?>)
            : null,
        algorithm: json['algorithm'] as String?,
        autoContrast: json['autoContrast'] as bool?,
        contrast: (json['contrast'] as num?)?.toDouble(),
        exposure: (json['exposure'] as num?)?.toDouble(),
        saturation: (json['saturation'] as num?)?.toDouble(),
        toneMapKnee: (json['toneMapKnee'] as num?)?.toDouble(),
        refreshMode: json['refreshMode'] as String?,
      );

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is ImageRenderOverrides &&
          fitMode == other.fitMode &&
          rotationDeg == other.rotationDeg &&
          crop == other.crop &&
          algorithm == other.algorithm &&
          autoContrast == other.autoContrast &&
          contrast == other.contrast &&
          exposure == other.exposure &&
          saturation == other.saturation &&
          toneMapKnee == other.toneMapKnee &&
          refreshMode == other.refreshMode;

  @override
  int get hashCode => Object.hash(
    fitMode,
    rotationDeg,
    crop,
    algorithm,
    autoContrast,
    contrast,
    exposure,
    saturation,
    toneMapKnee,
    refreshMode,
  );
}

/// Capabilities and defaults of a target e-paper display profile (`OD-150`).
@immutable
class TargetDisplayProfile {
  const TargetDisplayProfile({
    required this.targetId,
    required this.width,
    required this.height,
    required this.colorSchemeWire,
    this.displayName,
    this.supportsColor = false,
    this.supportsPartialRefresh = false,
    this.supportedAlgorithms = defaultAlgorithms,
    this.defaultSettings = const ImageRenderDefaults(),
  });

  static const Set<String> defaultAlgorithms = {
    'burkes',
    'floyd_steinberg',
    'atkinson',
    'dizzy',
    'ordered',
  };

  final String targetId;
  final String? displayName;
  final int width;
  final int height;
  final int colorSchemeWire;
  final bool supportsColor;
  final bool supportsPartialRefresh;
  final Set<String> supportedAlgorithms;
  final ImageRenderDefaults defaultSettings;

  /// Human-readable display label falling back to [targetId].
  String get label {
    final trimmed = displayName?.trim();
    return (trimmed != null && trimmed.isNotEmpty) ? trimmed : targetId;
  }

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is TargetDisplayProfile &&
          targetId == other.targetId &&
          displayName == other.displayName &&
          width == other.width &&
          height == other.height &&
          colorSchemeWire == other.colorSchemeWire &&
          supportsColor == other.supportsColor &&
          supportsPartialRefresh == other.supportsPartialRefresh &&
          setEquals(supportedAlgorithms, other.supportedAlgorithms) &&
          defaultSettings == other.defaultSettings;

  @override
  int get hashCode => Object.hash(
    targetId,
    displayName,
    width,
    height,
    colorSchemeWire,
    supportsColor,
    supportsPartialRefresh,
    Object.hashAllUnordered(supportedAlgorithms),
    defaultSettings,
  );
}

/// Provenance of a resolved setting field.
enum SettingSource {
  displayDefault,
  groupDefault,
  imageOverride,
  profileFallback,
}

/// Describes a setting requested by group/image overrides that the target panel
/// profile does not support, along with the safe fallback applied.
@immutable
class UnsupportedSetting {
  const UnsupportedSetting({
    required this.field,
    required this.requestedValue,
    required this.appliedFallback,
    required this.reason,
  });

  final String field;
  final Object requestedValue;
  final Object appliedFallback;
  final String reason;

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is UnsupportedSetting &&
          field == other.field &&
          requestedValue == other.requestedValue &&
          appliedFallback == other.appliedFallback &&
          reason == other.reason;

  @override
  int get hashCode =>
      Object.hash(field, requestedValue, appliedFallback, reason);

  @override
  String toString() =>
      'UnsupportedSetting($field: $requestedValue -> $appliedFallback, $reason)';
}

/// Effective settings resolved for one `(asset, targetProfile)` pair (`OD-150`).
///
/// Both preview and upload paths consume this exact value object so they never
/// diverge.
@immutable
class ResolvedImageSettings {
  const ResolvedImageSettings({
    required this.targetId,
    required this.fitMode,
    required this.rotationDeg,
    required this.crop,
    required this.algorithm,
    required this.autoContrast,
    required this.contrast,
    required this.exposure,
    required this.saturation,
    required this.toneMapKnee,
    required this.refreshMode,
    required this.fieldSources,
    required this.unsupportedSettings,
  });

  final String targetId;
  final String fitMode;
  final int rotationDeg;
  final CropRect crop;
  final String algorithm;
  final bool autoContrast;
  final double contrast;
  final double exposure;
  final double saturation;
  final double toneMapKnee;
  final String refreshMode;
  final Map<String, SettingSource> fieldSources;
  final List<UnsupportedSetting> unsupportedSettings;

  bool get hasUnsupportedSettings => unsupportedSettings.isNotEmpty;

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is ResolvedImageSettings &&
          targetId == other.targetId &&
          fitMode == other.fitMode &&
          rotationDeg == other.rotationDeg &&
          crop == other.crop &&
          algorithm == other.algorithm &&
          autoContrast == other.autoContrast &&
          contrast == other.contrast &&
          exposure == other.exposure &&
          saturation == other.saturation &&
          toneMapKnee == other.toneMapKnee &&
          refreshMode == other.refreshMode &&
          mapEquals(fieldSources, other.fieldSources) &&
          listEquals(unsupportedSettings, other.unsupportedSettings);

  @override
  int get hashCode => Object.hash(
    targetId,
    fitMode,
    rotationDeg,
    crop,
    algorithm,
    autoContrast,
    contrast,
    exposure,
    saturation,
    toneMapKnee,
    refreshMode,
    Object.hashAllUnordered(
      fieldSources.entries.map((e) => Object.hash(e.key, e.value)),
    ),
    Object.hashAll(unsupportedSettings),
  );
}

/// Single source of truth for resolving `display defaults -> group settings ->
/// sparse per-image overrides` against a [TargetDisplayProfile] (`OD-150`).
ResolvedImageSettings resolveImageSettings({
  required TargetDisplayProfile targetProfile,
  ImageRenderOverrides groupSettings = ImageRenderOverrides.empty,
  ImageRenderOverrides imageOverride = ImageRenderOverrides.empty,
}) {
  final defaults = targetProfile.defaultSettings;
  final sources = <String, SettingSource>{};
  final unsupported = <UnsupportedSetting>[];

  T resolveField<T>(String field, T displayDefault, T? groupVal, T? imageVal) {
    if (imageVal != null) {
      sources[field] = SettingSource.imageOverride;
      return imageVal;
    }
    if (groupVal != null) {
      sources[field] = SettingSource.groupDefault;
      return groupVal;
    }
    sources[field] = SettingSource.displayDefault;
    return displayDefault;
  }

  final fitMode = resolveField(
    'fitMode',
    defaults.fitMode,
    groupSettings.fitMode,
    imageOverride.fitMode,
  );
  final rotationDeg =
      resolveField(
        'rotationDeg',
        defaults.rotationDeg,
        groupSettings.rotationDeg,
        imageOverride.rotationDeg,
      ) %
      360;
  final crop = resolveField(
    'crop',
    defaults.crop,
    groupSettings.crop,
    imageOverride.crop,
  );
  var algorithm = resolveField(
    'algorithm',
    defaults.algorithm,
    groupSettings.algorithm,
    imageOverride.algorithm,
  );
  final autoContrast = resolveField(
    'autoContrast',
    defaults.autoContrast,
    groupSettings.autoContrast,
    imageOverride.autoContrast,
  );
  final contrast = resolveField(
    'contrast',
    defaults.contrast,
    groupSettings.contrast,
    imageOverride.contrast,
  );
  final exposure = resolveField(
    'exposure',
    defaults.exposure,
    groupSettings.exposure,
    imageOverride.exposure,
  );
  var saturation = resolveField(
    'saturation',
    defaults.saturation,
    groupSettings.saturation,
    imageOverride.saturation,
  );
  final toneMapKnee = resolveField(
    'toneMapKnee',
    defaults.toneMapKnee,
    groupSettings.toneMapKnee,
    imageOverride.toneMapKnee,
  );
  var refreshMode = resolveField(
    'refreshMode',
    defaults.refreshMode,
    groupSettings.refreshMode,
    imageOverride.refreshMode,
  );

  // Validate against target panel profile capabilities.
  if (targetProfile.supportedAlgorithms.isNotEmpty &&
      !targetProfile.supportedAlgorithms.contains(algorithm)) {
    final fallback =
        targetProfile.supportedAlgorithms.contains(defaults.algorithm)
        ? defaults.algorithm
        : targetProfile.supportedAlgorithms.first;
    unsupported.add(
      UnsupportedSetting(
        field: 'algorithm',
        requestedValue: algorithm,
        appliedFallback: fallback,
        reason:
            'Algorithm "$algorithm" is not supported by ${targetProfile.targetId}',
      ),
    );
    algorithm = fallback;
    sources['algorithm'] = SettingSource.profileFallback;
  }

  if (!targetProfile.supportsColor && saturation != 1.0) {
    unsupported.add(
      UnsupportedSetting(
        field: 'saturation',
        requestedValue: saturation,
        appliedFallback: 1.0,
        reason:
            'Color saturation adjustment is unsupported on monochrome panel ${targetProfile.targetId}',
      ),
    );
    saturation = 1.0;
    sources['saturation'] = SettingSource.profileFallback;
  }

  if (!targetProfile.supportsPartialRefresh && refreshMode == 'partial') {
    unsupported.add(
      UnsupportedSetting(
        field: 'refreshMode',
        requestedValue: refreshMode,
        appliedFallback: 'full',
        reason: 'Partial refresh is not supported by ${targetProfile.targetId}',
      ),
    );
    refreshMode = 'full';
    sources['refreshMode'] = SettingSource.profileFallback;
  }

  return ResolvedImageSettings(
    targetId: targetProfile.targetId,
    fitMode: fitMode,
    rotationDeg: rotationDeg < 0 ? rotationDeg + 360 : rotationDeg,
    crop: crop,
    algorithm: algorithm,
    autoContrast: autoContrast,
    contrast: contrast,
    exposure: exposure,
    saturation: saturation,
    toneMapKnee: toneMapKnee,
    refreshMode: refreshMode,
    fieldSources: Map.unmodifiable(sources),
    unsupportedSettings: List.unmodifiable(unsupported),
  );
}
