// ignore_for_file: prefer_initializing_formals
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';

/// Immutable, self-contained send request shared by manual Studio uploads and
/// future playlist senders (`OD-161` Item 10).
@immutable
class PreparedStudioSendRequest {
  const PreparedStudioSendRequest({
    required this.deviceKey,
    required this.encodedImage,
    required this.refreshMode,
    required this.algorithm,
    required this.colorSchemeWire,
    required this.driveMode,
    required this.rotationDeg,
    required this.fitMode,
    required this.contrast,
    this.exposure = 1.0,
    this.saturation = 1.0,
    this.toneMapKnee = 0.0,
    required this.autoContrast,
    required this.trigger,
  });

  final String deviceKey;
  final Uint8List encodedImage;
  final String refreshMode;
  final String algorithm;
  final int colorSchemeWire;
  final int? driveMode;
  final int rotationDeg;
  final String fitMode;
  final double contrast;
  final double exposure;
  final double saturation;
  final double toneMapKnee;
  final bool autoContrast;
  final String trigger;
}

/// Callback signature for decoding raw RGBA pixels into a GPU [ui.Image].
typedef RgbaPreviewDecoder =
    void Function(
      Uint8List pixels,
      int width,
      int height,
      void Function(ui.Image image) onDecoded,
    );

void _defaultRgbaDecoder(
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

/// Single-owner, generation-fenced decoded preview image slot extracted from
/// `_StudioShellPageState` (`OD-161` Item 10).
///
/// Guarantees:
/// - Late decodes arriving after a newer generation or target change are
///   immediately disposed and never replace the active image.
/// - Late decodes arriving after [dispose] are immediately disposed without
///   notifying listeners.
class PreviewImageSlot {
  PreviewImageSlot({
    required VoidCallback onUpdated,
    RgbaPreviewDecoder decoder = _defaultRgbaDecoder,
  }) : _onUpdated = onUpdated,
       _decoder = decoder;

  final VoidCallback _onUpdated;
  final RgbaPreviewDecoder _decoder;

  ui.Image? _image;
  BigInt? _generation;
  BigInt? _pendingGeneration;
  int _requestToken = 0;
  bool _disposed = false;

  ui.Image? get image => _image;
  BigInt? get generation => _generation;

  /// Requests decoding of [pixels] for [generation] if not already decoded or
  /// already in-flight for the same [generation].
  void update({
    required Uint8List pixels,
    required int width,
    required int height,
    required BigInt generation,
    required BigInt? Function() currentSourceGeneration,
  }) {
    if (_disposed ||
        _generation == generation ||
        _pendingGeneration == generation) {
      return;
    }
    _pendingGeneration = generation;
    final token = ++_requestToken;
    _decoder(pixels, width, height, (decoded) {
      if (_pendingGeneration == generation && token == _requestToken) {
        _pendingGeneration = null;
      }
      if (_disposed ||
          token != _requestToken ||
          generation != currentSourceGeneration()) {
        decoded.dispose();
        return;
      }
      _image?.dispose();
      _image = decoded;
      _generation = generation;
      _onUpdated();
    });
  }

  /// Clears and disposes the currently held image and invalidates any pending
  /// decode callback.
  void clear() {
    _requestToken += 1;
    _pendingGeneration = null;
    if (_image != null || _generation != null) {
      _image?.dispose();
      _image = null;
      _generation = null;
    }
  }

  void dispose() {
    if (_disposed) return;
    _disposed = true;
    clear();
  }
}
