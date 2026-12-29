// ignore_for_file: deprecated_member_use
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import '../widgets/display_badges.dart';
import '../widgets/error_formatter.dart';
import 'gallery_asset_store.dart';
import 'gallery_settings.dart';
import 'playlist_models.dart';
import 'playlist_runtime.dart';

/// Visual photo strip card with multi-select Add Photos, thumbnails,
/// tap-to-select, quick-send, reorder, and remove controls.
class PlaylistPhotosCard extends StatelessWidget {
  const PlaylistPhotosCard({
    super.key,
    required this.runtime,
    required this.playlist,
    required this.selectedAssetId,
    required this.activeSlotAssetId,
    this.onAddPhoto,
  });

  final PlaylistRuntime runtime;
  final PlaylistDefinition playlist;
  final String? selectedAssetId;
  final String? activeSlotAssetId;
  final Future<void> Function()? onAddPhoto;

  @override
  Widget build(BuildContext context) {
    final assets = playlist.assetIds;
    return Card(
      key: const Key('playlist-assets-card'),
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                const Text(
                  'Photos',
                  style: TextStyle(
                    fontSize: 15,
                    fontWeight: FontWeight.w600,
                    color: StudioColors.charcoal,
                  ),
                ),
                const SizedBox(width: 8),
                Container(
                  padding: const EdgeInsets.symmetric(
                    horizontal: 8,
                    vertical: 2,
                  ),
                  decoration: BoxDecoration(
                    color: StudioColors.pillSurface,
                    borderRadius: BorderRadius.circular(StudioRadii.pill),
                  ),
                  child: Text(
                    '${assets.length}',
                    style: const TextStyle(
                      fontSize: 11.5,
                      fontWeight: FontWeight.w600,
                      color: StudioColors.secondaryInk,
                    ),
                  ),
                ),
                const Spacer(),
                if (onAddPhoto != null)
                  FilledButton.icon(
                    key: const Key('playlist-add-photo-button'),
                    onPressed: () => onAddPhoto!.call(),
                    icon: const Icon(
                      Icons.add_photo_alternate_outlined,
                      size: 16,
                    ),
                    label: const Text('Add Photos'),
                    style: FilledButton.styleFrom(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 14,
                        vertical: 8,
                      ),
                      textStyle: const TextStyle(
                        fontSize: 12.5,
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                  ),
              ],
            ),
            const SizedBox(height: 12),
            if (assets.isEmpty)
              Container(
                width: double.infinity,
                padding: const EdgeInsets.symmetric(
                  horizontal: 16,
                  vertical: 20,
                ),
                decoration: BoxDecoration(
                  color: StudioColors.subduedSurface,
                  borderRadius: BorderRadius.circular(StudioRadii.control),
                  border: Border.all(color: StudioColors.subduedBorder),
                ),
                child: Column(
                  children: const [
                    Icon(
                      Icons.photo_library_outlined,
                      size: 28,
                      color: StudioColors.mutedInk,
                    ),
                    SizedBox(height: 8),
                    Text(
                      'No photos in this playlist yet.',
                      style: TextStyle(
                        fontSize: 13.5,
                        fontWeight: FontWeight.w600,
                        color: StudioColors.charcoal,
                      ),
                    ),
                    SizedBox(height: 4),
                    Text(
                      'Pick one or more photos — each display automatically '
                      'smart-crops and dithers to fit.',
                      textAlign: TextAlign.center,
                      style: TextStyle(
                        fontSize: 12,
                        color: StudioColors.mutedInk,
                      ),
                    ),
                  ],
                ),
              )
            else
              Wrap(
                spacing: 10,
                runSpacing: 10,
                children: [
                  for (var i = 0; i < assets.length; i++)
                    _PlaylistPhotoTile(
                      key: Key('playlist-asset-${assets[i]}'),
                      assetId: assets[i],
                      index: i,
                      total: assets.length,
                      assetStore: runtime.scheduler.assetStore,
                      isSelected: assets[i] == selectedAssetId,
                      isActive: assets[i] == activeSlotAssetId,
                      canSendNow: playlist.targetIds.isNotEmpty,
                      onSelect: () =>
                          runtime.selectAsset(playlist.id, assets[i]),
                      onSendNow: () =>
                          runtime.sendNow(playlist.id, assetId: assets[i]),
                      onMoveLeft: i > 0
                          ? () => runtime.reorderAsset(playlist.id, i, i - 1)
                          : null,
                      onMoveRight: i < assets.length - 1
                          ? () => runtime.reorderAsset(playlist.id, i, i + 1)
                          : null,
                      onRemove: () =>
                          runtime.removeAsset(playlist.id, assets[i]),
                    ),
                ],
              ),
          ],
        ),
      ),
    );
  }
}

