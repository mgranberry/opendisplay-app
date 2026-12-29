// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'smart_crop_controller.dart';
import 'smart_crop_models.dart';
import 'smart_crop_scroll_lock.dart';

/// Upward flick-to-send CTA and optional inline fallback status for
/// [SmartCropStudioPanel].
class SmartCropFlickToSendBar extends StatefulWidget {
  const SmartCropFlickToSendBar({
    super.key,
    required this.controller,
    required this.scrollLockTracker,
    this.transferStatusWidget,
  });

  final SmartCropController controller;
  final SmartCropScrollLockTracker scrollLockTracker;
  final Widget? transferStatusWidget;

  @override
  State<SmartCropFlickToSendBar> createState() =>
      _SmartCropFlickToSendBarState();
}

class _SmartCropFlickToSendBarState extends State<SmartCropFlickToSendBar> {
  double _dragDy = 0.0;

  @override
  Widget build(BuildContext context) {
    final ctrl = widget.controller;
    final progress = ctrl.transferProgress;
    final device = ctrl.targetDevice;
    final isBusy =
        progress.stage == SmartCropTransferStage.queued ||
        progress.stage == SmartCropTransferStage.sending;
    final externalStatus = widget.transferStatusWidget;

    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      mainAxisSize: MainAxisSize.min,
      children: [
        if (externalStatus != null && isBusy)
          externalStatus
        else ...[
          PointerScrollLock(
            tracker: widget.scrollLockTracker,
            child: GestureDetector(
              key: const ValueKey('flick_to_send_gesture_zone'),
              behavior: HitTestBehavior.opaque,
              onVerticalDragStart: (_) => _dragDy = 0.0,
              onVerticalDragUpdate: (d) => _dragDy += d.delta.dy,
              onVerticalDragEnd: (details) {
                final velocityY = details.primaryVelocity ?? 0.0;
                if (velocityY < -280.0 || _dragDy <= -36.0) {
                  unawaited(ctrl.flickSend());
                }
                _dragDy = 0.0;
              },
              onVerticalDragCancel: () => _dragDy = 0.0,
              onTap: isBusy ? null : () => unawaited(ctrl.flickSend()),
              child: Container(
                padding: const EdgeInsets.symmetric(
                  horizontal: 14,
                  vertical: 12,
                ),
                decoration: BoxDecoration(
                  color: StudioColors.terracotta,
                  borderRadius: BorderRadius.circular(StudioRadii.control),
                ),
                child: Row(
                  mainAxisAlignment: MainAxisAlignment.center,
                  children: [
                    Icon(
                      isBusy ? Icons.sync_rounded : Icons.swipe_up_rounded,
                      color: Colors.white,
                      size: 18,
                    ),
                    const SizedBox(width: 8),
                    Flexible(
                      child: Text(
                        isBusy
                            ? (progress.message ??
                                  'Sending to ${device.displayName}…')
                            : 'Flick Up to Send · ${device.supportsPipe ? 'Pipe' : 'Standard'}',
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 13.5,
                          fontWeight: FontWeight.w600,
                          color: Colors.white,
                        ),
                      ),
                    ),
                  ],
                ),
              ),
            ),
          ),
        ],
        if (progress.downgradedNotice != null) ...[
          const SizedBox(height: 8),
          Container(
            key: const ValueKey('flick_send_downgrade_banner'),
            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 7),
            decoration: BoxDecoration(
              color: StudioColors.terracottaSoft,
              borderRadius: BorderRadius.circular(8),
              border: Border.all(color: StudioColors.terracotta),
            ),
            child: Row(
              children: [
                const Icon(
                  Icons.info_outline_rounded,
                  size: 15,
                  color: StudioColors.terracotta,
                ),
                const SizedBox(width: 6),
                Expanded(
                  child: Text(
                    progress.downgradedNotice!,
                    style: const TextStyle(
                      fontSize: 12,
                      color: StudioColors.charcoal,
                    ),
                  ),
                ),
              ],
            ),
          ),
        ],
        if (externalStatus != null && !isBusy)
          externalStatus
        else if (externalStatus == null &&
            (isBusy ||
                (progress.stage == SmartCropTransferStage.completed &&
                    progress.message != null) ||
                ctrl.sendError != null)) ...[
          const SizedBox(height: 8),
          Container(
            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
            decoration: BoxDecoration(
              color: StudioColors.surfaceCard,
              borderRadius: BorderRadius.circular(10),
              border: Border.all(
                color: ctrl.sendError != null
                    ? StudioColors.crimsonAccent.withValues(alpha: 0.4)
                    : StudioColors.hairline,
              ),
            ),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                if (isBusy)
                  ClipRRect(
                    borderRadius: BorderRadius.circular(4),
                    child: LinearProgressIndicator(
                      key: const ValueKey('flick_send_progress_bar'),
                      minHeight: 5,
                      value: progress.fraction > 0 ? progress.fraction : null,
                      color: StudioColors.terracotta,
                      backgroundColor: StudioColors.hairline,
                    ),
                  ),
                if (progress.stage == SmartCropTransferStage.completed &&
                    progress.message != null)
                  Row(
                    children: [
                      const Icon(
                        Icons.check_circle_outline_rounded,
                        size: 15,
                        color: StudioColors.sageSuccess,
                      ),
                      const SizedBox(width: 6),
                      Expanded(
                        child: Text(
                          progress.message!,
                          key: const ValueKey('flick_send_completed_status'),
                          style: const TextStyle(
                            fontSize: 12,
                            fontWeight: FontWeight.w500,
                            color: StudioColors.sageSuccess,
                          ),
                        ),
                      ),
                    ],
                  ),
                if (ctrl.sendError != null)
                  Row(
                    children: [
                      const Icon(
                        Icons.error_outline_rounded,
                        size: 15,
                        color: StudioColors.crimsonAccent,
                      ),
                      const SizedBox(width: 6),
                      Expanded(
                        child: Text(
                          ctrl.sendError!,
                          key: const ValueKey('flick_send_error_text'),
                          style: const TextStyle(
                            fontSize: 12,
                            fontWeight: FontWeight.w500,
                            color: StudioColors.crimsonAccent,
                          ),
                        ),
                      ),
                    ],
                  ),
              ],
            ),
          ),
        ],
      ],
    );
  }
}
