// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../theme/studio_theme.dart';
import 'fleet_controller.dart';
import 'fleet_models.dart';
import 'telemetry_charts.dart';

/// Modal sheet for the `Add & Claim New Tag` flow (`OD-50`).
///
/// Supports discovering nearby tags, initiating a protected FW 3.0 SEC2 claim
/// in Rust, cancelling mid-flight, reporting rejected claims cleanly while
/// preserving canonical device identity across reconnects, and explicitly
/// importing a 32-char hex key from Home Assistant or `od` CLI into the vault.
class AddAndClaimTagSheet extends StatefulWidget {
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
  State<AddAndClaimTagSheet> createState() => _AddAndClaimTagSheetState();
}

enum _ClaimSheetTab { scanAndClaim, importKeyHex }

class _AddAndClaimTagSheetState extends State<AddAndClaimTagSheet> {
  _ClaimSheetTab _tab = _ClaimSheetTab.scanAndClaim;
  final TextEditingController _hwIdController = TextEditingController();
  final TextEditingController _nameController = TextEditingController();
  final TextEditingController _keyHexController = TextEditingController();
  bool _importBusy = false;
  String? _importError;
  String? _importSuccess;

  @override
  void dispose() {
    _hwIdController.dispose();
    _nameController.dispose();
    _keyHexController.dispose();
    super.dispose();
  }

  Future<void> _runClaim(FleetTagEntry tag) async {
    final outcome = await widget.fleet.claimDeviceSec2(
      deviceKey: tag.deviceKey,
      displayName: tag.displayName,
      firmwareVersion: tag.compatibility.firmwareVersion,
      routeKind: tag.lanReachable && !tag.bleReachable
          ? (tag.isThreadLink ? 'thread' : 'lan')
          : 'ble',
    );
    if (outcome.outcome == 'claimed') {
      widget.onClaimSucceeded?.call(tag);
    }
  }

