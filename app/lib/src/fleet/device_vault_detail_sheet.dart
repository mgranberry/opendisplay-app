part of 'claim_tag_sheet.dart';

class DeviceVaultDetailSheet extends StatefulWidget {
  const DeviceVaultDetailSheet({
    super.key,
    required this.fleet,
    required this.entry,
    this.onClaimSucceeded,
    this.onSendPhoto,
  });

  final FleetController fleet;
  final FleetTagEntry entry;
  final ValueChanged<FleetTagEntry>? onClaimSucceeded;
  final VoidCallback? onSendPhoto;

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
    final validationError = widget.fleet.validateKeyInput(
      _importHexController.text,
    );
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
                if (widget.onSendPhoto != null) ...[
                  FilledButton.icon(
                    key: ValueKey('vault_send_photo_button_$hw'),
                    onPressed: () {
                      Navigator.of(context).pop();
                      widget.onSendPhoto!();
                    },
                    style: FilledButton.styleFrom(
                      backgroundColor: StudioColors.terracotta,
                      foregroundColor: Colors.white,
                    ),
                    icon: const Icon(Icons.send_rounded, size: 17),
                    label: const Text('Send Photo'),
                  ),
                  const SizedBox(height: 12),
                ],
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
                      OutlinedButton.icon(
                        key: ValueKey('vault_forget_local_key_button_$hw'),
                        onPressed: _actionBusy
                            ? null
                            : () => unawaited(
                                _runVaultAction(
                                  () => widget.fleet.forgetLocalKey(hw),
                                ),
                              ),
                        icon: const Icon(Icons.delete_outline, size: 16),
                        label: const Text('Forget local key only'),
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

