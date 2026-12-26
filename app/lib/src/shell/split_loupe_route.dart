// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../ble/universal_ble_adapter.dart';
import '../rust/ble.dart' as frb_ble;
import '../theme/studio_theme.dart';
import '../widgets/dither_loupe_controller.dart';
import '../widgets/split_curtain_dither_loupe.dart';
import '../widgets/studio_primitives.dart';
import '../widgets/transfer_status_panel.dart';
import '../widgets/transfer_status_view.dart';

/// Route hosting the full-screen [SplitCurtainDitherLoupe] editor.
class SplitLoupeRoute extends StatefulWidget {
  const SplitLoupeRoute({
    super.key,
    required this.encodedBytes,
    required this.panelWidth,
    required this.panelHeight,
    required this.colorSchemeWire,
    required this.initialParams,
    required this.onParamsChanged,
    required this.canSend,
    required this.onSend,
    this.ble,
    this.deviceKey,
    this.displayName,
  });

  final Uint8List encodedBytes;
  final int panelWidth;
  final int panelHeight;
  final int colorSchemeWire;
  final DitherLoupeParams initialParams;
  final ValueChanged<DitherLoupeParams> onParamsChanged;
  final bool canSend;
  final Future<bool> Function() onSend;
  final BleBridgeController? ble;
  final String? deviceKey;
  final String? displayName;

  @override
  State<SplitLoupeRoute> createState() => _SplitLoupeRouteState();
}

class _SplitLoupeRouteState extends State<SplitLoupeRoute> {
  late final DitherLoupeController _loupe;
  bool _sending = false;
  final Map<String, frb_ble.TransferSessionReport> _dismissedReports = {};
  final Set<String> _seededDevices = {};
  final Map<String, TransferStatusSnapshot> _lastActiveByDevice = {};

  @override
  void initState() {
    super.initState();
    _loupe = DitherLoupeController(
      panelWidth: widget.panelWidth,
      panelHeight: widget.panelHeight,
      colorSchemeWire: widget.colorSchemeWire,
      initialParams: widget.initialParams,
      debounce: const Duration(milliseconds: 24),
      onParamsChanged: widget.onParamsChanged,
    );
    unawaited(_loupe.setEncodedSource(widget.encodedBytes));
  }

  @override
  void dispose() {
    _loupe.dispose();
    super.dispose();
  }

  bool _isBusy() {
    final ble = widget.ble;
    final deviceKey = widget.deviceKey;
    return _sending ||
        (ble != null && deviceKey != null && ble.isUploadingDevice(deviceKey));
  }

  Future<void> _handleSend() async {
    if (_isBusy() || !widget.canSend) return;
    setState(() => _sending = true);
    try {
      final ok = await widget.onSend();
      if (mounted && ok) Navigator.of(context).pop();
    } finally {
      if (mounted) setState(() => _sending = false);
    }
  }

  Widget _buildFooterAction() {
    final ble = widget.ble;
    if (ble == null) {
      return StudioPrimaryButton(
        label: _sending ? 'Sending…' : 'Send to Display',
        icon: Icons.send_rounded,
        busy: _sending,
        onPressed: (!widget.canSend || _sending)
            ? null
            : () => unawaited(_handleSend()),
      );
    }
    return ListenableBuilder(
      listenable: ble,
      builder: (context, _) {
        final isBusy = _isBusy();
        return Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          mainAxisSize: MainAxisSize.min,
          children: [
            StudioPrimaryButton(
              label: isBusy ? 'Sending…' : 'Send to Display',
              icon: Icons.send_rounded,
              busy: isBusy,
              onPressed: (!widget.canSend || isBusy)
                  ? null
                  : () => unawaited(_handleSend()),
            ),
            _buildTransferStatusStrip(ble),
          ],
        );
      },
    );
  }

  Widget _buildTransferStatusStrip(BleBridgeController ble) {
    final deviceKey = widget.deviceKey;
    if (deviceKey == null) return const SizedBox.shrink();
    if (_seededDevices.add(deviceKey)) {
      final existing = ble.reportForDevice(deviceKey);
      if (existing != null && existing.outcome != 'uncertain') {
        _dismissedReports[deviceKey] = existing;
      }
    }
    final isUploading = ble.isUploadingDevice(deviceKey);
    final progress = ble.progressForDevice(deviceKey);
    final rawReport = ble.reportForDevice(deviceKey);
    final report =
        (rawReport != null &&
            identical(rawReport, _dismissedReports[deviceKey]))
        ? null
        : rawReport;
    final previous = isUploading ? _lastActiveByDevice[deviceKey] : null;
    final snapshot = TransferStatusSnapshot.fromBle(
      progress: progress,
      isUploading: isUploading,
      report: report,
      displayName: widget.displayName,
      previous: previous,
    );
    if (isUploading) {
      _lastActiveByDevice[deviceKey] = snapshot;
    } else {
      _lastActiveByDevice.remove(deviceKey);
    }
    if (snapshot.isIdle) return const SizedBox.shrink();
    return Padding(
      padding: const EdgeInsets.only(top: 10),
      child: TransferStatusPanel.compactInline(
        snapshot: snapshot,
        onCancel: isUploading
            ? () => unawaited(ble.cancelUpload(deviceKey: deviceKey))
            : null,
        onDismiss: !isUploading && report != null
            ? () {
                if (report.outcome == 'uncertain') {
                  ble.acknowledgeUncertainUpload(deviceKey);
                }
                setState(() => _dismissedReports[deviceKey] = report);
              }
            : null,
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      key: const ValueKey('split_loupe_screen'),
      backgroundColor: StudioColors.canvas,
      appBar: AppBar(title: const Text('Split-Curtain Dither Loupe')),
      body: SingleChildScrollView(
        padding: const EdgeInsets.all(16),
        child: SplitCurtainDitherLoupe(
          controller: _loupe,
          footerAction: _buildFooterAction(),
        ),
      ),
    );
  }
}
