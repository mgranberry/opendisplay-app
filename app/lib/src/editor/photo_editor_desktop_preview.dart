// ignore_for_file: deprecated_member_use
part of 'photo_editor_desktop.dart';

extension _PhotoEditorDesktopPreviewColumn
    on _PhotoEditorDesktopWorkbenchState {
  Widget _buildCenterPreviewColumn(BuildContext context) {
    final panel = _c.selectedPanel;
    final refreshEst = panel.estimatedRefreshLabel(
      overrideWire: _c.effectiveColorSchemeWire,
      refreshMode: _c.effectiveRefreshMode,
    );
    final ditherFriendly = friendlyDitherMethodLabel(_c.ditherMethodId);

    return Material(
      key: const ValueKey('desktop_col_preview'),
      color: StudioColors.canvas,
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Wrap(
              spacing: 10,
              runSpacing: 8,
              crossAxisAlignment: WrapCrossAlignment.center,
              alignment: WrapAlignment.spaceBetween,
              children: [
                const Text(
                  'Live E-Paper Simulated Preview',
                  style: TextStyle(
                    fontSize: 14,
                    fontWeight: FontWeight.w700,
                    color: StudioColors.charcoal,
                  ),
                ),
                Wrap(
                  spacing: 8,
                  runSpacing: 6,
                  crossAxisAlignment: WrapCrossAlignment.center,
                  children: [
                    DropdownButtonHideUnderline(
                      child: Container(
                        padding: const EdgeInsets.symmetric(horizontal: 8),
                        decoration: BoxDecoration(
                          color: StudioColors.surfaceCard,
                          borderRadius: BorderRadius.circular(8),
                          border: Border.all(color: StudioColors.hairline),
                        ),
                        child: DropdownButton<bool>(
                          key: const ValueKey('desktop_zoom_dropdown'),
                          value: _c.zoom1to1,
                          isDense: true,
                          style: const TextStyle(
                            fontSize: 12,
                            color: StudioColors.charcoal,
                          ),
                          items: const [
                            DropdownMenuItem(
                              value: false,
                              child: Text('100% (Fit)'),
                            ),
                            DropdownMenuItem(
                              value: true,
                              child: Text('1:1 Pixel'),
                            ),
                          ],
                          onChanged: (v) {
                            if (v != null) _c.setZoom1to1(v);
                          },
                        ),
                      ),
                    ),
                    Row(
                      mainAxisSize: MainAxisSize.min,
                      children: [
                        Switch(
                          key: const ValueKey('desktop_split_switch'),
                          value: _c.splitEnabled,
                          onChanged: _c.setSplitEnabled,
                        ),
                        const Flexible(
                          child: Text(
                            'Split Comparison View',
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: TextStyle(
                              fontSize: 11.5,
                              fontWeight: FontWeight.w600,
                              color: StudioColors.charcoal,
                            ),
                          ),
                        ),
                      ],
                    ),
                    ConstrainedBox(
                      constraints: const BoxConstraints(maxWidth: 210),
                      child: DropdownButtonHideUnderline(
                        child: Container(
                          padding: const EdgeInsets.symmetric(horizontal: 8),
                          decoration: BoxDecoration(
                            color: StudioColors.surfaceCard,
                            borderRadius: BorderRadius.circular(8),
                            border: Border.all(color: StudioColors.hairline),
                          ),
                          child: DropdownButton<String>(
                            key: const ValueKey(
                              'desktop_render_profile_dropdown',
                            ),
                            value: panel.id,
                            isExpanded: true,
                            isDense: true,
                            style: const TextStyle(
                              fontSize: 11.5,
                              color: StudioColors.charcoal,
                            ),
                            items: [
                              for (final p in _c.panels)
                                DropdownMenuItem<String>(
                                  value: p.id,
                                  child: Text(
                                    p.renderProfileLabel(),
                                    maxLines: 1,
                                    overflow: TextOverflow.ellipsis,
                                  ),
                                ),
                            ],
                            onChanged: (nextId) {
                              if (nextId != null) {
                                unawaited(_c.selectPanel(nextId));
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
            Expanded(
              child: Container(
                decoration: BoxDecoration(
                  color: StudioColors.surfaceCard,
                  borderRadius: BorderRadius.circular(14),
                  border: Border.all(color: StudioColors.hairline),
                ),
                padding: const EdgeInsets.all(16),
                child: Stack(
                  fit: StackFit.expand,
                  children: [
                    Center(child: _buildCenterCanvasContent(panel)),
                    if (_c.overlayHeaderEnabled)
                      Positioned(
                        top: 10,
                        right: 10,
                        left: 10,
                        child: Align(
                          alignment: Alignment.topRight,
                          child: Container(
                            key: const ValueKey('desktop_overlay_canvas_badge'),
                            padding: const EdgeInsets.symmetric(
                              horizontal: 10,
                              vertical: 6,
                            ),
                            decoration: BoxDecoration(
                              color: StudioColors.surfaceCard.withValues(
                                alpha: 0.94,
                              ),
                              borderRadius: BorderRadius.circular(10),
                              border: Border.all(
                                color: StudioColors.terracotta,
                              ),
                            ),
                            child: const Row(
                              mainAxisSize: MainAxisSize.min,
                              children: [
                                Icon(
                                  Icons.notifications_active_outlined,
                                  size: 14,
                                  color: StudioColors.terracotta,
                                ),
                                SizedBox(width: 6),
                                Flexible(
                                  child: Text(
                                    'Header Overlay Preview Active',
                                    maxLines: 1,
                                    overflow: TextOverflow.ellipsis,
                                    style: TextStyle(
                                      fontSize: 11,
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
            const SizedBox(height: 10),
            Container(
              key: const ValueKey('desktop_preview_metadata_strip'),
              padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
              decoration: BoxDecoration(
                color: StudioColors.surfaceCard,
                borderRadius: BorderRadius.circular(10),
                border: Border.all(color: StudioColors.hairline),
              ),
              child: Text(
                'Size: ${panel.width}×${panel.height} px · '
                'Dither: $ditherFriendly · '
                'Panel Color: ${_c.effectiveSchemeLabel} · '
                'Estimated Refresh: $refreshEst'
                '${_c.elapsedMs != null ? " · ${_c.elapsedMs}ms" : ""}',
                textAlign: TextAlign.center,
                maxLines: 2,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  fontSize: 11.5,
                  fontWeight: FontWeight.w500,
                  color: StudioColors.mutedInk,
                ),
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildCenterCanvasContent(EditorPanelTarget panel) {
    final preview = _c.previewImage;
    final source = _c.sourceImage;
    final aspect = (panel.width / math.max(1, panel.height)).clamp(0.45, 2.6);

    if (!_c.hasPhoto) {
      return PhysicalEpaperPreview(
        key: const ValueKey('desktop_physical_epaper_preview'),
        image: null,
        panelWidth: panel.width,
        panelHeight: panel.height,
        colorSchemeWire: _c.effectiveColorSchemeWire,
        preferFallback: true,
        maxHeight: 440,
        emptyText:
            'Import a photo on the left to preview live e-paper dithering',
      );
    }

    if (_c.splitEnabled && preview != null && source != null) {
      return AspectRatio(
        aspectRatio: aspect,
        child: LayoutBuilder(
          builder: (context, constraints) {
            final w = constraints.maxWidth;
            final splitX = (w * _c.curtainPosition).clamp(0.0, w);
            return GestureDetector(
              key: const ValueKey('desktop_split_curtain_viewport'),
              behavior: HitTestBehavior.opaque,
              onHorizontalDragUpdate: (d) {
                if (w > 0) _c.setCurtainPosition(d.localPosition.dx / w);
              },
              child: Container(
                decoration: BoxDecoration(
                  color: StudioColors.epaperSubstrate,
                  borderRadius: BorderRadius.circular(10),
                  border: Border.all(color: StudioColors.hairline, width: 1.5),
                ),
                clipBehavior: Clip.antiAlias,
                child: Stack(
                  fit: StackFit.expand,
                  children: [
                    RawImage(
                      image: preview,
                      fit: BoxFit.contain,
                      filterQuality: FilterQuality.none,
                    ),
                    ClipRect(
                      clipper: _DesktopSplitClipper(_c.curtainPosition),
                      child: RawImage(
                        image: source,
                        fit: BoxFit.contain,
                        filterQuality: FilterQuality.low,
                      ),
                    ),
                    Positioned(
                      left: splitX - 1,
                      top: 0,
                      bottom: 0,
                      child: Container(width: 2, color: Colors.white),
                    ),
                    Positioned(
                      left: (splitX - 14).clamp(0.0, math.max(0.0, w - 28)),
                      top: (constraints.maxHeight / 2) - 14,
                      child: Container(
                        width: 28,
                        height: 28,
                        decoration: BoxDecoration(
                          color: StudioColors.terracotta,
                          shape: BoxShape.circle,
                          border: Border.all(color: Colors.white, width: 1.5),
                        ),
                        child: const Icon(
                          Icons.compare_arrows_rounded,
                          size: 16,
                          color: Colors.white,
                        ),
                      ),
                    ),
                  ],
                ),
              ),
            );
          },
        ),
      );
    }

    if (_c.zoom1to1 && preview != null) {
      return InteractiveViewer(
        key: const ValueKey('editor_zoom_viewer'),
        minScale: 1.0,
        maxScale: 4.0,
        constrained: false,
        child: SizedBox(
          width: preview.width.toDouble(),
          height: preview.height.toDouble(),
          child: RawImage(
            image: preview,
            fit: BoxFit.none,
            filterQuality: FilterQuality.none,
          ),
        ),
      );
    }

    return PhysicalEpaperPreview(
      key: const ValueKey('desktop_physical_epaper_preview'),
      image: preview,
      panelWidth: panel.width,
      panelHeight: panel.height,
      colorSchemeWire: _c.effectiveColorSchemeWire,
      algorithmLabel: friendlyDitherMethodLabel(_c.ditherMethodId),
      paletteLabel: _c.paletteId ?? _c.effectiveSchemeLabel,
      waveform: EpaperRefreshWaveform.forScheme(
        _c.effectiveColorSchemeWire,
        _c.effectiveRefreshMode,
      ),
      isRefreshing: _c.isRendering || widget.isDeviceRefreshing,
      preferFallback: true,
      maxHeight: 460,
      errorText: _c.renderError,
    );
  }
}

class _DesktopSplitClipper extends CustomClipper<Rect> {
  const _DesktopSplitClipper(this.fraction);

  final double fraction;

  @override
  Rect getClip(Size size) =>
      Rect.fromLTWH(0, 0, size.width * fraction.clamp(0.0, 1.0), size.height);

  @override
  bool shouldReclip(covariant _DesktopSplitClipper oldClipper) =>
      oldClipper.fraction != fraction;
}
