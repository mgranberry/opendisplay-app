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
    final rawErr = report.error ?? '';
    final friendlyErr = rawErr.contains('StartRejected')
        ? 'Display is busy with another transfer — try again in a moment'
        : (rawErr.isNotEmpty ? rawErr : 'Transfer did not complete');
    final message = ok
        ? 'Sent to ${widget.tag.localName ?? "display"}'
        : (uncertain
              ? 'Display state uncertain — verify screen before resending'
              : friendlyErr);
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

}
