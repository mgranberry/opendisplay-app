import 'package:flutter/foundation.dart';

import '../rust/api.dart' as frb;
import '../rust/lab.dart' as frb_lab;
import '../widgets/display_badges.dart';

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
  });

  final String id;
  final String name;
  final int width;
  final int height;
  final int colorSchemeWire;
  final String? deviceKey;
  final bool connected;

  bool get isMonochrome =>
      colorSchemeWire == 0 || colorSchemeWire == 5 || colorSchemeWire == 6;

  String get schemeLabel => colorSchemeLabel(colorSchemeWire);

  static const EditorPanelTarget fallbackSpectra6 = EditorPanelTarget(
    id: 'offline-spectra6',
    name: 'Spectra 6 (Offline)',
    width: 800,
    height: 480,
    colorSchemeWire: 4,
  );
}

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
  StandardDitherMethod(id: 'dizzy', name: 'Dizzy'),
  StandardDitherMethod(id: 'ordered', name: 'Ordered'),
  StandardDitherMethod(id: 'none', name: 'None'),
];

typedef ListTonePresetsFn = Future<List<frb.StudioTonePresetInfo>> Function();
typedef ListLabMethodsFn = Future<List<frb_lab.DitherLabMethodInfo>> Function();
typedef RenderEncodedFn =
    Future<frb.PreviewResponse> Function(frb.EncodedPreviewRequest req);
typedef RenderRgbaFn =
    Future<frb.PreviewResponse> Function(frb.PreviewRequest req);
typedef RenderSmartCropEncodedFn =
    Future<frb.PreviewResponse> Function(frb.SmartCropEncodedPreviewRequest req);
typedef RenderLabFn =
    Future<frb_lab.DitherLabRenderResponse> Function(
      frb_lab.DitherLabRenderRequest req,
    );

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
