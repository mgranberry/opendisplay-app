// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../bridge/studio_bridge.dart';
import '../studio/photo_studio_controller.dart';
import '../studio/photo_studio_workbench.dart';

/// Clean screen entry point for the Photo & E-Paper Studio (`OD-130`).
///
/// Hosts [PhotoStudioWorkbench] and manages a default [PhotoStudioController]
/// lifecycle when the caller does not inject an external controller. Contains
/// no BLE sessions or background transport timers.
class PhotoStudioScreen extends StatefulWidget {
  const PhotoStudioScreen({
    super.key,
    this.controller,
    this.panels,
    this.bridge,
    this.onSendToTag,
    this.onSavePreset,
    this.onImportPhoto,
    this.onBrowseGallery,
    this.onShowAllGallery,
    this.onBack,
    this.preferFallbackPreview = false,
  });

  final PhotoStudioController? controller;
  final List<PhotoStudioPanelOption>? panels;
  final StudioBridge? bridge;
  final PhotoStudioSendCallback? onSendToTag;
  final PhotoStudioSavePresetCallback? onSavePreset;
  final VoidCallback? onImportPhoto;
  final VoidCallback? onBrowseGallery;
  final VoidCallback? onShowAllGallery;
  final VoidCallback? onBack;
  final bool preferFallbackPreview;

  @override
  State<PhotoStudioScreen> createState() => _PhotoStudioScreenState();
}

class _PhotoStudioScreenState extends State<PhotoStudioScreen> {
  PhotoStudioController? _ownedController;

  PhotoStudioController get _activeController =>
      widget.controller ?? _ownedController!;

  @override
  void initState() {
    super.initState();
    if (widget.controller == null) {
      _ownedController = PhotoStudioController(
        panels: widget.panels,
        bridge: widget.bridge,
        onSendToTag: widget.onSendToTag,
        onSavePreset: widget.onSavePreset,
        onImportPhoto: widget.onImportPhoto,
        onBrowseGallery: widget.onBrowseGallery,
        onShowAllGallery: widget.onShowAllGallery,
      );
    }
  }

  @override
  void didUpdateWidget(covariant PhotoStudioScreen oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.controller == null && widget.controller != null) {
      _ownedController?.dispose();
      _ownedController = null;
    } else if (oldWidget.controller != null && widget.controller == null) {
      _ownedController = PhotoStudioController(
        panels: widget.panels,
        bridge: widget.bridge,
        onSendToTag: widget.onSendToTag,
        onSavePreset: widget.onSavePreset,
        onImportPhoto: widget.onImportPhoto,
        onBrowseGallery: widget.onBrowseGallery,
        onShowAllGallery: widget.onShowAllGallery,
      );
    }
  }

  @override
  void dispose() {
    _ownedController?.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return PhotoStudioWorkbench(
      controller: _activeController,
      onBack: widget.onBack,
      preferFallbackPreview: widget.preferFallbackPreview,
    );
  }
}
