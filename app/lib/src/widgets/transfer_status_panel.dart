// ignore_for_file: deprecated_member_use
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'studio_primitives.dart';
import 'transfer_progress_card.dart';
import 'transfer_status_view.dart';

/// Shared transfer progress & report panel used across Studio send surfaces.
///
/// - [TransferStatusPanel.cardStage] renders the full Displays-card stage
///   preserving `ValueKey('upload_stage')` and `ValueKey('report_stage')`.
/// - [TransferStatusPanel.compactInline] renders a compact bar beneath a Send
///   CTA in Photo Studio, Interactive Smart Crop, and Split Loupe.
class TransferStatusPanel extends StatelessWidget {
  const TransferStatusPanel.cardStage({
    super.key,
    required this.snapshot,
    this.onCancel,
    this.onDismiss,
  }) : _compact = false;

  const TransferStatusPanel.compactInline({
    super.key,
    required this.snapshot,
    this.onCancel,
    this.onDismiss,
  }) : _compact = true;

  final TransferStatusSnapshot snapshot;
  final VoidCallback? onCancel;
  final VoidCallback? onDismiss;
  final bool _compact;

  @override
  Widget build(BuildContext context) {
    return switch (snapshot.phase) {
      TransferIdle() => const SizedBox.shrink(),
      TransferActive() && final active => _compact
          ? _buildCompactActive(active)
          : _buildCardActive(active),
      TransferCompleted(message: final msg) => _buildReport(
        message: msg,
        tone: StudioColors.sageSuccess,
        icon: Icons.check_circle_rounded,
        actionLabel: 'Done',
      ),
      TransferCancelled(message: final msg) => _buildReport(
        message: msg,
        tone: StudioColors.mutedInk,
        icon: Icons.cancel_outlined,
        actionLabel: 'Dismiss',
      ),
      TransferUncertain(message: final msg) => _buildReport(
        message: msg,
        tone: StudioColors.amberWarning,
        icon: Icons.warning_amber_rounded,
        actionLabel: 'Acknowledge',
      ),
      TransferFailed(message: final msg) => _buildReport(
        message: msg,
        tone: StudioColors.crimsonAccent,
        icon: Icons.error_outline_rounded,
        actionLabel: 'Dismiss',
      ),
    };
  }

  Widget _buildCardActive(TransferActive active) {
    return Padding(
      key: const ValueKey('upload_stage'),
      padding: const EdgeInsets.only(top: 14),
      child: Container(
        padding: const EdgeInsets.all(14),
        decoration: BoxDecoration(
          color: StudioColors.canvas,
          borderRadius: BorderRadius.circular(14),
          border: Border.all(color: StudioColors.hairline),
        ),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Row(
              children: [
                Expanded(
                  child: Text(
                    active.detail,
                    style: const TextStyle(
                      fontSize: 12.5,
                      fontWeight: FontWeight.w500,
                      color: StudioColors.charcoal,
                      fontFeatures: [ui.FontFeature.tabularFigures()],
                    ),
                  ),
                ),
                Text(
                  '${snapshot.percent}%',
                  style: const TextStyle(
                    fontSize: 13,
                    fontWeight: FontWeight.w700,
                    color: StudioColors.terracotta,
                    fontFeatures: [ui.FontFeature.tabularFigures()],
                  ),
                ),
              ],
            ),
            const SizedBox(height: 8),
            TransferProgressBar(
              ackedFraction: active.ackedFraction,
              sentFraction: active.sentFraction,
              active: true,
              refreshing: active.refreshing,
              height: 8,
              trackColor: StudioColors.pillSurface,
            ),
            if (onCancel != null) ...[
              const SizedBox(height: 10),
              Align(
                alignment: Alignment.centerRight,
                child: StudioSecondaryButton(
                  label: 'Cancel',
                  onPressed: onCancel,
                ),
              ),
            ],
          ],
        ),
      ),
    );
  }

  Widget _buildCompactActive(TransferActive active) {
    return Container(
      key: const ValueKey('transfer_status_compact_active'),
      width: double.infinity,
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
      decoration: BoxDecoration(
        color: StudioColors.canvas,
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: StudioColors.hairline),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        mainAxisSize: MainAxisSize.min,
        children: [
          Row(
            children: [
              Expanded(
                child: Text(
                  active.detail,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    fontSize: 12,
                    fontWeight: FontWeight.w500,
                    color: StudioColors.charcoal,
                    fontFeatures: [ui.FontFeature.tabularFigures()],
                  ),
                ),
              ),
              const SizedBox(width: 8),
              Text(
                '${snapshot.percent}%',
                style: const TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.w700,
                  color: StudioColors.terracotta,
                  fontFeatures: [ui.FontFeature.tabularFigures()],
                ),
              ),
              if (onCancel != null) ...[
                const SizedBox(width: 8),
                TextButton(
                  onPressed: onCancel,
                  style: TextButton.styleFrom(
                    visualDensity: VisualDensity.compact,
                    padding: const EdgeInsets.symmetric(horizontal: 8),
                    minimumSize: const Size(0, 28),
                  ),
                  child: const Text('Cancel'),
                ),
              ],
            ],
          ),
          const SizedBox(height: 6),
          TransferProgressBar(
            ackedFraction: active.ackedFraction,
            sentFraction: active.sentFraction,
            active: true,
            refreshing: active.refreshing,
            height: 6,
            trackColor: StudioColors.pillSurface,
          ),
        ],
      ),
    );
  }

  Widget _buildReport({
    required String message,
    required Color tone,
    required IconData icon,
    required String actionLabel,
  }) {
    final bgAlpha = snapshot.tone == TransferTone.success ? 0.10 : 0.08;
    final content = Container(
      padding: EdgeInsets.symmetric(
        horizontal: _compact ? 12 : 14,
        vertical: _compact ? 8 : 12,
      ),
      decoration: BoxDecoration(
        color: tone.withValues(alpha: bgAlpha),
        borderRadius: BorderRadius.circular(_compact ? 10 : 14),
        border: Border.all(color: tone.withValues(alpha: 0.35)),
      ),
      child: Row(
        children: [
          Icon(icon, color: tone, size: _compact ? 18 : 20),
          const SizedBox(width: 10),
          Expanded(
            child: Text(
              message,
              style: TextStyle(
                fontSize: _compact ? 12 : 13,
                fontWeight: FontWeight.w600,
                color: tone,
              ),
            ),
          ),
          if (onDismiss != null)
            TextButton(
              onPressed: onDismiss,
              style: _compact
                  ? TextButton.styleFrom(
                      visualDensity: VisualDensity.compact,
                      padding: const EdgeInsets.symmetric(horizontal: 8),
                      minimumSize: const Size(0, 28),
                    )
                  : null,
              child: Text(actionLabel),
            ),
        ],
      ),
    );

    if (_compact) {
      return KeyedSubtree(
        key: const ValueKey('transfer_status_compact_report'),
        child: content,
      );
    }
    return Padding(
      key: const ValueKey('report_stage'),
      padding: const EdgeInsets.only(top: 14),
      child: content,
    );
  }
}

