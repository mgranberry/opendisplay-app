// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import '../battery/battery_soc.dart';
import '../ble/device_registry_models.dart' show LanEndpoint, LanLinkClass;
import '../rust/ble.dart' as frb_ble;
import '../theme/studio_theme.dart';
import 'companion_association_controller.dart';
import 'physical_epaper_preview.dart';
import 'studio_primitives.dart';
import 'transfer_progress_card.dart';

/// Consumer-grade "Living Frame" card for an OpenDisplay e-paper device.
///
/// Resting cards stay compact with a recessed e-paper bezel (showing animated
/// warm-paper bars until config arrives, or the last sent image). Selecting a
/// card expands the frame and reveals a clean "Adjust" more-caret + "Send"
/// action bar; tapping Send smoothly collapses adjustments and morphs the
/// footer into a live transfer progress stage.
class DisplayStudioCard extends StatefulWidget {
  const DisplayStudioCard({
    super.key,
    required this.tag,
    required this.isSelected,
    required this.isClaimed,
    this.isHeard = true,
    this.isLan = false,
    this.lanEndpoint,
    this.capacityEstimatorWire,
    this.powerModeWire,
    this.usbPowered = false,
    required this.isProbing,
    required this.isUploadingThis,
    required this.anyUploading,
    this.config,
    this.lastSentImage,
    this.primedPreviewImage,
    this.hasPrimedPhoto = false,
    this.previewLoading = false,
    this.previewError,
    this.photoCount = 0,
    this.selectedPhotoIndex = 0,
    this.rotationDeg = 0,
    this.fitMode = 'cover',
    this.autoContrast = true,
    this.algorithm = 'dizzy',
    this.selectedDriveMode,
    this.activeColorSchemeWire = 0xFF,
    this.progress,
    this.report,
    required this.onSelect,
    required this.onClaim,
    required this.onIgnore,
    required this.onPickPhoto,
    this.onPickMultiple,
    this.onOpenLoupe,
    required this.onRotate,
    required this.onToggleFitMode,
    required this.onToggleAutoContrast,
    required this.onAlgorithmChanged,
    required this.onDriveModeChanged,
    required this.onPrevPhoto,
    required this.onNextPhoto,
    required this.onSend,
    required this.onCancelUpload,
    required this.onDismissReport,
  });

  final frb_ble.DiscoveredDisplay tag;
  final bool isSelected;
  final bool isClaimed;
  final bool isHeard;
  final bool isLan;
  final LanEndpoint? lanEndpoint;
  final int? capacityEstimatorWire;
  final int? powerModeWire;
  final bool usbPowered;
  final bool isProbing;
  final bool isUploadingThis;
  final bool anyUploading;
  final frb_ble.ProbedDisplayConfig? config;
  final ui.Image? lastSentImage;
  final ui.Image? primedPreviewImage;
  final bool hasPrimedPhoto;
  final bool previewLoading;
  final String? previewError;
  final int photoCount;
  final int selectedPhotoIndex;
  final int rotationDeg;
  final String fitMode;
  final bool autoContrast;
  final String algorithm;
  final int? selectedDriveMode;
  final int activeColorSchemeWire;
  final frb_ble.TransferProgressEvent? progress;
  final frb_ble.TransferSessionReport? report;

  final VoidCallback onSelect;
  final VoidCallback onClaim;
  final VoidCallback onIgnore;
  final VoidCallback onPickPhoto;
  final VoidCallback? onPickMultiple;
  final VoidCallback? onOpenLoupe;
  final VoidCallback onRotate;
  final VoidCallback onToggleFitMode;
  final ValueChanged<bool> onToggleAutoContrast;
  final ValueChanged<String> onAlgorithmChanged;
  final ValueChanged<int?> onDriveModeChanged;
  final VoidCallback onPrevPhoto;
  final VoidCallback onNextPhoto;
  final VoidCallback onSend;
  final VoidCallback onCancelUpload;
  final VoidCallback onDismissReport;

  @override
  State<DisplayStudioCard> createState() => _DisplayStudioCardState();
}

class _DisplayStudioCardState extends State<DisplayStudioCard> {
  bool _controlsExpanded = false;
  late final CompanionAssociationController _companion;

  @override
  void initState() {
    super.initState();
    _companion = CompanionAssociationController(
      deviceKey: widget.tag.deviceKey,
      isLan: widget.isLan,
    )..addListener(_onCompanionChanged);
  }

  @override
  void dispose() {
    _companion.removeListener(_onCompanionChanged);
    _companion.dispose();
    super.dispose();
  }

  void _onCompanionChanged() {
    if (mounted) setState(() {});
  }

