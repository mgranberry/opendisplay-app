part of 'claim_tag_sheet.dart';

class _StaleTelemetryBanner extends StatelessWidget {
  const _StaleTelemetryBanner({
    required this.hardwareKey,
    required this.ageLabel,
  });

  final String hardwareKey;
  final String ageLabel;

  @override
  Widget build(BuildContext context) {
    return Container(
      key: ValueKey('stale_telemetry_banner_$hardwareKey'),
      padding: const EdgeInsets.all(10),
      decoration: BoxDecoration(
        color: StudioColors.terracottaSoft,
        borderRadius: BorderRadius.circular(StudioRadii.control),
        border: Border.all(
          color: StudioColors.crimsonAccent.withValues(alpha: 0.45),
        ),
      ),
      child: Row(
        children: [
          const Icon(
            Icons.schedule_outlined,
            size: 18,
            color: StudioColors.crimsonAccent,
          ),
          const SizedBox(width: 8),
          Expanded(
            child: Text(
              'Stale telemetry · Last heard $ageLabel',
              style: const TextStyle(
                fontSize: 12.5,
                fontWeight: FontWeight.w600,
                color: StudioColors.crimsonAccent,
              ),
            ),
          ),
        ],
      ),
    );
  }
}

class _VaultCompatibilitySection extends StatelessWidget {
  const _VaultCompatibilitySection({
    required this.authProtocol,
    required this.activeBadges,
  });

  final FleetAuthProtocol authProtocol;
  final List<String> activeBadges;

  @override
  Widget build(BuildContext context) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        const Text(
          'Device Compatibility',
          style: TextStyle(
            fontSize: 13,
            fontWeight: FontWeight.w600,
            color: StudioColors.charcoal,
          ),
        ),
        const SizedBox(height: 6),
        Wrap(
          spacing: 6,
          runSpacing: 6,
          children: [
            _SmallBadge(
              label: authProtocol.badgeLabel,
              color: authProtocol == FleetAuthProtocol.sec2Ecdh
                  ? StudioColors.terracotta
                  : StudioColors.mutedInk,
            ),
            for (final badge in activeBadges)
              _SmallBadge(label: badge, color: StudioColors.charcoal),
            if (activeBadges.isEmpty)
              const _SmallBadge(
                label: 'Standard E-Paper',
                color: StudioColors.mutedInk,
              ),
          ],
        ),
      ],
    );
  }
}

class _VaultSlotsSection extends StatelessWidget {
  const _VaultSlotsSection({
    required this.hardwareKey,
    required this.claimState,
    required this.keySlots,
    required this.aliases,
    required this.needsRebootAfterWrite,
  });

  final String hardwareKey;
  final FleetClaimState claimState;
  final List<FleetVaultSlot> keySlots;
  final List<FleetRouteAlias> aliases;
  final bool needsRebootAfterWrite;

  @override
  Widget build(BuildContext context) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Row(
          children: [
            const Icon(
              Icons.lock_outline,
              size: 16,
              color: StudioColors.terracotta,
            ),
            const SizedBox(width: 6),
            const Expanded(
              child: Text(
                'Protected Key Vault (Redacted)',
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.charcoal,
                ),
              ),
            ),
            const SizedBox(width: 8),
            _SmallBadge(
              label: claimState.label,
              color: claimState == FleetClaimState.claimed
                  ? StudioColors.sageSuccess
                  : claimState == FleetClaimState.locked
                  ? StudioColors.crimsonAccent
                  : StudioColors.mutedInk,
            ),
          ],
        ),
        const SizedBox(height: 8),
        Container(
          key: ValueKey('vault_slots_panel_$hardwareKey'),
          padding: const EdgeInsets.all(12),
          decoration: BoxDecoration(
            color: StudioColors.canvas,
            borderRadius: BorderRadius.circular(StudioRadii.control),
            border: Border.all(color: StudioColors.hairline),
          ),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              if (keySlots.isEmpty)
                const Text(
                  'No active key slots stored. Secret key bytes remain strictly inside the native SQLite vault.',
                  style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
                )
              else
                for (final slot in keySlots) ...[
                  Row(
                    children: [
                      Expanded(
                        child: Text(
                          '${slot.slotLabel} · ${slot.kindLabel}',
                          style: const TextStyle(
                            fontSize: 12.5,
                            fontWeight: FontWeight.w600,
                            color: StudioColors.charcoal,
                          ),
                        ),
                      ),
                      Text(
                        'Gen #${slot.generation} · Redacted',
                        style: const TextStyle(
                          fontSize: 11.5,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                    ],
                  ),
                  if ((slot.rotatedAtMs ?? slot.createdAtMs) > 0)
                    Padding(
                      padding: const EdgeInsets.only(top: 2),
                      child: ValueListenableBuilder<String>(
                        valueListenable: studioClockFormat,
                        builder: (context, clockPref, _) {
                          final tsMs = slot.rotatedAtMs ?? slot.createdAtMs;
                          final label = slot.rotatedAtMs != null
                              ? 'Rotated'
                              : 'Created';
                          return Text(
                            '$label ${formatClockDateTime(DateTime.fromMillisecondsSinceEpoch(tsMs), clockFormatOverride: clockPref)}',
                            style: const TextStyle(
                              fontSize: 10.5,
                              color: StudioColors.mutedInk,
                            ),
                          );
                        },
                      ),
                    ),
                  if (slot != keySlots.last) const Divider(height: 12),
                ],
              if (needsRebootAfterWrite) ...[
                const SizedBox(height: 8),
                const Text(
                  'Reboot required after key rotation or config write.',
                  style: TextStyle(
                    fontSize: 11.5,
                    fontWeight: FontWeight.w600,
                    color: StudioColors.terracotta,
                  ),
                ),
              ],
              if (aliases.isNotEmpty) ...[
                const SizedBox(height: 8),
                Text(
                  'Known routes: ${aliases.map((a) => '${a.routeKind.toUpperCase()} (${a.routeKey})').join(', ')}',
                  style: const TextStyle(
                    fontSize: 11,
                    color: StudioColors.mutedInk,
                  ),
                ),
              ],
            ],
          ),
        ),
      ],
    );
  }
}

