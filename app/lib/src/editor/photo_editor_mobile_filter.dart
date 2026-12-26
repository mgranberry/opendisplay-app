// ignore_for_file: deprecated_member_use
part of 'photo_editor_mobile.dart';

extension _PhotoEditorMobileFilterStep on _PhotoEditorMobileFlowState {
  Widget _buildStep2EpaperFilter(BuildContext context) {
    final panel = _c.selectedPanel;
    final paletteOpt = EditorColorPaletteOption.fromColorSchemeWire(
      _c.effectiveColorSchemeWire,
    );
    final patternOpt = MobileDitherPatternOption.fromAlgorithm(
      _c.ditherMethodId,
    );
    final isMono = _c.isEffectiveMonochrome;

    return ListView(
      key: const ValueKey('mobile_step2_epaper_filter'),
      padding: const EdgeInsets.fromLTRB(14, 12, 14, 16),
      children: [
        Card(
          child: Padding(
            padding: const EdgeInsets.all(12),
            child: Column(
              children: [
                PhysicalEpaperPreview(
                  key: const ValueKey('mobile_physical_epaper_preview'),
                  image: _c.previewImage,
                  panelWidth: panel.width,
                  panelHeight: panel.height,
                  colorSchemeWire: _c.effectiveColorSchemeWire,
                  algorithmLabel: friendlyDitherMethodLabel(_c.ditherMethodId),
                  paletteLabel: _c.paletteId ?? _c.effectiveSchemeLabel,
                  waveform: EpaperRefreshWaveform.forScheme(
                    _c.effectiveColorSchemeWire,
                    _c.effectiveRefreshMode,
                  ),
                  isRefreshing: _c.isRendering,
                  preferFallback: true,
                  maxHeight: 196,
                  emptyText: _c.hasPhoto
                      ? 'Rendering e-paper simulation…'
                      : 'Pick a photo in Step 1 to simulate e-paper',
                  errorText: _c.renderError,
                ),
                if (_c.elapsedMs != null) ...[
                  const SizedBox(height: 6),
                  Text(
                    '${_c.elapsedMs} ms · ${_c.paletteId ?? _c.effectiveSchemeLabel}',
                    style: const TextStyle(
                      fontSize: 11,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                ],
              ],
            ),
          ),
        ),
        const SizedBox(height: 12),
        StudioCardSection(
          title: 'Display Options',
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              const Text(
                'Panel Type',
                style: TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.mutedInk,
                ),
              ),
              const SizedBox(height: 6),
              DropdownButtonFormField<String>(
                key: const ValueKey('mobile_panel_type_dropdown'),
                value: panel.id,
                isExpanded: true,
                items: [
                  for (final p in _c.panels)
                    DropdownMenuItem<String>(
                      value: p.id,
                      child: Text(
                        '${p.name} (${p.width}×${p.height} · ${p.schemeLabel})',
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(fontSize: 12.5),
                      ),
                    ),
                ],
                onChanged: (nextId) {
                  if (nextId != null) unawaited(_c.selectPanel(nextId));
                },
              ),
              const SizedBox(height: 12),
              const Text(
                'Color Palette',
                style: TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.mutedInk,
                ),
              ),
              const SizedBox(height: 6),
              StudioSegmentedPill<EditorColorPaletteOption>(
                key: const ValueKey('mobile_color_palette_pills'),
                options: [
                  for (final opt in EditorColorPaletteOption.values)
                    (value: opt, label: opt.label),
                ],
                selected: paletteOpt,
                onChanged: (opt) => unawaited(
                  _c.setColorSchemeOverride(opt.colorSchemeWire),
                ),
              ),
              if (_c.presets.isNotEmpty) ...[
                const SizedBox(height: 12),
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
              _KeyedLabeledSlider(
                sliderKey: const ValueKey('tone_contrast_slider'),
                label: 'Contrast',
                valueLabel: '${((_c.contrast / 2.0) * 100).round()}%',
                value: _c.contrast,
                min: 0.5,
                max: 2.0,
                onChanged: (v) => unawaited(_c.setTone(contrast: v)),
              ),
              _KeyedLabeledSlider(
                sliderKey: const ValueKey('tone_exposure_slider'),
                label: 'Lightness',
                valueLabel: '${((_c.exposure / 1.8) * 100).round()}%',
                value: _c.exposure,
                min: 0.5,
                max: 1.8,
                onChanged: (v) => unawaited(_c.setTone(exposure: v)),
              ),
              _KeyedLabeledSlider(
                sliderKey: const ValueKey('tone_sharpen_slider'),
                label: 'Detail Sharpening',
                valueLabel: '${((_c.sharpen / 2.0) * 100).round()}%',
                value: _c.sharpen,
                min: 0.0,
                max: 2.0,
                onChanged: (v) => unawaited(_c.setTone(sharpen: v)),
              ),
              const SizedBox(height: 8),
              const Text(
                'Dither Pattern',
                style: TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.mutedInk,
                ),
              ),
              const SizedBox(height: 6),
              StudioSegmentedPill<MobileDitherPatternOption>(
                key: const ValueKey('mobile_dither_pattern_pills'),
                options: [
                  for (final opt in MobileDitherPatternOption.values)
                    (value: opt, label: opt.label),
                ],
                selected: patternOpt,
                onChanged: (opt) =>
                    unawaited(_c.selectDitherMethod(opt.algorithmId)),
              ),
              const SizedBox(height: 8),
              InkWell(
                key: const ValueKey('mobile_fine_controls_toggle'),
                onTap: _toggleFineToneExpanded,
                borderRadius: BorderRadius.circular(8),
                child: Padding(
                  padding: const EdgeInsets.symmetric(vertical: 6),
                  child: Row(
                    children: [
                      const Expanded(
                        child: Text(
                          'Fine Tone, Kernels & Matte',
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: TextStyle(
                            fontSize: 12.5,
                            fontWeight: FontWeight.w600,
                            color: StudioColors.terracotta,
                          ),
                        ),
                      ),
                      Icon(
                        _fineToneExpanded
                            ? Icons.expand_less_rounded
                            : Icons.expand_more_rounded,
                        size: 18,
                        color: StudioColors.terracotta,
                      ),
                    ],
                  ),
                ),
              ),
              if (_fineToneExpanded) ...[
                _KeyedLabeledSlider(
                  sliderKey: const ValueKey('tone_shadow_boost_slider'),
                  label: 'Shadows',
                  valueLabel: _c.shadowBoost.toStringAsFixed(2),
                  value: _c.shadowBoost,
                  min: -1.0,
                  max: 1.0,
                  onChanged: (v) => unawaited(_c.setTone(shadowBoost: v)),
                ),
                _KeyedLabeledSlider(
                  sliderKey: const ValueKey('tone_highlight_compress_slider'),
                  label: 'Highlights',
                  valueLabel: _c.highlightCompress.toStringAsFixed(2),
                  value: _c.highlightCompress,
                  min: 0.0,
                  max: 1.0,
                  onChanged: (v) =>
                      unawaited(_c.setTone(highlightCompress: v)),
                ),
                _KeyedLabeledSlider(
                  sliderKey: const ValueKey('tone_gamma_slider'),
                  label: 'Gamma',
                  valueLabel: _c.gamma.toStringAsFixed(2),
                  value: _c.gamma,
                  min: 0.5,
                  max: 2.2,
                  onChanged: (v) => unawaited(_c.setTone(gamma: v)),
                ),
                if (!isMono)
                  _KeyedLabeledSlider(
                    sliderKey: const ValueKey('tone_vibrance_slider'),
                    label: 'Vibrance',
                    valueLabel: _c.vibrance.toStringAsFixed(2),
                    value: _c.vibrance,
                    min: -1.0,
                    max: 1.5,
                    onChanged: (v) => unawaited(_c.setTone(vibrance: v)),
                  ),
                const SizedBox(height: 6),
                Wrap(
                  spacing: 6,
                  runSpacing: 6,
                  children: [
                    for (final alg in kStandardDitherMethods)
                      ChoiceChip(
                        key: ValueKey('dither_std_${alg.id}'),
                        label: Text(alg.name),
                        selected: _c.ditherMethodId == alg.id,
                        onSelected: (_) =>
                            unawaited(_c.selectDitherMethod(alg.id)),
                      ),
                  ],
                ),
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
                  value: _c.refineDithering,
                  onChanged: (v) =>
                      unawaited(_c.setDbs(enabled: v, immediate: true)),
                ),
                _KeyedLabeledSlider(
                  sliderKey: const ValueKey('dither_matte_slider'),
                  label: 'Gallery Matte',
                  valueLabel: '${_c.mattePx} px',
                  value: _c.mattePx.toDouble(),
                  min: 0,
                  max: 48,
                  divisions: 24,
                  onChanged: (v) => unawaited(_c.setMattePx(v.round())),
                ),
              ],
            ],
          ),
        ),
      ],
    );
  }
}

class _KeyedLabeledSlider extends StatelessWidget {
  const _KeyedLabeledSlider({
    required this.sliderKey,
    required this.label,
    required this.valueLabel,
    required this.value,
    required this.min,
    required this.max,
    this.divisions,
    required this.onChanged,
  });

  final Key sliderKey;
  final String label;
  final String valueLabel;
  final double value;
  final double min;
  final double max;
  final int? divisions;
  final ValueChanged<double> onChanged;

  @override
  Widget build(BuildContext context) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Row(
          children: [
            Expanded(
              child: Text(
                label,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  fontSize: 12.5,
                  fontWeight: FontWeight.w500,
                  color: StudioColors.charcoal,
                ),
              ),
            ),
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 2),
              decoration: BoxDecoration(
                color: StudioColors.canvas,
                borderRadius: BorderRadius.circular(6),
                border: Border.all(color: StudioColors.hairline),
              ),
              child: Text(
                valueLabel,
                style: const TextStyle(
                  fontSize: 11.5,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.charcoal,
                ),
              ),
            ),
          ],
        ),
        Slider(
          key: sliderKey,
          value: value.clamp(min, max),
          min: min,
          max: max,
          divisions: divisions,
          onChanged: onChanged,
        ),
      ],
    );
  }
}