class _PlaylistPhotoTile extends StatefulWidget {
  const _PlaylistPhotoTile({
    super.key,
    required this.assetId,
    required this.index,
    required this.total,
    required this.assetStore,
    required this.isSelected,
    required this.isActive,
    required this.canSendNow,
    required this.onSelect,
    required this.onSendNow,
    required this.onRemove,
    this.onMoveLeft,
    this.onMoveRight,
  });

  final String assetId;
  final int index;
  final int total;
  final GalleryAssetStore assetStore;
  final bool isSelected;
  final bool isActive;
  final bool canSendNow;
  final VoidCallback onSelect;
  final VoidCallback onSendNow;
  final VoidCallback onRemove;
  final VoidCallback? onMoveLeft;
  final VoidCallback? onMoveRight;

  @override
  State<_PlaylistPhotoTile> createState() => _PlaylistPhotoTileState();
}

class _PlaylistPhotoTileState extends State<_PlaylistPhotoTile> {
  late Future<AssetLoadResult> _loadFuture;

  @override
  void initState() {
    super.initState();
    _loadFuture = widget.assetStore.loadAsset(widget.assetId);
  }

  @override
  void didUpdateWidget(covariant _PlaylistPhotoTile oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.assetId != widget.assetId ||
        oldWidget.assetStore != widget.assetStore) {
      _loadFuture = widget.assetStore.loadAsset(widget.assetId);
    }
  }

  @override
  Widget build(BuildContext context) {
    final borderColor = widget.isSelected
        ? StudioColors.terracotta
        : (widget.isActive
              ? StudioColors.sageSuccess
              : StudioColors.hairline);

    return Material(
      color: widget.isSelected
          ? StudioColors.terracottaSoft
          : StudioColors.canvas,
      borderRadius: BorderRadius.circular(StudioRadii.control),
      child: InkWell(
        onTap: widget.onSelect,
        borderRadius: BorderRadius.circular(StudioRadii.control),
        child: Container(
          width: 112,
          decoration: BoxDecoration(
            borderRadius: BorderRadius.circular(StudioRadii.control),
            border: Border.all(
              color: borderColor,
              width: widget.isSelected ? 1.8 : 1.0,
            ),
          ),
          clipBehavior: Clip.antiAlias,
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              SizedBox(
                height: 82,
                child: Stack(
                  fit: StackFit.expand,
                  children: [
                    _buildThumbnail(),
                    Positioned(
                      top: 4,
                      left: 4,
                      child: Container(
                        padding: const EdgeInsets.symmetric(
                          horizontal: 5,
                          vertical: 1.5,
                        ),
                        decoration: BoxDecoration(
                          color: widget.isActive
                              ? StudioColors.statusActiveBg
                              : StudioColors.bezelSurface.withValues(
                                  alpha: 0.72,
                                ),
                          borderRadius: BorderRadius.circular(6),
                        ),
                        child: Text(
                          widget.isActive
                              ? 'On frame'
                              : '#${widget.index + 1}',
                          style: TextStyle(
                            fontSize: 10,
                            fontWeight: FontWeight.w600,
                            color: widget.isActive
                                ? StudioColors.statusActiveInk
                                : StudioColors.onBezelInk,
                          ),
                        ),
                      ),
                    ),
                    Positioned(
                      top: 2,
                      right: 2,
                      child: _MiniIconButton(
                        key: Key('playlist-asset-remove-${widget.assetId}'),
                        icon: Icons.close_rounded,
                        tooltip: 'Remove photo',
                        onPressed: widget.onRemove,
                        darkBackdrop: true,
                      ),
                    ),
                  ],
                ),
              ),
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 4, vertical: 3),
                color: widget.isSelected
                    ? StudioColors.terracottaSoft
                    : StudioColors.surfaceCard,
                child: Row(
                  mainAxisAlignment: MainAxisAlignment.spaceBetween,
                  children: [
                    _MiniIconButton(
                      key: Key('playlist-asset-left-${widget.assetId}'),
                      icon: Icons.chevron_left_rounded,
                      tooltip: 'Move earlier',
                      onPressed: widget.onMoveLeft,
                    ),
                    _MiniIconButton(
                      key: Key('playlist-asset-send-${widget.assetId}'),
                      icon: Icons.send_rounded,
                      tooltip: 'Send this photo now',
                      iconColor: widget.canSendNow
                          ? StudioColors.terracotta
                          : StudioColors.mutedInk,
                      onPressed: widget.canSendNow ? widget.onSendNow : null,
                    ),
                    _MiniIconButton(
                      key: Key('playlist-asset-right-${widget.assetId}'),
                      icon: Icons.chevron_right_rounded,
                      tooltip: 'Move later',
                      onPressed: widget.onMoveRight,
                    ),
                  ],
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildThumbnail() {
    return FutureBuilder<AssetLoadResult>(
      future: _loadFuture,
      builder: (context, snapshot) {
        final bytes = snapshot.data?.bytes;
        if (bytes != null && _looksLikeEncodedImage(bytes)) {
          return Image.memory(
            bytes,
            fit: BoxFit.cover,
            cacheWidth: 240,
            gaplessPlayback: true,
            errorBuilder: (_, _, _) => _placeholder(missing: false),
          );
        }
        final missing =
            snapshot.hasData &&
            snapshot.data!.availability != AssetAvailability.available;
        return _placeholder(missing: missing);
      },
    );
  }

  Widget _placeholder({required bool missing}) {
    return Container(
      color: StudioColors.epaperSubstrate,
      alignment: Alignment.center,
      padding: const EdgeInsets.all(6),
      child: Column(
        mainAxisAlignment: MainAxisAlignment.center,
        children: [
          Icon(
            missing
                ? Icons.broken_image_outlined
                : Icons.image_outlined,
            size: 22,
            color: missing
                ? StudioColors.crimsonAccent
                : StudioColors.mutedInk,
          ),
          const SizedBox(height: 2),
          Text(
            missing ? 'Missing' : 'Photo ${widget.index + 1}',
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
            style: TextStyle(
              fontSize: 10,
              color: missing
                  ? StudioColors.crimsonAccent
                  : StudioColors.mutedInk,
            ),
          ),
        ],
      ),
    );
  }

  static bool _looksLikeEncodedImage(Uint8List bytes) {
    if (bytes.length < 4) return false;
    // PNG
    if (bytes[0] == 0x89 &&
        bytes[1] == 0x50 &&
        bytes[2] == 0x4E &&
        bytes[3] == 0x47) {
      return true;
    }
    // JPEG
    if (bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF) {
      return true;
    }
    // WebP (RIFF....WEBP)
    if (bytes.length >= 12 &&
        bytes[0] == 0x52 &&
        bytes[1] == 0x49 &&
        bytes[2] == 0x46 &&
        bytes[3] == 0x46 &&
        bytes[8] == 0x57 &&
        bytes[9] == 0x45 &&
        bytes[10] == 0x42 &&
        bytes[11] == 0x50) {
      return true;
    }
    // GIF / BMP
    if ((bytes[0] == 0x47 && bytes[1] == 0x49 && bytes[2] == 0x46) ||
        (bytes[0] == 0x42 && bytes[1] == 0x4D)) {
      return true;
    }
    return false;
  }
}

class _MiniIconButton extends StatelessWidget {
  const _MiniIconButton({
    super.key,
    required this.icon,
    required this.tooltip,
    required this.onPressed,
    this.iconColor,
    this.darkBackdrop = false,
  });

  final IconData icon;
  final String tooltip;
  final VoidCallback? onPressed;
  final Color? iconColor;
  final bool darkBackdrop;

  @override
  Widget build(BuildContext context) {
    final enabled = onPressed != null;
    final fg = darkBackdrop
        ? StudioColors.onBezelInk
        : (enabled
              ? (iconColor ?? StudioColors.secondaryInk)
              : StudioColors.hairline);

    return Tooltip(
      message: tooltip,
      child: InkWell(
        onTap: onPressed,
        borderRadius: BorderRadius.circular(12),
        child: Container(
          width: 24,
          height: 24,
          decoration: darkBackdrop
              ? BoxDecoration(
                  color: StudioColors.bezelSurface.withValues(alpha: 0.65),
                  shape: BoxShape.circle,
                )
              : null,
          alignment: Alignment.center,
          child: Icon(icon, size: 15, color: fg),
        ),
      ),
    );
  }
}

/// Delivery activity card with friendly display names, phase pills, and
/// human-readable error formatting.
class PlaylistDeliveryHistoryCard extends StatelessWidget {
  const PlaylistDeliveryHistoryCard({
    super.key,
    required this.playlist,
    required this.lanes,
    required this.targetProfiles,
  });

  final PlaylistDefinition playlist;
  final List<ScheduleLaneState> lanes;
  final Map<String, TargetDisplayProfile> targetProfiles;

  @override
  Widget build(BuildContext context) {
    final rows =
        <
          ({
            String targetId,
            TargetDeliveryRecord record,
            SlotTargetState? active,
          })
        >[];

    for (final lane in lanes) {
      for (final targetId in lane.targetIds) {
        rows.add((
          targetId: targetId,
          record: lane.historyFor(targetId),
          active: lane.activeSlot?.targetStates[targetId],
        ));
      }
    }

    return Card(
      key: const Key('playlist-history-card'),
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: ValueListenableBuilder<String>(
          valueListenable: studioClockFormat,
          builder: (context, clockPref, _) => Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              const Text(
                'Delivery activity',
                style: TextStyle(
                  fontSize: 15,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.charcoal,
                ),
              ),
              const SizedBox(height: 10),
              if (rows.isEmpty)
                const Text(
                  'No targets assigned.',
                  style: TextStyle(
                    fontSize: 13,
                    color: StudioColors.mutedInk,
                  ),
                )
              else
                for (final row in rows)
                  Padding(
                    padding: const EdgeInsets.only(bottom: 10),
                    child: Container(
                      key: Key('playlist-history-target-${row.targetId}'),
                      width: double.infinity,
                      padding: const EdgeInsets.all(12),
                      decoration: BoxDecoration(
                        color: StudioColors.canvas,
                        borderRadius: BorderRadius.circular(
                          StudioRadii.control,
                        ),
                        border: Border.all(color: StudioColors.hairline),
                      ),
                      child: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Row(
                            children: [
                              Expanded(
                                child: Text(
                                  targetProfiles[row.targetId]?.label ??
                                      row.targetId,
                                  style: const TextStyle(
                                    fontSize: 13.5,
                                    fontWeight: FontWeight.w600,
                                    color: StudioColors.charcoal,
                                  ),
                                ),
                              ),
                              _PhasePill(phase: row.active?.phase),
                            ],
                          ),
                          const SizedBox(height: 6),
                          Text(
                            'Last attempted: '
                            '${_formatEntry(row.record.lastAttemptedAssetId, row.record.lastAttemptedAtUtc, row.record.lastAttemptedSlotId, clockPref)}',
                            key: Key('history-attempted-${row.targetId}'),
                            style: const TextStyle(
                              fontSize: 12,
                              color: StudioColors.secondaryInk,
                            ),
                          ),
                          const SizedBox(height: 2),
                          Text(
                            'Last completed: '
                            '${_formatEntry(row.record.lastCompletedAssetId, row.record.lastCompletedAtUtc, row.record.lastCompletedSlotId, clockPref)}',
                            key: Key('history-completed-${row.targetId}'),
                            style: const TextStyle(
                              fontSize: 12,
                              color: StudioColors.secondaryInk,
                            ),
                          ),
                          if (row.record.lastError != null) ...[
                            const SizedBox(height: 4),
                            Text(
                              'Last error: ${formatStudioError(row.record.lastError!, context: 'playlist.history')}',
                              key: Key('history-error-${row.targetId}'),
                              style: const TextStyle(
                                fontSize: 12,
                                color: StudioColors.crimsonAccent,
                              ),
                            ),
                          ],
                        ],
                      ),
                    ),
                  ),
            ],
          ),
        ),
      ),
    );
  }

  String _formatEntry(
    String? assetId,
    DateTime? atUtc,
    int? slotId,
    String clockPref,
  ) {
    if (assetId == null) return 'none';
    final slotLabel = slotId == null ? '' : ' (slot #$slotId)';
    final timeLabel = atUtc == null
        ? ''
        : ' @ ${formatClockDateTime(atUtc.toLocal(), clockFormatOverride: clockPref)}';
    return '$assetId$slotLabel$timeLabel';
  }
}

