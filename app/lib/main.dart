// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import 'src/ble/universal_ble_adapter.dart';
import 'src/bridge/studio_bridge.dart';
import 'src/intake/image_intake.dart';
import 'src/rust/api.dart' as frb;
import 'src/rust/ble.dart' as frb_ble;
import 'src/theme/studio_theme.dart';
import 'src/widgets/physical_epaper_preview.dart';
import 'src/widgets/transfer_progress_card.dart';

void main() {
  runApp(const OpenDisplayStudioApp());
}

class OpenDisplayStudioApp extends StatelessWidget {
  const OpenDisplayStudioApp({
    super.key,
    this.bridge,
    this.bleController,
    this.intakeController,
  });

  final StudioBridge? bridge;
  final BleBridgeController? bleController;
  final ImageIntakeController? intakeController;

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: 'OpenDisplay Studio',
      debugShowCheckedModeBanner: false,
      theme: buildStudioTheme(),
      home: StudioShellPage(
        bridge: bridge,
        bleController: bleController,
        intakeController: intakeController,
      ),
    );
  }
}

class StudioShellPage extends StatefulWidget {
  const StudioShellPage({
    super.key,
    this.bridge,
    this.bleController,
    this.intakeController,
  });

  final StudioBridge? bridge;
  final BleBridgeController? bleController;
  final ImageIntakeController? intakeController;

  @override
  State<StudioShellPage> createState() => _StudioShellPageState();
}

