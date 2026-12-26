// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../ble/universal_ble_adapter.dart';
import '../intake/image_intake.dart';
import '../rust/ble.dart' as frb_ble;
import '../rust/prefs.dart' as frb_prefs;
import '../theme/studio_theme.dart';
import '../widgets/studio_primitives.dart';
import '../widgets/transfer_status_panel.dart';
import '../widgets/transfer_status_view.dart';
import 'photo_editor_controller.dart';
import 'photo_editor_desktop.dart';
import 'photo_editor_mobile.dart';

/// Unified responsive Photo Studio & E-Paper Editor (`OD-130`):
/// - Mobile (`< 768 px`): 2-step `Select & Rotate` -> `E-Paper Filter` flow.
/// - Desktop & Web (`>= 768 px`): 3-column workbench (`Source Photo &
///   Adjustments` | `Live E-Paper Simulated Preview` | `Dithering Algorithm &
///   Preset Explorer`).
///
/// Backed by a single [PhotoEditorController] (zero Dart image math, single
/// `AppBar`, and live Rust-dithered previews with stale-request cancellation).
class PhotoEditorScreen extends StatefulWidget {
  const PhotoEditorScreen({
    super.key,
    required this.ble,
    required this.intake,
    this.initialDeviceKey,
    this.initialPrefs,
    this.initialMobileStep = PhotoEditorMobileStep.selectAndRotate,
    this.controller,
    this.onSendCompleted,
    this.autoPickOnEmpty = false,
  });

  final BleBridgeController ble;
  final ImageIntakeController intake;
  final String? initialDeviceKey;
  final frb_prefs.StudioAppPrefs? initialPrefs;
  final PhotoEditorMobileStep initialMobileStep;
  final PhotoEditorController? controller;
  final OnEditorSendCompleted? onSendCompleted;
  final bool autoPickOnEmpty;

  @override
  State<PhotoEditorScreen> createState() => _PhotoEditorScreenState();
}

class _PhotoEditorScreenState extends State<PhotoEditorScreen> {
  PhotoEditorController? _ownedController;
  final Map<String, frb_ble.TransferSessionReport> _dismissedReports = {};
  final Set<String> _seededDevices = {};
  final Map<String, TransferStatusSnapshot> _lastActiveByDevice = {};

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
        initialMobileStep: widget.initialMobileStep,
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
                'Target Display & Profile',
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

        return LayoutBuilder(
          builder: (context, constraints) {
            final isDesktop =
                constraints.maxWidth >= StudioBreakpoints.desktop;
            _controller.setDesktopLayoutActive(isDesktop);
            final titleText = isDesktop
                ? (constraints.maxWidth < 960
                      ? 'Photo Studio'
                      : 'OpenDisplay Photo Studio')
                : (_controller.mobileStep ==
                          PhotoEditorMobileStep.selectAndRotate
                      ? 'Studio'
                      : 'E-Paper Preview');
            final pillMaxWidth = isDesktop
                ? (constraints.maxWidth * 0.34).clamp(160.0, 320.0)
                : (constraints.maxWidth * 0.46).clamp(120.0, 210.0);

            return Scaffold(
              key: const ValueKey('photo_editor_screen'),
              backgroundColor: StudioColors.canvas,
              appBar: AppBar(
                title: Text(
                  titleText,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                ),
                actions: [
                  Center(
                    child: Padding(
                      padding: const EdgeInsets.only(right: 12),
                      child: ConstrainedBox(
                        constraints: BoxConstraints(maxWidth: pillMaxWidth),
                        child: ActiveTagContextPill(
                          key: const ValueKey('editor_target_panel_pill'),
                          label:
                              '${panel.name} · ${_controller.effectiveSchemeLabel}',
                          connected: panel.connected,
                          onTap: _controller.panels.length > 1
                              ? () => unawaited(_showTargetPicker(context))
                              : null,
                        ),
                      ),
                    ),
                  ),
                ],
                bottom: const PreferredSize(
                  preferredSize: Size.fromHeight(1),
                  child: Divider(height: 1),
                ),
              ),
              body: Column(
                children: [
                  _buildTransferStatusStrip(panel.deviceKey, panel.name),
                  Expanded(
                    child: isDesktop
                        ? PhotoEditorDesktopWorkbench(
                            controller: _controller,
                            canSend: canSend,
                          )
                        : PhotoEditorMobileFlow(
                            controller: _controller,
                            canSend: canSend,
                          ),
                  ),
                ],
              ),
            );
          },
        );
      },
    );
  }

  Widget _buildTransferStatusStrip(String? deviceKey, String panelName) {
    if (deviceKey == null) return const SizedBox.shrink();
    if (_seededDevices.add(deviceKey)) {
      final existing = widget.ble.reportForDevice(deviceKey);
      if (existing != null && existing.outcome != 'uncertain') {
        _dismissedReports[deviceKey] = existing;
      }
    }
    return ListenableBuilder(
      listenable: widget.ble,
      builder: (context, _) {
        final isUploading = widget.ble.isUploadingDevice(deviceKey);
        final progress = widget.ble.progressForDevice(deviceKey);
        final rawReport = widget.ble.reportForDevice(deviceKey);
        final report =
            (rawReport != null &&
                identical(rawReport, _dismissedReports[deviceKey]))
            ? null
            : rawReport;
        final previous = isUploading ? _lastActiveByDevice[deviceKey] : null;
        final snapshot = TransferStatusSnapshot.fromBle(
          progress: progress,
          isUploading: isUploading,
          report: report,
          displayName: panelName,
          previous: previous,
        );
        if (isUploading) {
          _lastActiveByDevice[deviceKey] = snapshot;
        } else {
          _lastActiveByDevice.remove(deviceKey);
        }
        if (snapshot.isIdle) return const SizedBox.shrink();
        return Padding(
          padding: const EdgeInsets.fromLTRB(12, 8, 12, 4),
          child: TransferStatusPanel.compactInline(
            snapshot: snapshot,
            onCancel: isUploading
                ? () => unawaited(widget.ble.cancelUpload(deviceKey: deviceKey))
                : null,
            onDismiss: !isUploading && report != null
                ? () {
                    if (report.outcome == 'uncertain') {
                      widget.ble.acknowledgeUncertainUpload(deviceKey);
                    }
                    setState(() => _dismissedReports[deviceKey] = report);
                  }
                : null,
          ),
        );
      },
    );
  }
}
