import 'package:flutter/foundation.dart';

import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../widgets/display_badges.dart';

/// Active step in the `< 768 px` mobile 2-step Photo Studio flow (`OD-130`).
enum PhotoEditorMobileStep {
  selectAndRotate,
  epaperFilter,
}

/// User-facing 3-way color palette selector in the mobile E-Paper Filter step (`OD-130`).
enum EditorColorPaletteOption {
  redAndBlack('Red & Black', 1),
  classicBw('Classic Black & White', 0),
  fullColor('Full Color E-Ink', 4);

  const EditorColorPaletteOption(this.label, this.colorSchemeWire);

  final String label;
  final int colorSchemeWire;

  static EditorColorPaletteOption fromColorSchemeWire(int wire) {
    return switch (wire) {
      0 || 5 || 6 => EditorColorPaletteOption.classicBw,
      4 || 7 => EditorColorPaletteOption.fullColor,
      _ => EditorColorPaletteOption.redAndBlack,
    };
  }
}

/// Mobile 3-way plain-English dither pattern selector (`OD-130`).
enum MobileDitherPatternOption {
  smooth('Smooth', 'stucki'),
  crisp('Crisp (Floyd-Steinberg)', 'floyd_steinberg'),
  retro('Retro', 'ordered');

  const MobileDitherPatternOption(this.label, this.algorithmId);

  final String label;
  final String algorithmId;

  static MobileDitherPatternOption fromAlgorithm(String id) {
    return switch (id) {
      'stucki' || 'dizzy' => MobileDitherPatternOption.smooth,
      'ordered' => MobileDitherPatternOption.retro,
      _ => MobileDitherPatternOption.crisp,
    };
  }
}

/// Desktop right-column Dithering Algorithm & Preset Explorer card descriptor (`OD-130`).
@immutable
class DesktopAlgorithmCardSpec {
  const DesktopAlgorithmCardSpec({
    required this.id,
    required this.title,
    required this.description,
  });

  final String id;
  final String title;
  final String description;
}

const List<DesktopAlgorithmCardSpec> kDesktopAlgorithmCards = [
  DesktopAlgorithmCardSpec(
    id: 'floyd_steinberg',
    title: 'Floyd-Steinberg (Balanced)',
    description: 'Default smooth error diffusion, natural gradients',
  ),
  DesktopAlgorithmCardSpec(
    id: 'atkinson',
    title: 'Atkinson (High Contrast)',
    description: 'Sharp details, clean edges, great for text & lines',
  ),
  DesktopAlgorithmCardSpec(
    id: 'ordered',
    title: 'Bayer 4x4 Ordered',
    description: 'Retro halftone pattern, fast transfer, high legibility',
  ),
  DesktopAlgorithmCardSpec(
    id: 'stucki',
    title: 'Stucki (Ultra Smooth)',
    description: 'Reduced grain, best for portrait faces',
  ),
  DesktopAlgorithmCardSpec(
    id: 'burkes',
    title: 'Error Diffusion (Sharp 1-Bit)',
    description: 'Crisp high-frequency detail & fast convergence',
  ),
];

/// Descriptor for a selectable target panel in the unified Photo Editor.
@immutable
class EditorPanelTarget {
  const EditorPanelTarget({
    required this.id,
    required this.name,
    required this.width,
    required this.height,
    required this.colorSchemeWire,
    this.deviceKey,
    this.connected = false,
    this.batteryPercent,
    this.routeLabel,
    this.driveModes = const [],
  });

  final String id;
  final String name;
  final int width;
  final int height;
  final int colorSchemeWire;
  final String? deviceKey;
  final bool connected;
  final int? batteryPercent;
  final String? routeLabel;
  final List<frb_ble.DisplayDriveMode> driveModes;

  bool get isMonochrome =>
      colorSchemeWire == 0 || colorSchemeWire == 5 || colorSchemeWire == 6;

  String get schemeLabel => colorSchemeLabel(colorSchemeWire);

