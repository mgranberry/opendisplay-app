// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../ble/universal_ble_adapter.dart';
import '../bridge/studio_bridge.dart';
import '../theme/studio_theme.dart';
import '../widgets/physical_epaper_preview.dart';
import '../widgets/studio_primitives.dart';

/// Settings and developer virtual scripted device screen.
/// Platform-agnostic, zero Android imports.
class SettingsScreen extends StatelessWidget {
  const SettingsScreen({
    super.key,
    required this.wide,
    required this.controller,
    required this.ble,
    required this.decodedPreview,
    required this.showWidgetMirrorToggle,
    required this.widgetMirrorEnabled,
    required this.onWidgetMirrorEnabledChanged,
    required this.onShowSnack,
  });

  final bool wide;
  final StudioUploadController controller;
  final BleBridgeController ble;
  final ui.Image? decodedPreview;
  final bool showWidgetMirrorToggle;
  final bool widgetMirrorEnabled;
  final ValueChanged<bool> onWidgetMirrorEnabledChanged;
  final ValueChanged<String> onShowSnack;

  @override
  Widget build(BuildContext context) {
    return ListView(
      key: const ValueKey('settings_view'),
      padding: const EdgeInsets.all(16),
      children: [
        StudioCardSection(
          title: 'Studio Preferences',
          child: Column(
            children: [
              const ListTile(
                contentPadding: EdgeInsets.zero,
                leading: Icon(Icons.palette_outlined),
                title: Text('Theme'),
                subtitle: Text('Warm Paper (Material 3 Light)'),
              ),
              if (showWidgetMirrorToggle) ...[
                const Divider(height: 8),
                SwitchListTile(
                  contentPadding: EdgeInsets.zero,
                  title: const Text('Android Widget Mirroring'),
                  subtitle: const Text(
                    'Cast home-screen widgets to paired e-paper tags',
                  ),
                  value: widgetMirrorEnabled,
                  onChanged: onWidgetMirrorEnabledChanged,
                ),
              ],
              if (ble.lastReport != null) ...[
                const Divider(height: 8),
                ListTile(
                  contentPadding: EdgeInsets.zero,
                  leading: const Icon(
                    Icons.copy_all_outlined,
                    color: StudioColors.terracotta,
                  ),
                  title: const Text(
                    'Copy Last Transfer Report (JSON)',
                    style: TextStyle(fontSize: 14, fontWeight: FontWeight.w500),
                  ),
                  subtitle: Text(
                    'Last upload: ${ble.lastReport!.outcome} · ${ble.lastReport!.e2EUs} µs',
                    style: const TextStyle(fontSize: 12),
                  ),
                  onTap: () {
                    final json = ble.exportLastReportJson();
                    if (json != null) {
                      unawaited(Clipboard.setData(ClipboardData(text: json)));
                      onShowSnack('Transfer report copied to clipboard');
                    }
                  },
                ),
              ],
            ],
          ),
        ),
        const SizedBox(height: 16),
        const Text(
          'Virtual Scripted Device (Developer)',
          style: TextStyle(
            fontSize: 13,
            fontWeight: FontWeight.w600,
            color: StudioColors.mutedInk,
          ),
        ),
        const SizedBox(height: 8),
        if (wide)
          Row(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Expanded(flex: 3, child: _buildDeviceListCard()),
              const SizedBox(width: 16),
              Expanded(flex: 4, child: _buildPreviewCard()),
              const SizedBox(width: 16),
              Expanded(flex: 3, child: _buildTransferCard()),
            ],
          )
        else ...[
          _buildDeviceListCard(),
          const SizedBox(height: 12),
          _buildPreviewCard(),
          const SizedBox(height: 12),
          _buildTransferCard(),
        ],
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
              'Tags',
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
                'No tags discovered',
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
            const SizedBox(height: 10),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                for (final alg in const [
                  'burkes',
                  'ordered',
                  'floyd_steinberg',
                  'dizzy',
                ])
                  ChoiceChip(
                    label: Text(alg),
                    selected: controller.algorithm == alg,
                    onSelected: (_) =>
                        unawaited(controller.setAlgorithm(alg)),
                  ),
              ],
            ),
            const SizedBox(height: 8),
            Row(
              children: [
                const Text('Contrast', style: TextStyle(fontSize: 12)),
                Expanded(
                  child: Slider(
                    value: controller.contrast.clamp(0.8, 1.6),
                    min: 0.8,
                    max: 1.6,
                    divisions: 8,
                    activeColor: StudioColors.terracotta,
                    onChanged: (v) => unawaited(controller.setContrast(v)),
                  ),
                ),
                Text(
                  controller.contrast.toStringAsFixed(2),
                  style: const TextStyle(fontSize: 12),
                ),
              ],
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
