// ignore_for_file: deprecated_member_use
part of 'photo_editor_mobile.dart';

extension _PhotoEditorMobileTuneTabs on _PhotoEditorMobileFlowState {
  Widget _buildStyleTuneTab(BuildContext context) {
    final paletteOpt = EditorColorPaletteOption.fromColorSchemeWire(
      _c.effectiveColorSchemeWire,
    );
    final patternOpt = MobileDitherPatternOption.fromAlgorithm(
      _c.ditherMethodId,
    );

    return Column(
      key: const ValueKey('mobile_tune_tab_style'),
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        if (_c.presets.isNotEmpty) ...[
          const Text(
            'Look & Tone Preset',
            style: TextStyle(
              fontSize: 12,
              fontWeight: FontWeight.w600,
              color: StudioColors.mutedInk,
            ),
          ),
          const SizedBox(height: 6),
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
          const SizedBox(height: 12),
        ],
        const Text(
          'Dither Style',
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
          onChanged: (opt) => unawaited(_c.selectDitherMethod(opt.algorithmId)),
        ),
        if (_c.selectedPanel.deviceKey == null) ...[
          const SizedBox(height: 12),
          const Text(
            'Preview Palette (Offline)',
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
            onChanged: (opt) =>
                unawaited(_c.setColorSchemeOverride(opt.colorSchemeWire)),
          ),
        ],
        const SizedBox(height: 10),
        InkWell(
          key: const ValueKey('mobile_fine_controls_toggle'),
          onTap: _toggleAdvancedDither,
          borderRadius: BorderRadius.circular(8),
          child: Padding(
            padding: const EdgeInsets.symmetric(vertical: 6),
            child: Row(
              children: [
                const Expanded(
                  child: Text(
                    'Dither Engines, DBS & Matte',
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
                  _advancedDitherExpanded
                      ? Icons.expand_less_rounded
                      : Icons.expand_more_rounded,
                  size: 18,
                  color: StudioColors.terracotta,
                ),
              ],
            ),
          ),
        ),
        if (_advancedDitherExpanded) ...[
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
                  onSelected: (_) => unawaited(_c.selectDitherMethod(alg.id)),
                ),
            ],
          ),
          SwitchListTile(
            key: const ValueKey('dither_dbs_toggle'),
            contentPadding: EdgeInsets.zero,
            dense: true,
            title: const Text(
              'DBS Refine',
              style: TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600),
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
        ],
      ],
    );
  }

  Widget _buildCropTuneTab(BuildContext context) {
    final is4x3 = _c.aspectPreset == '4:3';
    return Column(
      key: const ValueKey('mobile_tune_tab_crop'),
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Row(
          crossAxisAlignment: CrossAxisAlignment.center,
          children: [
            Expanded(
              child: Column(
                children: [
                  _FramingGridCard(
                    key: const ValueKey('crop_rotate_180'),
                    icon: Icons.screen_rotation_alt_rounded,
                    label: 'Rotate 180°',
                    active: _c.rotationDeg == 180,
                    onTap: () => unawaited(
                      _c.setGeometry(rotationDeg: (_c.rotationDeg + 180) % 360),
                    ),
                  ),
                  const SizedBox(height: 8),
                  _FramingGridCard(
                    key: const ValueKey('mobile_crop_4x3_button'),
                    icon: Icons.crop_rounded,
                    label: 'Crop 4:3',
                    active: is4x3,
                    onTap: () => unawaited(
                      _c.setGeometry(aspectPreset: is4x3 ? 'panel' : '4:3'),
                    ),
                  ),
                ],
              ),
            ),
            Padding(
              padding: const EdgeInsets.symmetric(horizontal: 8),
              child: (ModalRoute.of(context)?.isCurrent ?? true)
                  ? RadialRotationDial(
                      size: 108,
                      angleDeg: _c.userRotationDeg,
                      onChanged: (deg) => unawaited(
                        _c.setGeometry(userRotationDeg: deg, immediate: false),
                      ),
                    )
                  : const SizedBox.square(dimension: 108),
            ),
            Expanded(
              child: Column(
                children: [
                  _FramingGridCard(
                    key: const ValueKey('crop_flip_h'),
                    icon: Icons.flip_rounded,
                    label: 'Flip H',
                    active: _c.flipHorizontal,
                    onTap: () => unawaited(
                      _c.setGeometry(flipHorizontal: !_c.flipHorizontal),
                    ),
                  ),
                  const SizedBox(height: 8),
                  _FramingGridCard(
                    key: const ValueKey('crop_flip_v'),
                    icon: Icons.flip_camera_android_rounded,
                    label: 'Flip V',
                    active: _c.flipVertical,
                    onTap: () => unawaited(
                      _c.setGeometry(flipVertical: !_c.flipVertical),
                    ),
                  ),
                ],
              ),
            ),
          ],
        ),
        const SizedBox(height: 10),
        Wrap(
          spacing: 6,
          runSpacing: 6,
          children: [
            ChoiceChip(
              key: const ValueKey('crop_fit_cover'),
              label: const Text('Fill'),
              selected: _c.fitMode == 'cover',
              onSelected: (_) => unawaited(_c.setGeometry(fitMode: 'cover')),
            ),
            ActionChip(
              key: const ValueKey('crop_open_interactive_sheet'),
              avatar: const Icon(Icons.crop_rotate_rounded, size: 14),
              label: const Text('Freeform Crop'),
              onPressed: _c.hasPhoto
                  ? () => unawaited(openInteractiveSmartCropRoute(context, _c))
                  : null,
            ),
            ActionChip(
              key: const ValueKey('crop_reset_button'),
              label: const Text('Reset Framing'),
              onPressed: () => unawaited(_c.resetGeometry()),
            ),
          ],
        ),
        const SizedBox(height: 8),
        StudioLabeledSlider(
          sliderKey: const ValueKey('crop_straighten_slider'),
          label: 'Straighten',
          valueLabel: '${_c.userRotationDeg.toStringAsFixed(1)}°',
          value: _c.userRotationDeg.clamp(-45.0, 45.0),
          min: -45.0,
          max: 45.0,
          onChanged: (v) =>
              unawaited(_c.setGeometry(userRotationDeg: v, immediate: false)),
        ),
      ],
    );
  }

  Widget _buildToneTuneTab(BuildContext context) {
    final isMono = _c.isEffectiveMonochrome;
    return Column(
      key: const ValueKey('mobile_tune_tab_tone'),
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        SwitchListTile(
          key: const ValueKey('tone_auto_contrast_switch'),
          contentPadding: EdgeInsets.zero,
          dense: true,
          visualDensity: VisualDensity.compact,
          title: const Text(
            'Auto Contrast',
            style: TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600),
          ),
          subtitle: const Text(
            'Turns off automatically when you adjust tone sliders',
            style: TextStyle(fontSize: 11, color: StudioColors.mutedInk),
          ),
          value: _c.autoContrast,
          onChanged: (v) => unawaited(_c.setTone(autoContrast: v)),
        ),
        StudioLabeledSlider(
          sliderKey: const ValueKey('tone_contrast_slider'),
          label: 'Contrast',
          valueLabel: '${((_c.contrast / 2.0) * 100).round()}%',
          value: _c.contrast,
          min: 0.5,
          max: 2.0,
          onChanged: (v) => unawaited(_c.setTone(contrast: v)),
        ),
        StudioLabeledSlider(
          sliderKey: const ValueKey('tone_exposure_slider'),
          label: 'Lightness',
          valueLabel: '${((_c.exposure / 1.8) * 100).round()}%',
          value: _c.exposure,
          min: 0.5,
          max: 1.8,
          onChanged: (v) => unawaited(_c.setTone(exposure: v)),
        ),
        StudioLabeledSlider(
          sliderKey: const ValueKey('tone_sharpen_slider'),
          label: 'Detail Sharpening',
          valueLabel: '${((_c.sharpen / 2.0) * 100).round()}%',
          value: _c.sharpen,
          min: 0.0,
          max: 2.0,
          onChanged: (v) => unawaited(_c.setTone(sharpen: v)),
        ),
        StudioLabeledSlider(
          sliderKey: const ValueKey('tone_shadow_boost_slider'),
          label: 'Shadows',
          valueLabel: _c.shadowBoost.toStringAsFixed(2),
          value: _c.shadowBoost,
          min: -1.0,
          max: 1.0,
          onChanged: (v) => unawaited(_c.setTone(shadowBoost: v)),
        ),
        StudioLabeledSlider(
          sliderKey: const ValueKey('tone_highlight_compress_slider'),
          label: 'Highlights',
          valueLabel: _c.highlightCompress.toStringAsFixed(2),
          value: _c.highlightCompress,
          min: 0.0,
          max: 1.0,
          onChanged: (v) => unawaited(_c.setTone(highlightCompress: v)),
        ),
        StudioLabeledSlider(
          sliderKey: const ValueKey('tone_gamma_slider'),
          label: 'Gamma',
          valueLabel: _c.gamma.toStringAsFixed(2),
          value: _c.gamma,
          min: 0.5,
          max: 2.2,
          onChanged: (v) => unawaited(_c.setTone(gamma: v)),
        ),
        if (!isMono)
          StudioLabeledSlider(
            sliderKey: const ValueKey('tone_vibrance_slider'),
            label: 'Vibrance',
            valueLabel: _c.vibrance.toStringAsFixed(2),
            value: _c.vibrance,
            min: -1.0,
            max: 1.5,
            onChanged: (v) => unawaited(_c.setTone(vibrance: v)),
          ),
      ],
    );
  }
}
