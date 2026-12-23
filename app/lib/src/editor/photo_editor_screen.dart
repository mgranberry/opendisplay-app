// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../ble/universal_ble_adapter.dart';
import '../intake/image_intake.dart';
import '../rust/prefs.dart' as frb_prefs;
import '../theme/studio_theme.dart';
import 'photo_editor_canvas.dart';
import 'photo_editor_controller.dart';
import 'photo_editor_drawer.dart';

/// ONE unified Guy-Sie-grade Photo Editor screen (single AppBar, zero double
/// back buttons, zero fake sample photos).
class PhotoEditorScreen extends StatefulWidget {
  const PhotoEditorScreen({
    super.key,
    required this.ble,
    required this.intake,
    this.initialDeviceKey,
    this.initialPrefs,
    this.controller,
    this.onSendCompleted,
    this.autoPickOnEmpty = false,
  });

  final BleBridgeController ble;
  final ImageIntakeController intake;
  final String? initialDeviceKey;
  final frb_prefs.StudioAppPrefs? initialPrefs;
  final PhotoEditorController? controller;
  final OnEditorSendCompleted? onSendCompleted;
  final bool autoPickOnEmpty;

  @override
  State<PhotoEditorScreen> createState() => _PhotoEditorScreenState();
}

class _PhotoEditorScreenState extends State<PhotoEditorScreen> {
  PhotoEditorController? _ownedController;

  PhotoEditorController get _controller =>
      widget.controller ?? _ownedController!;

  @override
  void initState() {
    super.initState();
    if (widget.controller == null) {
      _ownedController = PhotoEditorController(
        ble: widget.ble,
        intake: widget.intake,
        initialDeviceKey: widget.initialDeviceKey,
        initialPrefs: widget.initialPrefs,
        onSendCompleted: widget.onSendCompleted,
      );
    }
    unawaited(_init());
  }

  Future<void> _init() async {
    await _controller.initialize();
    if (mounted && widget.autoPickOnEmpty && !_controller.hasPhoto) {
      await _controller.pickPhoto();
    }
  }

  @override
  void dispose() {
    _ownedController?.dispose();
    super.dispose();
  }

  Future<void> _showTargetPicker(BuildContext context) async {
    final panels = _controller.panels;
    if (panels.length <= 1) return;
    final picked = await showModalBottomSheet<String>(
      context: context,
      backgroundColor: StudioColors.surfaceCard,
      builder: (ctx) => SafeArea(
        child: ListView(
          shrinkWrap: true,
          children: [
            const ListTile(
              title: Text(
                'Target Display',
                style: TextStyle(fontWeight: FontWeight.w700),
              ),
            ),
            const Divider(height: 1),
            for (final panel in panels)
              ListTile(
                leading: Icon(
                  panel.id == _controller.selectedPanel.id
                      ? Icons.radio_button_checked
                      : Icons.radio_button_unchecked,
                  color: StudioColors.terracotta,
                ),
                title: Text(panel.name),
                subtitle: Text(
                  '${panel.width}×${panel.height} · ${panel.schemeLabel}',
                ),
                onTap: () => Navigator.of(ctx).pop(panel.id),
              ),
          ],
        ),
      ),
    );
    if (picked != null && mounted) {
      await _controller.selectPanel(picked);
    }
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: _controller,
      builder: (context, _) {
        final panel = _controller.selectedPanel;
        final canSend =
            _controller.hasPhoto &&
            !_controller.isSending &&
            panel.deviceKey != null;

        return Scaffold(
          key: const ValueKey('photo_editor_screen'),
          backgroundColor: StudioColors.canvas,
          appBar: AppBar(
            title: Text(
              panel.name,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
            ),
          ),
          body: Column(
            children: [
              PhotoEditorCanvas(
                controller: _controller,
                onPickPhoto: () => unawaited(_controller.pickPhoto()),
              ),
              _buildActionStrip(context, panel, canSend),
              if (_controller.sendError != null ||
                  _controller.sendStatusMessage != null)
                _buildSendBanner(),
              const Divider(height: 1),
              Expanded(child: PhotoEditorDrawer(controller: _controller)),
            ],
          ),
        );
      },
    );
  }

  Widget _buildActionStrip(
    BuildContext context,
    EditorPanelTarget panel,
    bool canSend,
  ) {
    return Container(
      key: const ValueKey('photo_editor_action_strip'),
      color: StudioColors.surfaceCard,
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
      child: Row(
        children: [
          OutlinedButton.icon(
            key: const ValueKey('editor_pick_photo_button'),
            onPressed: () => unawaited(_controller.pickPhoto()),
            style: OutlinedButton.styleFrom(
              visualDensity: VisualDensity.compact,
              padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
            ),
            icon: const Icon(Icons.photo_library_outlined, size: 16),
            label: const Text('Pick Photo', style: TextStyle(fontSize: 12.5)),
          ),
          const SizedBox(width: 8),
          Expanded(
            child: InkWell(
              key: const ValueKey('editor_target_panel_pill'),
              onTap: _controller.panels.length > 1
                  ? () => unawaited(_showTargetPicker(context))
                  : null,
              borderRadius: BorderRadius.circular(999),
              child: Container(
                padding: const EdgeInsets.symmetric(
                  horizontal: 10,
                  vertical: 7,
                ),
                decoration: BoxDecoration(
                  color: StudioColors.pillSurface,
                  borderRadius: BorderRadius.circular(999),
                  border: Border.all(color: StudioColors.hairline),
                ),
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    Icon(
                      Icons.tablet_outlined,
                      size: 14,
                      color: panel.connected
                          ? StudioColors.sageSuccess
                          : StudioColors.mutedInk,
                    ),
                    const SizedBox(width: 6),
                    Expanded(
                      child: Text(
                        '${panel.name} · ${panel.schemeLabel}',
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 11.5,
                          fontWeight: FontWeight.w600,
                          color: StudioColors.charcoal,
                        ),
                      ),
                    ),
                    if (_controller.panels.length > 1)
                      const Icon(Icons.expand_more, size: 15),
                  ],
                ),
              ),
            ),
          ),
          const SizedBox(width: 8),
          FilledButton.icon(
            key: const ValueKey('editor_send_button'),
            onPressed: canSend ? () => unawaited(_controller.send()) : null,
            style: FilledButton.styleFrom(
              backgroundColor: StudioColors.terracotta,
              foregroundColor: Colors.white,
              visualDensity: VisualDensity.compact,
              padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
            ),
            icon: _controller.isSending
                ? const SizedBox(
                    width: 14,
                    height: 14,
                    child: CircularProgressIndicator(
                      strokeWidth: 2,
                      color: Colors.white,
                    ),
                  )
                : const Icon(Icons.send_rounded, size: 15),
            label: Text(
              _controller.isSending ? 'Sending…' : 'Send',
              style: const TextStyle(fontSize: 12.5),
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildSendBanner() {
    final isError = _controller.sendError != null;
    final text = _controller.sendError ?? _controller.sendStatusMessage ?? '';
    return Container(
      width: double.infinity,
      color: isError
          ? StudioColors.crimsonAccent.withValues(alpha: 0.1)
          : StudioColors.sageSuccess.withValues(alpha: 0.12),
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 6),
      child: Text(
        text,
        style: TextStyle(
          fontSize: 12,
          fontWeight: FontWeight.w600,
          color: isError
              ? StudioColors.crimsonAccent
              : StudioColors.sageSuccess,
        ),
      ),
    );
  }
}
