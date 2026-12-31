// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'ha_dashboard_controller.dart';
import 'ha_entity_picker_sheet.dart';
import 'ha_odl_composer_models.dart';
import 'ha_rest_client.dart';

/// Inspector card for editing the currently selected [HaOdlElement], including
/// live Home Assistant entity binding, coordinates, size, and color choices.
class HaElementInspector extends StatelessWidget {
  const HaElementInspector({super.key, required this.controller});

  final HaDashboardController controller;

  Future<void> _openEntityPicker(BuildContext context, HaOdlElement el) async {
    final picked = await showDialog<HaEntityState>(
      context: context,
      builder: (_) => HaEntityPickerDialog(
        entities: controller.entities,
        initialEntityId: el.entityId,
      ),
    );
    if (picked != null) {
      controller.bindEntityToSelected(picked);
    }
  }

  @override
  Widget build(BuildContext context) {
    final el = controller.selectedElement;
    if (el == null) {
      return const Card(
        child: Padding(
          padding: EdgeInsets.all(16),
          child: Text(
            'Select or add an ODL element to inspect its Home Assistant binding and layout.',
            style: TextStyle(color: StudioColors.mutedInk, fontSize: 13),
          ),
        ),
      );
    }

    final supportsEntity =
        el.type == HaOdlElementType.text ||
        el.type == HaOdlElementType.multiline ||
        el.type == HaOdlElementType.dlimg ||
        el.type == HaOdlElementType.icon ||
        el.type == HaOdlElementType.progressBar ||
        el.type == HaOdlElementType.plot ||
        el.type == HaOdlElementType.qrcode;
    final hasEndCoords =
        el.type == HaOdlElementType.dlimg ||
        el.type == HaOdlElementType.progressBar ||
        el.type == HaOdlElementType.plot ||
        el.type == HaOdlElementType.rectangle ||
        el.type == HaOdlElementType.line;

    return Card(
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                Text(
                  el.type.label,
                  style: const TextStyle(
                    fontSize: 14,
                    fontWeight: FontWeight.w700,
                    color: StudioColors.charcoal,
                  ),
                ),
                const Spacer(),
                TextButton.icon(
                  key: const ValueKey('ha_remove_element_btn'),
                  onPressed: controller.removeSelectedElement,
                  icon: const Icon(Icons.delete_outline, size: 16),
                  label: const Text('Remove'),
                  style: TextButton.styleFrom(
                    foregroundColor: StudioColors.crimsonAccent,
                  ),
                ),
              ],
            ),
            const Divider(height: 16),
            if (supportsEntity) ...[
              Row(
                children: [
                  Expanded(
                    child: _CommitTextField(
                      key: ValueKey('entity_${el.id}_${el.entityId ?? ""}'),
                      label: 'HA Entity ID (optional)',
                      initialValue: el.entityId ?? '',
                      hintText: 'sensor.living_room_temperature',
                      onChanged: (v) {
                        final trimmed = v.trim();
                        controller.updateSelectedElement(
                          el.copyWith(
                            entityId: trimmed.isEmpty ? null : trimmed,
                            clearEntityId: trimmed.isEmpty,
                          ),
                        );
                      },
                    ),
                  ),
                  const SizedBox(width: 8),
                  OutlinedButton.icon(
                    key: const ValueKey('ha_pick_entity_btn'),
                    onPressed: controller.entities.isEmpty
                        ? null
                        : () => _openEntityPicker(context, el),
                    icon: const Icon(Icons.sensors, size: 16),
                    label: const Text('Pick Entity'),
                  ),
                ],
              ),
              const SizedBox(height: 10),
            ],
            if (el.type == HaOdlElementType.text ||
                el.type == HaOdlElementType.multiline) ...[
              if (!el.hasEntityBinding)
                _CommitTextField(
                  key: ValueKey('text_${el.id}'),
                  label: 'Static Text',
                  initialValue: el.text,
                  onChanged: (v) =>
                      controller.updateSelectedElement(el.copyWith(text: v)),
                )
              else
                Row(
                  children: [
                    Expanded(
                      child: _CommitTextField(
                        key: ValueKey('prefix_${el.id}'),
                        label: 'Prefix',
                        initialValue: el.prefix,
                        onChanged: (v) => controller.updateSelectedElement(
                          el.copyWith(prefix: v),
                        ),
                      ),
                    ),
                    const SizedBox(width: 8),
                    Expanded(
                      child: _CommitTextField(
                        key: ValueKey('suffix_${el.id}'),
                        label: 'Suffix / Unit',
                        initialValue: el.suffix,
                        onChanged: (v) => controller.updateSelectedElement(
                          el.copyWith(suffix: v),
                        ),
                      ),
                    ),
                    const SizedBox(width: 8),
                    Expanded(
                      child: _CommitTextField(
                        key: ValueKey('attr_${el.id}'),
                        label: 'Attribute (opt)',
                        initialValue: el.entityAttribute ?? '',
                        onChanged: (v) => controller.updateSelectedElement(
                          el.copyWith(
                            entityAttribute: v.trim().isEmpty ? null : v.trim(),
                            clearEntityAttribute: v.trim().isEmpty,
                          ),
                        ),
                      ),
                    ),
                  ],
                ),
              const SizedBox(height: 10),
            ],
            if (el.type == HaOdlElementType.dlimg) ...[
              if (!el.hasEntityBinding) ...[
                _CommitTextField(
                  key: ValueKey('dlimg_url_${el.id}'),
                  label: 'Image URL or HA path (/api/camera_proxy/…)',
                  initialValue: el.imageUrl,
                  hintText: 'https://… or /api/image_proxy/image.name',
                  onChanged: (v) => controller.updateSelectedElement(
                    el.copyWith(imageUrl: v.trim()),
                  ),
                ),
                const SizedBox(height: 8),
              ],
              Row(
                children: [
                  const Text(
                    'Fit:',
                    style: TextStyle(
                      fontSize: 11.5,
                      fontWeight: FontWeight.w600,
                      color: StudioColors.secondaryInk,
                    ),
                  ),
                  const SizedBox(width: 8),
                  for (final fit in const ['contain', 'cover', 'stretch']) ...[
                    ChoiceChip(
                      label: Text(fit, style: const TextStyle(fontSize: 11)),
                      selected: el.resizeMethod == fit,
                      visualDensity: VisualDensity.compact,
                      onSelected: (_) => controller.updateSelectedElement(
                        el.copyWith(resizeMethod: fit),
                      ),
                    ),
                    const SizedBox(width: 4),
                  ],
                  const Spacer(),
                  IconButton(
                    tooltip: 'Refresh picture preview',
                    icon: const Icon(Icons.refresh, size: 18),
                    onPressed: () =>
                        controller.refreshImagePreviewForElement(el),
                  ),
                ],
              ),
              const SizedBox(height: 10),
            ],
            if (el.type == HaOdlElementType.plot) ...[
              Row(
                children: [
                  Expanded(
                    child: Text(
                      controller.isFetchingPlot(el.id)
                          ? 'Loading live HA history…'
                          : el.plotPreviewValues.isNotEmpty
                          ? '${el.plotPreviewValues.length} live history samples'
                          : (el.hasEntityBinding
                                ? 'No numeric history loaded yet'
                                : 'Pick a numeric sensor entity for real plot data'),
                      style: const TextStyle(
                        fontSize: 11.5,
                        color: StudioColors.secondaryInk,
                      ),
                    ),
                  ),
                  if (el.hasEntityBinding)
                    TextButton.icon(
                      onPressed: () =>
                          controller.refreshPlotHistoryForElement(el.id),
                      icon: const Icon(Icons.refresh, size: 15),
                      label: const Text('Refresh'),
                    ),
                ],
              ),
              const SizedBox(height: 6),
              Wrap(
                spacing: 6,
                runSpacing: 4,
                crossAxisAlignment: WrapCrossAlignment.center,
                children: [
                  const Text(
                    'Window:',
                    style: TextStyle(
                      fontSize: 11.5,
                      fontWeight: FontWeight.w600,
                      color: StudioColors.secondaryInk,
                    ),
                  ),
                  for (final opt in const [
                    (21600, '6h'),
                    (43200, '12h'),
                    (86400, '24h'),
                    (259200, '3d'),
                    (604800, '7d'),
                  ])
                    ChoiceChip(
                      label: Text(opt.$2, style: const TextStyle(fontSize: 11)),
                      selected: el.plotDurationSec == opt.$1,
                      visualDensity: VisualDensity.compact,
                      onSelected: (_) => controller.updateSelectedElement(
                        el.copyWith(plotDurationSec: opt.$1),
                      ),
                    ),
                ],
              ),
              const SizedBox(height: 6),
              Wrap(
                spacing: 6,
                runSpacing: 4,
                crossAxisAlignment: WrapCrossAlignment.center,
                children: [
                  const Text(
                    'Style:',
                    style: TextStyle(
                      fontSize: 11.5,
                      fontWeight: FontWeight.w600,
                      color: StudioColors.secondaryInk,
                    ),
                  ),
                  for (final style in const ['line', 'bar', 'scatter'])
                    ChoiceChip(
                      label: Text(style, style: const TextStyle(fontSize: 11)),
                      selected: el.plotStyle == style,
                      visualDensity: VisualDensity.compact,
                      onSelected: (_) => controller.updateSelectedElement(
                        el.copyWith(plotStyle: style),
                      ),
                    ),
                  FilterChip(
                    label: const Text('Grid', style: TextStyle(fontSize: 11)),
                    selected: el.plotShowGrid,
                    visualDensity: VisualDensity.compact,
                    onSelected: (v) => controller.updateSelectedElement(
                      el.copyWith(plotShowGrid: v),
                    ),
                  ),
                  FilterChip(
                    label: const Text('Smooth', style: TextStyle(fontSize: 11)),
                    selected: el.plotSmooth,
                    visualDensity: VisualDensity.compact,
                    onSelected: (v) => controller.updateSelectedElement(
                      el.copyWith(plotSmooth: v),
                    ),
                  ),
                ],
              ),
              const SizedBox(height: 10),
            ],
            if (el.type == HaOdlElementType.progressBar) ...[
              if (!el.hasEntityBinding) ...[
                Row(
                  children: [
                    Text(
                      'Value: ${el.percent}%',
                      style: const TextStyle(fontSize: 12),
                    ),
                    Expanded(
                      child: Slider(
                        value: el.percent.clamp(0, 100).toDouble(),
                        min: 0,
                        max: 100,
                        divisions: 100,
                        onChanged: (v) => controller.updateSelectedElement(
                          el.copyWith(percent: v.round()),
                        ),
                      ),
                    ),
                  ],
                ),
              ],
              FilterChip(
                label: const Text('Show % label'),
                selected: el.showPercentage,
                visualDensity: VisualDensity.compact,
                onSelected: (v) => controller.updateSelectedElement(
                  el.copyWith(showPercentage: v),
                ),
              ),
              const SizedBox(height: 10),
            ],
            if (el.type == HaOdlElementType.text ||
                el.type == HaOdlElementType.multiline) ...[
              Wrap(
                spacing: 6,
                runSpacing: 4,
                crossAxisAlignment: WrapCrossAlignment.center,
                children: [
                  const Text(
                    'Align:',
                    style: TextStyle(
                      fontSize: 11.5,
                      fontWeight: FontWeight.w600,
                      color: StudioColors.secondaryInk,
                    ),
                  ),
                  for (final a in const [
                    ('lt', 'Left'),
                    ('mt', 'Center'),
                    ('rt', 'Right'),
                  ])
                    ChoiceChip(
                      label: Text(a.$2, style: const TextStyle(fontSize: 11)),
                      selected: el.anchor == a.$1,
                      visualDensity: VisualDensity.compact,
                      onSelected: (_) => controller.updateSelectedElement(
                        el.copyWith(anchor: a.$1),
                      ),
                    ),
                ],
              ),
              const SizedBox(height: 10),
            ],
            if (el.type == HaOdlElementType.icon) ...[
              _CommitTextField(
                key: ValueKey('icon_name_${el.id}'),
                label: 'Custom MDI Icon (e.g. mdi:home-thermometer)',
                initialValue: el.iconName,
                onChanged: (v) => controller.updateSelectedElement(
                  el.copyWith(iconName: v.trim()),
                ),
              ),
              const SizedBox(height: 8),
              DropdownButtonFormField<String>(
                initialValue: kHaOdlIconChoices.contains(el.iconName)
                    ? el.iconName
                    : kHaOdlIconChoices.first,
                decoration: const InputDecoration(
                  labelText: 'Quick Icon Preset',
                  border: OutlineInputBorder(),
                  isDense: true,
                ),
                items: [
                  for (final icon in kHaOdlIconChoices)
                    DropdownMenuItem(value: icon, child: Text(icon)),
                ],
                onChanged: (v) {
                  if (v != null) {
                    controller.updateSelectedElement(el.copyWith(iconName: v));
                  }
                },
              ),
              const SizedBox(height: 10),
            ],
            if (el.type == HaOdlElementType.qrcode && !el.hasEntityBinding) ...[
              _CommitTextField(
                key: ValueKey('qr_${el.id}'),
                label: 'QR Payload URL / Text',
                initialValue: el.qrData,
                onChanged: (v) =>
                    controller.updateSelectedElement(el.copyWith(qrData: v)),
              ),
              const SizedBox(height: 10),
            ],
            Row(
              children: [
                Expanded(
                  child: _IntStepperField(
                    label: 'X',
                    value: el.x,
                    onChanged: (v) =>
                        controller.updateSelectedElement(el.copyWith(x: v)),
                  ),
                ),
                const SizedBox(width: 8),
                Expanded(
                  child: _IntStepperField(
                    label: 'Y',
                    value: el.y,
                    onChanged: (v) =>
                        controller.updateSelectedElement(el.copyWith(y: v)),
                  ),
                ),
                if (hasEndCoords) ...[
                  const SizedBox(width: 8),
                  Expanded(
                    child: _IntStepperField(
                      label: 'X End',
                      value: el.xEnd ?? (el.x + 120),
                      onChanged: (v) => controller.updateSelectedElement(
                        el.copyWith(xEnd: v),
                      ),
                    ),
                  ),
                  const SizedBox(width: 8),
                  Expanded(
                    child: _IntStepperField(
                      label: 'Y End',
                      value: el.yEnd ?? (el.y + 32),
                      onChanged: (v) => controller.updateSelectedElement(
                        el.copyWith(yEnd: v),
                      ),
                    ),
                  ),
                ] else ...[
                  const SizedBox(width: 8),
                  Expanded(
                    child: _IntStepperField(
                      label: el.type == HaOdlElementType.circle
                          ? 'Radius'
                          : 'Size',
                      value: el.type == HaOdlElementType.circle
                          ? el.radius
                          : el.size,
                      min: 8,
                      max: 240,
                      onChanged: (v) => controller.updateSelectedElement(
                        el.type == HaOdlElementType.circle
                            ? el.copyWith(radius: v)
                            : el.copyWith(size: v),
                      ),
                    ),
                  ),
                ],
              ],
            ),
            if (el.type == HaOdlElementType.rectangle ||
                el.type == HaOdlElementType.circle ||
                el.type == HaOdlElementType.line ||
                el.type == HaOdlElementType.plot) ...[
              const SizedBox(height: 10),
              Row(
                children: [
                  Expanded(
                    child: _IntStepperField(
                      label: 'Stroke',
                      value: el.strokeWidth,
                      min: 1,
                      max: 12,
                      onChanged: (v) => controller.updateSelectedElement(
                        el.copyWith(strokeWidth: v),
                      ),
                    ),
                  ),
                  if (el.type == HaOdlElementType.rectangle) ...[
                    const SizedBox(width: 8),
                    Expanded(
                      child: _IntStepperField(
                        label: 'Corner Radius',
                        value: el.radius,
                        min: 0,
                        max: 48,
                        onChanged: (v) => controller.updateSelectedElement(
                          el.copyWith(radius: v),
                        ),
                      ),
                    ),
                  ],
                ],
              ),
            ],
            if (el.type != HaOdlElementType.dlimg) ...[
              const SizedBox(height: 10),
              Text(
                el.type == HaOdlElementType.progressBar ||
                        el.type == HaOdlElementType.rectangle ||
                        el.type == HaOdlElementType.circle
                    ? 'Fill Color'
                    : 'Color',
                style: const TextStyle(
                  fontSize: 11.5,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.secondaryInk,
                ),
              ),
              const SizedBox(height: 6),
              Wrap(
                spacing: 6,
                runSpacing: 6,
                children: [
                  for (final c in kHaOdlColorChoices)
                    ChoiceChip(
                      label: Text(c),
                      selected:
                          (el.type == HaOdlElementType.progressBar ||
                                  el.type == HaOdlElementType.rectangle ||
                                  el.type == HaOdlElementType.circle
                              ? el.fill
                              : el.color) ==
                          c,
                      onSelected: (_) {
                        controller.updateSelectedElement(
                          el.type == HaOdlElementType.progressBar ||
                                  el.type == HaOdlElementType.rectangle ||
                                  el.type == HaOdlElementType.circle
                              ? el.copyWith(fill: c)
                              : el.copyWith(color: c),
                        );
                      },
                    ),
                ],
              ),
            ],
          ],
        ),
      ),
    );
  }
}

