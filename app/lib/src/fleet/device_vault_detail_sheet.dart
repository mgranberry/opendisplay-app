part of 'claim_tag_sheet.dart';

/// Per-device Telemetry Charts, Compatibility, and Redacted Key Vault sheet.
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
  late final DeviceVaultDetailController _controller;

  @override
  void initState() {
    super.initState();
    _controller = DeviceVaultDetailController(
      fleet: widget.fleet,
      entry: widget.entry,
    );
  }

  @override
  void didUpdateWidget(covariant DeviceVaultDetailSheet oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (!identical(oldWidget.fleet, widget.fleet) ||
        !identical(oldWidget.entry, widget.entry)) {
      _controller.syncWidget(fleet: widget.fleet, entry: widget.entry);
    }
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  void _notifyClaimSucceeded(FleetTagEntry claimed) {
    if (!mounted) return;
    widget.onClaimSucceeded?.call(claimed);
  }

  Future<void> _handleCopyKey(String hw, int slot) async {
    final copied = await _controller.copyKeyForHomeAssistant(hw, slot);
    if (!copied || !mounted) return;
    ScaffoldMessenger.maybeOf(context)?.showSnackBar(
      const SnackBar(
        content: Text('Device key copied for Home Assistant'),
        duration: Duration(seconds: 3),
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: Listenable.merge([widget.fleet, _controller]),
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
                _VaultSheetHeader(
                  displayName: widget.entry.displayName,
                  hardwareKey: hw,
                  panelSubtitle: widget.entry.panelSubtitle,
                  onClose: () => Navigator.of(context).pop(),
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
                  _StaleTelemetryBanner(
                    hardwareKey: hw,
                    ageLabel: telemetry.ageLabel,
                  ),
                  const SizedBox(height: 12),
                ],
                _VaultCompatibilitySection(
                  authProtocol: authProtocol,
                  activeBadges: compat.activeBadges,
                ),
                const SizedBox(height: 16),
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
                _VaultSlotsSection(
                  hardwareKey: hw,
                  claimState: claimState,
                  keySlots: keySlots,
                  aliases: aliases,
                  needsRebootAfterWrite:
                      vaultDev?.needsRebootAfterWrite == true,
                ),
                if (_controller.actionState case VaultActionFeedback(
                  :final message,
                )) ...[
                  const SizedBox(height: 10),
                  Text(
                    message,
                    key: const ValueKey('vault_action_feedback'),
                    style: const TextStyle(
                      fontSize: 12,
                      fontWeight: FontWeight.w500,
                      color: StudioColors.charcoal,
                    ),
                  ),
                ],
                const SizedBox(height: 14),
                _VaultActionButtons(
                  hardwareKey: hw,
                  claimState: claimState,
                  hasKeySlots: keySlots.isNotEmpty,
                  isBusy: _controller.isBusy,
                  onClaim: () => unawaited(
                    _controller.runVaultAction(
                      () => widget.fleet.claimDeviceSec2(
                        deviceKey: widget.entry.deviceKey,
                        displayName: widget.entry.displayName,
                        firmwareVersion: compat.firmwareVersion,
                        routeKind:
                            widget.entry.lanReachable &&
                                !widget.entry.bleReachable
                            ? (widget.entry.isThreadLink ? 'thread' : 'lan')
                            : 'ble',
                      ),
                      onClaimSucceeded: _notifyClaimSucceeded,
                    ),
                  ),
                  onCopyKey: () => unawaited(
                    _handleCopyKey(hw, keySlots.first.slot),
                  ),
                  onRotateKey: () => unawaited(
                    _controller.runVaultAction(
                      () => widget.fleet.rotateDeviceKey(hw),
                      onClaimSucceeded: _notifyClaimSucceeded,
                    ),
                  ),
                  onUnclaim: () => unawaited(
                    _controller.runVaultAction(
                      () => widget.fleet.unclaimDevice(hw),
                      onClaimSucceeded: _notifyClaimSucceeded,
                    ),
                  ),
                  onForgetLocalKey: () => unawaited(
                    _controller.runVaultAction(
                      () => widget.fleet.forgetLocalKey(hw),
                      onClaimSucceeded: _notifyClaimSucceeded,
                    ),
                  ),
                  onToggleImport: _controller.toggleImportBox,
                ),
                if (_controller.showImportBox) ...[
                  const SizedBox(height: 12),
                  _VaultImportKeyBox(
                    hardwareKey: hw,
                    controller: _controller,
                    onSubmit: () => unawaited(
                      _controller.importKeyForThisTag(
                        hw,
                        onClaimSucceeded: _notifyClaimSucceeded,
                      ),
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

class _VaultSheetHeader extends StatelessWidget {
  const _VaultSheetHeader({
    required this.displayName,
    required this.hardwareKey,
    required this.panelSubtitle,
    required this.onClose,
  });

  final String displayName;
  final String hardwareKey;
  final String panelSubtitle;
  final VoidCallback onClose;

  @override
  Widget build(BuildContext context) {
    return Row(
      children: [
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                displayName,
                style: const TextStyle(
                  fontSize: 18,
                  fontWeight: FontWeight.w700,
                  color: StudioColors.charcoal,
                ),
              ),
              const SizedBox(height: 2),
              Text(
                'Hardware ID: $hardwareKey · $panelSubtitle',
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
          onPressed: onClose,
          icon: const Icon(Icons.close),
        ),
      ],
    );
  }
}