class _PhasePill extends StatelessWidget {
  const _PhasePill({required this.phase});

  final SlotTargetPhase? phase;

  @override
  Widget build(BuildContext context) {
    final (label, bg, fg) = switch (phase) {
      SlotTargetPhase.inFlight => (
        'Sending…',
        StudioColors.terracottaSoft,
        StudioColors.terracotta,
      ),
      SlotTargetPhase.completed => (
        'Delivered',
        StudioColors.statusActiveBg,
        StudioColors.statusActiveInk,
      ),
      SlotTargetPhase.retryableFailure => (
        'Retrying',
        StudioColors.terracottaSoft,
        StudioColors.terracotta,
      ),
      SlotTargetPhase.terminalFailure => (
        'Failed',
        StudioColors.crimsonAccent.withValues(alpha: 0.12),
        StudioColors.crimsonAccent,
      ),
      SlotTargetPhase.pending => (
        'Queued',
        StudioColors.pillSurface,
        StudioColors.secondaryInk,
      ),
      null => ('Idle', StudioColors.pillSurface, StudioColors.mutedInk),
    };

    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 2),
      decoration: BoxDecoration(
        color: bg,
        borderRadius: BorderRadius.circular(StudioRadii.pill),
      ),
      child: Text(
        label,
        style: TextStyle(
          fontSize: 11,
          fontWeight: FontWeight.w600,
          color: fg,
        ),
      ),
    );
  }
}

