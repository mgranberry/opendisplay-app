// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import '../battery/battery_soc.dart';
import '../ble/device_registry_models.dart'
    show LanEndpoint, TransportRouteAvailability;
import '../rust/ble.dart' as frb_ble;
import '../theme/studio_theme.dart';
import 'companion_association_controller.dart';
import 'physical_epaper_preview.dart';
import 'studio_primitives.dart';
import 'transfer_status_panel.dart';
import 'transfer_status_view.dart';

part 'display_card_header.dart';
part 'display_card_stages.dart';
part 'display_card_controls.dart';
part 'display_card_primitives.dart';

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
    this.routeAvailability,
    this.onToggleRoutePreference,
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
    this.onOpenEditor,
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
  final TransportRouteAvailability? routeAvailability;
  final ValueChanged<String>? onToggleRoutePreference;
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
  final VoidCallback? onOpenEditor;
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

  void _toggleControlsExpanded() {
    setState(() => _controlsExpanded = !_controlsExpanded);
  }

  void _handleClaim() {
    widget.onClaim();
    unawaited(_companion.ensureAssociated());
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

  String _schemeLabel(int wire) => colorSchemeLabel(wire);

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
      'negotiating' => 'Negotiating…',
      'reading_config' => 'Reading display config…',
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

}
