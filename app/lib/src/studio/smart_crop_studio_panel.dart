// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'radial_rotation_dial.dart';
import 'smart_crop_controller.dart';
import 'smart_crop_flick_bar.dart';
import 'smart_crop_models.dart';
import 'smart_crop_viewport.dart';

/// Complete adaptive Smart Crop & Flick-to-Send Studio workspace (`OD-56`).
///
/// Owns a single [SmartCropScrollLockTracker] shared across [SmartCropViewport],
/// [RadialRotationDial], and [_FlickToSendBar] so multi-touch never unlocks an
/// ancestor scroll view prematurely and disposal never calls `setState`
/// synchronously.
class SmartCropStudioPanel extends StatefulWidget {
  const SmartCropStudioPanel({
    super.key,
    required this.controller,
    this.viewportHeight = 250,
    this.onPointerDragStateChanged,
    this.transferStatusWidget,
  });

  final SmartCropController controller;
  final double viewportHeight;
  final ValueChanged<bool>? onPointerDragStateChanged;
  final Widget? transferStatusWidget;

  @override
  State<SmartCropStudioPanel> createState() => _SmartCropStudioPanelState();
}

class _SmartCropStudioPanelState extends State<SmartCropStudioPanel> {
  late final SmartCropScrollLockTracker _scrollLockTracker;

  @override
  void initState() {
    super.initState();
    _scrollLockTracker = SmartCropScrollLockTracker(
      onDragStateChanged: widget.onPointerDragStateChanged,
    );
  }

  @override
  void didUpdateWidget(covariant SmartCropStudioPanel oldWidget) {
    super.didUpdateWidget(oldWidget);
    _scrollLockTracker.onDragStateChanged = widget.onPointerDragStateChanged;
  }

  @override
  Widget build(BuildContext context) {
    final controller = widget.controller;
    return AnimatedBuilder(
      animation: controller,
      builder: (context, _) {
        final device = controller.targetDevice;
        final frame = controller.renderedFrame;
        return LayoutBuilder(
          builder: (context, constraints) {
            final isDesktop = constraints.maxWidth >= StudioBreakpoints.desktop;
            return Card(
              child: Padding(
                padding: const EdgeInsets.all(14),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    _HeaderBar(
                      device: device,
                      frame: frame,
                      onAutoFrame: () =>
                          unawaited(controller.applySmartSaliencyCrop()),
                    ),
                    const SizedBox(height: 12),
                    SmartCropViewport(
                      controller: controller,
                      height: widget.viewportHeight,
                      scrollLockTracker: _scrollLockTracker,
                    ),
                    const SizedBox(height: 12),
                    if (isDesktop)
                      _DesktopRotationControls(
                        controller: controller,
                        scrollLockTracker: _scrollLockTracker,
                      )
                    else
                      _MobileSelectAndRotateControls(
                        controller: controller,
                        scrollLockTracker: _scrollLockTracker,
                      ),
                    const SizedBox(height: 12),
                    SmartCropFlickToSendBar(
                      controller: controller,
                      scrollLockTracker: _scrollLockTracker,
                      transferStatusWidget: widget.transferStatusWidget,
                    ),
                  ],
                ),
              ),
            );
          },
        );
      },
    );
  }
}

class _HeaderBar extends StatelessWidget {
  const _HeaderBar({
    required this.device,
    required this.frame,
    required this.onAutoFrame,
  });

  final SmartCropTargetDevice device;
  final SmartCropRenderedFrame? frame;
  final VoidCallback onAutoFrame;

  @override
  Widget build(BuildContext context) {
    final dimText = frame != null
        ? '${frame!.width}×${frame!.height} px'
        : '${device.panelWidth}×${device.panelHeight} px';

    return Row(
      children: [
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              const Text(
                'Smart Crop & Rotate',
                style: TextStyle(
                  fontSize: 15,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.charcoal,
                ),
              ),
              const SizedBox(height: 2),
              Text(
                '${device.displayName} · $dimText',
                key: const ValueKey('smart_crop_panel_dimensions'),
                style: const TextStyle(
                  fontSize: 12,
                  color: StudioColors.mutedInk,
                ),
              ),
            ],
          ),
        ),
        OutlinedButton.icon(
          key: const ValueKey('smart_crop_auto_saliency_btn'),
          onPressed: onAutoFrame,
          icon: const Icon(Icons.auto_fix_high_rounded, size: 15),
          label: const Text('Smart Frame'),
          style: OutlinedButton.styleFrom(
            visualDensity: VisualDensity.compact,
            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
          ),
        ),
      ],
    );
  }
}

class _MobileSelectAndRotateControls extends StatelessWidget {
  const _MobileSelectAndRotateControls({
    required this.controller,
    required this.scrollLockTracker,
  });

  final SmartCropController controller;
  final SmartCropScrollLockTracker scrollLockTracker;

