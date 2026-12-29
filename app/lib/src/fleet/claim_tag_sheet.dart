// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import '../widgets/display_badges.dart';
import 'claim_tag_sheet_controller.dart';
import 'device_vault_detail_controller.dart';
import 'fleet_controller.dart';
import 'fleet_models.dart';
import 'telemetry_charts.dart';

part 'claim_tag_sheet_views.dart';
part 'device_vault_detail_sheet.dart';
part 'device_vault_detail_views.dart';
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

class _AddAndClaimTagSheetState extends State<AddAndClaimTagSheet> {
  late final ClaimTagSheetController _controller;

  @override
  void initState() {
    super.initState();
    _controller = ClaimTagSheetController(fleet: widget.fleet);
  }

  @override
  void didUpdateWidget(covariant AddAndClaimTagSheet oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (!identical(oldWidget.fleet, widget.fleet)) {
      _controller.syncFleet(widget.fleet);
    }
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final bottomInset = MediaQuery.of(context).viewInsets.bottom;
    return AnimatedBuilder(
      animation: Listenable.merge([widget.fleet, _controller]),
      builder: (context, _) {
        final flow = widget.fleet.claimFlow;
        return SafeArea(
          child: SingleChildScrollView(
            padding: EdgeInsets.fromLTRB(20, 16, 20, 20 + bottomInset),
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                _ClaimSheetHeader(
                  onClose: () {
                    if (flow.isBusy) {
                      widget.fleet.cancelActiveClaim();
                    }
                    Navigator.of(context).pop();
                  },
                ),
                const SizedBox(height: 12),
                SegmentedButton<ClaimSheetTab>(
                  segments: const [
                    ButtonSegment<ClaimSheetTab>(
                      value: ClaimSheetTab.scanAndClaim,
                      icon: Icon(Icons.radar_rounded, size: 16),
                      label: Text('Scan & Claim'),
                    ),
                    ButtonSegment<ClaimSheetTab>(
                      value: ClaimSheetTab.importKeyHex,
                      icon: Icon(Icons.vpn_key_outlined, size: 16),
                      label: Text('Import Key (Hex)'),
                    ),
                  ],
                  selected: {_controller.tab},
                  onSelectionChanged: (sel) => _controller.selectTab(sel.first),
                ),
                const SizedBox(height: 12),
                switch (_controller.tab) {
                  ClaimSheetTab.scanAndClaim => _ScanAndClaimTabBody(
                    fleet: widget.fleet,
                    flow: flow,
                    candidates: widget.candidates,
                    isScanning: widget.isScanning,
                    onScanToggle: widget.onScanToggle,
                    onClaimTag: (tag) => unawaited(
                      _controller.runClaim(
                        tag,
                        onClaimSucceeded: (claimed) {
                          if (!mounted) return;
                          widget.onClaimSucceeded?.call(claimed);
                        },
                      ),
                    ),
                  ),
                  ClaimSheetTab.importKeyHex => _ImportKeyTabBody(
                    controller: _controller,
                    candidates: widget.candidates,
                    onSubmit: () => unawaited(
                      _controller.runImportKey(
                        candidates: widget.candidates,
                        onClaimSucceeded: (claimed) {
                          if (!mounted) return;
                          widget.onClaimSucceeded?.call(claimed);
                        },
                      ),
                    ),
                  ),
                },
              ],
            ),
          ),
        );
      },
    );
  }
}

class _ClaimSheetHeader extends StatelessWidget {
  const _ClaimSheetHeader({required this.onClose});

  final VoidCallback onClose;

  @override
  Widget build(BuildContext context) {
    return Row(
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
                style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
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
