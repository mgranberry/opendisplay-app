part of 'photo_studio_workbench.dart';

class _DesktopCenterPreviewColumn extends StatefulWidget {
  const _DesktopCenterPreviewColumn({
    required this.controller,
    required this.preferFallbackPreview,
  });

  final PhotoStudioController controller;
  final bool preferFallbackPreview;

  @override
  State<_DesktopCenterPreviewColumn> createState() =>
      _DesktopCenterPreviewColumnState();
}

class _DesktopCenterPreviewColumnState
    extends State<_DesktopCenterPreviewColumn> {
  Size _lastViewportSize = Size.zero;

  @override
  Widget build(BuildContext context) {
    final ctrl = widget.controller;
    final loupe = ctrl.loupe;
    final panel = ctrl.selectedPanel;
    final splitOn = loupe.splitComparisonEnabled;

    return Column(
      key: const ValueKey('desktop_center_column'),
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        const _ColumnHeading('Live E-Paper Simulated Preview'),
        Expanded(
          child: Card(
            child: Padding(
              padding: const EdgeInsets.all(14),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  // Center toolbar: zoom, split comparison switch, render profile.
                  Wrap(
                    spacing: 10,
                    runSpacing: 8,
                    crossAxisAlignment: WrapCrossAlignment.center,
                    alignment: WrapAlignment.spaceBetween,
                    children: [
                      const Text(
                        'E-Paper Render Preview',
                        style: TextStyle(
                          fontSize: 13.5,
                          fontWeight: FontWeight.w600,
                          color: StudioColors.charcoal,
                        ),
                      ),
                      Wrap(
                        spacing: 10,
                        runSpacing: 6,
                        crossAxisAlignment: WrapCrossAlignment.center,
                        children: [
                          PopupMenuButton<double>(
                            key: const ValueKey('desktop_zoom_dropdown'),
                            tooltip: 'Preview zoom',
                            onSelected: (z) => loupe.setZoomPreset(
                              z,
                              viewportSize: _lastViewportSize,
                            ),
                            itemBuilder: (_) => [
                              for (final z in kLoupeZoomPresets)
                                PopupMenuItem<double>(
                                  value: z,
                                  child: Text(
                                    z == 1.0
                                        ? '100% (Fit)'
                                        : '${(z * 100).round()}%',
                                  ),
                                ),
                            ],
                            child: Container(
                              padding: const EdgeInsets.symmetric(
                                horizontal: 10,
                                vertical: 5,
                              ),
                              decoration: BoxDecoration(
                                color: StudioColors.canvas,
                                borderRadius: BorderRadius.circular(8),
                                border: Border.all(
                                  color: StudioColors.hairline,
                                ),
                              ),
                              child: Row(
                                mainAxisSize: MainAxisSize.min,
                                children: [
                                  Text(
                                    loupe.zoomLabel,
                                    key: const ValueKey('desktop_zoom_readout'),
                                    style: const TextStyle(
                                      fontSize: 12,
                                      fontWeight: FontWeight.w500,
                                      color: StudioColors.charcoal,
                                    ),
                                  ),
                                  const SizedBox(width: 4),
                                  const Icon(
                                    Icons.keyboard_arrow_down_rounded,
                                    size: 16,
                                    color: StudioColors.mutedInk,
                                  ),
                                ],
                              ),
                            ),
                          ),
                          Row(
                            mainAxisSize: MainAxisSize.min,
                            children: [
                              Transform.scale(
                                scale: 0.82,
                                child: Switch(
                                  key: const ValueKey(
                                    'desktop_split_comparison_switch',
                                  ),
                                  value: splitOn,
                                  onChanged: ctrl.setSplitComparisonEnabled,
                                ),
                              ),
                              const Flexible(
                                child: Text(
                                  'Split Comparison View',
                                  maxLines: 1,
                                  overflow: TextOverflow.ellipsis,
                                  style: TextStyle(
                                    fontSize: 12,
                                    fontWeight: FontWeight.w500,
                                    color: StudioColors.charcoal,
                                  ),
                                ),
                              ),
                            ],
                          ),
                          DropdownButtonHideUnderline(
                            child: ConstrainedBox(
                              constraints: const BoxConstraints(maxWidth: 196),
                              child: Container(
                                padding: const EdgeInsets.symmetric(
                                  horizontal: 8,
                                  vertical: 2,
                                ),
                                decoration: BoxDecoration(
                                  color: StudioColors.canvas,
                                  borderRadius: BorderRadius.circular(8),
                                  border: Border.all(
                                    color: StudioColors.hairline,
                                  ),
                                ),
                                child: DropdownButton<String>(
                                  key: const ValueKey(
                                    'desktop_render_profile_dropdown',
                                  ),
                                  value: kPhotoStudioRenderProfiles.contains(
                                        ctrl.renderProfile,
                                      )
                                      ? ctrl.renderProfile
                                      : kPhotoStudioRenderProfiles.first,
                                  isDense: true,
                                  isExpanded: true,
                                  style: const TextStyle(
                                    fontSize: 11.5,
                                    color: StudioColors.charcoal,
                                  ),
                                  items: [
                                    for (final p in kPhotoStudioRenderProfiles)
                                      DropdownMenuItem<String>(
                                        value: p,
                                        child: Text(
                                          p,
                                          maxLines: 1,
                                          overflow: TextOverflow.ellipsis,
                                        ),
                                      ),
                                  ],
                                  onChanged: (p) {
                                    if (p != null) {
                                      ctrl.setRenderProfile(p);
                                    }
                                  },
                                ),
                              ),
                            ),
                          ),
                        ],
                      ),
                    ],
                  ),
                  const SizedBox(height: 12),
                  // Large physical-bezel e-paper canvas: OD-48 split curtain when
                  // split comparison is ON, OD-47 physical e-paper preview when OFF.
                  Expanded(
                    child: Center(
                      child: splitOn
                          ? Container(
                              key: const ValueKey(
                                'desktop_split_curtain_canvas',
                              ),
                              padding: const EdgeInsets.all(10),
                              decoration: BoxDecoration(
                                color: const Color(0xFFF4F1EA),
                                borderRadius: BorderRadius.circular(14),
                                border: Border.all(
                                  color: const Color(0xFFDDD6C9),
                                ),
                                boxShadow: [
                                  BoxShadow(
                                    color: StudioColors.charcoal.withValues(
                                      alpha: 0.14,
                                    ),
                                    blurRadius: 18,
                                    offset: const Offset(0, 8),
                                  ),
                                ],
                              ),
                              child: AspectRatio(
                                aspectRatio: panel.width / panel.height,
                                child: LayoutBuilder(
                                  builder: (context, constraints) {
                                    _lastViewportSize = constraints.biggest;
                                    return SplitCurtainViewport(
                                      controller: loupe,
                                      viewportSize: constraints.biggest,
                                    );
                                  },
                                ),
                              ),
                            )
                          : PhysicalEpaperPreview(
                              key: const ValueKey(
                                'desktop_physical_epaper_canvas',
                              ),
                              image: loupe.ditheredImage,
                              panelWidth: panel.width,
                              panelHeight: panel.height,
                              colorSchemeWire: ctrl.palette.colorSchemeWire,
                              algorithmLabel:
                                  ctrl.selectedAlgorithmSpec.shortName,
                              paletteLabel: ctrl.palette.shortLabel,
                              waveform: EpaperRefreshWaveform.forScheme(
                                ctrl.palette.colorSchemeWire,
                                'full',
                              ),
                              preferFallback: widget.preferFallbackPreview,
                              maxHeight: 460,
                              showCaption: false,
                            ),
                    ),
                  ),
                  const SizedBox(height: 12),
                  // Bottom metadata strip.
                  Container(
                    key: const ValueKey('desktop_preview_metadata_strip'),
                    padding: const EdgeInsets.symmetric(
                      horizontal: 12,
                      vertical: 8,
                    ),
                    decoration: BoxDecoration(
                      color: StudioColors.canvas,
                      borderRadius: BorderRadius.circular(8),
                      border: Border.all(color: StudioColors.hairline),
                    ),
                    child: Row(
                      children: [
                        Expanded(
                          child: Text(
                            'Size: ${panel.width}×${panel.height} px · '
                            'Dither: ${ctrl.selectedAlgorithmSpec.shortName} · '
                            'Panel Color: ${ctrl.palette.shortLabel} · '
                            'Estimated Refresh: ${ctrl.palette.estimatedRefresh}',
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            textAlign: TextAlign.center,
                            style: const TextStyle(
                              fontSize: 11.5,
                              color: StudioColors.mutedInk,
                              fontFeatures: [ui.FontFeature.tabularFigures()],
                            ),
                          ),
                        ),
                        if (loupe.previewBusy) ...[
                          const SizedBox(width: 8),
                          const SizedBox(
                            width: 12,
                            height: 12,
                            child: CircularProgressIndicator(
                              strokeWidth: 1.8,
                              color: StudioColors.terracotta,
                            ),
                          ),
                        ],
                      ],
                    ),
                  ),
                ],
              ),
            ),
          ),
        ),
      ],
    );
  }
}

