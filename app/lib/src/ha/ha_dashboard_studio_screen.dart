// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../theme/studio_theme.dart';
import 'ha_connection_sheet.dart';
import 'ha_dashboard_controller.dart';
import 'ha_element_inspector.dart';
import 'ha_import_yaml_dialog.dart';
import 'ha_odl_composer_models.dart';
import 'ha_wysiwyg_canvas.dart';
import 'ha_yaml_generator.dart';
import 'ha_yaml_importer.dart';

/// Home Assistant ODL Dashboard Studio (`FE-3`):
/// - Live Home Assistant connection (Base URL + `RedactedHaToken`)
/// - Auto-discovered `opendisplay` `device_id` selector (`/api/template`)
/// - Pixel-exact Rust `od-imaging::odl::OdlScene` WYSIWYG `PhysicalEpaperPreview`
/// - Live `/api/states` entity picker & inspector
/// - 1-tap **Copy Home Assistant YAML** + 1-tap **Send via Home Assistant**
class HaDashboardStudioScreen extends StatefulWidget {
  const HaDashboardStudioScreen({super.key, this.controller});

  /// Optional externally owned controller (primarily for deterministic tests).
  final HaDashboardController? controller;

  @override
  State<HaDashboardStudioScreen> createState() =>
      _HaDashboardStudioScreenState();
}

class _HaDashboardStudioScreenState extends State<HaDashboardStudioScreen> {
  HaDashboardController? _ownedController;
  bool _showYamlPreview = false;
  late final TextEditingController _manualDeviceIdCtrl;

  HaDashboardController get _controller =>
      widget.controller ?? _ownedController!;

  @override
  void initState() {
    super.initState();
    if (widget.controller == null) {
      _ownedController = HaDashboardController();
    }
    _manualDeviceIdCtrl = TextEditingController(
      text: _controller.selectedDeviceId,
    );
    _controller.addListener(_syncManualDeviceField);
  }

  void _syncManualDeviceField() {
    final target = _controller.selectedDeviceId;
    if (_manualDeviceIdCtrl.text != target) {
      _manualDeviceIdCtrl.text = target;
    }
  }

  @override
  void dispose() {
    _controller.removeListener(_syncManualDeviceField);
    _manualDeviceIdCtrl.dispose();
    _ownedController?.dispose();
    super.dispose();
  }

  Future<void> _openConnectionDialog() async {
    await showDialog<bool>(
      context: context,
      builder: (_) => HaConnectionDialog(controller: _controller),
    );
  }

  Future<void> _openImportDialog() async {
    final imported = await showDialog<HaImportedDashboard>(
      context: context,
      builder: (_) => const HaImportYamlDialog(),
    );
    if (!mounted || imported == null) return;
    _controller.applyImportedDashboard(imported);
    ScaffoldMessenger.of(context).showSnackBar(
      SnackBar(
        content: Text(
          'Imported ${imported.elements.length} ODL element${imported.elements.length == 1 ? '' : 's'} into canvas',
        ),
      ),
    );
  }

