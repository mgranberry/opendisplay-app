// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import '../ble/universal_ble_adapter.dart';
import '../intake/image_intake.dart';
import '../rust/ble.dart' as frb_ble;
import '../shell/last_sent_preview_store.dart' show LastSentPreviewStore;
import '../theme/studio_theme.dart';
import '../widgets/display_studio_card.dart';
import '../widgets/studio_primitives.dart';

/// Cached decoded preview of the last frame sent to a tag.
class LastSentPreview {
  const LastSentPreview({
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

/// Shared callbacks and view state for rendering a [DisplayStudioCard].
class DisplayCardViewCallbacks {
  const DisplayCardViewCallbacks({
    required this.ble,
    required this.intake,
    required this.colorModeWire,
    required this.selectedDriveMode,
    required this.decodedBlePreview,
    required this.dismissedReportJobIds,
    required this.lastSentPreviews,
    required this.onDriveModeChanged,
    required this.onSendToSelectedTag,
    required this.onDismissReport,
    this.onOpenLoupe,
    this.onOpenEditor,
    this.onOpenOfflineEditor,
    this.allowGalleryInput = true,
  });

  final BleBridgeController ble;
  final ImageIntakeController intake;
  final bool allowGalleryInput;
  final int colorModeWire;
  final int? selectedDriveMode;
  final ui.Image? decodedBlePreview;
  final Set<BigInt> dismissedReportJobIds;
  final Map<String, LastSentPreview> lastSentPreviews;
  final ValueChanged<int?> onDriveModeChanged;
  final VoidCallback onSendToSelectedTag;
  final ValueChanged<frb_ble.TransferSessionReport> onDismissReport;
  final VoidCallback? onOpenLoupe;
  final void Function(frb_ble.DiscoveredDisplay tag, {bool autoPickOnEmpty})?
  onOpenEditor;
  final VoidCallback? onOpenOfflineEditor;

  Widget buildCard(frb_ble.DiscoveredDisplay tag) {
    final selected = ble.selectedTag;
    final isSelected = selected?.deviceKey == tag.deviceKey;
    final cfg = ble.cachedConfigFor(tag.deviceKey);
    final isProbingThis = ble.isProbing && ble.probingDeviceKey == tag.deviceKey;
    final isUploadingThis = ble.isUploadingDevice(tag.deviceKey);
    final lastSent =
        lastSentPreviews[tag.deviceKey] ??
        lastSentPreviews[LastSentPreviewStore.canonicalKey(tag.deviceKey)];
    final report = ble.reportForDevice(tag.deviceKey);
    final matchingReport =
        (report != null && !dismissedReportJobIds.contains(report.jobId))
            ? report
            : null;
    final activeWire = isSelected && colorModeWire != 0xFF
        ? colorModeWire
        : (cfg?.colorSchemeWire ?? 0);

    final routeAvailability = ble.routeAvailabilityFor(tag.deviceKey);

    return DisplayStudioCard(
      key: ValueKey('display_card_${tag.deviceKey}'),
      tag: tag,
      isSelected: isSelected,
      isClaimed: ble.isClaimed(tag.deviceKey),
      isHeard: ble.isHeard(tag.deviceKey),
      isLan: routeAvailability.lanAvailable,
      lanEndpoint: routeAvailability.lanEndpoint,
      routeAvailability: routeAvailability,
      onToggleRoutePreference: (routeKind) =>
          ble.toggleRoutePreference(tag.deviceKey, routeKind),
      capacityEstimatorWire: cfg?.capacityEstimatorWire,
      powerModeWire: cfg?.powerModeWire,
      isProbing: isProbingThis,
      isUploadingThis: isUploadingThis,
      anyUploading: isUploadingThis,
      config: cfg,
      lastSentImage: lastSent?.image,
      primedPreviewImage: isSelected ? decodedBlePreview : null,
      hasPrimedPhoto: isSelected && intake.selectedBytes != null,
      previewLoading: isSelected && intake.previewBusy,
      previewError: isSelected ? intake.previewError : null,
      photoCount: intake.items.length,
      selectedPhotoIndex: intake.selectedIndex,
      rotationDeg: intake.rotationDeg,
      fitMode: intake.fitMode,
      autoContrast: intake.autoContrast,
      algorithm: intake.algorithm,
      selectedDriveMode: isSelected ? selectedDriveMode : null,
      activeColorSchemeWire: activeWire,
      progress: isUploadingThis ? ble.progressForDevice(tag.deviceKey) : null,
      report: matchingReport,
      onSelect: () => ble.selectTag(tag),
      onClaim: () => ble.claimTag(tag.deviceKey),
      onIgnore: () => ble.ignoreTag(tag.deviceKey),
      onPickPhoto: () {
        if (!allowGalleryInput) return;
        if (!isSelected) {
          ble.selectTag(tag);
        }
        if (onOpenEditor != null) {
          onOpenEditor!(tag, autoPickOnEmpty: true);
        } else {
          unawaited(intake.pickSingle());
        }
      },
      onPickMultiple: () {
        if (!allowGalleryInput) return;
        if (!isSelected) {
          ble.selectTag(tag);
        }
        unawaited(intake.pickMultiple());
      },
      onOpenLoupe: isSelected && intake.selectedBytes != null
          ? onOpenLoupe
          : null,
      onOpenEditor: onOpenEditor != null
          ? () {
              if (!isSelected) ble.selectTag(tag);
              onOpenEditor!(tag, autoPickOnEmpty: false);
            }
          : null,
      onRotate: () => unawaited(intake.rotateClockwise()),
      onToggleFitMode: () => unawaited(
        intake.setFitMode(intake.fitMode == 'cover' ? 'contain' : 'cover'),
      ),
      onToggleAutoContrast: (v) => unawaited(intake.setAutoContrast(v)),
      onAlgorithmChanged: (alg) => unawaited(intake.setAlgorithm(alg)),
      onDriveModeChanged: onDriveModeChanged,
      onPrevPhoto: () {
        if (intake.selectedIndex > 0) {
          unawaited(intake.selectIndex(intake.selectedIndex - 1));
        }
      },
      onNextPhoto: () {
        if (intake.selectedIndex + 1 < intake.items.length) {
          unawaited(intake.selectIndex(intake.selectedIndex + 1));
        }
      },
      onSend: onSendToSelectedTag,
      onCancelUpload: () => unawaited(ble.cancelUpload(deviceKey: tag.deviceKey)),
      onDismissReport: () {
        if (report != null) {
          onDismissReport(report);
        }
      },
    );
  }
}

class DisplayPermissionBanner extends StatelessWidget {
  const DisplayPermissionBanner({
    super.key,
    required this.status,
    required this.onRetry,
  });

  final BleAdapterStatus status;
  final VoidCallback onRetry;

  @override
  Widget build(BuildContext context) {
    if (status != BleAdapterStatus.permissionDenied &&
        status != BleAdapterStatus.poweredOff) {
      return const SizedBox.shrink();
    }
    final isPerm = status == BleAdapterStatus.permissionDenied;
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: Card(
        color: StudioColors.terracottaSoft,
        child: ListTile(
          leading: Icon(
            isPerm ? Icons.bluetooth_disabled : Icons.bluetooth_searching,
            color: StudioColors.crimsonAccent,
          ),
          title: Text(
            isPerm ? 'Bluetooth permission needed' : 'Bluetooth is turned off',
            style: const TextStyle(fontWeight: FontWeight.w600, fontSize: 14),
          ),
          subtitle: Text(
            isPerm
                ? 'Grant nearby devices permission to scan and send over BLE.'
                : 'Turn on Bluetooth to reach nearby displays, or add a LAN display.',
            style: const TextStyle(fontSize: 12),
          ),
          trailing: TextButton(
            onPressed: onRetry,
            child: Text(isPerm ? 'Grant' : 'Retry'),
          ),
        ),
      ),
    );
  }
}

class EmptyDisplaysCard extends StatelessWidget {
  const EmptyDisplaysCard({
    super.key,
    required this.isScanning,
    required this.onScan,
    this.onOpenOfflineEditor,
  });

  final bool isScanning;
  final VoidCallback onScan;
  final VoidCallback? onOpenOfflineEditor;

  @override
  Widget build(BuildContext context) {
    return StudioPageContainer(
      maxWidth: StudioPageWidths.emptyState,
      child: Card(
        child: Padding(
          padding: const EdgeInsets.symmetric(horizontal: 24, vertical: 32),
          child: Column(
            children: [
              Container(
                width: 56,
                height: 56,
                decoration: BoxDecoration(
                  color: StudioColors.terracottaSoft,
                  borderRadius: BorderRadius.circular(16),
                ),
                child: Icon(
                  isScanning ? Icons.bluetooth_searching : Icons.cast_connected,
                  color: StudioColors.terracotta,
                  size: 28,
                ),
              ),
              const SizedBox(height: 16),
              Text(
                isScanning
                    ? 'Looking for your displays…'
                    : 'No displays nearby yet',
                textAlign: TextAlign.center,
                style: const TextStyle(
                  fontSize: 17,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.charcoal,
                ),
              ),
              const SizedBox(height: 6),
              Text(
                isScanning
                    ? 'Nearby OpenDisplay frames will appear here as soon as they wake.'
                    : 'Make sure your e-paper frame is nearby, then scan to load its screen.',
                textAlign: TextAlign.center,
                style: const TextStyle(
                  fontSize: 13,
                  color: StudioColors.mutedInk,
                ),
              ),
              const SizedBox(height: 18),
              StudioPrimaryButton(
                label: isScanning ? 'Scanning…' : 'Scan for Displays',
                icon: Icons.radar_rounded,
                busy: isScanning,
                onPressed: isScanning ? null : onScan,
              ),
              if (onOpenOfflineEditor != null) ...[
                const SizedBox(height: 10),
                StudioSecondaryButton(
                  key: const ValueKey('studio_open_offline_editor_button'),
                  label: 'Open Photo Studio',
                  icon: Icons.tune_rounded,
                  expand: true,
                  onPressed: onOpenOfflineEditor,
                ),
              ],
            ],
          ),
        ),
      ),
    );
  }
}

class BottomScanButton extends StatelessWidget {
  const BottomScanButton({
    super.key,
    required this.isScanning,
    required this.onStartScan,
    required this.onStopScan,
  });

  final bool isScanning;
  final VoidCallback onStartScan;
  final VoidCallback onStopScan;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.only(top: 4, bottom: 8),
      child: Center(
        child: OutlinedButton.icon(
          onPressed: isScanning ? onStopScan : onStartScan,
          icon: isScanning
              ? const SizedBox(
                  width: 16,
                  height: 16,
                  child: CircularProgressIndicator(
                    strokeWidth: 2,
                    color: StudioColors.terracotta,
                  ),
                )
              : const Icon(Icons.radar_rounded, size: 18),
          label: Text(isScanning ? 'Stop Scan' : 'Scan'),
        ),
      ),
    );
  }
}