  Future<void> _runImportKey() async {
    final hwRaw = _hwIdController.text.trim();
    if (canonicalizeFleetHardwareKey(hwRaw).isEmpty) {
      setState(() {
        _importError = 'Enter a tag Hardware ID or MAC address.';
        _importSuccess = null;
      });
      return;
    }
    final keyValidation = validateDeviceKeyHexInput(_keyHexController.text);
    if (keyValidation != null) {
      setState(() {
        _importError = keyValidation;
        _importSuccess = null;
      });
      return;
    }

    setState(() {
      _importBusy = true;
      _importError = null;
      _importSuccess = null;
    });
    try {
      final nameText = _nameController.text.trim();
      final imported = await widget.fleet.importDeviceKeyHex(
        deviceKey: hwRaw,
        keyHex: _keyHexController.text,
        displayName: nameText.isEmpty ? null : nameText,
      );
      // Clear plaintext key immediately so it does not linger in widget state.
      _keyHexController.clear();
      if (!mounted) return;
      for (final c in widget.candidates) {
        if (c.hardwareKey == imported.hardwareKey) {
          widget.onClaimSucceeded?.call(c);
          break;
        }
      }
      setState(() {
        _importSuccess =
            'Key imported into vault for ${imported.displayName ?? imported.hardwareKey} (Slot 0).';
      });
    } catch (e) {
      if (!mounted) return;
      setState(() {
        _importError = e.toString().replaceFirst('FormatException: ', '');
      });
    } finally {
      if (mounted) {
        setState(() => _importBusy = false);
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    final bottomInset = MediaQuery.of(context).viewInsets.bottom;
    return AnimatedBuilder(
      animation: widget.fleet,
      builder: (context, _) {
        final flow = widget.fleet.claimFlow;
        return SafeArea(
          child: SingleChildScrollView(
            padding: EdgeInsets.fromLTRB(20, 16, 20, 20 + bottomInset),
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
                          widget.fleet.cancelActiveClaim();
                        }
                        Navigator.of(context).pop();
                      },
                      icon: const Icon(Icons.close),
                    ),
                  ],
                ),
                const SizedBox(height: 12),
                SegmentedButton<_ClaimSheetTab>(
                  segments: const [
                    ButtonSegment<_ClaimSheetTab>(
                      value: _ClaimSheetTab.scanAndClaim,
                      icon: Icon(Icons.radar_rounded, size: 16),
                      label: Text('Scan & Claim'),
                    ),
                    ButtonSegment<_ClaimSheetTab>(
                      value: _ClaimSheetTab.importKeyHex,
                      icon: Icon(Icons.vpn_key_outlined, size: 16),
                      label: Text('Import Key (Hex)'),
                    ),
                  ],
                  selected: {_tab},
                  onSelectionChanged: (sel) {
                    setState(() {
                      _tab = sel.first;
                      _importError = null;
                      _importSuccess = null;
                    });
                  },
                ),
                const SizedBox(height: 12),
                if (_tab == _ClaimSheetTab.scanAndClaim) ...[
                  if (flow.phase != FleetClaimPhase.idle) ...[
                    _ClaimFlowStatusBanner(
                      flow: flow,
                      onCancel: flow.isBusy
                          ? widget.fleet.cancelActiveClaim
                          : null,
                      onDismiss: flow.isBusy
                          ? null
                          : widget.fleet.resetClaimFlow,
                    ),
                    const SizedBox(height: 12),
                  ],
                  Row(
                    children: [
                      Expanded(
                        child: Text(
                          'Nearby & Known Tags (${widget.candidates.length})',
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
                        onPressed: widget.onScanToggle,
                        icon: Icon(
                          widget.isScanning ? Icons.stop : Icons.radar_rounded,
                          size: 16,
                        ),
                        label: Text(
                          widget.isScanning ? 'Stop Scan' : 'Scan Nearby',
                        ),
                      ),
                    ],
                  ),
                  const SizedBox(height: 10),
                  if (widget.candidates.isEmpty)
                    Container(
                      padding: const EdgeInsets.all(20),
                      decoration: BoxDecoration(
                        color: StudioColors.canvas,
                        borderRadius: BorderRadius.circular(
                          StudioRadii.control,
                        ),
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
                        itemCount: widget.candidates.length,
                        separatorBuilder: (_, _) => const SizedBox(height: 8),
                        itemBuilder: (context, idx) {
                          final tag = widget.candidates[idx];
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
                                    crossAxisAlignment:
                                        CrossAxisAlignment.start,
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
                                    onPressed: widget.fleet.cancelActiveClaim,
                                    child: const Text('Cancel'),
                                  )
                                else
                                  FilledButton(
                                    key: ValueKey(
                                      'claim_action_${tag.hardwareKey}',
                                    ),
                                    onPressed: flow.isBusy
                                        ? null
                                        : () => unawaited(_runClaim(tag)),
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
                ] else ...[
                  const Text(
                    'Paste a 32-char hex key, 16-byte base64 key, or opendisplay.org/l/?... QR URL from Home Assistant or `od` CLI to store it encrypted in the Studio vault.',
                    style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
                  ),
                  if (widget.candidates.isNotEmpty) ...[
                    const SizedBox(height: 10),
                    Wrap(
                      spacing: 6,
                      runSpacing: 6,
                      children: [
                        for (final tag in widget.candidates)
                          ActionChip(
                            label: Text(
                              tag.displayName,
                              style: const TextStyle(fontSize: 11.5),
                            ),
                            onPressed: () {
                              _hwIdController.text = tag.hardwareKey;
                              _nameController.text = tag.displayName;
                              setState(() {
                                _importError = null;
                                _importSuccess = null;
                              });
                            },
                          ),
                      ],
                    ),
                  ],
                  const SizedBox(height: 10),
                  TextField(
                    key: const ValueKey('import_key_hardware_id_field'),
                    controller: _hwIdController,
                    decoration: const InputDecoration(
                      labelText: 'Tag Hardware ID / MAC',
                      hintText: 'aa:bb:cc:dd:ee:01',
                      isDense: true,
                    ),
                  ),
                  const SizedBox(height: 10),
                  TextField(
                    key: const ValueKey('import_key_display_name_field'),
                    controller: _nameController,
                    decoration: const InputDecoration(
                      labelText: 'Display Name (optional)',
                      hintText: 'Living Room Desk',
                      isDense: true,
                    ),
                  ),
                  const SizedBox(height: 10),
                  TextField(
                    key: const ValueKey('import_key_hex_field'),
                    controller: _keyHexController,
                    autocorrect: false,
                    enableSuggestions: false,
                    decoration: const InputDecoration(
                      labelText: 'Device Key (Hex, Base64, or QR URL)',
                      hintText:
                          '32-char hex, base64, or https://opendisplay.org/l/?...',
                      helperText:
                          'Accepts 32-char hex (with optional 0x/colons/spaces), 16-byte base64, or opendisplay.org/l/?... URL.',
                      isDense: true,
                    ),
                  ),
                  if (_importError != null) ...[
                    const SizedBox(height: 8),
                    Text(
                      _importError!,
                      key: const ValueKey('import_key_error_text'),
                      style: const TextStyle(
                        fontSize: 12,
                        color: StudioColors.crimsonAccent,
                        fontWeight: FontWeight.w500,
                      ),
                    ),
                  ],
                  if (_importSuccess != null) ...[
                    const SizedBox(height: 8),
                    Text(
                      _importSuccess!,
                      key: const ValueKey('import_key_success_text'),
                      style: const TextStyle(
                        fontSize: 12,
                        color: StudioColors.sageSuccess,
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                  ],
                  const SizedBox(height: 12),
                  FilledButton.icon(
                    key: const ValueKey('import_key_submit_button'),
                    onPressed: _importBusy
                        ? null
                        : () => unawaited(_runImportKey()),
                    icon: const Icon(Icons.download_done_outlined, size: 17),
                    label: Text(_importBusy ? 'Importing…' : 'Import Key'),
                  ),
                ],
              ],
            ),
          ),
        );
      },
    );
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
  final TextEditingController _importHexController = TextEditingController();
  String? _actionFeedback;
  String? _importError;
  bool _actionBusy = false;
  bool _showImportBox = false;

  @override
  void dispose() {
    _importHexController.dispose();
    super.dispose();
  }

  Future<void> _runVaultAction(Future<FleetClaimOutcome> Function() fn) async {
    setState(() {
      _actionBusy = true;
      _actionFeedback = null;
      _importError = null;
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

  Future<void> _copyKeyForHomeAssistant(String hw, int slot) async {
    setState(() {
      _actionBusy = true;
      _actionFeedback = null;
      _importError = null;
    });
    try {
      final keyHex = await widget.fleet.exportDeviceKeyHex(hw, slot: slot);
      await Clipboard.setData(ClipboardData(text: keyHex));
      if (!mounted) return;
      ScaffoldMessenger.maybeOf(context)?.showSnackBar(
        const SnackBar(
          content: Text('Device key copied for Home Assistant'),
          duration: Duration(seconds: 3),
        ),
      );
      setState(
        () => _actionFeedback = 'Device key copied to clipboard for Home Assistant.',
      );
    } catch (e) {
      if (!mounted) return;
      setState(() => _actionFeedback = 'Failed to export key: $e');
    } finally {
      if (mounted) {
        setState(() => _actionBusy = false);
      }
    }
  }

  Future<void> _importKeyForThisTag(String hw) async {
    final validationError = validateDeviceKeyHexInput(_importHexController.text);
    if (validationError != null) {
      setState(() => _importError = validationError);
      return;
    }
    setState(() {
      _actionBusy = true;
      _actionFeedback = null;
      _importError = null;
    });
    try {
      await widget.fleet.importDeviceKeyHex(
        deviceKey: hw,
        keyHex: _importHexController.text,
        displayName: widget.entry.displayName,
      );
      _importHexController.clear();
      if (!mounted) return;
      widget.onClaimSucceeded?.call(widget.entry);
      setState(() {
        _showImportBox = false;
        _actionFeedback = 'Imported key into vault (Slot 0).';
      });
    } catch (e) {
      if (!mounted) return;
      setState(
        () => _importError = e.toString().replaceFirst('FormatException: ', ''),
      );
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

        final bottomInset = MediaQuery.of(context).viewInsets.bottom;
        return SafeArea(
          child: SingleChildScrollView(
            padding: EdgeInsets.fromLTRB(20, 16, 20, 24 + bottomInset),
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
                                        ? (widget.entry.isThreadLink
                                              ? 'thread'
                                              : 'lan')
                                        : 'ble',
                                  ),
                                ),
                              ),
                        icon: const Icon(Icons.key_outlined, size: 16),
                        label: const Text('Claim (FW 3.0 SEC2)'),
                      ),
                    if (claimState == FleetClaimState.claimed) ...[
                      if (keySlots.isNotEmpty)
                        OutlinedButton.icon(
                          key: ValueKey('vault_copy_key_button_$hw'),
                          onPressed: _actionBusy
                              ? null
                              : () => unawaited(
                                  _copyKeyForHomeAssistant(
                                    hw,
                                    keySlots.first.slot,
                                  ),
                                ),
                          icon: const Icon(Icons.copy_outlined, size: 16),
                          label: const Text('Copy Key (HA)'),
                        ),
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
                    OutlinedButton.icon(
                      key: ValueKey('vault_toggle_import_button_$hw'),
                      onPressed: _actionBusy
                          ? null
                          : () => setState(() {
                              _showImportBox = !_showImportBox;
                              _importError = null;
                            }),
                      icon: const Icon(Icons.vpn_key_outlined, size: 16),
                      label: const Text('Import Key (Hex)'),
                    ),
                  ],
                ),
                if (_showImportBox) ...[
                  const SizedBox(height: 12),
                  Container(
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
                          key: ValueKey('vault_import_hex_field_$hw'),
                          controller: _importHexController,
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
                        if (_importError != null) ...[
                          const SizedBox(height: 6),
                          Text(
                            _importError!,
                            key: ValueKey('vault_import_error_$hw'),
                            style: const TextStyle(
                              fontSize: 12,
                              color: StudioColors.crimsonAccent,
                            ),
                          ),
                        ],
                        const SizedBox(height: 10),
                        FilledButton.icon(
                          key: ValueKey('vault_import_submit_$hw'),
                          onPressed: _actionBusy
                              ? null
                              : () => unawaited(_importKeyForThisTag(hw)),
                          icon: const Icon(
                            Icons.download_done_outlined,
                            size: 16,
                          ),
                          label: const Text('Save Key to Vault'),
                        ),
                      ],
                    ),
                  ),
                ],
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
