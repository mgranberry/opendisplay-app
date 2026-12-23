part of 'photo_studio_workbench.dart';

class _DesktopRightExplorerColumn extends StatelessWidget {
  const _DesktopRightExplorerColumn({required this.controller});

  final PhotoStudioController controller;

  @override
  Widget build(BuildContext context) {
    final panel = controller.selectedPanel;
    final dexcom = kMockMirrorFixtures.first;

    return Column(
      key: const ValueKey('desktop_right_column'),
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        const _ColumnHeading('Dithering Algorithm & Preset Explorer'),
        Expanded(
          child: SingleChildScrollView(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                StudioCardSection(
                  title: 'Dithering Engines & Kernels',
                  padding: const EdgeInsets.all(12),
                  child: Column(
                    children: [
                      for (final spec in kPhotoStudioAlgorithmCards) ...[
                        _AlgorithmExplorerCardItem(
                          key: ValueKey('algo_card_${spec.id}'),
                          spec: spec,
                          selected: controller.selectedAlgorithm == spec.id,
                          thumbnail: controller.algorithmThumbnail(spec.id),
                          onTap: () =>
                              unawaited(controller.setAlgorithm(spec.id)),
                        ),
                        if (spec != kPhotoStudioAlgorithmCards.last)
                          const SizedBox(height: 8),
                      ],
                    ],
                  ),
                ),
                const SizedBox(height: 12),
                // Collapsible Deep Notification & Widget Overlay section.
                Card(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.stretch,
                    children: [
                      InkWell(
                        key: const ValueKey('desktop_overlay_collapse_toggle'),
                        borderRadius: BorderRadius.circular(StudioRadii.card),
                        onTap: () => controller.setOverlaySectionExpanded(
                          !controller.overlaySectionExpanded,
                        ),
                        child: Padding(
                          padding: const EdgeInsets.symmetric(
                            horizontal: 12,
                            vertical: 10,
                          ),
                          child: Row(
                            children: [
                              const Expanded(
                                child: Text(
                                  'Deep Notification & Widget Overlay',
                                  maxLines: 1,
                                  overflow: TextOverflow.ellipsis,
                                  style: TextStyle(
                                    fontSize: 13,
                                    fontWeight: FontWeight.w600,
                                    color: StudioColors.charcoal,
                                  ),
                                ),
                              ),
                              Icon(
                                controller.overlaySectionExpanded
                                    ? Icons.keyboard_arrow_up_rounded
                                    : Icons.keyboard_arrow_down_rounded,
                                size: 18,
                                color: StudioColors.mutedInk,
                              ),
                            ],
                          ),
                        ),
                      ),
                      if (controller.overlaySectionExpanded)
                        Padding(
                          padding: const EdgeInsets.fromLTRB(12, 0, 12, 12),
                          child: Column(
                            crossAxisAlignment: CrossAxisAlignment.stretch,
                            children: [
                              Row(
                                children: [
                                  const Expanded(
                                    child: Text(
                                      'Overlay Notification Header',
                                      style: TextStyle(
                                        fontSize: 12.5,
                                        color: StudioColors.charcoal,
                                      ),
                                    ),
                                  ),
                                  Transform.scale(
                                    scale: 0.82,
                                    child: Switch(
                                      key: const ValueKey(
                                        'desktop_overlay_header_switch',
                                      ),
                                      value: controller.overlayHeaderEnabled,
                                      onChanged:
                                          controller.setOverlayHeaderEnabled,
                                    ),
                                  ),
                                ],
                              ),
                              const SizedBox(height: 6),
                              Container(
                                padding: const EdgeInsets.all(10),
                                decoration: BoxDecoration(
                                  color: StudioColors.canvas,
                                  borderRadius: BorderRadius.circular(10),
                                  border: Border.all(
                                    color: controller.overlayHeaderEnabled
                                        ? StudioColors.terracotta
                                        : StudioColors.hairline,
                                  ),
                                ),
                                child: Row(
                                  children: [
                                    Expanded(
                                      child: Column(
                                        crossAxisAlignment:
                                            CrossAxisAlignment.start,
                                        children: [
                                          Text(
                                            '${dexcom.title} (${dexcom.headline} + Chart)',
                                            maxLines: 1,
                                            overflow: TextOverflow.ellipsis,
                                            style: const TextStyle(
                                              fontSize: 12,
                                              fontWeight: FontWeight.w600,
                                              color: StudioColors.charcoal,
                                            ),
                                          ),
                                          const SizedBox(height: 2),
                                          const Text(
                                            'Ready to composite into top corner',
                                            style: TextStyle(
                                              fontSize: 11,
                                              color: StudioColors.mutedInk,
                                            ),
                                          ),
                                        ],
                                      ),
                                    ),
                                    const SizedBox(width: 8),
                                    const Icon(
                                      Icons.show_chart_rounded,
                                      size: 20,
                                      color: StudioColors.terracotta,
                                    ),
                                  ],
                                ),
                              ),
                            ],
                          ),
                        ),
                    ],
                  ),
                ),
              ],
            ),
          ),
        ),
        const SizedBox(height: 10),
        // Sticky bottom footer matching desktop mockup.
        Card(
          key: const ValueKey('desktop_sticky_footer'),
          child: Padding(
            padding: const EdgeInsets.all(12),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                Text(
                  controller.sendError ??
                      controller.lastSendSummary ??
                      'Ready to update ${panel.name} · ${panel.batteryPct}% Battery',
                  key: const ValueKey('desktop_footer_status'),
                  textAlign: TextAlign.center,
                  maxLines: 2,
                  overflow: TextOverflow.ellipsis,
                  style: TextStyle(
                    fontSize: 11.5,
                    fontWeight: FontWeight.w500,
                    color: controller.sendError != null
                        ? StudioColors.crimsonAccent
                        : controller.lastSendSummary != null
                        ? StudioColors.sageSuccess
                        : StudioColors.mutedInk,
                  ),
                ),
                const SizedBox(height: 8),
                SizedBox(
                  width: double.infinity,
                  child: FilledButton(
                    key: const ValueKey('desktop_send_ble_cta'),
                    onPressed: controller.isSending
                        ? null
                        : () => unawaited(controller.sendToTag()),
                    style: FilledButton.styleFrom(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 12,
                        vertical: 13,
                      ),
                    ),
                    child: Row(
                      mainAxisAlignment: MainAxisAlignment.center,
                      children: [
                        if (controller.isSending)
                          const SizedBox(
                            width: 16,
                            height: 16,
                            child: CircularProgressIndicator(
                              strokeWidth: 2,
                              color: Colors.white,
                            ),
                          )
                        else
                          const Icon(
                            Icons.bluetooth_connected_rounded,
                            size: 18,
                          ),
                        const SizedBox(width: 8),
                        const Flexible(
                          child: Text(
                            'Send to Connected Tag (BLE)',
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                          ),
                        ),
                      ],
                    ),
                  ),
                ),
                const SizedBox(height: 8),
                SizedBox(
                  width: double.infinity,
                  child: OutlinedButton(
                    key: const ValueKey('desktop_save_preset_cta'),
                    onPressed: () => unawaited(controller.savePreset()),
                    child: Text(
                      controller.lastPresetSaved != null
                          ? "Saved '${controller.lastPresetSaved}'"
                          : "Save Preset as '${controller.defaultPresetName}'",
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                    ),
                  ),
                ),
              ],
            ),
          ),
        ),
      ],
    );
  }
}

