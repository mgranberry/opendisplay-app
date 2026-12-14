// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import 'src/ble/universal_ble_adapter.dart';
import 'src/bridge/studio_bridge.dart';
import 'src/rust/api.dart' as frb;
import 'src/theme/studio_theme.dart';
import 'src/widgets/transfer_progress_card.dart';

void main() {
  runApp(const OpenDisplayStudioApp());
}

class OpenDisplayStudioApp extends StatelessWidget {
  const OpenDisplayStudioApp({super.key, this.bridge, this.bleController});

  final StudioBridge? bridge;
  final BleBridgeController? bleController;

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: 'OpenDisplay Studio',
      debugShowCheckedModeBanner: false,
      theme: buildStudioTheme(),
      home: StudioShellPage(bridge: bridge, bleController: bleController),
    );
  }
}

class StudioShellPage extends StatefulWidget {
  const StudioShellPage({super.key, this.bridge, this.bleController});

  final StudioBridge? bridge;
  final BleBridgeController? bleController;

  @override
  State<StudioShellPage> createState() => _StudioShellPageState();
}

class _StudioShellPageState extends State<StudioShellPage> {
  late final StudioUploadController _controller;
  late final BleBridgeController _ble;
  late final bool _ownsBle;
  String _bleAlgorithm = 'ordered';
  ui.Image? _decodedPreview;
  BigInt? _decodedGeneration;

  @override
  void initState() {
    super.initState();
    _controller = StudioUploadController(
      bridge: widget.bridge ?? RustStudioBridge(),
    )..addListener(_onControllerChanged);
    _ownsBle = widget.bleController == null;
    _ble =
        widget.bleController ??
        BleBridgeController(driver: UniversalBlePlatformDriver());
    _ble.addListener(_onBleChanged);
    unawaited(_controller.initialize());
  }

  void _onBleChanged() {
    if (mounted) setState(() {});
  }

  void _onControllerChanged() {
    if (!mounted) return;
    final preview = _controller.latestPreview;
    final rgba = _controller.previewRgba;
    if (preview != null && rgba != null) {
      if (_decodedGeneration != preview.generation) {
        _decodeRgbaPreview(preview, rgba);
      }
    } else if (_decodedPreview != null) {
      _decodedPreview?.dispose();
      _decodedPreview = null;
      _decodedGeneration = null;
    }
    setState(() {});
  }

  void _decodeRgbaPreview(frb.PreviewResponse preview, Uint8List rgba) {
    final gen = preview.generation;
    ui.decodeImageFromPixels(
      rgba,
      preview.width,
      preview.height,
      ui.PixelFormat.rgba8888,
      (image) {
        if (!mounted || gen != _controller.previewGeneration) {
          image.dispose();
          return;
        }
        _decodedPreview?.dispose();
        setState(() {
          _decodedPreview = image;
          _decodedGeneration = gen;
        });
      },
    );
  }