class _StudioShellPageState extends State<StudioShellPage> {
  late final StudioUploadController _controller;
  late final BleBridgeController _ble;
  late final bool _ownsBle;
  late final ImageIntakeController _intake;
  late final bool _ownsIntake;
  String _bleAlgorithm = 'ordered';
  int _colorModeWire = 0xFF;
  int? _selectedDriveMode;
  String? _lastSelectedTagKey;
  ui.Image? _decodedPreview;
  BigInt? _decodedGeneration;
  ui.Image? _decodedBlePreview;
  BigInt? _decodedBleGeneration;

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
    _ownsIntake = widget.intakeController == null;
    _intake =
        widget.intakeController ??
        ImageIntakeController(driver: AndroidImageIntakeDriver());
    _intake.addListener(_onIntakeChanged);
    unawaited(_controller.initialize());
    unawaited(_intake.initialize());
  }

  ({int width, int height, int colorSchemeWire})? _resolvedBleTarget() {
    final cfg = _ble.selectedTagConfig;
    if (cfg != null && cfg.panelWidth > 0 && cfg.panelHeight > 0) {
      return (
        width: cfg.panelWidth,
        height: cfg.panelHeight,
        colorSchemeWire: cfg.colorSchemeWire,
      );
    }
    final report = _ble.lastReport;
    final selectedKey = _ble.selectedTag?.deviceKey;
    if (report != null &&
        report.panelWidth > 0 &&
        report.panelHeight > 0 &&
        (selectedKey == null || report.deviceKey == selectedKey)) {
      return (
        width: report.panelWidth,
        height: report.panelHeight,
        colorSchemeWire: report.colorSchemeWire,
      );
    }
    return null;
  }

  static String _schemeLabel(int wire) {
    return switch (wire) {
      0 => 'Mono',
      1 => 'BWR',
      2 => 'BWY',
      3 => 'BWRY',
      4 => 'Spectra 6',
      5 => 'Gray4',
      6 => 'Gray16',
      7 => '7-Color',
      10 => 'BWRY 16',
      _ => 'Scheme $wire',
    };
  }

  void _onBleChanged() {
    final selectedKey = _ble.selectedTag?.deviceKey;
    if (selectedKey != _lastSelectedTagKey) {
      _lastSelectedTagKey = selectedKey;
      _selectedDriveMode = null;
      _colorModeWire = 0xFF;
    }
    final target = _resolvedBleTarget();
    if (target != null) {
      _intake.setDisplayTarget(
        width: target.width,
        height: target.height,
        colorSchemeWire: _colorModeWire == 0xFF
            ? target.colorSchemeWire
            : _colorModeWire,
      );
    }
    if (mounted) setState(() {});
  }

  void _onIntakeChanged() {
    if (!mounted) return;
    final p = _intake.preview;
    if (p != null) {
      if (_decodedBleGeneration != p.generation) {
        final gen = p.generation;
        ui.decodeImageFromPixels(
          p.previewRgba,
          p.width,
          p.height,
          ui.PixelFormat.rgba8888,
          (img) {
            if (!mounted || gen != _intake.previewGeneration) {
              img.dispose();
              return;
            }
            _decodedBlePreview?.dispose();
            setState(() {
              _decodedBlePreview = img;
              _decodedBleGeneration = gen;
            });
          },
        );
      }
    } else if (_decodedBlePreview != null) {
      _decodedBlePreview?.dispose();
      _decodedBlePreview = null;
      _decodedBleGeneration = null;
    }
    setState(() {});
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
    _intake.removeListener(_onIntakeChanged);
    if (_ownsIntake) {
      _intake.dispose();
    }
    _decodedPreview?.dispose();
    _decodedPreview = null;
    _decodedBlePreview?.dispose();
    _decodedBlePreview = null;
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
                    Expanded(
                      child: Row(
                        children: [
                          ScanningPulseIndicator(active: _ble.isScanning),
                          if (_ble.isScanning) const SizedBox(width: 8),
                          Expanded(
                            child: Text(
                              'BLE Adapter: ${_ble.status.name}',
                              style: const TextStyle(
                                fontWeight: FontWeight.w600,
                              ),
                              overflow: TextOverflow.ellipsis,
                            ),
                          ),
                        ],
                      ),
                    ),
                    const SizedBox(width: 8),
                    FilledButton(
                      onPressed: _ble.isScanning
                          ? () => unawaited(_ble.stopScan())
                          : () => unawaited(_ble.startScan()),
                      child: Text(_ble.isScanning ? 'Stop Scan' : 'Scan BLE'),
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
                    Builder(
                      builder: (context) {
                        final cached = _ble.cachedConfigFor(tag.deviceKey);
                        final isProbingThis = _ble.isProbing &&
                            _ble.probingDeviceKey == tag.deviceKey;
                        return Padding(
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
                              child: Column(
                                crossAxisAlignment: CrossAxisAlignment.start,
                                children: [
                                  Text(
                                    '${tag.localName ?? "OpenDisplay"} (${tag.deviceKey})'
                                    '  RSSI: ${tag.rssi ?? "?"}',
                                    style: const TextStyle(
                                      fontWeight: FontWeight.w600,
                                    ),
                                  ),
                                  if (isProbingThis) ...[
                                    const SizedBox(height: 4),
                                    const Text(
                                      'Reading config...',
                                      style: TextStyle(
                                        fontSize: 12,
                                        color: StudioColors.terracotta,
                                      ),
                                    ),
                                  ] else if (cached != null &&
                                      cached.panelWidth > 0) ...[
                                    const SizedBox(height: 4),
                                    Builder(
                                      builder: (context) {
                                        final altModes = cached.driveModes
                                            .where(
                                              (m) =>
                                                  m.supported &&
                                                  m.colorSchemeWire !=
                                                      cached.colorSchemeWire,
                                            )
                                            .map(
                                              (m) => m.name.isNotEmpty
                                                  ? m.name
                                                  : _schemeLabel(
                                                      m.colorSchemeWire,
                                                    ),
                                            )
                                            .toList(growable: false);
                                        final altSuffix = altModes.isEmpty
                                            ? ''
                                            : ' (+${altModes.join(", ")})';
                                        return Text(
                                          '${cached.panelWidth}×${cached.panelHeight}'
                                          ' · ${_schemeLabel(cached.colorSchemeWire)}'
                                          '$altSuffix'
                                          '${cached.hasCalibration ? " · calibrated" : ""}',
                                          style: const TextStyle(
                                            fontSize: 12,
                                            color: StudioColors.mutedInk,
                                          ),
                                        );
                                      },
                                    ),
                                  ],
                                ],
                              ),
                            ),
                          ),
                        );
                      },
                    ),
              ],
            ),
          ),
        ),
        const SizedBox(height: 12),
        _buildIntakeCard(),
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
                Builder(
                  builder: (context) {
                    final cfg = _ble.selectedTagConfig;
                    if (cfg == null) {
                      return Text(
                        _ble.isProbing
                            ? 'Reading panel modes...'
                            : 'Default (select a tag to read panel modes)',
                        style: const TextStyle(
                          fontSize: 12,
                          color: StudioColors.mutedInk,
                        ),
                      );
                    }
                    return Wrap(
                      spacing: 8,
                      runSpacing: 8,
                      children: [
                        ChoiceChip(
                          label: Text(
                            'Default (${_schemeLabel(cfg.colorSchemeWire)})',
                          ),
                          selected: _selectedDriveMode == null,
                          onSelected: _ble.isUploading
                              ? null
                              : (_) {
                                  setState(() {
                                    _selectedDriveMode = null;
                                    _colorModeWire = 0xFF;
                                  });
                                  _intake.setDisplayTarget(
                                    width: cfg.panelWidth,
                                    height: cfg.panelHeight,
                                    colorSchemeWire: cfg.colorSchemeWire,
                                  );
                                },
                        ),
                        for (final mode in cfg.driveModes)
                          ChoiceChip(
                            label: Text(_driveModeLabel(mode)),
                            selected: _selectedDriveMode == mode.modeIndex,
                            onSelected: (_ble.isUploading || !mode.supported)
                                ? null
                                : (_) {
                                    setState(() {
                                      _selectedDriveMode = mode.modeIndex;
                                      _colorModeWire = mode.colorSchemeWire;
                                    });
                                    _intake.setDisplayTarget(
                                      width: cfg.panelWidth,
                                      height: cfg.panelHeight,
                                      colorSchemeWire: mode.colorSchemeWire,
                                    );
                                  },
                          ),
                      ],
                    );
                  },
                ),
                const SizedBox(height: 8),
                if (_intake.selectedBytes == null)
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
                          : () => _sendToSelectedTag(),
                      child: Text(
                        _intake.selectedBytes != null
                            ? 'Send Photo'
                            : 'Send Test Pattern',
                      ),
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
                          : () => _sendToSelectedTag(),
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

  String _driveModeLabel(frb_ble.BleDriveMode mode) {
    final name = mode.name.trim();
    final schemeLabel = _schemeLabel(mode.colorSchemeWire);
    final base = name.isEmpty
        ? 'Mode ${mode.modeIndex}'
        : (name.toLowerCase() == schemeLabel.toLowerCase()
              ? name
              : '$name · $schemeLabel');
    if (mode.supported) return base;
    return mode.passes > 1
        ? '$base (${mode.passes}-pass)'
        : '$base (unsupported)';
  }

  void _sendToSelectedTag() {
    final photo = _intake.selectedBytes;
    if (photo != null) {
      unawaited(
        _ble.sendTestPattern(
          algorithm: _intake.algorithm,
          colorSchemeWire: _colorModeWire,
          driveMode: _selectedDriveMode,
          encodedImage: photo,
          rotationDeg: _intake.rotationDeg,
          fitMode: _intake.fitMode,
          contrast: _intake.contrast,
          autoContrast: _intake.autoContrast,
        ),
      );
    } else {
      unawaited(
        _ble.sendTestPattern(
          algorithm: _bleAlgorithm,
          colorSchemeWire: _colorModeWire,
          driveMode: _selectedDriveMode,
        ),
      );
    }
  }

  Widget _buildIntakeCard() {
    final items = _intake.items;
    final selected = _intake.selectedItem;
    return Card(
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              mainAxisAlignment: MainAxisAlignment.spaceBetween,
              children: [
                const Text(
                  'Photo Input (OD-51)',
                  style: TextStyle(fontWeight: FontWeight.w600, fontSize: 15),
                ),
                if (items.isNotEmpty)
                  TextButton(
                    onPressed: () => unawaited(_intake.clear()),
                    child: const Text('Clear'),
                  ),
              ],
            ),
            const SizedBox(height: 8),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                OutlinedButton.icon(
                  onPressed: () => unawaited(_intake.pickSingle()),
                  icon: const Icon(Icons.photo_library_outlined, size: 18),
                  label: const Text('Pick Photo'),
                ),
                OutlinedButton.icon(
                  onPressed: () => unawaited(_intake.pickMultiple()),
                  icon: const Icon(Icons.collections_outlined, size: 18),
                  label: const Text('Pick Multiple'),
                ),
              ],
            ),
            if (_intake.intakeError != null) ...[
              const SizedBox(height: 8),
              Text(
                _intake.intakeError!,
                style: const TextStyle(fontSize: 12, color: Colors.redAccent),
              ),
            ],
            if (items.length > 1) ...[
              const SizedBox(height: 8),
              Row(
                children: [
                  IconButton(
                    onPressed: _intake.selectedIndex > 0
                        ? () => unawaited(
                            _intake.selectIndex(_intake.selectedIndex - 1),
                          )
                        : null,
                    icon: const Icon(Icons.chevron_left),
                  ),
                  Text(
                    'Photo ${_intake.selectedIndex + 1} / ${items.length}'
                    ' (${selected?.source.name ?? ""})',
                    style: const TextStyle(fontSize: 12),
                  ),
                  IconButton(
                    onPressed: _intake.selectedIndex + 1 < items.length
                        ? () => unawaited(
                            _intake.selectIndex(_intake.selectedIndex + 1),
                          )
                        : null,
                    icon: const Icon(Icons.chevron_right),
                  ),
                ],
              ),
            ],
            if (_intake.selectedBytes != null) ...[
              const SizedBox(height: 10),
              Builder(
                builder: (context) {
                  final target = _resolvedBleTarget();
                  final effectiveScheme = _intake.preview?.colorSchemeWire ??
                      (_colorModeWire == 0xFF
                          ? (target?.colorSchemeWire ?? 0)
                          : _colorModeWire);
                  final isColorPanel = const {1, 2, 3, 4, 7}.contains(
                    effectiveScheme,
                  );
                  return Column(
                    crossAxisAlignment: CrossAxisAlignment.stretch,
                    children: [
                      PhysicalEpaperPreview(
                        image: _decodedBlePreview,
                        panelWidth:
                            _intake.preview?.width ?? (target?.width ?? 800),
                        panelHeight:
                            _intake.preview?.height ?? (target?.height ?? 480),
                        colorSchemeWire: effectiveScheme,
                        algorithmLabel: _intake.algorithm,
                        paletteLabel: _intake.preview?.paletteId,
                        waveform: EpaperRefreshWaveform.forScheme(
                          effectiveScheme,
                          'full',
                        ),
                        isRefreshing:
                            _ble.latestProgress?.stage == 'refreshing',
                        maxHeight: 220,
                        emptyText: _intake.previewBusy
                            ? 'Decoding & dithering in Rust...'
                            : 'Preparing preview...',
                        errorText: _intake.previewError,
                      ),
                      const SizedBox(height: 10),
                      Wrap(
                        spacing: 8,
                        runSpacing: 8,
                        children: [
                          ActionChip(
                            avatar: const Icon(Icons.rotate_right, size: 16),
                            label: Text('${_intake.rotationDeg}°'),
                            onPressed: () =>
                                unawaited(_intake.rotateClockwise()),
                          ),
                          ChoiceChip(
                            label: Text(_intake.fitMode),
                            selected: true,
                            onSelected: (_) => unawaited(
                              _intake.setFitMode(
                                _intake.fitMode == 'cover'
                                    ? 'contain'
                                    : 'cover',
                              ),
                            ),
                          ),
                          if (!isColorPanel)
                            FilterChip(
                              label: const Text('Auto contrast'),
                              selected: _intake.autoContrast,
                              onSelected: (v) =>
                                  unawaited(_intake.setAutoContrast(v)),
                            ),
                          for (final alg in const [
                            'dizzy',
                            'burkes',
                            'ordered',
                            'none',
                          ])
                            ChoiceChip(
                              label: Text(alg),
                              selected: _intake.algorithm == alg,
                              onSelected: (_) =>
                                  unawaited(_intake.setAlgorithm(alg)),
                            ),
                        ],
                      ),
                    ],
                  );
                },
              ),
            ],
          ],
        ),
      ),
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
            PhysicalEpaperPreview(
              image: _decodedPreview,
              panelWidth: preview?.width ?? (_controller.selectedDevice?.width ?? 400),
              panelHeight: preview?.height ?? (_controller.selectedDevice?.height ?? 300),
              colorSchemeWire: preview?.colorSchemeWire ??
                  (_controller.selectedDevice?.colorSchemeWire ?? 0),
              algorithmLabel: _controller.algorithm,
              paletteLabel: preview?.paletteId,
              waveform: EpaperRefreshWaveform.forScheme(
                preview?.colorSchemeWire ??
                    (_controller.selectedDevice?.colorSchemeWire ?? 0),
                'full',
              ),
              isRefreshing: _controller.lastProgress?.stage == 'refreshing',
              maxHeight: 220,
              emptyText: _controller.previewBusy
                  ? 'Dithering in Rust...'
                  : 'No preview',
              errorText: _controller.previewError,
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