class IgnoredDisplaysSection extends StatelessWidget {
  const IgnoredDisplaysSection({
    super.key,
    required this.ignoredTags,
    required this.onRestore,
  });

  final List<frb_ble.DiscoveredDisplay> ignoredTags;
  final ValueChanged<String> onRestore;

  @override
  Widget build(BuildContext context) {
    if (ignoredTags.isEmpty) return const SizedBox.shrink();
    return Padding(
      padding: const EdgeInsets.only(top: 12),
      child: ExpansionTile(
        tilePadding: const EdgeInsets.symmetric(horizontal: 4),
        title: Text(
          'Ignored displays (${ignoredTags.length})',
          style: const TextStyle(
            fontSize: 13,
            fontWeight: FontWeight.w600,
            color: StudioColors.mutedInk,
          ),
        ),
        children: [
          for (final tag in ignoredTags)
            ListTile(
              dense: true,
              contentPadding: const EdgeInsets.symmetric(horizontal: 4),
              title: Text(tag.localName ?? 'OpenDisplay'),
              subtitle: Text(
                tag.deviceKey,
                style: const TextStyle(fontSize: 11),
              ),
              trailing: TextButton(
                onPressed: () => onRestore(tag.deviceKey),
                child: const Text('Restore'),
              ),
            ),
        ],
      ),
    );
  }
}

