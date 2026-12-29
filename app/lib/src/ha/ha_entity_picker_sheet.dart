// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'ha_rest_client.dart';

/// Searchable, domain-filtered Home Assistant entity picker backed by
/// `GET /api/states`.
class HaEntityPickerDialog extends StatefulWidget {
  const HaEntityPickerDialog({
    super.key,
    required this.entities,
    this.initialEntityId,
  });

  final List<HaEntityState> entities;
  final String? initialEntityId;

  @override
  State<HaEntityPickerDialog> createState() => _HaEntityPickerDialogState();
}

class _HaEntityPickerDialogState extends State<HaEntityPickerDialog> {
  static const List<String> _domains = [
    'all',
    'sensor',
    'weather',
    'binary_sensor',
    'calendar',
    'person',
    'sun',
  ];

  String _selectedDomain = 'all';
  String _query = '';

  List<HaEntityState> get _filtered {
    final q = _query.trim().toLowerCase();
    return widget.entities
        .where((e) {
          if (_selectedDomain != 'all' && e.domain != _selectedDomain) {
            return false;
          }
          if (q.isEmpty) return true;
          return e.entityId.toLowerCase().contains(q) ||
              e.friendlyName.toLowerCase().contains(q) ||
              e.state.toLowerCase().contains(q);
        })
        .toList(growable: false);
  }

  @override
  Widget build(BuildContext context) {
    final items = _filtered;
    return AlertDialog(
      backgroundColor: StudioColors.surfaceCard,
      title: Text('Pick Home Assistant Entity (${widget.entities.length})'),
      content: SizedBox(
        width: 520,
        height: 440,
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            TextField(
              key: const ValueKey('ha_entity_search_field'),
              onChanged: (v) => setState(() => _query = v),
              decoration: const InputDecoration(
                prefixIcon: Icon(Icons.search, size: 18),
                hintText: 'Filter by entity_id or friendly name…',
                border: OutlineInputBorder(),
                isDense: true,
              ),
            ),
            const SizedBox(height: 8),
            Wrap(
              spacing: 6,
              runSpacing: 6,
              children: [
                for (final d in _domains)
                  ChoiceChip(
                    label: Text(d == 'all' ? 'All' : d),
                    selected: _selectedDomain == d,
                    onSelected: (_) => setState(() => _selectedDomain = d),
                  ),
              ],
            ),
            const SizedBox(height: 8),
            const Divider(height: 1),
            Expanded(
              child: items.isEmpty
                  ? const Center(
                      child: Text(
                        'No matching entities found.',
                        style: TextStyle(color: StudioColors.mutedInk),
                      ),
                    )
                  : ListView.separated(
                      itemCount: items.length,
                      separatorBuilder: (_, _) => const Divider(height: 1),
                      itemBuilder: (context, index) {
                        final entity = items[index];
                        final isSelected =
                            entity.entityId == widget.initialEntityId;
                        return ListTile(
                          dense: true,
                          selected: isSelected,
                          selectedTileColor: StudioColors.terracottaSoft,
                          title: Text(
                            entity.friendlyName,
                            style: const TextStyle(
                              fontWeight: FontWeight.w600,
                              fontSize: 13,
                            ),
                          ),
                          subtitle: Text(
                            entity.entityId,
                            style: const TextStyle(
                              fontFamily: 'monospace',
                              fontSize: 11.5,
                            ),
                          ),
                          trailing: Container(
                            padding: const EdgeInsets.symmetric(
                              horizontal: 8,
                              vertical: 4,
                            ),
                            decoration: BoxDecoration(
                              color: StudioColors.pillSurface,
                              borderRadius: BorderRadius.circular(
                                StudioRadii.pill,
                              ),
                            ),
                            child: Text(
                              entity.formattedStateWithUnit,
                              style: const TextStyle(
                                fontSize: 12,
                                fontWeight: FontWeight.w600,
                                color: StudioColors.charcoal,
                              ),
                            ),
                          ),
                          onTap: () => Navigator.of(context).pop(entity),
                        );
                      },
                    ),
            ),
          ],
        ),
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.of(context).pop(),
          child: const Text('Close'),
        ),
      ],
    );
  }
}
