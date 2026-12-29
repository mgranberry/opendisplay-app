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
        el.type == HaOdlElementType.icon ||
        el.type == HaOdlElementType.progressBar ||
        el.type == HaOdlElementType.plot ||
        el.type == HaOdlElementType.qrcode;
    final hasEndCoords =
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
            if (el.type == HaOdlElementType.icon) ...[
              DropdownButtonFormField<String>(
                initialValue: kHaOdlIconChoices.contains(el.iconName)
                    ? el.iconName
                    : kHaOdlIconChoices.first,
                decoration: const InputDecoration(
                  labelText: 'MDI Icon',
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
            const SizedBox(height: 10),
            Text(
              el.type == HaOdlElementType.progressBar ? 'Fill Color' : 'Color',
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
                        (el.type == HaOdlElementType.progressBar
                            ? el.fill
                            : el.color) ==
                        c,
                    onSelected: (_) {
                      controller.updateSelectedElement(
                        el.type == HaOdlElementType.progressBar
                            ? el.copyWith(fill: c)
                            : el.copyWith(color: c),
                      );
                    },
                  ),
              ],
            ),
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
