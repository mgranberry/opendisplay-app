part of 'claim_tag_sheet.dart';

class _ClaimFlowStatusBanner extends StatelessWidget {
  const _ClaimFlowStatusBanner({
    required this.flow,
    this.onCancel,
    this.onDismiss,
  });

  final FleetClaimFlowState flow;
  final VoidCallback? onCancel;
  final VoidCallback? onDismiss;

  @override
  Widget build(BuildContext context) {
    final isErrorOrRejected =
        flow.phase == FleetClaimPhase.rejected ||
        flow.phase == FleetClaimPhase.error;
    final isSuccess = flow.phase == FleetClaimPhase.succeeded;
    final accent = isSuccess
        ? StudioColors.sageSuccess
        : isErrorOrRejected
        ? StudioColors.crimsonAccent
        : StudioColors.terracotta;
    final title = switch (flow.phase) {
      FleetClaimPhase.claiming => 'Claiming Tag…',
      FleetClaimPhase.succeeded => 'Tag Claimed (FW 3.0 SEC2)',
      FleetClaimPhase.cancelled => 'Claim Cancelled',
      FleetClaimPhase.rejected => 'Claim Rejected',
      FleetClaimPhase.error => 'Claim Error',
      FleetClaimPhase.idle => '',
    };

    return Container(
      key: const ValueKey('claim_flow_status_banner'),
      padding: const EdgeInsets.all(12),
      decoration: BoxDecoration(
        color: StudioColors.terracottaSoft,
        borderRadius: BorderRadius.circular(StudioRadii.control),
        border: Border.all(color: accent.withValues(alpha: 0.5)),
      ),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          if (flow.isBusy)
            const Padding(
              padding: EdgeInsets.only(top: 2),
              child: SizedBox(
                width: 16,
                height: 16,
                child: CircularProgressIndicator(
                  strokeWidth: 2,
                  color: StudioColors.terracotta,
                ),
              ),
            )
          else
            Icon(
              isSuccess
                  ? Icons.check_circle_outline
                  : isErrorOrRejected
                  ? Icons.gpp_bad_outlined
                  : Icons.info_outline,
              size: 18,
              color: accent,
            ),
          const SizedBox(width: 10),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  title,
                  style: TextStyle(
                    fontSize: 13,
                    fontWeight: FontWeight.w700,
                    color: accent,
                  ),
                ),
                if (flow.message != null) ...[
                  const SizedBox(height: 2),
                  Text(
                    flow.message!,
                    style: const TextStyle(
                      fontSize: 12,
                      color: StudioColors.charcoal,
                    ),
                  ),
                ],
                if (flow.canonicalHardwareKey != null) ...[
                  const SizedBox(height: 2),
                  Text(
                    'Device ID preserved: ${flow.canonicalHardwareKey}',
                    style: const TextStyle(
                      fontSize: 11,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                ],
              ],
            ),
          ),
          if (onCancel != null)
            TextButton(onPressed: onCancel, child: const Text('Cancel'))
          else if (onDismiss != null)
            IconButton(
              iconSize: 16,
              visualDensity: VisualDensity.compact,
              onPressed: onDismiss,
              icon: const Icon(Icons.close),
            ),
        ],
      ),
    );
  }
}

class _SmallBadge extends StatelessWidget {
  const _SmallBadge({required this.label, required this.color});

  final String label;
  final Color color;

  @override
  Widget build(BuildContext context) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 3),
      decoration: BoxDecoration(
        color: color.withValues(alpha: 0.1),
        borderRadius: BorderRadius.circular(6),
        border: Border.all(color: color.withValues(alpha: 0.35)),
      ),
      child: Text(
        label,
        style: TextStyle(
          fontSize: 10.5,
          fontWeight: FontWeight.w600,
          color: color,
        ),
      ),
    );
  }
}
