// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import 'src/ble/universal_ble_adapter.dart';
import 'src/bridge/studio_bridge.dart';
import 'src/intake/image_intake.dart';
import 'src/mock/studio_mocks.dart';
import 'src/rust/api.dart' as frb;
import 'src/rust/ble.dart' as frb_ble;
import 'src/shell/studio_shell.dart';
import 'src/theme/studio_theme.dart';
import 'src/widgets/physical_epaper_preview.dart';
import 'src/widgets/studio_primitives.dart';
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
    this.mockStore,
  });

  final StudioBridge? bridge;
  final BleBridgeController? bleController;
  final ImageIntakeController? intakeController;
  final StudioMockStore? mockStore;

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
        mockStore: mockStore,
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
    this.mockStore,
  });

  final StudioBridge? bridge;
  final BleBridgeController? bleController;
  final ImageIntakeController? intakeController;
  final StudioMockStore? mockStore;

  @override
  State<StudioShellPage> createState() => _StudioShellPageState();
}

class _LastSentPreview {
  const _LastSentPreview({
    required this.image,
    required this.width,
    required this.height,
    required this.colorSchemeWire,
    required this.algorithm,
    this.paletteId,
  });

  final ui.Image image;
  final int width;
  final int height;
  final int colorSchemeWire;
  final String algorithm;
  final String? paletteId;
}

class _StudioShellPageState extends State<StudioShellPage> {
  late final StudioUploadController _controller;
  late final BleBridgeController _ble;
  late final bool _ownsBle;
  late final ImageIntakeController _intake;
  late final bool _ownsIntake;
  late final StudioMockStore _mocks;
  late final bool _ownsMocks;

  StudioDestination _destination = StudioDestination.studio;
  late final TextEditingController _tagsSearchController =
      TextEditingController();
  int _colorModeWire = 0xFF;
  int? _selectedDriveMode;
  String? _lastSelectedTagKey;
  ui.Image? _decodedPreview;
  BigInt? _decodedGeneration;
  ui.Image? _decodedBlePreview;
  BigInt? _decodedBleGeneration;
  final Map<String, _LastSentPreview> _lastSentPreviews = {};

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
    _ownsMocks = widget.mockStore == null;
    _mocks = widget.mockStore ?? StudioMockStore();
    _mocks.addListener(_onMocksChanged);