  @override
  void dispose() {
    _controller.removeListener(_onControllerChanged);
    _controller.dispose();
    _ble.removeListener(_onBleChanged);
    if (_ownsBle) {
      _ble.dispose();
    }
    _decodedPreview?.dispose();
    _decodedPreview = null;
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final wide = MediaQuery.sizeOf(context).width >= 860;
    return DefaultTabController(
      length: 2,
      child: Scaffold(
        appBar: AppBar(
          title: const Row(
            children: [
              Icon(Icons.wallpaper_outlined, color: StudioColors.terracotta),
              SizedBox(width: 10),
              Text(
                'OpenDisplay Studio',
                style: TextStyle(fontWeight: FontWeight.w600, fontSize: 18),
              ),
            ],
          ),
          bottom: const TabBar(
            labelColor: StudioColors.terracotta,
            unselectedLabelColor: StudioColors.mutedInk,
            indicatorColor: StudioColors.terracotta,
            tabs: [
              Tab(text: 'Scripted (OD-42)'),
              Tab(text: 'BLE Tag (OD-104)'),
            ],
          ),
        ),
        body: TabBarView(
          children: [
            Padding(
              padding: const EdgeInsets.all(16),
              child: wide
                  ? Row(
                      crossAxisAlignment: CrossAxisAlignment.stretch,
                      children: [
                        SizedBox(width: 260, child: _buildDeviceListCard()),
                        const SizedBox(width: 16),
                        Expanded(child: _buildPreviewCard()),
                        const SizedBox(width: 16),
                        SizedBox(width: 300, child: _buildTransferCard()),
                      ],
                    )
                  : ListView(
                      children: [
                        _buildDeviceListCard(),
                        const SizedBox(height: 12),
                        _buildPreviewCard(),
                        const SizedBox(height: 12),
                        _buildTransferCard(),
                      ],
                    ),
            ),
            Padding(
              padding: const EdgeInsets.all(16),
              child: _buildBleTab(),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildBleTab() {
    final tags = _ble.tags;
    final selected = _ble.selectedTag;
    final report = _ble.lastReport;
    return ListView(
      children: [
        Card(
          child: Padding(
            padding: const EdgeInsets.all(14),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Row(
                  mainAxisAlignment: MainAxisAlignment.spaceBetween,
                  children: [
                    Row(
                      children: [
                        ScanningPulseIndicator(active: _ble.isScanning),
                        if (_ble.isScanning) const SizedBox(width: 8),
                        Text(
                          'BLE Adapter: ${_ble.status.name}',
                          style: const TextStyle(fontWeight: FontWeight.w600),
                        ),
                      ],
                    ),
                    Row(
                      children: [
                        FilledButton(
                          onPressed: _ble.isScanning
                              ? () => unawaited(_ble.stopScan())
                              : () => unawaited(_ble.startScan()),
                          child: Text(_ble.isScanning ? 'Stop Scan' : 'Scan BLE'),
                        ),
                      ],
                    ),
                  ],
                ),
                if (_ble.lastError != null) ...[
                  const SizedBox(height: 8),
                  Text(
                    _ble.lastError!,
                    style: const TextStyle(fontSize: 12, color: Colors.redAccent),
                  ),
                ],
                const SizedBox(height: 10),
                if (tags.isEmpty)
                  const Text(
                    'No OpenDisplay tags discovered yet.',
                    style: TextStyle(color: StudioColors.mutedInk),
                  )
                else
                  for (final tag in tags)
                    Padding(
                      padding: const EdgeInsets.only(bottom: 8),
                      child: InkWell(
                        borderRadius: BorderRadius.circular(10),
                        onTap: () => _ble.selectTag(tag),
                        child: Container(
                          width: double.infinity,
                          padding: const EdgeInsets.all(10),
                          decoration: BoxDecoration(
                            color: selected?.deviceKey == tag.deviceKey
                                ? StudioColors.terracottaSoft
                                : StudioColors.canvas,
                            borderRadius: BorderRadius.circular(10),
                            border: Border.all(
                              color: selected?.deviceKey == tag.deviceKey
                                  ? StudioColors.terracotta
                                  : StudioColors.hairline,
                            ),
                          ),
                          child: Text(
                            '${tag.localName ?? "OpenDisplay"} (${tag.deviceKey})'
                            '  RSSI: ${tag.rssi ?? "?"}',
                            style: const TextStyle(fontWeight: FontWeight.w600),
                          ),
                        ),
                      ),
                    ),
              ],
            ),
          ),
        ),
        const SizedBox(height: 12),
        Card(
          child: Padding(
            padding: const EdgeInsets.all(14),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                const Text(
                  'GATT Session (OD-104)',
                  style: TextStyle(fontWeight: FontWeight.w600, fontSize: 15),
                ),
                const SizedBox(height: 10),
                Wrap(
                  spacing: 8,
                  runSpacing: 8,
                  children: [
                    for (final alg in const ['ordered', 'burkes', 'dizzy', 'none'])
                      ChoiceChip(
                        label: Text(alg),
                        selected: _bleAlgorithm == alg,
                        onSelected: _ble.isUploading
                            ? null
                            : (_) => setState(() => _bleAlgorithm = alg),
                      ),
                  ],
                ),
                const SizedBox(height: 10),
                Wrap(
                  spacing: 8,
                  runSpacing: 8,
                  children: [
                    FilledButton(
                      onPressed: selected == null || _ble.isUploading
                          ? null
                          : () => unawaited(
                              _ble.sendTestPattern(algorithm: _bleAlgorithm),
                            ),
                      child: const Text('Send Test Pattern'),
                    ),
                    OutlinedButton(
                      onPressed: _ble.isUploading
                          ? () => unawaited(_ble.cancelUpload())
                          : null,
                      child: const Text('Cancel BLE'),
                    ),
                    OutlinedButton(
                      onPressed: selected == null || _ble.isUploading
                          ? null
                          : () => unawaited(
                              _ble.sendTestPattern(algorithm: _bleAlgorithm),
                            ),
                      child: const Text('Reconnect & Resend'),
                    ),
                  ],
                ),
              ],
            ),
          ),
        ),
        const SizedBox(height: 12),
        TransferProgressCard(
          progress: _ble.latestProgress,
          isUploading: _ble.isUploading,
          report: report,
        ),
      ],
    );
  }

  Widget _buildDeviceListCard() {
    final devices = _controller.devices;
    final selected = _controller.selectedDevice;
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
            if (!_controller.isInitialized)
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
                    onTap: () => unawaited(_controller.selectDevice(d)),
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
    final preview = _controller.latestPreview;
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
                  'gen ${_controller.previewGeneration}',
                  style: const TextStyle(
                    fontSize: 12,
                    color: StudioColors.mutedInk,
                  ),
                ),
              ],
            ),
            const SizedBox(height: 12),
            Container(
              height: 200,
              width: double.infinity,
              decoration: BoxDecoration(
                color: StudioColors.epaperSubstrate,
                borderRadius: BorderRadius.circular(10),
                border: Border.all(color: StudioColors.hairline),
              ),
              alignment: Alignment.center,
              child: _decodedPreview != null
                  ? RawImage(
                      image: _decodedPreview,
                      fit: BoxFit.contain,
                      filterQuality: FilterQuality.none,
                    )
                  : Text(
                      _controller.previewError ??
                          (_controller.previewBusy
                              ? 'Dithering in Rust...'
                              : 'No preview'),
                      style: const TextStyle(color: StudioColors.mutedInk),
                    ),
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
                    selected: _controller.algorithm == alg,
                    onSelected: (_) =>
                        unawaited(_controller.setAlgorithm(alg)),
                  ),
              ],
            ),
            const SizedBox(height: 8),
            Row(
              children: [
                const Text('Contrast', style: TextStyle(fontSize: 12)),
                Expanded(
                  child: Slider(
                    value: _controller.contrast.clamp(0.8, 1.6),
                    min: 0.8,
                    max: 1.6,
                    divisions: 8,
                    activeColor: StudioColors.terracotta,
                    onChanged: (v) => unawaited(_controller.setContrast(v)),
                  ),
                ),
                Text(
                  _controller.contrast.toStringAsFixed(2),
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
    final state = _controller.jobState;
    final progress = _controller.lastProgress;
    final summary = _controller.lastSummary;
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
            if (_controller.uploadError != null) ...[
              const SizedBox(height: 6),
              Text(
                _controller.uploadError!,
                style: const TextStyle(fontSize: 12, color: Colors.redAccent),
              ),
            ],
            const SizedBox(height: 14),
            Row(
              children: [
                Expanded(
                  child: FilledButton(
                    onPressed: _controller.selectedDevice == null || isRunning
                        ? null
                        : () => unawaited(_controller.sendOnce()),
                    child: const Text('Send'),
                  ),
                ),
                const SizedBox(width: 8),
                OutlinedButton(
                  onPressed: isRunning
                      ? () => unawaited(_controller.cancel())
                      : null,
                  child: const Text('Cancel'),
                ),
              ],
            ),
            const SizedBox(height: 8),
            SizedBox(
              width: double.infinity,
              child: OutlinedButton(
                onPressed: _controller.selectedDevice == null || isRunning
                    ? null
                    : () => unawaited(_controller.sendOnce()),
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
