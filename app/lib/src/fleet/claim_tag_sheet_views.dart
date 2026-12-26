part of 'claim_tag_sheet.dart';

class _ScanAndClaimTabBody extends StatelessWidget {
  const _ScanAndClaimTabBody({
    required this.fleet,
    required this.flow,
    required this.candidates,
    required this.isScanning,
    required this.onScanToggle,
    required this.onClaimTag,
  });

  final FleetController fleet;
  final FleetClaimFlowState flow;
  final List<FleetTagEntry> candidates;
  final bool isScanning;
  final VoidCallback onScanToggle;
  final ValueChanged<FleetTagEntry> onClaimTag;

  @override
  Widget build(BuildContext context) {
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        if (flow.phase != FleetClaimPhase.idle) ...[
          _ClaimFlowStatusBanner(
            flow: flow,
            onCancel: flow.isBusy ? fleet.cancelActiveClaim : null,
            onDismiss: flow.isBusy ? null : fleet.resetClaimFlow,
          ),
          const SizedBox(height: 12),
        ],
        Row(
          children: [
            Expanded(
              child: Text(
                'Nearby & Known Tags (${candidates.length})',
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.charcoal,
                ),
              ),
            ),
            const SizedBox(width: 8),
            OutlinedButton.icon(
              onPressed: onScanToggle,
              icon: Icon(
                isScanning ? Icons.stop : Icons.radar_rounded,
                size: 16,
              ),
              label: Text(isScanning ? 'Stop Scan' : 'Scan Nearby'),
            ),
          ],
        ),
        const SizedBox(height: 10),
        if (candidates.isEmpty)
          Container(
            padding: const EdgeInsets.all(20),
            decoration: BoxDecoration(
              color: StudioColors.canvas,
              borderRadius: BorderRadius.circular(StudioRadii.control),
              border: Border.all(color: StudioColors.hairline),
            ),
            child: const Text(
              'No nearby OpenDisplay tags detected yet. Tap Scan Nearby to wake and discover tags.',
              textAlign: TextAlign.center,
              style: TextStyle(fontSize: 12.5, color: StudioColors.mutedInk),
            ),
          )
        else
          ConstrainedBox(
            constraints: const BoxConstraints(maxHeight: 340),
            child: ListView.separated(
              shrinkWrap: true,
              itemCount: candidates.length,
              separatorBuilder: (_, _) => const SizedBox(height: 8),
              itemBuilder: (context, idx) => _ClaimCandidateTile(
                tag: candidates[idx],
                flow: flow,
                onCancel: fleet.cancelActiveClaim,
                onClaim: () => onClaimTag(candidates[idx]),
              ),
            ),
          ),
      ],
    );
  }
}

class _ClaimCandidateTile extends StatelessWidget {
  const _ClaimCandidateTile({
    required this.tag,
    required this.flow,
    required this.onCancel,
    required this.onClaim,
  });

  final FleetTagEntry tag;
  final FleetClaimFlowState flow;
  final VoidCallback onCancel;
  final VoidCallback onClaim;

  @override
  Widget build(BuildContext context) {
    final isClaimingThis =
        flow.isBusy && flow.canonicalHardwareKey == tag.hardwareKey;
    final isLocked = tag.claimState == FleetClaimState.locked;
    final isClaimed = tag.claimState == FleetClaimState.claimed;

    return Container(
      key: ValueKey('claim_candidate_${tag.hardwareKey}'),
      padding: const EdgeInsets.all(12),
      decoration: BoxDecoration(
        color: StudioColors.surfaceCard,
        borderRadius: BorderRadius.circular(StudioRadii.control),
        border: Border.all(
          color: isClaimingThis
              ? StudioColors.terracotta
              : StudioColors.hairline,
        ),
      ),
      child: Row(
        children: [
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  tag.displayName,
                  style: const TextStyle(
                    fontWeight: FontWeight.w600,
                    fontSize: 14,
                    color: StudioColors.charcoal,
                  ),
                ),
                const SizedBox(height: 2),
                Text(
                  'ID: ${tag.hardwareKey} · ${tag.panelSubtitle}',
                  style: const TextStyle(
                    fontSize: 11.5,
                    color: StudioColors.mutedInk,
                  ),
                ),
                const SizedBox(height: 4),
                Wrap(
                  spacing: 6,
                  runSpacing: 4,
                  children: [
                    _SmallBadge(
                      label: tag.claimState.label,
                      color: isClaimed
                          ? StudioColors.sageSuccess
                          : isLocked
                          ? StudioColors.crimsonAccent
                          : StudioColors.mutedInk,
                    ),
                    if (tag.compatibility.fw3Sec2Capable)
                      const _SmallBadge(
                        label: 'FW 3.0 SEC2',
                        color: StudioColors.terracotta,
                      ),
                    if (tag.telemetry.isStale)
                      const _SmallBadge(
                        label: 'Stale telemetry',
                        color: StudioColors.crimsonAccent,
                      ),
                  ],
                ),
              ],
            ),
          ),
          const SizedBox(width: 8),
          if (isClaimingThis)
            OutlinedButton(
              key: const ValueKey('cancel_claim_button'),
              onPressed: onCancel,
              child: const Text('Cancel'),
            )
          else
            FilledButton(
              key: ValueKey('claim_action_${tag.hardwareKey}'),
              onPressed: flow.isBusy ? null : onClaim,
              child: Text(
                isClaimed
                    ? 'Re-Claim'
                    : isLocked
                    ? 'Retry Claim'
                    : 'Claim SEC2',
              ),
            ),
        ],
      ),
    );
  }
}

