// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../theme/studio_theme.dart';
import 'fleet_controller.dart';
import 'fleet_models.dart';
import 'telemetry_charts.dart';

part 'device_vault_detail_sheet.dart';
part 'claim_flow_widgets.dart';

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
    if (widget.fleet.canonicalizeTargetId(hwRaw).isEmpty) {
      setState(() {
        _importError = 'Enter a tag Hardware ID or MAC address.';
        _importSuccess = null;
      });
      return;
    }
    final keyValidation = widget.fleet.validateKeyInput(_keyHexController.text);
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
