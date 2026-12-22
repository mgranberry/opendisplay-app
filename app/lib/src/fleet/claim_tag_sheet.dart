// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'fleet_controller.dart';
import 'fleet_models.dart';
import 'telemetry_charts.dart';

/// Modal sheet for the `Add & Claim New Tag` flow (`OD-50`).
///
/// Supports discovering nearby tags, initiating a protected FW 3.0 SEC2 claim
/// in Rust, cancelling mid-flight, and reporting rejected claims cleanly while
/// preserving canonical device identity across reconnects.
class AddAndClaimTagSheet extends StatelessWidget {
  const AddAndClaimTagSheet({
    super.key,
    required this.fleet,
    required this.candidates,
    required this.isScanning,
    required this.onScanToggle,
    this.onClaimSucceeded,
  });

  final FleetController fleet;
  final List<FleetTagEntry> candidates;
  final bool isScanning;
  final VoidCallback onScanToggle;
  final ValueChanged<FleetTagEntry>? onClaimSucceeded;

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: fleet,
      builder: (context, _) {
        final flow = fleet.claimFlow;
        return SafeArea(
          child: Padding(
            padding: const EdgeInsets.fromLTRB(20, 16, 20, 20),
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                Row(
                  children: [
                    Container(
                      width: 36,
                      height: 36,
                      decoration: BoxDecoration(
                        color: StudioColors.terracottaSoft,
                        borderRadius: BorderRadius.circular(10),
                      ),
                      child: const Icon(
                        Icons.verified_user_outlined,
                        color: StudioColors.terracotta,
                        size: 20,
                      ),
                    ),
                    const SizedBox(width: 12),
                    const Expanded(
                      child: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Text(
                            'Add & Claim New Tag',
                            style: TextStyle(
                              fontSize: 17,
                              fontWeight: FontWeight.w700,
                              color: StudioColors.charcoal,
                            ),
                          ),
                          Text(
                            'Protected FW 3.0 SEC2 claiming · Keys stay in Rust vault',
                            style: TextStyle(
                              fontSize: 12,
                              color: StudioColors.mutedInk,
                            ),
                          ),
                        ],
                      ),
                    ),
                    IconButton(
                      tooltip: 'Close',
                      onPressed: () {
                        if (flow.isBusy) {
                          fleet.cancelActiveClaim();
                        }
                        Navigator.of(context).pop();
                      },
                      icon: const Icon(Icons.close),
                    ),
                  ],
                ),
                const SizedBox(height: 12),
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
                      style: TextStyle(
                        fontSize: 12.5,
                        color: StudioColors.mutedInk,
                      ),
                    ),
                  )
                else
                  ConstrainedBox(
                    constraints: const BoxConstraints(maxHeight: 340),
                    child: ListView.separated(
                      shrinkWrap: true,
                      itemCount: candidates.length,
                      separatorBuilder: (_, _) => const SizedBox(height: 8),
                      itemBuilder: (context, idx) {
                        final tag = candidates[idx];
                        final isClaimingThis =
                            flow.isBusy &&
                            flow.canonicalHardwareKey == tag.hardwareKey;
                        final isLocked =
                            tag.claimState == FleetClaimState.locked;
                        final isClaimed =
                            tag.claimState == FleetClaimState.claimed;
                        return Container(
                          key: ValueKey('claim_candidate_${tag.hardwareKey}'),
                          padding: const EdgeInsets.all(12),
                          decoration: BoxDecoration(
                            color: StudioColors.surfaceCard,
                            borderRadius: BorderRadius.circular(
                              StudioRadii.control,
                            ),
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
                                  onPressed: fleet.cancelActiveClaim,
                                  child: const Text('Cancel'),
                                )
                              else
                                FilledButton(
                                  key: ValueKey(
                                    'claim_action_${tag.hardwareKey}',
                                  ),
                                  onPressed: flow.isBusy
                                      ? null
                                      : () => unawaited(
                                          _runClaim(tag),
                                        ),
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
                      },
                    ),
                  ),
              ],
            ),
          ),
        );
      },
    );
  }

  Future<void> _runClaim(FleetTagEntry tag) async {
    final outcome = await fleet.claimDeviceSec2(
      deviceKey: tag.deviceKey,
      displayName: tag.displayName,
      firmwareVersion: tag.compatibility.firmwareVersion,
      routeKind: tag.lanReachable && !tag.bleReachable ? 'lan' : 'ble',
    );
    if (outcome.outcome == 'claimed') {
      onClaimSucceeded?.call(tag);
    }
  }
}