  String schemeLabelFor({int? overrideWire}) =>
      colorSchemeLabel(overrideWire ?? colorSchemeWire);

  String renderProfileLabel({int? overrideWire}) {
    final wire = overrideWire ?? colorSchemeWire;
    final profile = switch (wire) {
      0 || 5 || 6 => 'Measured Mono (1-Bit)',
      4 || 7 => 'Measured Spectra 6 (OKLab)',
      _ => 'Measured BWR (CIE L*a*b*)',
    };
    return '$name · $profile';
  }

  String estimatedRefreshLabel({
    int? overrideWire,
    String refreshMode = 'full',
  }) {
    final wire = overrideWire ?? colorSchemeWire;
    final mode = refreshMode.toLowerCase();
    final isMono = wire == 0 || wire == 5 || wire == 6;
    if (isMono && (mode == 'fast' || mode == 'partial')) return '0.4s';
    if (isMono) return '0.9s';
    if (wire == 1 || wire == 2 || wire == 3) return '1.2s';
    return '2.2s';
  }

  static const EditorPanelTarget fallbackSpectra6 = EditorPanelTarget(
    id: 'offline-spectra6',
    name: 'Spectra 6 (Offline)',
    width: 800,
    height: 480,
    colorSchemeWire: 4,
  );

  static const EditorPanelTarget fallbackBwr42 = EditorPanelTarget(
    id: 'offline-bwr-42',
    name: 'Desk Tag 4.2" BWR (Offline)',
    width: 400,
    height: 300,
    colorSchemeWire: 1,
  );

  static const EditorPanelTarget fallbackMono29 = EditorPanelTarget(
    id: 'offline-mono-29',
    name: 'Classic 2.9" Mono (Offline)',
    width: 296,
    height: 128,
    colorSchemeWire: 0,
  );
}

const List<EditorPanelTarget> kOfflineReferencePanels = [
  EditorPanelTarget.fallbackSpectra6,
  EditorPanelTarget.fallbackBwr42,
  EditorPanelTarget.fallbackMono29,
];

/// Standard `od-photo` dithering algorithm descriptor.
@immutable
class StandardDitherMethod {
  const StandardDitherMethod({required this.id, required this.name});

  final String id;
  final String name;
}

const List<StandardDitherMethod> kStandardDitherMethods = [
  StandardDitherMethod(id: 'atkinson', name: 'Atkinson'),
  StandardDitherMethod(id: 'burkes', name: 'Burkes'),
  StandardDitherMethod(id: 'floyd_steinberg', name: 'Floyd-Steinberg'),
  StandardDitherMethod(id: 'stucki', name: 'Stucki'),
  StandardDitherMethod(id: 'dizzy', name: 'Dizzy'),
  StandardDitherMethod(id: 'ordered', name: 'Ordered'),
  StandardDitherMethod(id: 'none', name: 'None'),
];

String friendlyDitherMethodLabel(String id) {
  for (final m in kStandardDitherMethods) {
    if (m.id == id) return m.name;
  }
  return id;
}

typedef ListTonePresetsFn = Future<List<frb.StudioTonePresetInfo>> Function();
typedef RenderEncodedFn =
    Future<frb.PreviewResponse> Function(frb.EncodedPreviewRequest req);
typedef RenderRgbaFn =
    Future<frb.PreviewResponse> Function(frb.PreviewRequest req);
typedef RenderSmartCropEncodedFn =
    Future<frb.PreviewResponse> Function(frb.SmartCropEncodedPreviewRequest req);

typedef SaveEditorPresetFn =
    Future<void> Function({
      required String ditherMethodId,
      required int dbsPasses,
      required String tonePresetId,
      required String fitMode,
    });

typedef OnEditorSendCompleted =
    Future<void> Function({
      required String deviceKey,
      required int width,
      required int height,
      required int colorSchemeWire,
      required String algorithm,
      required String paletteId,
      required String fingerprintHex,
      required Uint8List? previewRgba,
    });
