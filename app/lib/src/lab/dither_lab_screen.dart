// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../ble/universal_ble_adapter.dart';
import '../intake/image_intake.dart';
import '../theme/studio_theme.dart';
import 'dither_lab_controller.dart';
import 'dither_lab_controls.dart';
import 'dither_lab_preview.dart';

/// Isolated Dither Lab A/B screen for comparing experimental Rust halftoning
/// algorithms and sending any result to a real panel in 1 tap.
class DitherLabScreen extends StatefulWidget {
  const DitherLabScreen({
    super.key,
    required this.ble,
    this.intake,
    this.controller,
  });

  final BleBridgeController ble;
  final ImageIntakeController? intake;
  final DitherLabController? controller;

  @override
  State<DitherLabScreen> createState() => _DitherLabScreenState();
}

class _DitherLabScreenState extends State<DitherLabScreen> {
  late final DitherLabController _controller;
  late final bool _ownsController;

  @override
  void initState() {
    super.initState();
    _ownsController = widget.controller == null;
    _controller =
        widget.controller ??
        DitherLabController(ble: widget.ble, intake: widget.intake);
    unawaited(_controller.initialize());
  }

  @override
  void dispose() {
    if (_ownsController) _controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: _controller,
      builder: (context, _) {
        final ctrl = _controller;
        return ListView(
          key: const ValueKey('dither_lab_screen'),
          padding: const EdgeInsets.all(16),
          children: [
            _buildTopActions(ctrl),
            const SizedBox(height: 12),
            if (ctrl.sendError != null || ctrl.renderError != null) ...[
              _StatusBanner(
                key: const ValueKey('dither_lab_error_banner'),
                message: ctrl.sendError ?? ctrl.renderError!,
                isError: true,
              ),
              const SizedBox(height: 12),
            ] else if (ctrl.sendStatusMessage != null) ...[
              _StatusBanner(
                key: const ValueKey('dither_lab_status_banner'),
                message: ctrl.sendStatusMessage!,
                isError: false,
              ),
              const SizedBox(height: 12),
            ],
            DitherLabPreviewCard(controller: ctrl),
            const SizedBox(height: 12),
            DitherLabPanelSelector(controller: ctrl),
            const SizedBox(height: 12),
            DitherLabMethodSelector(controller: ctrl),
            const SizedBox(height: 12),
            DitherLabTuningCard(controller: ctrl),
          ],
        );
      },
    );
  }

  Widget _buildTopActions(DitherLabController ctrl) {
    final panel = ctrl.selectedPanel;
    final canPick = widget.intake != null;

    return Wrap(
      spacing: 10,
      runSpacing: 8,
      crossAxisAlignment: WrapCrossAlignment.center,
      children: [
        OutlinedButton.icon(
          key: const ValueKey('dither_lab_pick_photo_button'),
          onPressed: canPick ? () => unawaited(ctrl.pickPhoto()) : null,
          icon: const Icon(Icons.photo_library_outlined, size: 18),
          label: Text(ctrl.hasPhoto ? 'Change Photo' : 'Pick Photo'),
        ),
        FilledButton.icon(
          key: const ValueKey('dither_lab_send_button'),
          onPressed: ctrl.isSending
              ? null
              : () => unawaited(ctrl.sendToSelectedPanel()),
          icon: ctrl.isSending
              ? const SizedBox(
                  width: 15,
                  height: 15,
                  child: CircularProgressIndicator(
                    strokeWidth: 2,
                    color: Colors.white,
                  ),
                )
              : const Icon(Icons.send_rounded, size: 17),
          label: Text(
            ctrl.isSending
                ? 'Sending…'
                : (panel.isOfflineFallback
                      ? 'Send to Panel'
                      : 'Send to ${panel.name}'),
          ),
        ),
      ],
    );
  }
}

class _StatusBanner extends StatelessWidget {
  const _StatusBanner({
    super.key,
    required this.message,
    required this.isError,
  });

  final String message;
  final bool isError;

  @override
  Widget build(BuildContext context) {
    final fg = isError ? StudioColors.crimsonAccent : StudioColors.sageSuccess;
    final bg = isError ? const Color(0xFFFCECEC) : const Color(0xFFEAF3EC);
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 10),
      decoration: BoxDecoration(
        color: bg,
        borderRadius: BorderRadius.circular(StudioRadii.control),
        border: Border.all(color: fg.withValues(alpha: 0.35)),
      ),
      child: Row(
        children: [
          Icon(
            isError ? Icons.error_outline : Icons.check_circle_outline,
            size: 18,
            color: fg,
          ),
          const SizedBox(width: 8),
          Expanded(
            child: Text(
              message,
              style: TextStyle(
                fontSize: 12.5,
                fontWeight: FontWeight.w500,
                color: fg,
              ),
            ),
          ),
        ],
      ),
    );
  }
}