/// Unified in-place send CTA & transfer progress stage shared across Photo
/// Studio, Split Loupe, and Smart Crop.
///
/// Morphs smoothly in the exact same bottom slot:
/// - `TransferIdle` -> ONE primary [StudioPrimaryButton] (never a spinner-icon
///   button stacked with a separate top banner).
/// - `TransferActive` -> [TransferStatusPanel.compactInline] with dual-layer
///   [TransferProgressBar], tabular percentage, and clean `Cancel`.
/// - `TransferCompleted` / `Cancelled` / `Uncertain` / `Failed` -> calm report
///   banner with `Done` / `Dismiss` / `Acknowledge`.
class StudioSendActionStage extends StatelessWidget {
  const StudioSendActionStage({
    super.key,
    required this.snapshot,
    required this.buttonLabel,
    required this.onSend,
    this.buttonKey,
    this.buttonIcon = Icons.send_rounded,
    this.isLocalBusy = false,
    this.onCancel,
    this.onDismiss,
  });

  final TransferStatusSnapshot snapshot;
  final String buttonLabel;
  final VoidCallback? onSend;
  final Key? buttonKey;
  final IconData buttonIcon;
  final bool isLocalBusy;
  final VoidCallback? onCancel;
  final VoidCallback? onDismiss;

  @override
  Widget build(BuildContext context) {
    final effectiveSnapshot = (snapshot.isIdle && isLocalBusy)
        ? TransferStatusSnapshot.fromBle(
            progress: null,
            isUploading: true,
            report: null,
          )
        : snapshot;

    final Widget child;
    if (effectiveSnapshot.isIdle) {
      child = KeyedSubtree(
        key: const ValueKey('send_stage_idle'),
        child: StudioPrimaryButton(
          key: buttonKey,
          label: buttonLabel,
          icon: buttonIcon,
          onPressed: onSend,
        ),
      );
    } else {
      child = KeyedSubtree(
        key: ValueKey('send_stage_${effectiveSnapshot.phase.runtimeType}'),
        child: TransferStatusPanel.compactInline(
          snapshot: effectiveSnapshot,
          onCancel: effectiveSnapshot.isActive ? onCancel : null,
          onDismiss: effectiveSnapshot.hasReport ? onDismiss : null,
        ),
      );
    }

    return AnimatedSize(
      duration: const Duration(milliseconds: 200),
      curve: Curves.easeOutCubic,
      alignment: Alignment.bottomCenter,
      child: AnimatedSwitcher(
        duration: const Duration(milliseconds: 180),
        switchInCurve: Curves.easeOutCubic,
        switchOutCurve: Curves.easeInCubic,
        child: child,
      ),
    );
  }
}