  @override
  Widget build(BuildContext context) {
    final t = controller.transform;
    return Row(
      crossAxisAlignment: CrossAxisAlignment.center,
      children: [
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              _SquareActionCard(
                key: const ValueKey('btn_rotate_90_cw'),
                icon: Icons.rotate_right_rounded,
                label: 'Rotate 90°',
                onTap: () => unawaited(controller.rotateBy90(clockwise: true)),
              ),
              const SizedBox(height: 8),
              _SquareActionCard(
                key: const ValueKey('btn_rotate_180'),
                icon: Icons.rotate_90_degrees_cw_rounded,
                label: 'Rotate 180°',
                onTap: () => unawaited(controller.rotate180()),
              ),
            ],
          ),
        ),
        const SizedBox(width: 10),
        PointerScrollLock(
          tracker: scrollLockTracker,
          onPointerUp: () => unawaited(controller.commitDraftRotationDeg()),
          onPointerCancel: controller.cancelDraftRotationDeg,
          child: RadialRotationDial(
            angleDeg: controller.displayRotationDeg,
            onChanged: controller.setDraftRotationDeg,
            size: 118,
          ),
        ),
        const SizedBox(width: 10),
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              _SquareActionCard(
                key: const ValueKey('btn_fit_to_screen'),
                icon: Icons.fit_screen_rounded,
                label: 'Fit to Screen',
                selected: t.fitMode == SmartCropFitMode.contain,
                onTap: () => unawaited(
                  controller.setFitMode(
                    t.fitMode == SmartCropFitMode.contain
                        ? SmartCropFitMode.cover
                        : SmartCropFitMode.contain,
                  ),
                ),
              ),
              const SizedBox(height: 8),
              _SquareActionCard(
                key: const ValueKey('btn_crop_4_3'),
                icon: Icons.crop_rounded,
                label: 'Crop 4:3',
                selected:
                    t.fitMode == SmartCropFitMode.cover &&
                    t.aspectPreset == SmartCropAspectPreset.ratio4x3,
                onTap: () => unawaited(
                  controller.setAspectPreset(SmartCropAspectPreset.ratio4x3),
                ),
              ),
            ],
          ),
        ),
      ],
    );
  }
}

class _SquareActionCard extends StatelessWidget {
  const _SquareActionCard({
    super.key,
    required this.icon,
    required this.label,
    required this.onTap,
    this.selected = false,
  });

  final IconData icon;
  final String label;
  final VoidCallback onTap;
  final bool selected;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(10),
      child: Container(
        padding: const EdgeInsets.symmetric(vertical: 10, horizontal: 8),
        decoration: BoxDecoration(
          color: selected
              ? StudioColors.terracottaSoft
              : StudioColors.surfaceCard,
          borderRadius: BorderRadius.circular(10),
          border: Border.all(
            color: selected ? StudioColors.terracotta : StudioColors.hairline,
          ),
        ),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(
              icon,
              size: 18,
              color: selected ? StudioColors.terracotta : StudioColors.charcoal,
            ),
            const SizedBox(height: 4),
            Text(
              label,
              textAlign: TextAlign.center,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                fontSize: 11.5,
                fontWeight: FontWeight.w500,
                color: selected
                    ? StudioColors.terracotta
                    : StudioColors.charcoal,
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class _DesktopRotationControls extends StatelessWidget {
  const _DesktopRotationControls({
    required this.controller,
    required this.scrollLockTracker,
  });

  final SmartCropController controller;
  final SmartCropScrollLockTracker scrollLockTracker;

  @override
  Widget build(BuildContext context) {
    return Row(
      crossAxisAlignment: CrossAxisAlignment.center,
      children: [
        PointerScrollLock(
          tracker: scrollLockTracker,
          onPointerUp: () => unawaited(controller.commitDraftRotationDeg()),
          onPointerCancel: controller.cancelDraftRotationDeg,
          child: RadialRotationDial(
            angleDeg: controller.displayRotationDeg,
            onChanged: controller.setDraftRotationDeg,
            size: 126,
          ),
        ),
        const SizedBox(width: 14),
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              OutlinedButton.icon(
                key: const ValueKey('btn_rotate_90_ccw'),
                onPressed: () =>
                    unawaited(controller.rotateBy90(clockwise: false)),
                icon: const Icon(Icons.rotate_left_rounded, size: 16),
                label: const Text('Rotate 90° CCW'),
              ),
              const SizedBox(height: 6),
              OutlinedButton.icon(
                key: const ValueKey('btn_rotate_90_cw'),
                onPressed: () =>
                    unawaited(controller.rotateBy90(clockwise: true)),
                icon: const Icon(Icons.rotate_right_rounded, size: 16),
                label: const Text('Rotate 90° CW'),
              ),
              const SizedBox(height: 6),
              OutlinedButton.icon(
                key: const ValueKey('btn_rotate_180'),
                onPressed: () => unawaited(controller.rotate180()),
                icon: const Icon(Icons.rotate_90_degrees_cw_rounded, size: 16),
                label: const Text('Rotate 180°'),
              ),
              const SizedBox(height: 6),
              OutlinedButton.icon(
                key: const ValueKey('btn_straighten'),
                onPressed: () => unawaited(controller.straighten()),
                icon: const Icon(Icons.straighten_rounded, size: 16),
                label: const Text('Straighten'),
              ),
            ],
          ),
        ),
      ],
    );
  }
}