  @override
  void didUpdateWidget(covariant DisplayStudioCard oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.tag.deviceKey != widget.tag.deviceKey ||
        oldWidget.isLan != widget.isLan) {
      _companion.updateTarget(
        deviceKey: widget.tag.deviceKey,
        isLan: widget.isLan,
      );
    }
    if (widget.isUploadingThis && _controlsExpanded) {
      _controlsExpanded = false;
    }
    if (!widget.isSelected && oldWidget.isSelected && _controlsExpanded) {
      _controlsExpanded = false;
    }
  }

  String _schemeLabel(int wire) {
    return switch (wire) {
      0 => 'Monochrome',
      1 => 'Black · White · Red',
      2 => 'Black · White · Yellow',
      3 => '4-Color',
      4 => 'Spectra 6',
      5 => '4-Gray',
      6 => '16-Gray',
      7 => '7-Color',
      _ => 'E-Paper',
    };
  }

  List<Color> _paletteDots(int wire) {
    return switch (wire) {
      0 || 5 || 6 => const [Color(0xFF1F1D1A), Color(0xFFF5F3EC)],
      1 => const [Color(0xFF1F1D1A), Color(0xFFF5F3EC), Color(0xFFB83227)],
      2 => const [Color(0xFF1F1D1A), Color(0xFFF5F3EC), Color(0xFFD9A326)],
      3 => const [
          Color(0xFF1F1D1A),
          Color(0xFFF5F3EC),
          Color(0xFFD9A326),
          Color(0xFFB83227),
        ],
      4 || 7 => const [
          Color(0xFF1F1D1A),
          Color(0xFFF5F3EC),
          Color(0xFFD9A326),
          Color(0xFFB83227),
          Color(0xFF28589C),
          Color(0xFF337345),
        ],
      _ => const [Color(0xFF1F1D1A), Color(0xFFF5F3EC)],
    };
  }

  String _driveModeLabel(frb_ble.DisplayDriveMode mode) {
    final base = mode.name.isNotEmpty
        ? mode.name
        : _schemeLabel(mode.colorSchemeWire);
    return mode.supported ? base : '$base (Soon)';
  }

  String _humanPhase(String? stage) {
    return switch (stage) {
      'connecting' => 'Connecting to display…',
      'probing' => 'Preparing display…',
      'dithering' => 'Optimizing for e-paper…',
      'uploading' => 'Transferring image…',
      'refreshing' => 'Refreshing e-paper…',
      'completed' => 'Display updated',
      _ => 'Sending…',
    };
  }

  @override
  Widget build(BuildContext context) {
    final tag = widget.tag;
    final cfg = widget.config;
    final isSelected = widget.isSelected;
    final isUploading = widget.isUploadingThis;

    final borderRadius = isUploading
        ? 24.0
        : (isSelected ? 22.0 : StudioRadii.card);
    final borderColor = isUploading
        ? StudioColors.terracottaBright
        : (isSelected
              ? StudioColors.terracotta.withValues(alpha: 0.55)
              : StudioColors.hairline);
    final borderWidth = isUploading ? 2.0 : (isSelected ? 1.5 : 1.0);
    final frameHeight = isUploading ? 276.0 : (isSelected ? 248.0 : 148.0);

    final effectiveWire = cfg != null
        ? (widget.activeColorSchemeWire != 0xFF
              ? widget.activeColorSchemeWire
              : cfg.colorSchemeWire)
        : 0;
    final isColorPanel =
        effectiveWire == 1 ||
        effectiveWire == 2 ||
        effectiveWire == 3 ||
        effectiveWire == 4 ||
        effectiveWire == 7;

    return AnimatedContainer(
      duration: const Duration(milliseconds: 320),
      curve: Curves.easeOutCubic,
      decoration: BoxDecoration(
        color: StudioColors.surfaceCard,
        borderRadius: BorderRadius.circular(borderRadius),
        border: Border.all(color: borderColor, width: borderWidth),
        boxShadow: [
          if (isUploading)
            BoxShadow(
              color: StudioColors.terracotta.withValues(alpha: 0.16),
              blurRadius: 24,
              offset: const Offset(0, 10),
            )
          else if (isSelected)
            BoxShadow(
              color: StudioColors.charcoal.withValues(alpha: 0.08),
              blurRadius: 18,
              offset: const Offset(0, 6),
            )
          else
            BoxShadow(
              color: StudioColors.charcoal.withValues(alpha: 0.04),
              blurRadius: 8,
              offset: const Offset(0, 2),
            ),
        ],
      ),
      child: Material(
        color: Colors.transparent,
        borderRadius: BorderRadius.circular(borderRadius),
        child: InkWell(
          borderRadius: BorderRadius.circular(borderRadius),
          onTap: isSelected ? null : widget.onSelect,
          child: Padding(
            padding: const EdgeInsets.all(16),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                _buildHeader(tag, cfg, effectiveWire),
                const SizedBox(height: 12),
                _buildFrameBezel(
                  frameHeight: frameHeight,
                  cfg: cfg,
                  effectiveWire: effectiveWire,
                ),
                AnimatedSize(
                  duration: const Duration(milliseconds: 300),
                  curve: Curves.easeOutCubic,
                  alignment: Alignment.topCenter,
                  child: _buildFooter(
                    isColorPanel: isColorPanel,
                    cfg: cfg,
                  ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }

  String? _diagonalLabel(frb_ble.ProbedDisplayConfig? cfg) {
    if (cfg == null || cfg.screenDiagonalTenthsInch == 0) return null;
    final tenths = cfg.screenDiagonalTenthsInch;
    final whole = tenths ~/ 10;
    final frac = tenths % 10;
    return frac == 0 ? '$whole"' : '$whole.$frac"';
  }

  String _resolvedTitle(
    frb_ble.DiscoveredDisplay tag,
    frb_ble.ProbedDisplayConfig? cfg,
  ) {
    final friendly = cfg?.friendlyName?.trim();
    if (friendly != null && friendly.isNotEmpty) return friendly;

    final local = tag.localName?.trim();
    if (local != null && local.isNotEmpty) return local;

    final mfr = cfg?.manufacturerName?.trim();
    final model = cfg?.modelName?.trim();
    final diag = _diagonalLabel(cfg);
    if (mfr != null && mfr.isNotEmpty && model != null && model.isNotEmpty) {
      return '$mfr $model';
    }
    if (model != null && model.isNotEmpty) return model;
    if (mfr != null && mfr.isNotEmpty && diag != null) {
      return '$mfr $diag E-Paper';
    }
    if (mfr != null && mfr.isNotEmpty) return '$mfr Display';
    if (cfg != null && cfg.panelWidth > 0) {
      final scheme = _schemeLabel(cfg.colorSchemeWire);
      return diag != null ? '$diag $scheme' : '${cfg.panelWidth}×${cfg.panelHeight} $scheme';
    }
    return 'OpenDisplay';
  }

  String? _hardwareDetails(frb_ble.ProbedDisplayConfig? cfg) {
    if (cfg == null) return null;
    final parts = <String>[
      if (cfg.manufacturerName != null && cfg.manufacturerName!.trim().isNotEmpty)
        cfg.manufacturerName!.trim(),
      if (cfg.modelName != null && cfg.modelName!.trim().isNotEmpty)
        cfg.modelName!.trim(),
      if (cfg.deviceLocation != null && cfg.deviceLocation!.trim().isNotEmpty)
        cfg.deviceLocation!.trim(),
      if (cfg.displayCount > 1) '${cfg.displayCount} displays',
    ];
    return parts.isEmpty ? null : parts.join(' · ');
  }

  Widget? _buildBatteryPill(frb_ble.DiscoveredDisplay tag) {
    final isUsb = widget.usbPowered || widget.powerModeWire == PowerModeWire.usb;
    final mv = tag.batteryMv;
    if (isUsb) {
      final tooltip = (mv != null && mv > 0)
          ? 'USB powered (${mv}mV)'
          : 'USB powered';
      return Tooltip(
        message: tooltip,
        child: Semantics(
          label: tooltip,
          child: Container(
            key: const ValueKey('display_battery_pill'),
            padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
            decoration: BoxDecoration(
              color: StudioColors.pillSurface,
              borderRadius: BorderRadius.circular(StudioRadii.pill),
              border: Border.all(color: StudioColors.hairline),
            ),
            child: const Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                Icon(Icons.usb, size: 12, color: StudioColors.charcoal),
                SizedBox(width: 3),
                Text(
                  'USB',
                  style: TextStyle(
                    fontSize: 10,
                    fontWeight: FontWeight.w700,
                    color: StudioColors.charcoal,
                  ),
                ),
              ],
            ),
          ),
        ),
      );
    }

    if (mv == null || mv <= 0) return null;
    final pct = estimateBatteryPercent(
      batteryMv: mv,
      capacityEstimatorWire: widget.capacityEstimatorWire,
      powerModeWire: widget.powerModeWire,
    );
    final isLow = pct != null && pct <= 15;
    final IconData icon = switch (pct) {
      null => Icons.battery_std,
      <= 10 => Icons.battery_alert,
      <= 20 => Icons.battery_1_bar,
      <= 35 => Icons.battery_2_bar,
      <= 50 => Icons.battery_3_bar,
      <= 65 => Icons.battery_4_bar,
      <= 80 => Icons.battery_5_bar,
      <= 92 => Icons.battery_6_bar,
      _ => Icons.battery_full,
    };
    final fg = isLow ? StudioColors.terracotta : StudioColors.charcoal;
    final label = pct != null ? '$pct%' : '${mv}mV';
    final tooltip = pct != null ? '$pct% (${mv}mV)' : '${mv}mV';
    return Tooltip(
      message: tooltip,
      child: Semantics(
        label: tooltip,
        child: Container(
          key: const ValueKey('display_battery_pill'),
          padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
          decoration: BoxDecoration(
            color: isLow
                ? StudioColors.terracotta.withValues(alpha: 0.12)
                : StudioColors.pillSurface,
            borderRadius: BorderRadius.circular(StudioRadii.pill),
            border: Border.all(
              color: isLow
                  ? StudioColors.terracotta.withValues(alpha: 0.45)
                  : StudioColors.hairline,
            ),
          ),
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(icon, size: 12, color: fg),
              const SizedBox(width: 2),
              Text(
                label,
                style: TextStyle(
                  fontSize: 10,
                  fontWeight: FontWeight.w700,
                  color: fg,
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildHeader(
    frb_ble.DiscoveredDisplay tag,
    frb_ble.ProbedDisplayConfig? cfg,
    int effectiveWire,
  ) {
    final name = _resolvedTitle(tag, cfg);
    final diag = _diagonalLabel(cfg);
    final hwDetails = _hardwareDetails(cfg);
    final batteryPill = _buildBatteryPill(tag);

    Widget subtitleWidget;
    if (widget.isUploadingThis) {
      subtitleWidget = Text(
        _humanPhase(widget.progress?.stage),
        style: const TextStyle(
          fontSize: 12.5,
          fontWeight: FontWeight.w600,
          color: StudioColors.terracotta,
        ),
      );
    } else if (widget.isProbing) {
      subtitleWidget = const Row(
        children: [
          SizedBox(
            width: 10,
            height: 10,
            child: CircularProgressIndicator(
              strokeWidth: 1.8,
              color: StudioColors.terracotta,
            ),
          ),
          SizedBox(width: 6),
          Text(
            'Reading display…',
            style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
          ),
        ],
      );
    } else if (cfg != null && cfg.panelWidth > 0) {
      final dots = _paletteDots(effectiveWire);
      final specLine = [
        ?diag,
        '${cfg.panelWidth} × ${cfg.panelHeight}',
        _schemeLabel(effectiveWire),
      ].join(' · ');
      subtitleWidget = Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Flexible(
                child: Text(
                  specLine,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    fontSize: 12,
                    color: StudioColors.mutedInk,
                  ),
                ),
              ),
              const SizedBox(width: 6),
              for (final c in dots)
                Container(
                  width: 7,
                  height: 7,
                  margin: const EdgeInsets.only(right: 3),
                  decoration: BoxDecoration(
                    color: c,
                    shape: BoxShape.circle,
                    border: Border.all(
                      color: StudioColors.hairline,
                      width: 0.7,
                    ),
                  ),
                ),
            ],
          ),
          if (hwDetails != null) ...[
            const SizedBox(height: 1),
            Text(
              hwDetails,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                fontSize: 11,
                color: StudioColors.mutedInk.withValues(alpha: 0.85),
              ),
            ),
          ],
        ],
      );
    } else {
      subtitleWidget = Text(
        widget.isHeard ? 'Nearby display' : 'Remembered · not heard yet',
        style: const TextStyle(fontSize: 12, color: StudioColors.mutedInk),
      );
    }

    return Row(
      crossAxisAlignment: CrossAxisAlignment.center,
      children: [
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(
                children: [
                  Flexible(
                    child: Text(
                      name,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: const TextStyle(
                        fontSize: 16,
                        fontWeight: FontWeight.w600,
                        color: StudioColors.charcoal,
                      ),
                    ),
                  ),
                  const SizedBox(width: 8),
                  if (widget.isLan) ...[
                    Builder(
                      builder: (_) {
                        final ep = widget.lanEndpoint;
                        final (IconData icon, String label) = switch (ep) {
                          final e? when e.isThreadLink => (
                            Icons.hub_outlined,
                            'Thread',
                          ),
                          final e? when e.linkClass == LanLinkClass.wifi => (
                            Icons.wifi,
                            'Wi-Fi',
                          ),
                          _ => (Icons.lan, 'LAN'),
                        };
                        return Container(
                          padding: const EdgeInsets.symmetric(
                            horizontal: 6,
                            vertical: 2,
                          ),
                          decoration: BoxDecoration(
                            color: StudioColors.pillSurface,
                            borderRadius: BorderRadius.circular(
                              StudioRadii.pill,
                            ),
                            border: Border.all(color: StudioColors.hairline),
                          ),
                          child: Row(
                            mainAxisSize: MainAxisSize.min,
                            children: [
                              Icon(icon, size: 11, color: StudioColors.charcoal),
                              const SizedBox(width: 3),
                              Text(
                                label,
                                style: const TextStyle(
                                  fontSize: 10,
                                  fontWeight: FontWeight.w700,
                                  color: StudioColors.charcoal,
                                ),
                              ),
                            ],
                          ),
                        );
                      },
                    ),
                    const SizedBox(width: 6),
                  ],
                  if (batteryPill != null) ...[
                    batteryPill,
                    const SizedBox(width: 6),
                  ],
                  if (_companion.state.supported) ...[
                    InkWell(
                      onTap: _companion.state.busy
                          ? null
                          : () => unawaited(_companion.toggle()),
                      borderRadius: BorderRadius.circular(StudioRadii.pill),
                      child: Container(
                        padding: const EdgeInsets.symmetric(
                          horizontal: 7,
                          vertical: 2,
                        ),
                        decoration: BoxDecoration(
                          color: _companion.state.associated
                              ? StudioColors.sageSuccess.withValues(alpha: 0.14)
                              : StudioColors.pillSurface,
                          borderRadius: BorderRadius.circular(StudioRadii.pill),
                          border: Border.all(
                            color: _companion.state.associated
                                ? StudioColors.sageSuccess.withValues(
                                    alpha: 0.45,
                                  )
                                : StudioColors.hairline,
                          ),
                        ),
                        child: Text(
                          _companion.state.busy
                              ? '...'
                              : _companion.state.associated
                              ? (_companion.state.present
                                    ? 'CDM · Ready'
                                    : 'CDM Paired')
                              : 'Pair BG',
                          style: TextStyle(
                            fontSize: 10,
                            fontWeight: FontWeight.w700,
                            color: _companion.state.associated
                                ? StudioColors.sageSuccess
                                : StudioColors.mutedInk,
                          ),
                        ),
                      ),
                    ),
                    const SizedBox(width: 6),
                  ],
                  if (widget.isClaimed)
                    Container(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 7,
                        vertical: 2,
                      ),
                      decoration: BoxDecoration(
                        color: StudioColors.sageSuccess.withValues(alpha: 0.12),
                        borderRadius: BorderRadius.circular(StudioRadii.pill),
                      ),
                      child: const Row(
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          Icon(
                            Icons.check_circle,
                            size: 11,
                            color: StudioColors.sageSuccess,
                          ),
                          SizedBox(width: 3),
                          Text(
                            'Claimed',
                            style: TextStyle(
                              fontSize: 10.5,
                              fontWeight: FontWeight.w600,
                              color: StudioColors.sageSuccess,
                            ),
                          ),
                        ],
                      ),
                    )
                  else
                    Container(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 7,
                        vertical: 2,
                      ),
                      decoration: BoxDecoration(
                        color: widget.isHeard
                            ? StudioColors.terracottaSoft
                            : StudioColors.pillSurface,
                        borderRadius: BorderRadius.circular(StudioRadii.pill),
                      ),
                      child: Text(
                        widget.isHeard ? 'Discovered' : 'Sleeping',
                        style: TextStyle(
                          fontSize: 10.5,
                          fontWeight: FontWeight.w600,
                          color: widget.isHeard
                              ? StudioColors.terracotta
                              : StudioColors.mutedInk,
                        ),
                      ),
                    ),
                ],
              ),
              const SizedBox(height: 3),
              subtitleWidget,
            ],
          ),
        ),
        const SizedBox(width: 8),
        _SignalBars(rssi: widget.isHeard ? tag.rssi : null),
      ],
    );
  }

  Widget _buildFrameBezel({
    required double frameHeight,
    required frb_ble.ProbedDisplayConfig? cfg,
    required int effectiveWire,
  }) {
    final panelW = (cfg != null && cfg.panelWidth > 0) ? cfg.panelWidth : 800;
    final panelH = (cfg != null && cfg.panelHeight > 0) ? cfg.panelHeight : 480;
    final previewImg = widget.isSelected
        ? (widget.primedPreviewImage ?? widget.lastSentImage)
        : widget.lastSentImage;
    final isRefreshing =
        widget.isUploadingThis && widget.progress?.stage == 'refreshing';

    Widget bezelContent;
    if (cfg == null && previewImg == null && !widget.hasPrimedPhoto) {
      bezelContent = _EpaperChannelColorBars(
        channels: _channelBarsForWire(null),
        aspectRatio: panelW / panelH,
        label: widget.isProbing
            ? 'Reading display…'
            : (widget.isHeard ? 'Waiting for display…' : 'Sleeping display'),
        busy: widget.isProbing,
      );
    } else if (widget.isSelected &&
        (previewImg != null || widget.hasPrimedPhoto)) {
      bezelContent = LayoutBuilder(
        builder: (context, constraints) {
          final safeMax = (constraints.maxHeight - 24).clamp(60.0, 400.0);
          return Stack(
            alignment: Alignment.center,
            children: [
              PhysicalEpaperPreview(
                image: previewImg,
                panelWidth: panelW,
                panelHeight: panelH,
                colorSchemeWire: effectiveWire,
                waveform: EpaperRefreshWaveform.forScheme(effectiveWire, 'full'),
                isRefreshing: isRefreshing,
                maxHeight: safeMax,
                showCaption: false,
                emptyText: widget.previewLoading
                    ? 'Preparing preview…'
                    : 'Tap to choose a photo',
                errorText: widget.hasPrimedPhoto ? widget.previewError : null,
              ),
              if (!widget.isUploadingThis)
                Positioned(
                  right: 8,
                  bottom: 8,
                  child: Row(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      if (widget.hasPrimedPhoto && widget.onOpenLoupe != null) ...[
                        _FloatingFramePill(
                          icon: Icons.compare_rounded,
                          label: 'Loupe',
                          onTap: widget.onOpenLoupe!,
                        ),
                        const SizedBox(width: 6),
                      ],
                      _FloatingFramePill(
                        icon: Icons.photo_library_outlined,
                        label: widget.hasPrimedPhoto ? 'Change' : 'Choose photo',
                        onTap: widget.onPickPhoto,
                      ),
                    ],
                  ),
                ),
            ],
          );
        },
      );
    } else if (previewImg != null) {
      bezelContent = Container(
        padding: const EdgeInsets.all(8),
        decoration: BoxDecoration(
          color: const Color(0xFFF4F1EA),
          borderRadius: BorderRadius.circular(12),
          border: Border.all(color: const Color(0xFFDDD6C9)),
        ),
        child: AspectRatio(
          aspectRatio: panelW / panelH,
          child: Container(
            decoration: BoxDecoration(
              color: StudioColors.epaperSubstrate,
              borderRadius: BorderRadius.circular(4),
              border: Border.all(color: const Color(0xFFCFC8B9)),
            ),
            clipBehavior: Clip.antiAlias,
            child: RawImage(image: previewImg, fit: BoxFit.cover),
          ),
        ),
      );
    } else {
      bezelContent = _EpaperChannelColorBars(
        channels: _channelBarsForWire(effectiveWire),
        aspectRatio: panelW / panelH,
        label: widget.isSelected
            ? 'Tap to choose a photo'
            : 'Tap to prime',
        busy: false,
      );
    }

    return GestureDetector(
      onTap: widget.isUploadingThis
          ? null
          : (widget.isSelected ? widget.onPickPhoto : widget.onSelect),
      child: AnimatedContainer(
        duration: const Duration(milliseconds: 320),
        curve: Curves.easeOutCubic,
        height: frameHeight,
        alignment: Alignment.center,
        child: bezelContent,
      ),
    );
  }

  Widget _buildFooter({
    required bool isColorPanel,
    required frb_ble.ProbedDisplayConfig? cfg,
  }) {
    if (widget.isUploadingThis) {
      return _buildUploadStage();
    }
    if (widget.isSelected && widget.report != null) {
      return _buildReportStage(widget.report!);
    }
    if (widget.isSelected) {
      return _buildSelectedControls(isColorPanel: isColorPanel, cfg: cfg);
    }
    if (!widget.isClaimed) {
      return Padding(
        padding: const EdgeInsets.only(top: 12),
        child: Row(
          children: [
            Expanded(
              child: FilledButton.tonalIcon(
                onPressed: widget.onClaim,
                icon: const Icon(Icons.add_circle_outline, size: 17),
                label: const Text('Claim'),
                style: FilledButton.styleFrom(
                  backgroundColor: StudioColors.terracottaSoft,
                  foregroundColor: StudioColors.terracotta,
                ),
              ),
            ),
            const SizedBox(width: 8),
            TextButton(
              onPressed: widget.onIgnore,
              style: TextButton.styleFrom(
                foregroundColor: StudioColors.mutedInk,
              ),
              child: const Text('Ignore'),
            ),
          ],
        ),
      );
    }
    return const SizedBox.shrink();
  }

  Widget _buildUploadStage() {
    final prog = widget.progress;
    final ackedFraction = (prog?.fraction ?? 0.05).clamp(0.0, 1.0);
    final totalBytes = prog?.totalBytes.toInt() ?? 0;
    final bytesSent = prog?.bytesSent.toInt() ?? 0;
    final bytesAcked = (prog?.bytesAcked.toInt() ?? 0).clamp(
      0,
      totalBytes > 0 ? totalBytes : bytesSent,
    );
    final double sentFraction;
    if (prog?.stage == 'uploading' && totalBytes > 0) {
      final rawSent = 0.25 + (bytesSent / totalBytes).clamp(0.0, 1.0) * 0.67;
      sentFraction = rawSent.clamp(ackedFraction, 0.92);
    } else {
      sentFraction = ackedFraction;
    }
    final phaseLabel = _humanPhase(prog?.stage);
    final displayPct = (ackedFraction * 100).round();
    final pendingBytes = (bytesSent - bytesAcked).clamp(
      0,
      totalBytes > 0 ? totalBytes : bytesSent,
    );
    final detail = totalBytes > 0
        ? (totalBytes < 1024
              ? '$bytesAcked / $totalBytes B acked'
                    '${pendingBytes > 0 ? ' · $pendingBytes B pending' : ''}'
              : '${(bytesAcked / 1024).toStringAsFixed(1)} / ${(totalBytes / 1024).toStringAsFixed(1)} KB acked'
                    '${pendingBytes > 0 ? ' · ${(pendingBytes / 1024).toStringAsFixed(1)} KB pending' : ''}')
        : phaseLabel;

    return Padding(
      key: const ValueKey('upload_stage'),
      padding: const EdgeInsets.only(top: 14),
      child: Container(
        padding: const EdgeInsets.all(14),
        decoration: BoxDecoration(
          color: StudioColors.canvas,
          borderRadius: BorderRadius.circular(14),
          border: Border.all(color: StudioColors.hairline),
        ),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Row(
              children: [
                Expanded(
                  child: Text(
                    detail,
                    style: const TextStyle(
                      fontSize: 12.5,
                      fontWeight: FontWeight.w500,
                      color: StudioColors.charcoal,
                      fontFeatures: [ui.FontFeature.tabularFigures()],
                    ),
                  ),
                ),
                Text(
                  '$displayPct%',
                  style: const TextStyle(
                    fontSize: 13,
                    fontWeight: FontWeight.w700,
                    color: StudioColors.terracotta,
                    fontFeatures: [ui.FontFeature.tabularFigures()],
                  ),
                ),
              ],
            ),
            const SizedBox(height: 8),
            TransferProgressBar(
              ackedFraction: ackedFraction,
              sentFraction: sentFraction,
              active: widget.isUploadingThis,
              refreshing: prog?.stage == 'refreshing',
              height: 8,
              trackColor: StudioColors.pillSurface,
            ),
            const SizedBox(height: 10),
            Align(
              alignment: Alignment.centerRight,
              child: StudioSecondaryButton(
                label: 'Cancel',
                onPressed: widget.onCancelUpload,
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildReportStage(frb_ble.TransferSessionReport report) {
    final ok = report.outcome == 'completed';
    final uncertain = report.outcome == 'uncertain';
    final tone = ok
        ? StudioColors.sageSuccess
        : (uncertain ? Colors.amber.shade800 : StudioColors.crimsonAccent);
    final icon = ok
        ? Icons.check_circle_rounded
        : (uncertain ? Icons.warning_amber_rounded : Icons.error_outline_rounded);
    final message = ok
        ? 'Sent to ${widget.tag.localName ?? "display"}'
        : (uncertain
              ? 'Display state uncertain — verify screen before resending'
              : (report.error ?? 'Transfer did not complete'));
    final actionLabel = ok ? 'Done' : (uncertain ? 'Acknowledge' : 'Dismiss');
    return Padding(
      key: const ValueKey('report_stage'),
      padding: const EdgeInsets.only(top: 14),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 12),
        decoration: BoxDecoration(
          color: tone.withValues(alpha: ok ? 0.1 : 0.08),
          borderRadius: BorderRadius.circular(14),
          border: Border.all(
            color: tone.withValues(alpha: 0.35),
          ),
        ),
        child: Row(
          children: [
            Icon(
              icon,
              color: tone,
              size: 20,
            ),
            const SizedBox(width: 10),
            Expanded(
              child: Text(
                message,
                style: TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w600,
                  color: tone,
                ),
              ),
            ),
            TextButton(
              onPressed: widget.onDismissReport,
              child: Text(actionLabel),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildSelectedControls({
    required bool isColorPanel,
    required frb_ble.ProbedDisplayConfig? cfg,
  }) {
    return Padding(
      key: const ValueKey('selected_controls'),
      padding: const EdgeInsets.only(top: 14),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(
            children: [
              InkWell(
                borderRadius: BorderRadius.circular(StudioRadii.pill),
                onTap: () =>
                    setState(() => _controlsExpanded = !_controlsExpanded),
                child: Container(
                  padding: const EdgeInsets.symmetric(
                    horizontal: 14,
                    vertical: 10,
                  ),
                  decoration: BoxDecoration(
                    color: _controlsExpanded
                        ? StudioColors.terracottaSoft
                        : StudioColors.pillSurface,
                    borderRadius: BorderRadius.circular(StudioRadii.pill),
                    border: Border.all(
                      color: _controlsExpanded
                          ? StudioColors.terracotta.withValues(alpha: 0.4)
                          : StudioColors.hairline,
                    ),
                  ),
                  child: Row(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      Icon(
                        Icons.tune_rounded,
                        size: 17,
                        color: _controlsExpanded
                            ? StudioColors.terracotta
                            : StudioColors.charcoal,
                      ),
                      const SizedBox(width: 6),
                      Text(
                        'Adjust',
                        style: TextStyle(
                          fontSize: 13,
                          fontWeight: FontWeight.w600,
                          color: _controlsExpanded
                              ? StudioColors.terracotta
                              : StudioColors.charcoal,
                        ),
                      ),
                      const SizedBox(width: 4),
                      AnimatedRotation(
                        turns: _controlsExpanded ? 0.5 : 0.0,
                        duration: const Duration(milliseconds: 220),
                        curve: Curves.easeOutCubic,
                        child: Icon(
                          Icons.expand_more_rounded,
                          size: 18,
                          color: _controlsExpanded
                              ? StudioColors.terracotta
                              : StudioColors.charcoal,
                        ),
                      ),
                    ],
                  ),
                ),
              ),
              const SizedBox(width: 10),
              Expanded(
                child: StudioPrimaryButton(
                  label: widget.hasPrimedPhoto ? 'Send' : 'Choose Photo',
                  icon: widget.hasPrimedPhoto
                      ? Icons.send_rounded
                      : Icons.add_photo_alternate_outlined,
                  onPressed: widget.anyUploading
                      ? null
                      : (widget.hasPrimedPhoto
                            ? widget.onSend
                            : widget.onPickPhoto),
                ),
              ),
            ],
          ),
          AnimatedCrossFade(
            firstChild: const SizedBox.shrink(),
            secondChild: _buildMoreCaretDropdown(
              isColorPanel: isColorPanel,
              cfg: cfg,
            ),
            crossFadeState: _controlsExpanded
                ? CrossFadeState.showSecond
                : CrossFadeState.showFirst,
            duration: const Duration(milliseconds: 260),
            sizeCurve: Curves.easeOutCubic,
          ),
          if (!widget.isClaimed) ...[
            const SizedBox(height: 10),
            Row(
              mainAxisAlignment: MainAxisAlignment.end,
              children: [
                TextButton(
                  onPressed: widget.onIgnore,
                  style: TextButton.styleFrom(
                    foregroundColor: StudioColors.mutedInk,
                    visualDensity: VisualDensity.compact,
                  ),
                  child: const Text('Ignore'),
                ),
                const SizedBox(width: 4),
                FilledButton.tonalIcon(
                  onPressed: widget.onClaim,
                  icon: const Icon(Icons.add_circle_outline, size: 16),
                  label: const Text('Claim'),
                  style: FilledButton.styleFrom(
                    backgroundColor: StudioColors.terracottaSoft,
                    foregroundColor: StudioColors.terracotta,
                    visualDensity: VisualDensity.compact,
                  ),
                ),
              ],
            ),
          ],
        ],
      ),
    );
  }

  String _algorithmTechnicalName(String alg) {
    return switch (alg) {
      'dizzy' => 'Dizzy',
      'burkes' => 'Burkes',
      'ordered' => 'Ordered (Bayer)',
      'none' => 'None',
      _ => alg,
    };
  }

  Widget _buildMoreCaretDropdown({
    required bool isColorPanel,
    required frb_ble.ProbedDisplayConfig? cfg,
  }) {
    return Container(
      margin: const EdgeInsets.only(top: 12),
      padding: const EdgeInsets.all(14),
      decoration: BoxDecoration(
        color: StudioColors.canvas,
        borderRadius: BorderRadius.circular(14),
        border: Border.all(color: StudioColors.hairline),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          if (widget.photoCount > 1) ...[
            Row(
              mainAxisAlignment: MainAxisAlignment.spaceBetween,
              children: [
                const Text(
                  'Selected Photo',
                  style: TextStyle(
                    fontSize: 12,
                    fontWeight: FontWeight.w600,
                    color: StudioColors.mutedInk,
                  ),
                ),
                Row(
                  children: [
                    IconButton(
                      visualDensity: VisualDensity.compact,
                      onPressed: widget.selectedPhotoIndex > 0
                          ? widget.onPrevPhoto
                          : null,
                      icon: const Icon(Icons.chevron_left),
                    ),
                    Text(
                      '${widget.selectedPhotoIndex + 1} / ${widget.photoCount}',
                      style: const TextStyle(
                        fontSize: 12,
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                    IconButton(
                      visualDensity: VisualDensity.compact,
                      onPressed: widget.selectedPhotoIndex + 1 < widget.photoCount
                          ? widget.onNextPhoto
                          : null,
                      icon: const Icon(Icons.chevron_right),
                    ),
                  ],
                ),
              ],
            ),
            const SizedBox(height: 8),
          ],
          Wrap(
            spacing: 8,
            runSpacing: 8,
            children: [
              ActionChip(
                avatar: const Icon(Icons.photo_library_outlined, size: 16),
                label: Text(widget.hasPrimedPhoto ? 'Change Photo' : 'Choose Photo'),
                onPressed: widget.onPickPhoto,
              ),
              if (widget.onPickMultiple != null)
                ActionChip(
                  avatar: const Icon(Icons.collections_outlined, size: 16),
                  label: const Text('Pick Multiple'),
                  onPressed: widget.onPickMultiple,
                ),
              if (widget.hasPrimedPhoto) ...[
                if (widget.onOpenLoupe != null)
                  ActionChip(
                    avatar: const Icon(Icons.compare_rounded, size: 16),
                    label: const Text('Split Loupe'),
                    onPressed: widget.onOpenLoupe,
                  ),
                ActionChip(
                  avatar: const Icon(Icons.rotate_right, size: 16),
                  label: Text('${widget.rotationDeg}°'),
                  onPressed: widget.onRotate,
                ),
                ChoiceChip(
                  label: Text(widget.fitMode == 'cover' ? 'Fill' : 'Fit'),
                  selected: true,
                  onSelected: (_) => widget.onToggleFitMode(),
                ),
                if (!isColorPanel)
                  FilterChip(
                    label: const Text('Auto contrast'),
                    selected: widget.autoContrast,
                    onSelected: widget.onToggleAutoContrast,
                  ),
              ],
            ],
          ),
          if (widget.hasPrimedPhoto) ...[
            const SizedBox(height: 12),
            Row(
              mainAxisAlignment: MainAxisAlignment.spaceBetween,
              children: [
                const Text(
                  'Dither Style',
                  style: TextStyle(
                    fontSize: 12,
                    fontWeight: FontWeight.w600,
                    color: StudioColors.mutedInk,
                  ),
                ),
                Text(
                  _algorithmTechnicalName(widget.algorithm),
                  style: const TextStyle(
                    fontSize: 12,
                    fontWeight: FontWeight.w600,
                    color: StudioColors.terracotta,
                  ),
                ),
              ],
            ),
            const SizedBox(height: 6),
            StudioSegmentedPill<String>(
              options: const [
                (value: 'dizzy', label: 'Smooth'),
                (value: 'burkes', label: 'Crisp'),
                (value: 'ordered', label: 'Halftone'),
                (value: 'none', label: 'Sharp'),
              ],
              selected: widget.algorithm,
              onChanged: widget.onAlgorithmChanged,
            ),
          ],
          if (cfg != null && cfg.driveModes.isNotEmpty) ...[
            const SizedBox(height: 12),
            const Text(
              'Color Mode',
              style: TextStyle(
                fontSize: 12,
                fontWeight: FontWeight.w600,
                color: StudioColors.mutedInk,
              ),
            ),
            const SizedBox(height: 6),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                ChoiceChip(
                  label: Text('Default (${_schemeLabel(cfg.colorSchemeWire)})'),
                  selected: widget.selectedDriveMode == null,
                  onSelected: (_) => widget.onDriveModeChanged(null),
                ),
                for (final mode in cfg.driveModes)
                  ChoiceChip(
                    label: Text(_driveModeLabel(mode)),
                    selected: widget.selectedDriveMode == mode.modeIndex,
                    onSelected: mode.supported
                        ? (_) => widget.onDriveModeChanged(mode.modeIndex)
                        : null,
                  ),
              ],
            ),
          ],
        ],
      ),
    );
  }
  List<Color> _channelBarsForWire(int? wire) {
    return switch (wire) {
      0 => const [Color(0xFF23201D), Color(0xFFF2EFE7)],
      1 => const [Color(0xFF23201D), Color(0xFFF2EFE7), Color(0xFFBA3B2E)],
      2 => const [Color(0xFF23201D), Color(0xFFF2EFE7), Color(0xFFD9A72B)],
      3 => const [
          Color(0xFF23201D),
          Color(0xFFF2EFE7),
          Color(0xFFD9A72B),
          Color(0xFFBA3B2E),
        ],
      5 => const [
          Color(0xFF23201D),
          Color(0xFF63605A),
          Color(0xFFADA89F),
          Color(0xFFF2EFE7),
        ],
      6 => const [
          Color(0xFF23201D),
          Color(0xFF47443F),
          Color(0xFF706C65),
          Color(0xFF9E9990),
          Color(0xFFCAC5BC),
          Color(0xFFF2EFE7),
        ],
      4 || 7 || null => const [
          Color(0xFF23201D),
          Color(0xFFF2EFE7),
          Color(0xFFD9A72B),
          Color(0xFFBA3B2E),
          Color(0xFF2D5C99),
          Color(0xFF377549),
        ],
      _ => const [Color(0xFF23201D), Color(0xFFF2EFE7)],
    };
  }
}

class _FloatingFramePill extends StatelessWidget {
  const _FloatingFramePill({
    required this.icon,
    required this.label,
    required this.onTap,
  });

  final IconData icon;
  final String label;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return Material(
      color: StudioColors.charcoal.withValues(alpha: 0.72),
      borderRadius: BorderRadius.circular(StudioRadii.pill),
      child: InkWell(
        borderRadius: BorderRadius.circular(StudioRadii.pill),
        onTap: onTap,
        child: Padding(
          padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(icon, size: 14, color: Colors.white),
              const SizedBox(width: 5),
              Text(
                label,
                style: const TextStyle(
                  fontSize: 11.5,
                  fontWeight: FontWeight.w600,
                  color: Colors.white,
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }
}

class _SignalBars extends StatelessWidget {
  const _SignalBars({required this.rssi});

  final int? rssi;

  @override
  Widget build(BuildContext context) {
    final strength = rssi == null
        ? 0
        : rssi! >= -62
        ? 4
        : rssi! >= -74
        ? 3
        : rssi! >= -85
        ? 2
        : 1;
    return Row(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.end,
      children: [
        for (var i = 1; i <= 4; i++)
          Container(
            width: 3.5,
            height: 4.0 + i * 3.0,
            margin: const EdgeInsets.only(left: 2),
            decoration: BoxDecoration(
              color: i <= strength
                  ? StudioColors.sageSuccess
                  : StudioColors.hairline,
              borderRadius: BorderRadius.circular(1.5),
            ),
          ),
      ],
    );
  }
}

class _EpaperChannelColorBars extends StatelessWidget {
  const _EpaperChannelColorBars({
    required this.channels,
    required this.aspectRatio,
    required this.label,
    required this.busy,
  });

  final List<Color> channels;
  final double aspectRatio;
  final String label;
  final bool busy;

  @override
  Widget build(BuildContext context) {
    return Container(
      padding: const EdgeInsets.all(8),
      decoration: BoxDecoration(
        color: const Color(0xFFF4F1EA),
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: const Color(0xFFDDD6C9)),
      ),
      child: AspectRatio(
        aspectRatio: aspectRatio,
        child: Container(
          decoration: BoxDecoration(
            color: StudioColors.epaperSubstrate,
            borderRadius: BorderRadius.circular(4),
            border: Border.all(color: const Color(0xFFCFC8B9)),
          ),
          clipBehavior: Clip.antiAlias,
          child: Stack(
            fit: StackFit.expand,
            children: [
              Row(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  for (var i = 0; i < channels.length; i++)
                    Expanded(
                      child: Container(
                        decoration: BoxDecoration(
                          color: channels[i],
                          border: i < channels.length - 1
                              ? Border(
                                  right: BorderSide(
                                    color: StudioColors.charcoal.withValues(
                                      alpha: 0.08,
                                    ),
                                    width: 1,
                                  ),
                                )
                              : null,
                        ),
                      ),
                    ),
                ],
              ),
              DecoratedBox(
                decoration: BoxDecoration(
                  gradient: LinearGradient(
                    begin: Alignment.topCenter,
                    end: Alignment.bottomCenter,
                    colors: [
                      const Color(0xFFF4F1EA).withValues(alpha: 0.06),
                      const Color(0xFF1F1D1A).withValues(alpha: 0.12),
                    ],
                  ),
                ),
              ),
              Align(
                alignment: Alignment.bottomCenter,
                child: Padding(
                  padding: const EdgeInsets.only(bottom: 10),
                  child: Container(
                    padding: const EdgeInsets.symmetric(
                      horizontal: 11,
                      vertical: 5,
                    ),
                    decoration: BoxDecoration(
                      color: const Color(0xFFFAF7F2).withValues(alpha: 0.90),
                      borderRadius: BorderRadius.circular(StudioRadii.pill),
                      border: Border.all(color: StudioColors.hairline),
                    ),
                    child: Row(
                      mainAxisSize: MainAxisSize.min,
                      children: [
                        if (busy) ...[
                          const SizedBox(
                            width: 11,
                            height: 11,
                            child: CircularProgressIndicator(
                              strokeWidth: 1.8,
                              color: StudioColors.terracotta,
                            ),
                          ),
                          const SizedBox(width: 6),
                        ],
                        Flexible(
                          child: Text(
                            label,
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: const TextStyle(
                              fontSize: 11.5,
                              fontWeight: FontWeight.w600,
                              color: StudioColors.charcoal,
                            ),
                          ),
                        ),
                      ],
                    ),
                  ),
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }
}