/// Demoted, subtle footer showing runtime platform capabilities & wake status
/// without cluttering the primary Automagic Frame workflow above.
class PlaylistPlatformFooterCard extends StatelessWidget {
  const PlaylistPlatformFooterCard({
    super.key,
    required this.capabilities,
    required this.lifecycleState,
    required this.armedDeadlineUtc,
  });

  final StudioPlatformConfig capabilities;
  final AppLifecycleState lifecycleState;
  final DateTime? armedDeadlineUtc;

  @override
  Widget build(BuildContext context) {
    final unsupported = capabilities.unsupportedTransports;

    return Container(
      key: const Key('playlist-platform-card'),
      padding: const EdgeInsets.all(14),
      decoration: BoxDecoration(
        color: StudioColors.subduedSurface,
        borderRadius: BorderRadius.circular(StudioRadii.card),
        border: Border.all(color: StudioColors.subduedBorder),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              const Icon(
                Icons.info_outline_rounded,
                size: 16,
                color: StudioColors.mutedInk,
              ),
              const SizedBox(width: 6),
              Text(
                'Platform: ${capabilities.platformLabel}',
                style: const TextStyle(
                  fontSize: 12.5,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.secondaryInk,
                ),
              ),
              const Spacer(),
              Container(
                key: const Key('playlist-mirror-status-chip'),
                padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 3),
                decoration: BoxDecoration(
                  color: StudioColors.surfaceCard,
                  borderRadius: BorderRadius.circular(StudioRadii.pill),
                  border: Border.all(color: StudioColors.hairline),
                ),
                child: Text(
                  capabilities.androidMirrorAvailable
                      ? 'Mirroring independent'
                      : 'Android mirroring absent',
                  style: const TextStyle(
                    fontSize: 11,
                    color: StudioColors.mutedInk,
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 8),
          Container(
            key: const Key('playlist-background-banner'),
            width: double.infinity,
            padding: const EdgeInsets.all(10),
            decoration: BoxDecoration(
              color: StudioColors.surfaceCard,
              borderRadius: BorderRadius.circular(8),
              border: Border.all(color: StudioColors.hairline),
            ),
            child: Text(
              capabilities.backgroundLimitationSummary,
              style: const TextStyle(
                fontSize: 12,
                color: StudioColors.secondaryInk,
              ),
            ),
          ),
          const SizedBox(height: 8),
          ValueListenableBuilder<String>(
            valueListenable: studioClockFormat,
            builder: (context, clockPref, _) => Text(
              'Lifecycle: ${lifecycleState.name} · '
              'Next wake: ${armedDeadlineUtc != null ? formatClockDateTime(armedDeadlineUtc!.toLocal(), clockFormatOverride: clockPref) : 'none'}',
              key: const Key('playlist-wake-status'),
              style: const TextStyle(
                fontSize: 11.5,
                color: StudioColors.mutedInk,
              ),
            ),
          ),
          const SizedBox(height: 8),
          Wrap(
            spacing: 6,
            runSpacing: 6,
            children: [
              for (final t in capabilities.supportedTransports)
                Chip(
                  key: Key('transport-supported-${t.kind.name}'),
                  visualDensity: VisualDensity.compact,
                  label: Text(
                    t.support == TransportSupportState.foregroundOnly
                        ? '${t.label} (foreground)'
                        : t.label,
                    style: const TextStyle(fontSize: 11),
                  ),
                ),
            ],
          ),
          if (unsupported.isNotEmpty) ...[
            const SizedBox(height: 8),
            Container(
              key: const Key('playlist-unsupported-transports'),
              width: double.infinity,
              padding: const EdgeInsets.all(10),
              decoration: BoxDecoration(
                color: StudioColors.surfaceCard,
                borderRadius: BorderRadius.circular(8),
                border: Border.all(color: StudioColors.hairline),
              ),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(
                    'Not used on ${capabilities.platformLabel}:',
                    style: const TextStyle(
                      fontSize: 11.5,
                      fontWeight: FontWeight.w600,
                      color: StudioColors.secondaryInk,
                    ),
                  ),
                  const SizedBox(height: 4),
                  for (final t in unsupported)
                    Text(
                      '• ${t.label}: '
                      '${t.limitationReason ?? 'Unavailable on this platform'}',
                      key: Key('transport-unsupported-${t.kind.name}'),
                      style: const TextStyle(
                        fontSize: 11.5,
                        color: StudioColors.mutedInk,
                      ),
                    ),
                ],
              ),
            ),
          ],
        ],
      ),
    );
  }
}