/// Per-device Telemetry Charts, Compatibility, and Redacted Key Vault sheet.
class DeviceVaultDetailSheet extends StatefulWidget {
  const DeviceVaultDetailSheet({
    super.key,
    required this.fleet,
    required this.entry,
    this.onClaimSucceeded,
  });

  final FleetController fleet;
  final FleetTagEntry entry;
  final ValueChanged<FleetTagEntry>? onClaimSucceeded;

  @override
  State<DeviceVaultDetailSheet> createState() => _DeviceVaultDetailSheetState();
}

class _DeviceVaultDetailSheetState extends State<DeviceVaultDetailSheet> {
  String? _actionFeedback;
  bool _actionBusy = false;

  Future<void> _runVaultAction(Future<FleetClaimOutcome> Function() fn) async {
    setState(() {
      _actionBusy = true;
      _actionFeedback = null;
    });
    try {
      final res = await fn();
      if (!mounted) return;
      setState(() => _actionFeedback = res.message);
      if (res.outcome == 'claimed') {
        widget.onClaimSucceeded?.call(widget.entry);
      }
    } finally {
      if (mounted) {
        setState(() => _actionBusy = false);
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: widget.fleet,
      builder: (context, _) {
        final hw = widget.entry.hardwareKey;
        final vaultDev =
            widget.fleet.vaultDeviceFor(hw) ?? widget.entry.vaultDevice;
        final telemetry = widget.fleet.telemetryFor(hw);
        final claimState = vaultDev?.claimState ?? widget.entry.claimState;
        final authProtocol =
            vaultDev?.authProtocol ?? widget.entry.authProtocol;
        final keySlots = vaultDev?.keySlots ?? const <FleetVaultSlot>[];
        final aliases = vaultDev?.aliases ?? const <FleetRouteAlias>[];
        final compat = vaultDev?.compatibility ?? widget.entry.compatibility;

        return SafeArea(
          child: SingleChildScrollView(
            padding: const EdgeInsets.fromLTRB(20, 16, 20, 24),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                Row(
                  children: [
                    Expanded(
                      child: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Text(
                            widget.entry.displayName,
                            style: const TextStyle(
                              fontSize: 18,
                              fontWeight: FontWeight.w700,
                              color: StudioColors.charcoal,
                            ),
                          ),
                          const SizedBox(height: 2),
                          Text(
                            'Hardware ID: $hw · ${widget.entry.panelSubtitle}',
                            style: const TextStyle(
                              fontSize: 12,
                              color: StudioColors.mutedInk,
                            ),
                          ),
                        ],
                      ),
                    ),
                    IconButton(
                      tooltip: 'Close',
                      onPressed: () => Navigator.of(context).pop(),
                      icon: const Icon(Icons.close),
                    ),
                  ],
                ),
                const SizedBox(height: 12),
                if (telemetry.isStale) ...[
                  Container(
                    key: ValueKey('stale_telemetry_banner_$hw'),
                    padding: const EdgeInsets.all(10),
                    decoration: BoxDecoration(
                      color: StudioColors.terracottaSoft,
                      borderRadius: BorderRadius.circular(StudioRadii.control),
                      border: Border.all(
                        color: StudioColors.crimsonAccent.withValues(
                          alpha: 0.45,
                        ),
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
                            'Stale telemetry · Last heard ${telemetry.ageLabel}',
                            style: const TextStyle(
                              fontSize: 12.5,
                              fontWeight: FontWeight.w600,
                              color: StudioColors.crimsonAccent,
                            ),
                          ),
                        ),
                      ],
                    ),
                  ),
                  const SizedBox(height: 12),
                ],
                // Compatibility Badges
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
                    for (final badge in compat.activeBadges)
                      _SmallBadge(
                        label: badge,
                        color: StudioColors.charcoal,
                      ),
                    if (compat.activeBadges.isEmpty)
                      const _SmallBadge(
                        label: 'Standard E-Paper',
                        color: StudioColors.mutedInk,
                      ),
                  ],
                ),
                const SizedBox(height: 16),
                // Battery & Temperature History Charts
                const Text(
                  'Telemetry History',
                  style: TextStyle(
                    fontSize: 13,
                    fontWeight: FontWeight.w600,
                    color: StudioColors.charcoal,
                  ),
                ),
                const SizedBox(height: 8),
                DeviceTelemetryChartsPanel(telemetry: telemetry),
                const SizedBox(height: 16),
                // Protected Key Vault Status (Redacted Metadata Only)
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
                  key: ValueKey('vault_slots_panel_$hw'),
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
                          style: TextStyle(
                            fontSize: 12,
                            color: StudioColors.mutedInk,
                          ),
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
                          if (slot != keySlots.last) const Divider(height: 12),
                        ],
                      if (vaultDev?.needsRebootAfterWrite == true) ...[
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
                if (_actionFeedback != null) ...[
                  const SizedBox(height: 10),
                  Text(
                    _actionFeedback!,
                    key: const ValueKey('vault_action_feedback'),
                    style: const TextStyle(
                      fontSize: 12,
                      fontWeight: FontWeight.w500,
                      color: StudioColors.charcoal,
                    ),
                  ),
                ],
                const SizedBox(height: 14),
                Wrap(
                  spacing: 8,
                  runSpacing: 8,
                  children: [
                    if (claimState != FleetClaimState.claimed)
                      FilledButton.icon(
                        key: ValueKey('vault_claim_button_$hw'),
                        onPressed: _actionBusy
                            ? null
                            : () => unawaited(
                                _runVaultAction(
                                  () => widget.fleet.claimDeviceSec2(
                                    deviceKey: widget.entry.deviceKey,
                                    displayName: widget.entry.displayName,
                                    firmwareVersion: compat.firmwareVersion,
                                    routeKind: widget.entry.lanReachable &&
                                            !widget.entry.bleReachable
                                        ? 'lan'
                                        : 'ble',
                                  ),
                                ),
                              ),
                        icon: const Icon(Icons.key_outlined, size: 16),
                        label: const Text('Claim (FW 3.0 SEC2)'),
                      ),
                    if (claimState == FleetClaimState.claimed) ...[
                      FilledButton.icon(
                        key: ValueKey('vault_rotate_button_$hw'),
                        onPressed: _actionBusy
                            ? null
                            : () => unawaited(
                                _runVaultAction(
                                  () => widget.fleet.rotateDeviceKey(hw),
                                ),
                              ),
                        icon: const Icon(Icons.sync_lock_outlined, size: 16),
                        label: const Text('Rotate Key'),
                      ),
                      OutlinedButton.icon(
                        key: ValueKey('vault_unclaim_button_$hw'),
                        onPressed: _actionBusy
                            ? null
                            : () => unawaited(
                                _runVaultAction(
                                  () => widget.fleet.unclaimDevice(hw),
                                ),
                              ),
                        icon: const Icon(Icons.link_off, size: 16),
                        label: const Text('Unclaim'),
                      ),
                    ],
                  ],
                ),
              ],
            ),
          ),
        );
      },
    );
  }
}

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