class _ImportKeyTabBody extends StatelessWidget {
  const _ImportKeyTabBody({
    required this.controller,
    required this.candidates,
    required this.onSubmit,
  });

  final ClaimTagSheetController controller;
  final List<FleetTagEntry> candidates;
  final VoidCallback onSubmit;

  @override
  Widget build(BuildContext context) {
    final importState = controller.importState;
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        const Text(
          'Paste a 32-char hex key, 16-byte base64 key, or opendisplay.org/l/?... QR URL from Home Assistant or `od` CLI to store it encrypted in the Studio vault.',
          style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
        ),
        if (candidates.isNotEmpty) ...[
          const SizedBox(height: 10),
          Wrap(
            spacing: 6,
            runSpacing: 6,
            children: [
              for (final tag in candidates)
                ActionChip(
                  label: Text(
                    tag.displayName,
                    style: const TextStyle(fontSize: 11.5),
                  ),
                  onPressed: () => controller.prefillCandidate(tag),
                ),
            ],
          ),
        ],
        const SizedBox(height: 10),
        TextField(
          key: const ValueKey('import_key_hardware_id_field'),
          controller: controller.hwIdController,
          decoration: const InputDecoration(
            labelText: 'Tag Hardware ID / MAC',
            hintText: 'aa:bb:cc:dd:ee:01',
            isDense: true,
          ),
        ),
        const SizedBox(height: 10),
        TextField(
          key: const ValueKey('import_key_display_name_field'),
          controller: controller.nameController,
          decoration: const InputDecoration(
            labelText: 'Display Name (optional)',
            hintText: 'Living Room Desk',
            isDense: true,
          ),
        ),
        const SizedBox(height: 10),
        TextField(
          key: const ValueKey('import_key_hex_field'),
          controller: controller.keyHexController,
          autocorrect: false,
          enableSuggestions: false,
          decoration: const InputDecoration(
            labelText: 'Device Key (Hex, Base64, or QR URL)',
            hintText: '32-char hex, base64, or https://opendisplay.org/l/?...',
            helperText:
                'Accepts 32-char hex (with optional 0x/colons/spaces), 16-byte base64, or opendisplay.org/l/?... URL.',
            isDense: true,
          ),
        ),
        switch (importState) {
          ClaimImportError(:final message) => Padding(
            padding: const EdgeInsets.only(top: 8),
            child: Text(
              message,
              key: const ValueKey('import_key_error_text'),
              style: const TextStyle(
                fontSize: 12,
                color: StudioColors.crimsonAccent,
                fontWeight: FontWeight.w500,
              ),
            ),
          ),
          ClaimImportSuccess(:final message) => Padding(
            padding: const EdgeInsets.only(top: 8),
            child: Text(
              message,
              key: const ValueKey('import_key_success_text'),
              style: const TextStyle(
                fontSize: 12,
                color: StudioColors.sageSuccess,
                fontWeight: FontWeight.w600,
              ),
            ),
          ),
          ClaimImportIdle() || ClaimImportBusy() => const SizedBox.shrink(),
        },
        const SizedBox(height: 12),
        FilledButton.icon(
          key: const ValueKey('import_key_submit_button'),
          onPressed: controller.isImportBusy ? null : onSubmit,
          icon: const Icon(Icons.download_done_outlined, size: 17),
          label: Text(controller.isImportBusy ? 'Importing…' : 'Import Key'),
        ),
      ],
    );
  }
}
