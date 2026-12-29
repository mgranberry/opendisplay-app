part of 'display_studio_card.dart';

extension _DisplayCardStages on _DisplayStudioCardState {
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
                waveform: EpaperRefreshWaveform.forScheme(
                  effectiveWire,
                  'full',
                ),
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
                      if (widget.hasPrimedPhoto &&
                          widget.onOpenLoupe != null) ...[
                        _FloatingFramePill(
                          icon: Icons.compare_rounded,
                          label: 'Loupe',
                          onTap: widget.onOpenLoupe!,
                        ),
                        const SizedBox(width: 6),
                      ],
                      _FloatingFramePill(
                        icon: Icons.photo_library_outlined,
                        label: widget.hasPrimedPhoto
                            ? 'Change'
                            : 'Choose photo',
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
      bezelContent = RepaintBoundary(
        child: Container(
          padding: const EdgeInsets.all(8),
          decoration: BoxDecoration(
            color: StudioColors.paperMat,
            borderRadius: BorderRadius.circular(12),
            border: Border.all(color: StudioColors.paperMatBorder),
          ),
          child: AspectRatio(
            aspectRatio: panelW / panelH,
            child: Container(
              decoration: BoxDecoration(
                color: StudioColors.epaperSubstrate,
                borderRadius: BorderRadius.circular(4),
                border: Border.all(color: StudioColors.epaperInnerBorder),
              ),
              clipBehavior: Clip.antiAlias,
              child: RawImage(image: previewImg, fit: BoxFit.cover),
            ),
          ),
        ),
      );
    } else {
      bezelContent = _EpaperChannelColorBars(
        channels: _channelBarsForWire(effectiveWire),
        aspectRatio: panelW / panelH,
        label: widget.isSelected ? 'Tap to choose a photo' : 'Tap to prime',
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
                onPressed: _handleClaim,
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
    final snapshot = TransferStatusSnapshot.fromBle(
      progress: widget.progress,
      isUploading: true,
      report: null,
      displayName: _resolvedTitle(widget.tag, widget.config),
      previous: _lastActiveSnapshot,
    );
    _lastActiveSnapshot = snapshot;
    return TransferStatusPanel.cardStage(
      snapshot: snapshot,
      onCancel: widget.onCancelUpload,
    );
  }

  Widget _buildReportStage(frb_ble.TransferSessionReport report) {
    final snapshot = TransferStatusSnapshot.fromBle(
      progress: widget.progress,
      isUploading: false,
      report: report,
      displayName: _resolvedTitle(widget.tag, widget.config),
    );
    return TransferStatusPanel.cardStage(
      snapshot: snapshot,
      onDismiss: widget.onDismissReport,
    );
  }
}