class _VaultActionButtons extends StatelessWidget {
  const _VaultActionButtons({
    required this.hardwareKey,
    required this.claimState,
    required this.hasKeySlots,
    required this.isBusy,
    required this.onClaim,
    required this.onCopyKey,
    required this.onRotateKey,
    required this.onUnclaim,
    required this.onForgetLocalKey,
    required this.onToggleImport,
  });

  final String hardwareKey;
  final FleetClaimState claimState;
  final bool hasKeySlots;
  final bool isBusy;
  final VoidCallback onClaim;
  final VoidCallback onCopyKey;
  final VoidCallback onRotateKey;
  final VoidCallback onUnclaim;
  final VoidCallback onForgetLocalKey;
  final VoidCallback onToggleImport;

  @override
  Widget build(BuildContext context) {
    return Wrap(
      spacing: 8,
      runSpacing: 8,
      children: [
        if (claimState != FleetClaimState.claimed)
          FilledButton.icon(
            key: ValueKey('vault_claim_button_$hardwareKey'),
            onPressed: isBusy ? null : onClaim,
            icon: const Icon(Icons.key_outlined, size: 16),
            label: const Text('Claim (FW 3.0 SEC2)'),
          ),
        if (claimState == FleetClaimState.claimed) ...[
          if (hasKeySlots)
            OutlinedButton.icon(
              key: ValueKey('vault_copy_key_button_$hardwareKey'),
              onPressed: isBusy ? null : onCopyKey,
              icon: const Icon(Icons.copy_outlined, size: 16),
              label: const Text('Copy Key (HA)'),
            ),
          FilledButton.icon(
            key: ValueKey('vault_rotate_button_$hardwareKey'),
            onPressed: isBusy ? null : onRotateKey,
            icon: const Icon(Icons.sync_lock_outlined, size: 16),
            label: const Text('Rotate Key'),
          ),
          OutlinedButton.icon(
            key: ValueKey('vault_unclaim_button_$hardwareKey'),
            onPressed: isBusy ? null : onUnclaim,
            icon: const Icon(Icons.link_off, size: 16),
            label: const Text('Unclaim'),
          ),
          OutlinedButton.icon(
            key: ValueKey('vault_forget_local_key_button_$hardwareKey'),
            onPressed: isBusy ? null : onForgetLocalKey,
            icon: const Icon(Icons.delete_outline, size: 16),
            label: const Text('Forget local key only'),
          ),
        ],
        OutlinedButton.icon(
          key: ValueKey('vault_toggle_import_button_$hardwareKey'),
          onPressed: isBusy ? null : onToggleImport,
          icon: const Icon(Icons.vpn_key_outlined, size: 16),
          label: const Text('Import Key (Hex)'),
        ),
      ],
    );
  }
}

class _VaultImportKeyBox extends StatelessWidget {
  const _VaultImportKeyBox({
    required this.hardwareKey,
    required this.controller,
    required this.onSubmit,
  });

  final String hardwareKey;
  final DeviceVaultDetailController controller;
  final VoidCallback onSubmit;

  @override
  Widget build(BuildContext context) {
    final importError = switch (controller.actionState) {
      VaultActionImportError(:final message) => message,
      VaultActionIdle() ||
      VaultActionBusy() ||
      VaultActionFeedback() => null,
    };

    return Container(
      padding: const EdgeInsets.all(12),
      decoration: BoxDecoration(
        color: StudioColors.canvas,
        borderRadius: BorderRadius.circular(StudioRadii.control),
        border: Border.all(color: StudioColors.hairline),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          const Text(
            'Import Key (Hex) from Home Assistant or `od` CLI',
            style: TextStyle(
              fontSize: 12.5,
              fontWeight: FontWeight.w600,
              color: StudioColors.charcoal,
            ),
          ),
          const SizedBox(height: 8),
          TextField(
            key: ValueKey('vault_import_hex_field_$hardwareKey'),
            controller: controller.importHexController,
            autocorrect: false,
            enableSuggestions: false,
            decoration: const InputDecoration(
              labelText: 'Device Key (Hex, Base64, or QR URL)',
              hintText:
                  '32-char hex, base64, or https://opendisplay.org/l/?...',
              helperText:
                  'Accepts 32-char hex (0x/colons/spaces), 16-byte base64, or opendisplay.org/l/?... URL.',
              isDense: true,
            ),
          ),
          if (importError != null) ...[
            const SizedBox(height: 6),
            Text(
              importError,
              key: ValueKey('vault_import_error_$hardwareKey'),
              style: const TextStyle(
                fontSize: 12,
                color: StudioColors.crimsonAccent,
              ),
            ),
          ],
          const SizedBox(height: 10),
          FilledButton.icon(
            key: ValueKey('vault_import_submit_$hardwareKey'),
            onPressed: controller.isBusy ? null : onSubmit,
            icon: const Icon(Icons.download_done_outlined, size: 16),
            label: const Text('Save Key to Vault'),
          ),
        ],
      ),
    );
  }
}