  void _copyYaml() {
    final yaml = _controller.generateYaml();
    Clipboard.setData(ClipboardData(text: yaml));
    ScaffoldMessenger.of(context).showSnackBar(
      const SnackBar(
        content: Text('Copied Home Assistant opendisplay.drawcustom YAML'),
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    return ListenableBuilder(
      listenable: _controller,
      builder: (context, _) {
        final ctrl = _controller;
        final isWide =
            MediaQuery.sizeOf(context).width >= StudioBreakpoints.desktop;
        final conn = ctrl.connectionStatus;
        final send = ctrl.sendStatus;

        return SingleChildScrollView(
          key: const ValueKey('ha_dashboard_studio_view'),
          padding: const EdgeInsets.all(16),
          child: Center(
            child: ConstrainedBox(
              constraints: const BoxConstraints(maxWidth: 1080),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  _buildHeaderBar(ctrl, conn),
                  if (conn is HaConnectionFailed &&
                      conn.corsConfigSnippet != null) ...[
                    const SizedBox(height: 12),
                    HaCorsHelperCard(
                      message: conn.message,
                      snippet: conn.corsConfigSnippet!,
                    ),
                  ],
                  if (send is HaSendSucceeded) ...[
                    const SizedBox(height: 12),
                    _SendStatusBanner(
                      isError: false,
                      text: send.receipt.humanSummary,
                    ),
                  ] else if (send is HaSendFailed) ...[
                    const SizedBox(height: 12),
                    if (send.corsConfigSnippet != null)
                      HaCorsHelperCard(
                        message: send.message,
                        snippet: send.corsConfigSnippet!,
                      )
                    else
                      _SendStatusBanner(isError: true, text: send.message),
                  ],
                  const SizedBox(height: 14),
                  if (isWide)
                    Row(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Expanded(flex: 6, child: _buildPreviewColumn(ctrl)),
                        const SizedBox(width: 16),
                        Expanded(flex: 5, child: _buildInspectorColumn(ctrl)),
                      ],
                    )
                  else ...[
                    _buildPreviewColumn(ctrl),
                    const SizedBox(height: 14),
                    _buildInspectorColumn(ctrl),
                  ],
                ],
              ),
            ),
          ),
        );
      },
    );
  }

  Widget _buildHeaderBar(HaDashboardController ctrl, HaConnectionStatus conn) {
    final (pillBg, pillFg, pillText) = switch (conn) {
      HaDisconnected() => (
        StudioColors.pillSurface,
        StudioColors.secondaryInk,
        'Offline · Connect Home Assistant',
      ),
      HaConnecting() => (
        StudioColors.terracottaSoft,
        StudioColors.terracotta,
        'Connecting to Home Assistant…',
      ),
      HaConnected(:final host, :final entityCount, :final deviceCount) => (
        StudioColors.statusActiveBg,
        StudioColors.statusActiveInk,
        'Connected to $host · $entityCount entities · $deviceCount tags',
      ),
      HaConnectionFailed() => (
        StudioColors.terracottaSoft,
        StudioColors.crimsonAccent,
        'Connection error · Tap to fix',
      ),
    };

    return Card(
      child: Padding(
        padding: const EdgeInsets.all(12),
        child: Wrap(
          spacing: 10,
          runSpacing: 10,
          crossAxisAlignment: WrapCrossAlignment.center,
          children: [
            InkWell(
              key: const ValueKey('ha_connection_pill'),
              borderRadius: BorderRadius.circular(StudioRadii.pill),
              onTap: _openConnectionDialog,
              child: Container(
                padding: const EdgeInsets.symmetric(
                  horizontal: 12,
                  vertical: 7,
                ),
                decoration: BoxDecoration(
                  color: pillBg,
                  borderRadius: BorderRadius.circular(StudioRadii.pill),
                ),
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    Icon(
                      ctrl.isConnected ? Icons.home : Icons.link,
                      size: 16,
                      color: pillFg,
                    ),
                    const SizedBox(width: 6),
                    Flexible(
                      child: Text(
                        pillText,
                        overflow: TextOverflow.ellipsis,
                        style: TextStyle(
                          fontSize: 12.5,
                          fontWeight: FontWeight.w600,
                          color: pillFg,
                        ),
                      ),
                    ),
                  ],
                ),
              ),
            ),
            if (ctrl.isConnected)
              IconButton(
                tooltip: 'Refresh live entities & tags',
                onPressed: ctrl.refreshFromHomeAssistant,
                icon: const Icon(Icons.refresh, size: 18),
              ),
            SizedBox(
              width: 240,
              child: DropdownButtonFormField<String>(
                key: const ValueKey('ha_panel_preset_dropdown'),
                initialValue: ctrl.preset.id,
                isExpanded: true,
                isDense: true,
                decoration: const InputDecoration(
                  labelText: 'Panel Canvas',
                  border: OutlineInputBorder(),
                  contentPadding: EdgeInsets.symmetric(
                    horizontal: 10,
                    vertical: 8,
                  ),
                ),
                items: [
                  for (final p in HaPanelPreset.defaults)
                    DropdownMenuItem(
                      value: p.id,
                      child: Text(p.label, overflow: TextOverflow.ellipsis),
                    ),
                ],
                onChanged: (id) {
                  final found = HaPanelPreset.defaults
                      .where((p) => p.id == id)
                      .firstOrNull;
                  if (found != null) ctrl.selectPanelPreset(found);
                },
              ),
            ),
            if (ctrl.discoveredDevices.isNotEmpty)
              SizedBox(
                width: 240,
                child: DropdownButtonFormField<String>(
                  key: const ValueKey('ha_device_dropdown'),
                  initialValue:
                      ctrl.discoveredDevices.any(
                        (d) => d.deviceId == ctrl.selectedDeviceId,
                      )
                      ? ctrl.selectedDeviceId
                      : null,
                  isExpanded: true,
                  isDense: true,
                  decoration: const InputDecoration(
                    labelText: 'HA OpenDisplay Tag',
                    border: OutlineInputBorder(),
                    contentPadding: EdgeInsets.symmetric(
                      horizontal: 10,
                      vertical: 8,
                    ),
                  ),
                  items: [
                    for (final d in ctrl.discoveredDevices)
                      DropdownMenuItem(
                        value: d.deviceId,
                        child: Text(d.name, overflow: TextOverflow.ellipsis),
                      ),
                  ],
                  onChanged: (v) {
                    if (v != null) ctrl.setSelectedDeviceId(v);
                  },
                ),
              )
            else
              SizedBox(
                width: 240,
                child: TextField(
                  key: const ValueKey('ha_manual_device_id_field'),
                  controller: _manualDeviceIdCtrl,
                  onChanged: ctrl.setSelectedDeviceId,
                  decoration: const InputDecoration(
                    labelText: 'HA device_id (optional)',
                    hintText: '8f3c2a1b…',
                    border: OutlineInputBorder(),
                    isDense: true,
                  ),
                ),
              ),
          ],
        ),
      ),
    );
  }

  Widget _buildPreviewColumn(HaDashboardController ctrl) {
    final yaml = ctrl.generateYaml();
    final canSend =
        ctrl.isConnected &&
        ctrl.selectedDeviceId.trim().isNotEmpty &&
        ctrl.sendStatus is! HaSending;

    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Card(
          child: Padding(
            padding: const EdgeInsets.all(14),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                Wrap(
                  spacing: 8,
                  runSpacing: 6,
                  crossAxisAlignment: WrapCrossAlignment.center,
                  children: [
                    const Text(
                      'Pixel-Exact ODL Preview',
                      style: TextStyle(
                        fontSize: 14,
                        fontWeight: FontWeight.w700,
                      ),
                    ),
                    for (final tpl in HaDashboardTemplate.presets)
                      ActionChip(
                        label: Text(tpl.name),
                        onPressed: () => ctrl.applyTemplate(tpl),
                      ),
                  ],
                ),
                const SizedBox(height: 10),
                HaWysiwygCanvas(controller: ctrl, maxHeight: 280),
                const SizedBox(height: 12),
                Wrap(
                  spacing: 6,
                  runSpacing: 6,
                  children: [
                    for (var i = 0; i < ctrl.elements.length; i++)
                      ChoiceChip(
                        key: ValueKey('ha_el_chip_$i'),
                        label: ConstrainedBox(
                          constraints: const BoxConstraints(maxWidth: 240),
                          child: Text(
                            ctrl.elements[i].summaryTitle,
                            overflow: TextOverflow.ellipsis,
                            maxLines: 1,
                          ),
                        ),
                        selected: ctrl.selectedIndex == i,
                        onSelected: (_) => ctrl.selectElement(i),
                      ),
                  ],
                ),
                const SizedBox(height: 10),
                Wrap(
                  spacing: 6,
                  runSpacing: 6,
                  children: [
                    for (final kind in const [
                      HaOdlElementType.text,
                      HaOdlElementType.icon,
                      HaOdlElementType.progressBar,
                      HaOdlElementType.plot,
                      HaOdlElementType.rectangle,
                      HaOdlElementType.line,
                      HaOdlElementType.qrcode,
                    ])
                      OutlinedButton.icon(
                        onPressed: () => ctrl.addElement(kind),
                        icon: const Icon(Icons.add, size: 15),
                        label: Text(kind.label),
                      ),
                  ],
                ),
              ],
            ),
          ),
        ),
        const SizedBox(height: 12),
        Card(
          child: Padding(
            padding: const EdgeInsets.all(14),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                Wrap(
                  spacing: 10,
                  runSpacing: 10,
                  crossAxisAlignment: WrapCrossAlignment.center,
                  children: [
                    FilledButton.icon(
                      key: const ValueKey('ha_copy_yaml_btn'),
                      onPressed: _copyYaml,
                      icon: const Icon(Icons.copy, size: 16),
                      label: const Text('Copy Home Assistant YAML'),
                    ),
                    OutlinedButton.icon(
                      key: const ValueKey('ha_import_yaml_btn'),
                      onPressed: _openImportDialog,
                      icon: const Icon(Icons.file_upload_outlined, size: 16),
                      label: const Text('Import YAML / JSON'),
                    ),
                    FilledButton.tonalIcon(
                      key: const ValueKey('ha_send_drawcustom_btn'),
                      onPressed: canSend ? ctrl.sendViaHomeAssistant : null,
                      icon: ctrl.sendStatus is HaSending
                          ? const SizedBox(
                              width: 14,
                              height: 14,
                              child: CircularProgressIndicator(strokeWidth: 2),
                            )
                          : const Icon(Icons.send, size: 16),
                      label: const Text('Send via Home Assistant'),
                    ),
                    TextButton.icon(
                      key: const ValueKey('ha_toggle_yaml_preview_btn'),
                      onPressed: () =>
                          setState(() => _showYamlPreview = !_showYamlPreview),
                      icon: Icon(
                        _showYamlPreview
                            ? Icons.expand_less
                            : Icons.code_rounded,
                        size: 16,
                      ),
                      label: Text(_showYamlPreview ? 'Hide YAML' : 'View YAML'),
                    ),
                  ],
                ),
                if (_showYamlPreview) ...[
                  const SizedBox(height: 10),
                  SegmentedButton<HaYamlMode>(
                    segments: const [
                      ButtonSegment(
                        value: HaYamlMode.actionCall,
                        label: Text('Action Call'),
                      ),
                      ButtonSegment(
                        value: HaYamlMode.fullAutomation,
                        label: Text('Full Automation'),
                      ),
                    ],
                    selected: {ctrl.yamlMode},
                    onSelectionChanged: (s) => ctrl.setYamlMode(s.first),
                  ),
                  const SizedBox(height: 10),
                  Container(
                    key: const ValueKey('ha_yaml_preview_box'),
                    padding: const EdgeInsets.all(12),
                    decoration: BoxDecoration(
                      color: StudioColors.charcoal,
                      borderRadius: BorderRadius.circular(StudioRadii.control),
                    ),
                    child: SelectableText(
                      yaml,
                      style: const TextStyle(
                        fontFamily: 'monospace',
                        fontSize: 12,
                        color: StudioColors.onBezelInk,
                      ),
                    ),
                  ),
                ],
              ],
            ),
          ),
        ),
      ],
    );
  }

  Widget _buildInspectorColumn(HaDashboardController ctrl) {
    return HaElementInspector(controller: ctrl);
  }
}

class _SendStatusBanner extends StatelessWidget {
  const _SendStatusBanner({required this.isError, required this.text});

  final bool isError;
  final String text;

  @override
  Widget build(BuildContext context) {
    return Container(
      key: ValueKey(isError ? 'ha_send_error_banner' : 'ha_send_ok_banner'),
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 10),
      decoration: BoxDecoration(
        color: isError
            ? StudioColors.terracottaSoft
            : StudioColors.statusActiveBg,
        borderRadius: BorderRadius.circular(StudioRadii.control),
      ),
      child: Row(
        children: [
          Icon(
            isError ? Icons.error_outline : Icons.check_circle_outline,
            size: 18,
            color: isError
                ? StudioColors.crimsonAccent
                : StudioColors.statusActiveInk,
          ),
          const SizedBox(width: 8),
          Expanded(
            child: Text(
              text,
              style: TextStyle(
                fontSize: 12.5,
                fontWeight: FontWeight.w600,
                color: isError
                    ? StudioColors.crimsonAccent
                    : StudioColors.statusActiveInk,
              ),
            ),
          ),
        ],
      ),
    );
  }
}