    unawaited(_controller.initialize());
    unawaited(_intake.initialize());
  }

  void _onMocksChanged() {
    if (_tagsSearchController.text != _mocks.searchQuery) {
      _tagsSearchController.value = TextEditingValue(
        text: _mocks.searchQuery,
        selection: TextSelection.collapsed(offset: _mocks.searchQuery.length),
      );
    }
    if (mounted) setState(() {});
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
    _mocks.removeListener(_onMocksChanged);
    if (_ownsMocks) {
      _mocks.dispose();
    }
    _tagsSearchController.dispose();
    _decodedPreview?.dispose();
    _decodedPreview = null;
    _decodedBlePreview?.dispose();
    _decodedBlePreview = null;
    for (final entry in _lastSentPreviews.values) {
      entry.image.dispose();
    }
    _lastSentPreviews.clear();
    super.dispose();
  }

  String _activeTagLabel() {
    final live = _ble.selectedTag;
    if (live != null) {
      final cfg = _ble.selectedTagConfig;
      final name = live.localName ?? live.deviceKey;
      if (cfg != null && cfg.panelWidth > 0) {
        return '$name · ${_schemeLabel(cfg.colorSchemeWire)}';
      }
      return name;
    }
    return _mocks.selectedTag.contextLabel;
  }

  bool _activeTagConnected() {
    if (_ble.selectedTag != null) {
      return _ble.selectedTagConfig != null || _ble.isUploading;
    }
    return _mocks.selectedTag.connected;
  }

  String _quickPresetTitle() {
    final live = _ble.selectedTag;
    if (live != null) {
      return live.localName ?? live.deviceKey;
    }
    return _mocks.selectedTag.name;
  }

  String _quickPresetSubtitle() {
    final cfg = _ble.selectedTagConfig;
    if (cfg != null && cfg.panelWidth > 0) {
      return '${_schemeLabel(cfg.colorSchemeWire)}, ${cfg.panelWidth}×${cfg.panelHeight} px';
    }
    final m = _mocks.selectedTag;
    return '${m.panelLabel}, ${m.width}×${m.height} px';
  }

  @override
  Widget build(BuildContext context) {
    final connectedCount = _ble.tags.isNotEmpty
        ? _ble.tags.length
        : _mocks.connectedCount;

    return StudioShell(
      destination: _destination,
      onDestinationChanged: (next) => setState(() => _destination = next),
      activeTagLabel: _activeTagLabel(),
      activeTagConnected: _activeTagConnected(),
      quickPresetTitle: _quickPresetTitle(),
      quickPresetSubtitle: _quickPresetSubtitle(),
      connectedFleetCount: connectedCount,
      searchQuery: _mocks.searchQuery,
      onSearchChanged: _mocks.setSearchQuery,
      onAddClaimTag: () {
        setState(() => _destination = StudioDestination.tags);
        if (!_ble.isScanning) {
          unawaited(_ble.startScan());
        }
      },
      onActiveTagTap: () =>
          setState(() => _destination = StudioDestination.tags),
      body: LayoutBuilder(
        builder: (context, constraints) {
          final isDesktop =
              MediaQuery.sizeOf(context).width >= StudioBreakpoints.desktop;
          return switch (_destination) {
            StudioDestination.studio => _buildStudioView(),
            StudioDestination.tags => _buildTagsView(
              showInlineSearch: MediaQuery.sizeOf(context).width < 920,
            ),
            StudioDestination.widgets => _buildWidgetStudioView(),
            StudioDestination.mirror => isDesktop
                ? _buildNotificationMirrorView()
                : _buildWidgetsAndMirrorView(),
            StudioDestination.presets => _buildPresetsView(),
            StudioDestination.settings => _buildSettingsView(
              wide: constraints.maxWidth >= 820,
            ),
          };
        },
      ),
    );
  }

  Widget _buildStudioView() {
    final selected = _ble.selectedTag;
    final report = _ble.lastReport;
    final target = _resolvedBleTarget();

    return ListView(
      key: const ValueKey('studio_view'),
      padding: const EdgeInsets.all(16),
      children: [
        if (selected == null)
          Padding(
            padding: const EdgeInsets.only(bottom: 12),
            child: Card(
              color: StudioColors.terracottaSoft,
              child: ListTile(
                leading: const Icon(
                  Icons.bluetooth_searching,
                  color: StudioColors.terracotta,
                ),
                title: const Text(
                  'No live tag selected',
                  style: TextStyle(fontWeight: FontWeight.w600, fontSize: 14),
                ),
                subtitle: Text(
                  'Previewing ${_mocks.selectedTag.contextLabel}. Tap to scan & select a tag.',
                  style: const TextStyle(fontSize: 12),
                ),
                trailing: const Icon(Icons.chevron_right),
                onTap: () {
                  setState(() => _destination = StudioDestination.tags);
                  unawaited(_ble.startScan());
                },
              ),
            ),
          ),
        _buildIntakeCard(target: target),
        const SizedBox(height: 12),
        StudioCardSection(
          title: 'Display & Send',
          subtitle: selected == null
              ? 'Select a tag in My Tags to send over BLE'
              : (selected.localName ?? selected.deviceKey),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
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
              const SizedBox(height: 12),
              Row(
                children: [
                  Expanded(
                    child: StudioPrimaryButton(
                      label: 'Send Photo',
                      icon: Icons.send_outlined,
                      busy: _ble.isUploading,
                      onPressed:
                          selected == null ||
                              _intake.selectedBytes == null ||
                              _ble.isUploading
                          ? null
                          : () => unawaited(_sendToSelectedTag()),
                    ),
                  ),
                  if (_ble.isUploading) ...[
                    const SizedBox(width: 8),
                    StudioSecondaryButton(
                      label: 'Cancel',
                      onPressed: () => unawaited(_ble.cancelUpload()),
                    ),
                  ],
                ],
              ),
            ],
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

  Widget _buildTagsView({required bool showInlineSearch}) {
    final query = _mocks.searchQuery.trim().toLowerCase();
    final tags = query.isEmpty
        ? _ble.tags
        : _ble.tags
              .where(
                (t) =>
                    (t.localName ?? '').toLowerCase().contains(query) ||
                    t.deviceKey.toLowerCase().contains(query),
              )
              .toList(growable: false);
    final selected = _ble.selectedTag;
    final mockTags = _mocks.filteredTags;

    return ListView(
      key: const ValueKey('tags_view'),
      padding: const EdgeInsets.all(16),
      children: [
        if (showInlineSearch) ...[
          TextField(
            controller: _tagsSearchController,
            onChanged: _mocks.setSearchQuery,
            decoration: const InputDecoration(
              hintText: 'Search your tags...',
              prefixIcon: Icon(Icons.search, size: 18),
            ),
          ),
          const SizedBox(height: 12),
        ],
        Card(
          color: StudioColors.terracottaSoft,
          child: ListTile(
            leading: CircleAvatar(
              backgroundColor: StudioColors.terracotta,
              child: Icon(
                _ble.isScanning
                    ? Icons.bluetooth_searching
                    : Icons.bluetooth,
                color: Colors.white,
                size: 20,
              ),
            ),
            title: Text(
              _ble.isScanning
                  ? 'Scanning for OpenDisplay Tags...'
                  : 'Add & Claim New Tag',
              style: const TextStyle(fontWeight: FontWeight.w600),
            ),
            subtitle: Text(
              _ble.isScanning
                  ? 'Tap to stop BLE scan (${tags.length} found)'
                  : 'Pair or update a nearby tag · Tap to scan',
              style: const TextStyle(fontSize: 12),
            ),
            trailing: ScanningPulseIndicator(active: _ble.isScanning),
            onTap: _ble.isScanning
                ? () => unawaited(_ble.stopScan())
                : () => unawaited(_ble.startScan()),
          ),
        ),
        if (_ble.lastError != null) ...[
          const SizedBox(height: 8),
          Text(
            _ble.lastError!,
            style: const TextStyle(fontSize: 12, color: Colors.redAccent),
          ),
        ],
        const SizedBox(height: 16),
        if (tags.isNotEmpty) ...[
          const Text(
            'Nearby BLE Tags',
            style: TextStyle(
              fontSize: 13,
              fontWeight: FontWeight.w600,
              color: StudioColors.mutedInk,
            ),
          ),
          const SizedBox(height: 8),
          for (final tag in tags)
            Builder(
              builder: (context) {
                final cached = _ble.cachedConfigFor(tag.deviceKey);
                final isProbingThis =
                    _ble.isProbing && _ble.probingDeviceKey == tag.deviceKey;
                final isSelected = selected?.deviceKey == tag.deviceKey;
                String subtitle = '${tag.deviceKey} · RSSI ${tag.rssi ?? "?"}';
                if (isProbingThis) {
                  subtitle = 'Reading config...';
                } else if (cached != null && cached.panelWidth > 0) {
                  final altModes = cached.driveModes
                      .where(
                        (m) =>
                            m.supported &&
                            m.colorSchemeWire != cached.colorSchemeWire,
                      )
                      .map(
                        (m) => m.name.isNotEmpty
                            ? m.name
                            : _schemeLabel(m.colorSchemeWire),
                      )
                      .toList(growable: false);
                  final altSuffix =
                      altModes.isEmpty ? '' : ' (+${altModes.join(", ")})';
                  subtitle =
                      '${cached.panelWidth}×${cached.panelHeight}'
                      ' · ${_schemeLabel(cached.colorSchemeWire)}'
                      '$altSuffix'
                      '${cached.hasCalibration ? " · calibrated" : ""}';
                }
                return Padding(
                  padding: const EdgeInsets.only(bottom: 8),
                  child: Card(
                    color: isSelected
                        ? StudioColors.terracottaSoft
                        : StudioColors.surfaceCard,
                    shape: RoundedRectangleBorder(
                      borderRadius: BorderRadius.circular(StudioRadii.card),
                      side: BorderSide(
                        color: isSelected
                            ? StudioColors.terracotta
                            : StudioColors.hairline,
                      ),
                    ),
                    child: ListTile(
                      leading: _lastSentPreviews[tag.deviceKey] != null
                          ? ClipRRect(
                              borderRadius: BorderRadius.circular(6),
                              child: SizedBox(
                                width: 48,
                                height: 36,
                                child: RawImage(
                                  image: _lastSentPreviews[tag.deviceKey]!.image,
                                  fit: BoxFit.cover,
                                ),
                              ),
                            )
                          : const Icon(
                              Icons.sell_outlined,
                              color: StudioColors.terracotta,
                            ),
                      title: Text(
                        tag.localName ?? 'OpenDisplay Tag',
                        style: const TextStyle(fontWeight: FontWeight.w600),
                      ),
                      subtitle: Text(subtitle, style: const TextStyle(fontSize: 12)),
                      trailing: isSelected
                          ? const Icon(
                              Icons.check_circle,
                              color: StudioColors.terracotta,
                            )
                          : null,
                      onTap: () => _ble.selectTag(tag),
                    ),
                  ),
                );
              },
            ),
          const SizedBox(height: 8),
        ],
        const Text(
          'Virtual Preview Tags',
          style: TextStyle(
            fontSize: 13,
            fontWeight: FontWeight.w600,
            color: StudioColors.mutedInk,
          ),
        ),
        const SizedBox(height: 8),
        for (final m in mockTags)
          Padding(
            padding: const EdgeInsets.only(bottom: 8),
            child: Card(
              color: _mocks.selectedTagId == m.id && selected == null
                  ? StudioColors.terracottaSoft
                  : StudioColors.surfaceCard,
              child: ListTile(
                leading: Icon(
                  Icons.sell_outlined,
                  color: m.connected
                      ? StudioColors.terracotta
                      : StudioColors.mutedInk,
                ),
                title: Text(
                  m.name,
                  style: const TextStyle(fontWeight: FontWeight.w600),
                ),
                subtitle: Text(
                  '${m.panelLabel} · ${m.width}×${m.height} px · ${m.batteryPct}% Battery · ${m.lastUpdated}',
                  style: const TextStyle(fontSize: 12),
                ),
                trailing: OutlinedButton(
                  onPressed: () {
                    _ble.clearSelectedTag();
                    _mocks.selectTag(m.id);
                    _intake.setDisplayTarget(
                      width: m.width,
                      height: m.height,
                      colorSchemeWire: m.colorSchemeWire,
                    );
                    setState(() => _destination = StudioDestination.studio);
                  },
                  child: const Text('Use'),
                ),
                onTap: () {
                  _ble.clearSelectedTag();
                  _mocks.selectTag(m.id);
                  _intake.setDisplayTarget(
                    width: m.width,
                    height: m.height,
                    colorSchemeWire: m.colorSchemeWire,
                  );
                },
              ),
            ),
          ),
      ],
    );
  }

  Widget _buildNotificationMirrorSection() {
    final notificationFixtures = kMockMirrorFixtures
        .where((f) => f.id != 'calendar-widget')
        .toList(growable: false);
    return Column(
      children: [
        StudioCardSection(
          title: 'Mirror Notifications',
          subtitle: 'Show incoming phone alerts on your selected tag',
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: const Text(
                  'Enable Notification Mirror',
                  style: TextStyle(fontSize: 14, fontWeight: FontWeight.w500),
                ),
                value: _mocks.mirrorNotificationsEnabled,
                onChanged: _mocks.setMirrorNotificationsEnabled,
              ),
              const SizedBox(height: 8),
              const Text(
                'Privacy Filter',
                style: TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.mutedInk,
                ),
              ),
              const SizedBox(height: 6),
              StudioSegmentedPill<MirrorPrivacyFilter>(
                options: const [
                  (value: MirrorPrivacyFilter.full, label: 'Show full alert'),
                  (value: MirrorPrivacyFilter.sender, label: 'Sender only'),
                  (value: MirrorPrivacyFilter.icon, label: 'App icon only'),
                ],
                selected: _mocks.privacyFilter,
                onChanged: _mocks.setPrivacyFilter,
              ),
            ],
          ),
        ),
        const SizedBox(height: 12),
        StudioCardSection(
          title: 'Active Deep Mirrors',
          subtitle: 'Structured notification cards',
          child: Column(
            children: [
              for (final fixture in notificationFixtures) ...[
                SwitchListTile(
                  contentPadding: EdgeInsets.zero,
                  title: Text(
                    fixture.title,
                    style: const TextStyle(
                      fontSize: 14,
                      fontWeight: FontWeight.w600,
                    ),
                  ),
                  subtitle: Text(
                    '${fixture.headline} · ${fixture.detail}',
                    style: const TextStyle(fontSize: 12),
                  ),
                  value: _mocks.isFixtureActive(fixture.id),
                  onChanged: (v) => _mocks.toggleFixture(fixture.id, v),
                ),
                if (fixture != notificationFixtures.last)
                  const Divider(height: 12),
              ],
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildWidgetStudioSection() {
    final widgetFixture = kMockMirrorFixtures.firstWhere(
      (f) => f.id == 'calendar-widget',
    );
    return Column(
      children: [
        StudioCardSection(
          title: 'Android Widget Mirroring',
          subtitle: 'Cast home-screen widgets to your e-paper tags',
          child: Column(
            children: [
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: const Text(
                  'Enable Widget Mirroring',
                  style: TextStyle(fontSize: 14, fontWeight: FontWeight.w600),
                ),
                value: _mocks.widgetMirrorEnabled,
                onChanged: _mocks.setWidgetMirrorEnabled,
              ),
              const Divider(height: 12),
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: Text(
                  widgetFixture.title,
                  style: const TextStyle(
                    fontSize: 14,
                    fontWeight: FontWeight.w600,
                  ),
                ),
                subtitle: Text(
                  '${widgetFixture.headline} · ${widgetFixture.detail}',
                  style: const TextStyle(fontSize: 12),
                ),
                value: _mocks.isFixtureActive(widgetFixture.id),
                onChanged: (v) => _mocks.toggleFixture(widgetFixture.id, v),
              ),
            ],
          ),
        ),
        const SizedBox(height: 12),
        StudioCardSection(
          title: 'Rendering Controls',
          subtitle: 'E-paper contrast & highlight tuning',
          child: Column(
            children: [
              StudioLabeledSlider(
                label: 'Contrast',
                valueLabel: '${(_mocks.contrast * 100).round()}%',
                value: _mocks.contrast,
                min: 0.4,
                max: 1.0,
                divisions: 12,
                onChanged: _mocks.setContrast,
              ),
              StudioLabeledSlider(
                label: 'Gamma / Midtones',
                valueLabel: _mocks.gamma.toStringAsFixed(2),
                value: _mocks.gamma,
                min: 0.8,
                max: 1.5,
                divisions: 14,
                onChanged: _mocks.setGamma,
              ),
              StudioLabeledSlider(
                label: 'Red / Color Accent Threshold',
                valueLabel: '${(_mocks.redAccentThreshold * 100).round()}%',
                value: _mocks.redAccentThreshold,
                min: 0.2,
                max: 1.0,
                divisions: 16,
                activeTrackColor: StudioColors.crimsonAccent,
                onChanged: _mocks.setRedAccentThreshold,
              ),
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildWidgetStudioView() {
    return ListView(
      key: const ValueKey('widgets_view'),
      padding: const EdgeInsets.all(16),
      children: [_buildWidgetStudioSection()],
    );
  }

  Widget _buildNotificationMirrorView() {
    return ListView(
      key: const ValueKey('mirror_view'),
      padding: const EdgeInsets.all(16),
      children: [_buildNotificationMirrorSection()],
    );
  }

  Widget _buildWidgetsAndMirrorView() {
    return ListView(
      key: const ValueKey('widgets_and_mirror_view'),
      padding: const EdgeInsets.all(16),
      children: [
        _buildNotificationMirrorSection(),
        const SizedBox(height: 12),
        _buildWidgetStudioSection(),
      ],
    );
  }

  Widget _buildPresetsView() {
    return ListView(
      key: const ValueKey('presets_view'),
      padding: const EdgeInsets.all(16),
      children: [
        StudioCardSection(
          title: 'Sample Photo Presets',
          subtitle: 'Offline reference subjects for dithering evaluation',
          child: Column(
            children: [
              for (final sample in kMockSamplePhotos) ...[
                ListTile(
                  contentPadding: EdgeInsets.zero,
                  leading: const Icon(
                    Icons.photo_library_outlined,
                    color: StudioColors.terracotta,
                  ),
                  title: Text(
                    sample.title,
                    style: const TextStyle(fontWeight: FontWeight.w600),
                  ),
                  subtitle: Text(
                    '${sample.subtitle} · Recommended: ${sample.recommendedAlgorithm}',
                    style: const TextStyle(fontSize: 12),
                  ),
                ),
                if (sample != kMockSamplePhotos.last) const Divider(height: 8),
              ],
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildSettingsView({required bool wide}) {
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
              const Divider(height: 8),
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: const Text('Android Widget Mirroring'),
                subtitle: const Text(
                  'Cast home-screen widgets to paired e-paper tags',
                ),
                value: _mocks.widgetMirrorEnabled,
                onChanged: _mocks.setWidgetMirrorEnabled,
              ),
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

  Future<void> _sendToSelectedTag() async {
    final photo = _intake.selectedBytes;
    final tag = _ble.selectedTag;
    if (photo == null || tag == null) return;

    final deviceKey = tag.deviceKey;
    final capturedImage = _decodedBlePreview?.clone();
    final capturedPreview = _intake.preview;
    final capturedAlgorithm = _intake.algorithm;
    final target = _resolvedBleTarget();

    try {
      final report = await _ble.sendTestPattern(
        algorithm: capturedAlgorithm,
        colorSchemeWire: _colorModeWire,
        driveMode: _selectedDriveMode,
        encodedImage: photo,
        rotationDeg: _intake.rotationDeg,
        fitMode: _intake.fitMode,
        contrast: _intake.contrast,
        autoContrast: _intake.autoContrast,
      );
      if (mounted &&
          report != null &&
          report.outcome == 'completed' &&
          capturedImage != null) {
        final prev = _lastSentPreviews.remove(deviceKey);
        prev?.image.dispose();
        _lastSentPreviews[deviceKey] = _LastSentPreview(
          image: capturedImage,
          width:
              capturedPreview?.width ??
              (report.panelWidth > 0 ? report.panelWidth : target?.width ?? 800),
          height:
              capturedPreview?.height ??
              (report.panelHeight > 0
                  ? report.panelHeight
                  : target?.height ?? 480),
          colorSchemeWire:
              capturedPreview?.colorSchemeWire ?? report.colorSchemeWire,
          algorithm: capturedAlgorithm,
          paletteId: capturedPreview?.paletteId,
        );
        setState(() {});
      } else {
        capturedImage?.dispose();
      }
    } catch (_) {
      capturedImage?.dispose();
    }
  }

  Widget _buildIntakeCard({
    required ({int width, int height, int colorSchemeWire})? target,
  }) {
    final items = _intake.items;
    final selected = _intake.selectedItem;
    final selectedBle = _ble.selectedTag;
    final lastSent = selectedBle != null
        ? _lastSentPreviews[selectedBle.deviceKey]
        : null;
    final fallbackTarget = _mocks.selectedTag;
    final hasPhoto = _intake.selectedBytes != null;
    final panelWidth = hasPhoto
        ? (_intake.preview?.width ?? target?.width ?? fallbackTarget.width)
        : (lastSent?.width ?? target?.width ?? fallbackTarget.width);
    final panelHeight = hasPhoto
        ? (_intake.preview?.height ?? target?.height ?? fallbackTarget.height)
        : (lastSent?.height ?? target?.height ?? fallbackTarget.height);
    final effectiveScheme = hasPhoto
        ? (_intake.preview?.colorSchemeWire ??
              (_colorModeWire == 0xFF
                  ? (target?.colorSchemeWire ?? fallbackTarget.colorSchemeWire)
                  : _colorModeWire))
        : (lastSent?.colorSchemeWire ??
              (_colorModeWire == 0xFF
                  ? (target?.colorSchemeWire ?? fallbackTarget.colorSchemeWire)
                  : _colorModeWire));
    final isColorPanel = const {1, 2, 3, 4, 7}.contains(effectiveScheme);

    return StudioCardSection(
      title: 'Photo Studio',
      trailing: items.isNotEmpty
          ? TextButton(
              onPressed: () => unawaited(_intake.clear()),
              child: const Text('Clear'),
            )
          : null,
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          PhysicalEpaperPreview(
            image: hasPhoto ? _decodedBlePreview : lastSent?.image,
            panelWidth: panelWidth,
            panelHeight: panelHeight,
            colorSchemeWire: effectiveScheme,
            algorithmLabel: hasPhoto
                ? _intake.algorithm
                : (lastSent != null
                      ? 'Last sent · ${lastSent.algorithm}'
                      : null),
            paletteLabel: hasPhoto
                ? _intake.preview?.paletteId
                : lastSent?.paletteId,
            waveform: EpaperRefreshWaveform.forScheme(effectiveScheme, 'full'),
            isRefreshing: _ble.latestProgress?.stage == 'refreshing',
            maxHeight: 220,
            emptyText: hasPhoto
                ? (_intake.previewBusy
                      ? 'Decoding & dithering in Rust...'
                      : 'Preparing preview...')
                : 'Pick a photo to preview on $panelWidth×$panelHeight e-paper',
            errorText: hasPhoto ? _intake.previewError : null,
          ),
          const SizedBox(height: 12),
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
          if (hasPhoto) ...[
            const SizedBox(height: 10),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                ActionChip(
                  avatar: const Icon(Icons.rotate_right, size: 16),
                  label: Text('${_intake.rotationDeg}°'),
                  onPressed: () => unawaited(_intake.rotateClockwise()),
                ),
                ChoiceChip(
                  label: Text(_intake.fitMode),
                  selected: true,
                  onSelected: (_) => unawaited(
                    _intake.setFitMode(
                      _intake.fitMode == 'cover' ? 'contain' : 'cover',
                    ),
                  ),
                ),
                if (!isColorPanel)
                  FilterChip(
                    label: const Text('Auto contrast'),
                    selected: _intake.autoContrast,
                    onSelected: (v) => unawaited(_intake.setAutoContrast(v)),
                  ),
                for (final alg in const ['dizzy', 'burkes', 'ordered', 'none'])
                  ChoiceChip(
                    label: Text(alg),
                    selected: _intake.algorithm == alg,
                    onSelected: (_) => unawaited(_intake.setAlgorithm(alg)),
                  ),
              ],
            ),
          ],
        ],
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
              panelWidth:
                  preview?.width ?? (_controller.selectedDevice?.width ?? 400),
              panelHeight:
                  preview?.height ?? (_controller.selectedDevice?.height ?? 300),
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
