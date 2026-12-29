// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import '../bridge/studio_bridge.dart';
import '../theme/studio_theme.dart';
import '../widgets/physical_epaper_preview.dart';

/// Collapsible Rust Virtual Scripted Device diagnostics workbench embedded
/// under Settings -> Diagnostics (`OD-188`).
class SettingsDiagnosticsWorkbench extends StatelessWidget {
  const SettingsDiagnosticsWorkbench({
    super.key,
    required this.wide,
    required this.controller,
    required this.decodedPreview,
  });

  final bool wide;
  final StudioUploadController controller;
  final ui.Image? decodedPreview;

  @override
  Widget build(BuildContext context) {
    if (wide) {
      return Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Expanded(flex: 3, child: _buildDeviceListCard()),
          const SizedBox(width: 12),
          Expanded(flex: 4, child: _buildPreviewCard()),
          const SizedBox(width: 12),
          Expanded(flex: 3, child: _buildTransferCard()),
        ],
      );
    }
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        _buildDeviceListCard(),
        const SizedBox(height: 12),
        _buildPreviewCard(),
        const SizedBox(height: 12),
        _buildTransferCard(),
      ],
    );
  }

  Widget _buildDeviceListCard() {
    final devices = controller.devices;
    final selected = controller.selectedDevice;
    return Card(
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            const Text(
              'Scripted Targets',
              style: TextStyle(fontWeight: FontWeight.w600, fontSize: 15),
            ),
            const SizedBox(height: 10),
            if (!controller.isInitialized)
              const Padding(
                padding: EdgeInsets.symmetric(vertical: 12),
                child: Text(
                  'Discovering Rust targets...',
                  style: TextStyle(color: StudioColors.mutedInk),
                ),
              )
            else if (devices.isEmpty)
              const Text(
                'No targets discovered',
                style: TextStyle(color: StudioColors.mutedInk),
              )
            else
              for (final d in devices)
                Padding(
                  padding: const EdgeInsets.only(bottom: 8),
                  child: InkWell(
                    borderRadius: BorderRadius.circular(10),
                    onTap: () => unawaited(controller.selectDevice(d)),
                    child: Container(
                      width: double.infinity,
                      padding: const EdgeInsets.all(10),
                      decoration: BoxDecoration(
                        color: selected?.id == d.id
                            ? StudioColors.terracottaSoft
                            : StudioColors.canvas,
                        borderRadius: BorderRadius.circular(10),
                        border: Border.all(
                          color: selected?.id == d.id
                              ? StudioColors.terracotta
                              : StudioColors.hairline,
                        ),
                      ),
                      child: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Text(
                            d.label,
                            style: const TextStyle(fontWeight: FontWeight.w600),
                          ),
                          const SizedBox(height: 6),
                          Wrap(
                            spacing: 6,
                            runSpacing: 4,
                            children: [
                              if (d.supportsPipe) _capBadge('pipe'),
                              if (d.supportsCompression) _capBadge('zlib'),
                              if (d.supportsPartial) _capBadge('partial'),
                              if (d.supportsFastRefresh) _capBadge('fast'),
                            ],
                          ),
                        ],
                      ),
                    ),
                  ),
                ),
          ],
        ),
      ),
    );
  }

  Widget _capBadge(String label) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
      decoration: BoxDecoration(
        color: StudioColors.surfaceCard,
        borderRadius: BorderRadius.circular(6),
        border: Border.all(color: StudioColors.hairline),
      ),
      child: Text(
        label,
        style: const TextStyle(fontSize: 11, color: StudioColors.mutedInk),
      ),
    );
  }

  Widget _buildPreviewCard() {
    final preview = controller.latestPreview;
    return Card(
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              mainAxisAlignment: MainAxisAlignment.spaceBetween,
              children: [
                const Text(
                  'E-Paper Preview',
                  style: TextStyle(fontWeight: FontWeight.w600, fontSize: 15),
                ),
                Text(
                  'gen ${controller.previewGeneration}',
                  style: const TextStyle(
                    fontSize: 12,
                    color: StudioColors.mutedInk,
                  ),
                ),
              ],
            ),
            const SizedBox(height: 12),
            PhysicalEpaperPreview(
              image: decodedPreview,
              panelWidth:
                  preview?.width ?? (controller.selectedDevice?.width ?? 400),
              panelHeight:
                  preview?.height ?? (controller.selectedDevice?.height ?? 300),
              colorSchemeWire:
                  preview?.colorSchemeWire ??
                  (controller.selectedDevice?.colorSchemeWire ?? 0),
              algorithmLabel: controller.algorithm,
              paletteLabel: preview?.paletteId,
              waveform: EpaperRefreshWaveform.forScheme(
                preview?.colorSchemeWire ??
                    (controller.selectedDevice?.colorSchemeWire ?? 0),
                'full',
              ),
              isRefreshing: controller.lastProgress?.stage == 'refreshing',
              maxHeight: 220,
              emptyText: controller.previewBusy
                  ? 'Dithering in Rust...'
                  : 'No preview',
              errorText: controller.previewError,
            ),
            const SizedBox(height: 12),
            if (preview != null)
              Text(
                'palette: ${preview.paletteId}  •  sha256: ${preview.fingerprintHex.substring(0, 12)}',
                style: const TextStyle(
                  fontSize: 12,
                  color: StudioColors.mutedInk,
                ),
              ),
          ],
        ),
      ),
    );
  }

  Widget _buildTransferCard() {
    final state = controller.jobState;
    final progress = controller.lastProgress;
    final summary = controller.lastSummary;
    final isRunning = state == UploadJobState.running;

    return Card(
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            const Text(
              'Transfer & Timing',
              style: TextStyle(fontWeight: FontWeight.w600, fontSize: 15),
            ),
            const SizedBox(height: 10),
            Text(
              'State: ${state.name}',
              style: TextStyle(
                fontWeight: FontWeight.w600,
                color: state == UploadJobState.completed
                    ? StudioColors.sageSuccess
                    : StudioColors.charcoal,
              ),
            ),
            if (progress != null) ...[
              const SizedBox(height: 6),
              Text(
                '${progress.stage}: ${progress.bytesSent}/${progress.totalBytes} B (${progress.elapsedMs} ms)',
                style: const TextStyle(
                  fontSize: 12,
                  color: StudioColors.mutedInk,
                ),
              ),
            ],
            if (controller.uploadError != null) ...[
              const SizedBox(height: 6),
              Text(
                controller.uploadError!,
                style: const TextStyle(fontSize: 12, color: Colors.redAccent),
              ),
            ],
            const SizedBox(height: 14),
            Row(
              children: [
                Expanded(
                  child: FilledButton(
                    onPressed: controller.selectedDevice == null || isRunning
                        ? null
                        : () => unawaited(controller.sendOnce()),
                    child: const Text('Send'),
                  ),
                ),
                const SizedBox(width: 8),
                OutlinedButton(
                  onPressed: isRunning
                      ? () => unawaited(controller.cancel())
                      : null,
                  child: const Text('Cancel'),
                ),
              ],
            ),
            const SizedBox(height: 8),
            SizedBox(
              width: double.infinity,
              child: OutlinedButton(
                onPressed: controller.selectedDevice == null || isRunning
                    ? null
                    : () => unawaited(controller.sendOnce()),
                child: const Text('Resend'),
              ),
            ),
            if (summary != null) ...[
              const Divider(height: 24),
              Text(
                'Rust Report (job ${summary.jobId})',
                style: const TextStyle(
                  fontWeight: FontWeight.w600,
                  fontSize: 13,
                ),
              ),
              const SizedBox(height: 6),
              Text(
                'outcome: ${summary.outcome}\n'
                'writes: ${summary.writes}  retx: ${summary.retransmissions}\n'
                'raw: ${summary.rawBytes} B  encoded: ${summary.encodedBytes} B\n'
                'e2e: ${summary.e2EUs} µs',
                style: const TextStyle(
                  fontSize: 12,
                  color: StudioColors.mutedInk,
                ),
              ),
            ],
          ],
        ),
      ),
    );
  }
}
