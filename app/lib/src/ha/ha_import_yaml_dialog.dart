// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'ha_yaml_importer.dart';

/// Dialog for pasting Home Assistant `opendisplay.drawcustom` YAML or ODL JSON
/// and loading it directly into the live WYSIWYG canvas.
class HaImportYamlDialog extends StatefulWidget {
  const HaImportYamlDialog({super.key, this.initialText = ''});

  final String initialText;

  @override
  State<HaImportYamlDialog> createState() => _HaImportYamlDialogState();
}

class _HaImportYamlDialogState extends State<HaImportYamlDialog> {
  late final TextEditingController _inputCtrl = TextEditingController(
    text: widget.initialText,
  );
  List<String> _errors = const [];

  @override
  void dispose() {
    _inputCtrl.dispose();
    super.dispose();
  }

  void _attemptImport() {
    final result = HaDrawcustomYamlImporter.parse(_inputCtrl.text);
    switch (result) {
      case HaImportSuccess(:final dashboard):
        Navigator.of(context).pop(dashboard);
      case HaImportFailure(:final errors):
        setState(() => _errors = errors);
    }
  }

  @override
  Widget build(BuildContext context) {
    final maxWidth = MediaQuery.sizeOf(context).width < 600 ? 360.0 : 560.0;
    return AlertDialog(
      title: const Row(
        children: [
          Icon(Icons.file_upload_outlined, size: 20),
          SizedBox(width: 8),
          Expanded(
            child: Text(
              'Import Home Assistant YAML / JSON',
              overflow: TextOverflow.ellipsis,
            ),
          ),
        ],
      ),
      content: SizedBox(
        width: maxWidth,
        child: SingleChildScrollView(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              const Text(
                'Paste an opendisplay.drawcustom action, full automation YAML, or ODL JSON payload.',
                style: TextStyle(fontSize: 12.5, color: StudioColors.mutedInk),
              ),
              const SizedBox(height: 10),
              TextField(
                key: const ValueKey('ha_import_yaml_input'),
                controller: _inputCtrl,
                maxLines: 12,
                minLines: 7,
                style: const TextStyle(fontFamily: 'monospace', fontSize: 12),
                decoration: const InputDecoration(
                  hintText: 'action: opendisplay.drawcustom\ndata:\n  background: white\n  payload:\n    - type: text\n      value: "{{ states(\'sensor.indoor_temperature\') }}°C"\n      x: 16\n      y: 16',
                  border: OutlineInputBorder(),
                  alignLabelWithHint: true,
                ),
                onChanged: (_) {
                  if (_errors.isNotEmpty) {
                    setState(() => _errors = const []);
                  }
                },
              ),
              if (_errors.isNotEmpty) ...[
                const SizedBox(height: 10),
                Container(
                  key: const ValueKey('ha_import_error_box'),
                  padding: const EdgeInsets.all(10),
                  decoration: BoxDecoration(
                    color: StudioColors.terracottaSoft,
                    borderRadius: BorderRadius.circular(StudioRadii.control),
                    border: Border.all(
                      color: StudioColors.crimsonAccent.withValues(alpha: 0.4),
                    ),
                  ),
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      const Row(
                        children: [
                          Icon(
                            Icons.error_outline,
                            size: 16,
                            color: StudioColors.crimsonAccent,
                          ),
                          SizedBox(width: 6),
                          Text(
                            'Could not import ODL payload',
                            style: TextStyle(
                              fontSize: 12.5,
                              fontWeight: FontWeight.w700,
                              color: StudioColors.crimsonAccent,
                            ),
                          ),
                        ],
                      ),
                      const SizedBox(height: 4),
                      for (final err in _errors)
                        Padding(
                          padding: const EdgeInsets.only(top: 2),
                          child: Text(
                            '• $err',
                            style: const TextStyle(
                              fontSize: 12,
                              color: StudioColors.charcoal,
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
      actions: [
        TextButton(
          onPressed: () => Navigator.of(context).pop(),
          child: const Text('Cancel'),
        ),
        FilledButton.icon(
          key: const ValueKey('ha_import_confirm_btn'),
          onPressed: _attemptImport,
          icon: const Icon(Icons.check, size: 16),
          label: const Text('Load into Canvas'),
        ),
      ],
    );
  }
}