class _CommitTextField extends StatefulWidget {
  const _CommitTextField({
    super.key,
    required this.label,
    required this.initialValue,
    required this.onChanged,
    this.hintText,
  });

  final String label;
  final String initialValue;
  final String? hintText;
  final ValueChanged<String> onChanged;

  @override
  State<_CommitTextField> createState() => _CommitTextFieldState();
}

class _CommitTextFieldState extends State<_CommitTextField> {
  late final TextEditingController _ctrl = TextEditingController(
    text: widget.initialValue,
  );

  @override
  void didUpdateWidget(covariant _CommitTextField oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.initialValue != widget.initialValue &&
        _ctrl.text != widget.initialValue) {
      _ctrl.text = widget.initialValue;
    }
  }

  @override
  void dispose() {
    _ctrl.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return TextField(
      controller: _ctrl,
      onChanged: widget.onChanged,
      decoration: InputDecoration(
        labelText: widget.label,
        hintText: widget.hintText,
        border: const OutlineInputBorder(),
        isDense: true,
      ),
    );
  }
}

class _IntStepperField extends StatelessWidget {
  const _IntStepperField({
    required this.label,
    required this.value,
    required this.onChanged,
    this.min = 0,
    this.max = 2048,
  });

  final String label;
  final int value;
  final int min;
  final int max;
  final ValueChanged<int> onChanged;

  @override
  Widget build(BuildContext context) {
    return InputDecorator(
      decoration: InputDecoration(
        labelText: label,
        border: const OutlineInputBorder(),
        contentPadding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
        isDense: true,
      ),
      child: Row(
        mainAxisAlignment: MainAxisAlignment.spaceBetween,
        children: [
          InkWell(
            onTap: () => onChanged((value - 4).clamp(min, max)),
            child: const Icon(Icons.remove, size: 16),
          ),
          Text(
            '$value',
            style: const TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600),
          ),
          InkWell(
            onTap: () => onChanged((value + 4).clamp(min, max)),
            child: const Icon(Icons.add, size: 16),
          ),
        ],
      ),
    );
  }
}
