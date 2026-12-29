// ignore_for_file: deprecated_member_use
part of 'photo_editor_desktop.dart';

extension _PhotoEditorDesktopExplorerColumn
    on _PhotoEditorDesktopWorkbenchState {
  Widget _buildRightExplorerColumn(BuildContext context) {
    final panel = _c.selectedPanel;
    final batterySuffix = panel.batteryPercent != null
        ? ' · ${panel.batteryPercent}% Battery'
        : (panel.deviceKey == null ? ' · Offline profile' : '');
    final routeSuffix = panel.routeLabel ?? 'BLE';

    return Material(
      key: const ValueKey('desktop_col_explorer'),
      color: StudioColors.canvas,
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Expanded(
            child: ListView(
              padding: const EdgeInsets.all(14),
              children: [
                const Text(
                  'Dithering Algorithm & Preset Explorer',
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: TextStyle(
                    fontSize: 14,
                    fontWeight: FontWeight.w700,
                    color: StudioColors.charcoal,
                  ),
                ),
                if (_c.presets.isNotEmpty) ...[
                  const SizedBox(height: 10),
                  Wrap(
                    spacing: 6,
                    runSpacing: 6,
                    children: [
                      for (final preset in _c.presets)
                        ChoiceChip(
                          key: ValueKey('tone_preset_${preset.id}'),
                          label: Text(preset.name),
                          selected: _c.activePresetId == preset.id,
                          onSelected: (_) => unawaited(_c.applyPreset(preset)),
                        ),
                    ],
                  ),
                ],
                const SizedBox(height: 12),
                const Text(
                  'Dithering Engines & Kernels',
                  style: TextStyle(
                    fontSize: 12,
                    fontWeight: FontWeight.w600,
                    color: StudioColors.mutedInk,
                  ),
                ),
                const SizedBox(height: 8),
                for (final card in kDesktopAlgorithmCards) ...[
                  _AlgorithmExplorerCard(
                    spec: card,
                    selected: _c.ditherMethodId == card.id,
                    thumbnail: _c.algorithmThumbnailFor(card.id),
                    hasThumbnailBytes: _c.hasAlgorithmThumbnail(card.id),
                    onTap: () => unawaited(_c.selectDitherMethod(card.id)),
                  ),
                  const SizedBox(height: 8),
                ],
                SwitchListTile(
                  key: const ValueKey('dither_dbs_toggle'),
                  contentPadding: EdgeInsets.zero,
                  dense: true,
                  title: const Text(
                    'DBS Refine',
                    style: TextStyle(
                      fontSize: 12.5,
                      fontWeight: FontWeight.w600,
                    ),
                  ),
                  subtitle: Text(
                    _c.refineDithering
                        ? '${_c.dbsPasses} perceptual passes'
                        : 'Fast single-pass preview',
                    style: const TextStyle(fontSize: 11),
                  ),
                  value: _c.refineDithering,
                  onChanged: (v) =>
                      unawaited(_c.setDbs(enabled: v, immediate: true)),
                ),
                StudioLabeledSlider(
                  sliderKey: const ValueKey('dither_matte_slider'),
                  label: 'Gallery Matte',
                  valueLabel: '${_c.mattePx} px',
                  value: _c.mattePx.toDouble(),
                  min: 0,
                  max: 48,
                  divisions: 24,
                  onChanged: (v) => unawaited(_c.setMattePx(v.round())),
                ),
                const SizedBox(height: 8),
                Card(
                  key: const ValueKey('desktop_overlay_section'),
                  child: Padding(
                    padding: const EdgeInsets.all(10),
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.stretch,
                      children: [
                        InkWell(
                          key: const ValueKey('desktop_overlay_expand_header'),
                          onTap: _toggleOverlaySectionOpen,
                          child: Row(
                            children: [
                              const Expanded(
                                child: Text(
                                  'Deep Notification & Widget Overlay',
                                  maxLines: 1,
                                  overflow: TextOverflow.ellipsis,
                                  style: TextStyle(
                                    fontSize: 12.5,
                                    fontWeight: FontWeight.w700,
                                    color: StudioColors.charcoal,
                                  ),
                                ),
                              ),
                              Icon(
                                _overlaySectionOpen
                                    ? Icons.expand_less_rounded
                                    : Icons.expand_more_rounded,
                                size: 18,
                                color: StudioColors.mutedInk,
                              ),
                            ],
                          ),
                        ),
                        if (_overlaySectionOpen) ...[
                          const SizedBox(height: 6),
                          Row(
                            children: [
                              const Expanded(
                                child: Text(
                                  'Overlay Notification Header',
                                  style: TextStyle(
                                    fontSize: 12,
                                    color: StudioColors.charcoal,
                                  ),
                                ),
                              ),
                              Switch(
                                key: const ValueKey(
                                  'desktop_overlay_header_switch',
                                ),
                                value: _c.overlayHeaderEnabled,
                                onChanged: _c.setOverlayHeaderEnabled,
                              ),
                            ],
                          ),
                          Container(
                            padding: const EdgeInsets.all(8),
                            decoration: BoxDecoration(
                              color: StudioColors.canvas,
                              borderRadius: BorderRadius.circular(8),
                              border: Border.all(color: StudioColors.hairline),
                            ),
                            child: const Row(
                              children: [
                                Icon(
                                  Icons.widgets_outlined,
                                  size: 16,
                                  color: StudioColors.terracotta,
                                ),
                                SizedBox(width: 8),
                                Expanded(
                                  child: Text(
                                    'Notification & Widget Header · Ready to composite into top corner',
                                    style: TextStyle(
                                      fontSize: 11,
                                      color: StudioColors.mutedInk,
                                    ),
                                  ),
                                ),
                              ],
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
          const Divider(height: 1),
          Container(
            color: StudioColors.surfaceCard,
            padding: const EdgeInsets.all(12),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                Text(
                  'Ready to update ${panel.name}$batterySuffix',
                  key: const ValueKey('desktop_footer_status'),
                  textAlign: TextAlign.center,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    fontSize: 11.5,
                    fontWeight: FontWeight.w500,
                    color: StudioColors.mutedInk,
                  ),
                ),
                if (_c.savedPresetMessage != null) ...[
                  const SizedBox(height: 4),
                  Text(
                    _c.savedPresetMessage!,
                    textAlign: TextAlign.center,
                    style: const TextStyle(
                      fontSize: 11,
                      fontWeight: FontWeight.w600,
                      color: StudioColors.sageSuccess,
                    ),
                  ),
                ],
                const SizedBox(height: 8),
                StudioSendActionStage(
                  buttonKey: const ValueKey('editor_send_button'),
                  snapshot: widget.transferSnapshot,
                  isLocalBusy: _c.isSending,
                  buttonLabel: 'Send to ${panel.name} ($routeSuffix)',
                  onSend: widget.canSend ? () => unawaited(_c.send()) : null,
                  onCancel: widget.onCancelUpload,
                  onDismiss: widget.onDismissReport,
                ),
                const SizedBox(height: 8),
                StudioSecondaryButton(
                  key: const ValueKey('desktop_save_preset_button'),
                  label: 'Save Preset',
                  icon: Icons.bookmark_border_rounded,
                  expand: true,
                  onPressed: () => unawaited(_c.savePreset()),
                ),
              ],
            ),
          ),
        ],
      ),
    );
  }
}

class _AlgorithmExplorerCard extends StatelessWidget {
  const _AlgorithmExplorerCard({
    required this.spec,
    required this.selected,
    required this.thumbnail,
    required this.hasThumbnailBytes,
    required this.onTap,
  });

  final DesktopAlgorithmCardSpec spec;
  final bool selected;
  final dynamic thumbnail;
  final bool hasThumbnailBytes;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      key: ValueKey('desktop_algo_card_${spec.id}'),
      onTap: onTap,
      borderRadius: BorderRadius.circular(12),
      child: Container(
        padding: const EdgeInsets.all(10),
        decoration: BoxDecoration(
          color: selected
              ? StudioColors.terracottaSoft
              : StudioColors.surfaceCard,
          borderRadius: BorderRadius.circular(12),
          border: Border.all(
            color: selected ? StudioColors.terracotta : StudioColors.hairline,
            width: selected ? 1.5 : 1.0,
          ),
        ),
        child: Row(
          children: [
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(
                    spec.title,
                    key: ValueKey('dither_std_${spec.id}'),
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(
                      fontSize: 12.5,
                      fontWeight: FontWeight.w700,
                      color: StudioColors.charcoal,
                    ),
                  ),
                  const SizedBox(height: 2),
                  Text(
                    spec.description,
                    maxLines: 2,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(
                      fontSize: 11,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                ],
              ),
            ),
            const SizedBox(width: 8),
            Container(
              key: ValueKey('desktop_algo_thumb_${spec.id}'),
              width: 52,
              height: 40,
              decoration: BoxDecoration(
                color: StudioColors.epaperSubstrate,
                borderRadius: BorderRadius.circular(6),
                border: Border.all(color: StudioColors.hairline),
              ),
              clipBehavior: Clip.antiAlias,
              child: thumbnail != null
                  ? RawImage(
                      image: thumbnail,
                      fit: BoxFit.cover,
                      filterQuality: FilterQuality.none,
                    )
                  : Icon(
                      hasThumbnailBytes
                          ? Icons.check_circle_outline
                          : Icons.grain_rounded,
                      size: 16,
                      color: selected
                          ? StudioColors.terracotta
                          : StudioColors.mutedInk,
                    ),
            ),
          ],
        ),
      ),
    );
  }
}