class AddLanDisplayDialog extends StatefulWidget {
  const AddLanDisplayDialog({super.key});

  @override
  State<AddLanDisplayDialog> createState() => _AddLanDisplayDialogState();
}

class _AddLanDisplayDialogState extends State<AddLanDisplayDialog> {
  final _hostCtrl = TextEditingController();
  final _portCtrl = TextEditingController(text: '2446');
  final _nameCtrl = TextEditingController();
  String? _errorText;

  @override
  void dispose() {
    _hostCtrl.dispose();
    _portCtrl.dispose();
    _nameCtrl.dispose();
    super.dispose();
  }

  void _submit() {
    final port = int.tryParse(_portCtrl.text.trim()) ?? -1;
    final endpoint = LanEndpoint.tryParse(_hostCtrl.text, port);
    if (endpoint == null) {
      setState(() {
        _errorText = 'Enter a host and port between 1 and 65535';
      });
      return;
    }
    final name = _nameCtrl.text.trim();
    Navigator.of(context).pop((
      host: endpoint.host,
      port: endpoint.port,
      name: name.isEmpty ? null : name,
    ));
  }

  @override
  Widget build(BuildContext context) {
    return AlertDialog(
      title: const Text('Add LAN Display'),
      content: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          TextField(
            controller: _hostCtrl,
            decoration: const InputDecoration(
              labelText: 'Host or IP address',
              hintText: '192.168.1.50',
            ),
            autofocus: true,
          ),
          const SizedBox(height: 8),
          TextField(
            controller: _portCtrl,
            keyboardType: TextInputType.number,
            decoration: const InputDecoration(labelText: 'TCP Port'),
          ),
          const SizedBox(height: 8),
          TextField(
            controller: _nameCtrl,
            decoration: const InputDecoration(
              labelText: 'Display name (optional)',
            ),
          ),
          if (_errorText != null) ...[
            const SizedBox(height: 8),
            Text(
              _errorText!,
              style: TextStyle(
                color: Theme.of(context).colorScheme.error,
                fontSize: 12,
              ),
            ),
          ],
        ],
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.of(context).pop(),
          child: const Text('Cancel'),
        ),
        FilledButton(
          onPressed: _submit,
          child: const Text('Add'),
        ),
      ],
    );
  }
}