class _AlgorithmExplorerCardItem extends StatelessWidget {
  const _AlgorithmExplorerCardItem({
    super.key,
    required this.spec,
    required this.selected,
    required this.thumbnail,
    required this.onTap,
  });

  final PhotoStudioAlgorithmCardSpec spec;
  final bool selected;
  final ui.Image? thumbnail;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return Material(
      color: selected ? StudioColors.terracottaSoft : StudioColors.surfaceCard,
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(StudioRadii.control),
        side: BorderSide(
          color: selected ? StudioColors.terracotta : StudioColors.hairline,
          width: selected ? 1.5 : 1.0,
        ),
      ),
      child: InkWell(
        borderRadius: BorderRadius.circular(StudioRadii.control),
        onTap: onTap,
        child: Padding(
          padding: const EdgeInsets.all(9),
          child: Row(
            children: [
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      spec.title,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                        fontSize: 12.5,
                        fontWeight: selected
                            ? FontWeight.w700
                            : FontWeight.w600,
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
                key: ValueKey('algo_thumb_${spec.id}'),
                width: 56,
                height: 42,
                decoration: BoxDecoration(
                  color: StudioColors.epaperSubstrate,
                  borderRadius: BorderRadius.circular(6),
                  border: Border.all(
                    color: selected
                        ? StudioColors.terracotta
                        : StudioColors.hairline,
                  ),
                ),
                clipBehavior: Clip.antiAlias,
                child: thumbnail != null
                    ? RawImage(
                        image: thumbnail,
                        fit: BoxFit.cover,
                        filterQuality: FilterQuality.none,
                      )
                    : const Center(
                        child: Icon(
                          Icons.grain_rounded,
                          size: 16,
                          color: StudioColors.mutedInk,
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

