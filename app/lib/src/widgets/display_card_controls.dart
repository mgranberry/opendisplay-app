part of 'display_studio_card.dart';

extension _DisplayCardControls on _DisplayStudioCardState {
  Widget _buildSelectedControls({
    required bool isColorPanel,
    required frb_ble.ProbedDisplayConfig? cfg,
  }) {
    return Padding(
      key: const ValueKey('selected_controls'),
      padding: const EdgeInsets.only(top: 14),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          if (widget.photoCount > 1 && !_controlsExpanded) ...[
            _buildSelectedPhotoStepper(),
            const SizedBox(height: 8),
          ],
          Row(
            children: [
              InkWell(
                key: ValueKey('display_adjust_button_${widget.tag.deviceKey}'),
                borderRadius: BorderRadius.circular(StudioRadii.pill),
                onTap: widget.onOpenEditor ?? _toggleControlsExpanded,
                child: Container(
                  padding: const EdgeInsets.symmetric(
                    horizontal: 14,
                    vertical: 10,
                  ),
                  decoration: BoxDecoration(
                    color: _controlsExpanded && widget.onOpenEditor == null
                        ? StudioColors.terracottaSoft
                        : StudioColors.pillSurface,
                    borderRadius: BorderRadius.circular(StudioRadii.pill),
                    border: Border.all(
                      color: _controlsExpanded && widget.onOpenEditor == null
                          ? StudioColors.terracotta.withValues(alpha: 0.4)
                          : StudioColors.hairline,
                    ),
                  ),
                  child: Row(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      Icon(
                        Icons.tune_rounded,
                        size: 17,
                        color: _controlsExpanded && widget.onOpenEditor == null
                            ? StudioColors.terracotta
                            : StudioColors.charcoal,
                      ),
                      const SizedBox(width: 6),
                      Text(
                        'Adjust',
                        style: TextStyle(
                          fontSize: 13,
                          fontWeight: FontWeight.w600,
                          color:
                              _controlsExpanded && widget.onOpenEditor == null
                              ? StudioColors.terracotta
                              : StudioColors.charcoal,
                        ),
                      ),
                      if (widget.onOpenEditor == null) ...[
                        const SizedBox(width: 4),
                        AnimatedRotation(
                          turns: _controlsExpanded ? 0.5 : 0.0,
                          duration: const Duration(milliseconds: 220),
                          curve: Curves.easeOutCubic,
                          child: Icon(
                            Icons.expand_more_rounded,
                            size: 18,
                            color: _controlsExpanded
                                ? StudioColors.terracotta
                                : StudioColors.charcoal,
                          ),
                        ),
                      ],
                    ],
                  ),
                ),
              ),
              if (widget.onOpenEditor != null) ...[
                const SizedBox(width: 6),
                IconButton(
                  key: ValueKey(
                    'display_more_controls_${widget.tag.deviceKey}',
                  ),
                  tooltip: 'More options',
                  visualDensity: VisualDensity.compact,
                  style: IconButton.styleFrom(
                    backgroundColor: _controlsExpanded
                        ? StudioColors.terracottaSoft
                        : StudioColors.pillSurface,
                    side: BorderSide(
                      color: _controlsExpanded
                          ? StudioColors.terracotta.withValues(alpha: 0.4)
                          : StudioColors.hairline,
                    ),
                  ),
                  onPressed: _toggleControlsExpanded,
                  icon: AnimatedRotation(
                    turns: _controlsExpanded ? 0.5 : 0.0,
                    duration: const Duration(milliseconds: 220),
                    curve: Curves.easeOutCubic,
                    child: Icon(
                      Icons.expand_more_rounded,
                      size: 18,
                      color: _controlsExpanded
                          ? StudioColors.terracotta
                          : StudioColors.charcoal,
                    ),
                  ),
                ),
              ],
              const SizedBox(width: 10),
              Expanded(
                child: StudioPrimaryButton(
                  label: widget.hasPrimedPhoto ? 'Send' : 'Choose Photo',
                  icon: widget.hasPrimedPhoto
                      ? Icons.send_rounded
                      : Icons.add_photo_alternate_outlined,
                  onPressed: widget.anyUploading
                      ? null
                      : (widget.hasPrimedPhoto
                            ? widget.onSend
                            : widget.onPickPhoto),
                ),
              ),
            ],
          ),
          AnimatedCrossFade(
            firstChild: const SizedBox.shrink(),
            secondChild: _buildMoreCaretDropdown(
              isColorPanel: isColorPanel,
              cfg: cfg,
            ),
            crossFadeState: _controlsExpanded
                ? CrossFadeState.showSecond
                : CrossFadeState.showFirst,
            duration: const Duration(milliseconds: 260),
            sizeCurve: Curves.easeOutCubic,
          ),
          if (!widget.isClaimed) ...[
            const SizedBox(height: 10),
            Row(
              mainAxisAlignment: MainAxisAlignment.end,
              children: [
                TextButton(
                  onPressed: widget.onIgnore,
                  style: TextButton.styleFrom(
                    foregroundColor: StudioColors.mutedInk,
                    visualDensity: VisualDensity.compact,
                  ),
                  child: const Text('Ignore'),
                ),
                const SizedBox(width: 4),
                FilledButton.tonalIcon(
                  onPressed: _handleClaim,
                  icon: const Icon(Icons.add_circle_outline, size: 16),
                  label: const Text('Claim'),
                  style: FilledButton.styleFrom(
                    backgroundColor: StudioColors.terracottaSoft,
                    foregroundColor: StudioColors.terracotta,
                    visualDensity: VisualDensity.compact,
                  ),
                ),
              ],
            ),
          ],
        ],
      ),
    );
  }

  String _algorithmTechnicalName(String alg) {
    return switch (alg) {
      'dizzy' => 'Dizzy',
      'burkes' => 'Burkes',
      'ordered' => 'Ordered (Bayer)',
      'none' => 'None',
      _ => alg,
    };
  }

  Widget _buildSelectedPhotoStepper() {
    return Row(
      mainAxisAlignment: MainAxisAlignment.spaceBetween,
      children: [
        const Text(
          'Selected Photo',
          style: TextStyle(
            fontSize: 12,
            fontWeight: FontWeight.w600,
            color: StudioColors.mutedInk,
          ),
        ),
        Row(
          children: [
            IconButton(
              visualDensity: VisualDensity.compact,
              onPressed: widget.selectedPhotoIndex > 0
                  ? widget.onPrevPhoto
                  : null,
              icon: const Icon(Icons.chevron_left),
            ),
            Text(
              '${widget.selectedPhotoIndex + 1} / ${widget.photoCount}',
              style: const TextStyle(fontSize: 12, fontWeight: FontWeight.w600),
            ),
            IconButton(
              visualDensity: VisualDensity.compact,
              onPressed: widget.selectedPhotoIndex + 1 < widget.photoCount
                  ? widget.onNextPhoto
                  : null,
              icon: const Icon(Icons.chevron_right),
            ),
          ],
        ),
      ],
    );
  }

  Widget _buildMoreCaretDropdown({
    required bool isColorPanel,
    required frb_ble.ProbedDisplayConfig? cfg,
  }) {
    return Container(
      margin: const EdgeInsets.only(top: 12),
      padding: const EdgeInsets.all(14),
      decoration: BoxDecoration(
        color: StudioColors.canvas,
        borderRadius: BorderRadius.circular(14),
        border: Border.all(color: StudioColors.hairline),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          if (widget.photoCount > 1) ...[
            _buildSelectedPhotoStepper(),
            const SizedBox(height: 8),
          ],
          Wrap(
            spacing: 8,
            runSpacing: 8,
            children: [
              ActionChip(
                avatar: const Icon(Icons.photo_library_outlined, size: 16),
                label: Text(
                  widget.hasPrimedPhoto ? 'Change Photo' : 'Choose Photo',
                ),
                onPressed: widget.onPickPhoto,
              ),
              if (widget.onPickMultiple != null)
                ActionChip(
                  avatar: const Icon(Icons.collections_outlined, size: 16),
                  label: const Text('Pick Multiple'),
                  onPressed: widget.onPickMultiple,
                ),
              if (widget.hasPrimedPhoto) ...[
                if (widget.onOpenLoupe != null)
                  ActionChip(
                    avatar: const Icon(Icons.compare_rounded, size: 16),
                    label: const Text('Split Loupe'),
                    onPressed: widget.onOpenLoupe,
                  ),
                ActionChip(
                  avatar: const Icon(Icons.rotate_right, size: 16),
                  label: Text('${widget.rotationDeg}°'),
                  onPressed: widget.onRotate,
                ),
                ChoiceChip(
                  label: Text(widget.fitMode == 'cover' ? 'Fill' : 'Fit'),
                  selected: true,
                  onSelected: (_) => widget.onToggleFitMode(),
                ),
                FilterChip(
                  label: const Text('Auto contrast'),
                  selected: widget.autoContrast,
                  onSelected: widget.onToggleAutoContrast,
                ),
              ],
            ],
          ),
          if (widget.hasPrimedPhoto) ...[
            const SizedBox(height: 12),
            Row(
              mainAxisAlignment: MainAxisAlignment.spaceBetween,
              children: [
                const Text(
                  'Dither Style',
                  style: TextStyle(
                    fontSize: 12,
                    fontWeight: FontWeight.w600,
                    color: StudioColors.mutedInk,
                  ),
                ),
                Text(
                  _algorithmTechnicalName(widget.algorithm),
                  style: const TextStyle(
                    fontSize: 12,
                    fontWeight: FontWeight.w600,
                    color: StudioColors.terracotta,
                  ),
                ),
              ],
            ),
            const SizedBox(height: 6),
            StudioSegmentedPill<String>(
              options: const [
                (value: 'dizzy', label: 'Smooth'),
                (value: 'burkes', label: 'Crisp'),
                (value: 'ordered', label: 'Halftone'),
                (value: 'none', label: 'Sharp'),
              ],
              selected: widget.algorithm,
              onChanged: widget.onAlgorithmChanged,
            ),
          ],
          if (cfg != null && cfg.driveModes.isNotEmpty) ...[
            const SizedBox(height: 12),
            const Text(
              'Color Mode',
              style: TextStyle(
                fontSize: 12,
                fontWeight: FontWeight.w600,
                color: StudioColors.mutedInk,
              ),
            ),
            const SizedBox(height: 6),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                ChoiceChip(
                  label: Text('Default (${_schemeLabel(cfg.colorSchemeWire)})'),
                  selected: widget.selectedDriveMode == null,
                  onSelected: (_) => widget.onDriveModeChanged(null),
                ),
                for (final mode in cfg.driveModes)
                  ChoiceChip(
                    label: Text(_driveModeLabel(mode)),
                    selected: widget.selectedDriveMode == mode.modeIndex,
                    onSelected: mode.supported
                        ? (_) => widget.onDriveModeChanged(mode.modeIndex)
                        : null,
                  ),
              ],
            ),
          ],
        ],
      ),
    );
  }

  List<Color> _channelBarsForWire(int? wire) {
    return switch (wire) {
      0 => const [Color(0xFF23201D), Color(0xFFF2EFE7)],
      1 => const [Color(0xFF23201D), Color(0xFFF2EFE7), Color(0xFFBA3B2E)],
      2 => const [Color(0xFF23201D), Color(0xFFF2EFE7), Color(0xFFD9A72B)],
      3 => const [
        Color(0xFF23201D),
        Color(0xFFF2EFE7),
        Color(0xFFD9A72B),
        Color(0xFFBA3B2E),
      ],
      5 => const [
        Color(0xFF23201D),
        Color(0xFF63605A),
        Color(0xFFADA89F),
        Color(0xFFF2EFE7),
      ],
      6 => const [
        Color(0xFF23201D),
        Color(0xFF47443F),
        Color(0xFF706C65),
        Color(0xFF9E9990),
        Color(0xFFCAC5BC),
        Color(0xFFF2EFE7),
      ],
      4 || 7 || null => const [
        Color(0xFF23201D),
        Color(0xFFF2EFE7),
        Color(0xFFD9A72B),
        Color(0xFFBA3B2E),
        Color(0xFF2D5C99),
        Color(0xFF377549),
      ],
      _ => const [Color(0xFF23201D), Color(0xFFF2EFE7)],
    };
  }
}