/// Adapter verification diagnostics footer shown only when records exist.
class PlaylistVerificationFooterCard extends StatelessWidget {
  const PlaylistVerificationFooterCard({super.key, required this.records});

  final List<PlatformSendVerificationRecord> records;

  @override
  Widget build(BuildContext context) {
    final physical = records
        .where((r) => r.evidenceKind == VerificationEvidenceKind.physical)
        .length;
    final simulator = records
        .where((r) => r.evidenceKind == VerificationEvidenceKind.simulator)
        .length;
    final scripted = records
        .where((r) => r.evidenceKind == VerificationEvidenceKind.scripted)
        .length;
    return Container(
      key: const Key('playlist-verification-card'),
      padding: const EdgeInsets.all(14),
      decoration: BoxDecoration(
        color: StudioColors.subduedSurface,
        borderRadius: BorderRadius.circular(StudioRadii.card),
        border: Border.all(color: StudioColors.subduedBorder),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          const Text(
            'Adapter send verification',
            style: TextStyle(
              fontSize: 12.5,
              fontWeight: FontWeight.w600,
              color: StudioColors.secondaryInk,
            ),
          ),
          const SizedBox(height: 6),
          Text(
            'Physical: $physical · Simulator: $simulator · Scripted: $scripted',
            key: const Key('playlist-verification-counts'),
            style: const TextStyle(
              fontSize: 12,
              color: StudioColors.secondaryInk,
            ),
          ),
          if (records.isNotEmpty) ...[
            const SizedBox(height: 6),
            for (var i = 0; i < records.length; i++)
              Padding(
                padding: const EdgeInsets.only(top: 2),
                child: Text(
                  '${records[i].platform.displayName} · '
                  '${records[i].transportKind.name} · '
                  '${records[i].evidenceKind.name} · '
                  '${records[i].outcomeKind.name}',
                  key: Key('playlist-verification-record-$i'),
                  style: const TextStyle(
                    fontSize: 11,
                    color: StudioColors.mutedInk,
                  ),
                ),
              ),
          ],
        ],
      ),
    );
  }
}
