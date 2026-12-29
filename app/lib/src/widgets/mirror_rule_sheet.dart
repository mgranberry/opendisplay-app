// ignore_for_file: deprecated_member_use
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../android/mirror_rules.dart';
import '../theme/studio_theme.dart';
import 'mirror_rule_config_controller.dart';
import 'mirror_rule_form_sections.dart';

export 'mirror_rule_config_controller.dart';

/// Shows the modal configuration sheet for a [MirrorRule] and returns the
/// updated rule if the user tapped Save, or `null` if cancelled.
Future<MirrorRule?> showMirrorRuleConfigSheet({
  required BuildContext context,
  required MirrorRule rule,
  required List<MirrorRuleTargetOption> targets,
  Uint8List? previewPng,
  Future<Uint8List?> Function()? loadPreview,
  double previewAspectRatio = 800 / 480,
}) {
  return showModalBottomSheet<MirrorRule>(
    context: context,
    isScrollControlled: true,
    useSafeArea: true,
    backgroundColor: StudioColors.surfaceCard,
    shape: const RoundedRectangleBorder(
      borderRadius: BorderRadius.vertical(top: Radius.circular(20)),
    ),
    builder: (ctx) => MirrorRuleConfigSheet(
      rule: rule,
      targets: targets,
      previewPng: previewPng,
      loadPreview: loadPreview,
      previewAspectRatio: previewAspectRatio,
    ),
  );
}

class MirrorRuleConfigSheet extends StatefulWidget {
  const MirrorRuleConfigSheet({
    super.key,
    required this.rule,
    required this.targets,
    this.previewPng,
    this.loadPreview,
    this.previewAspectRatio = 800 / 480,
  });

  final MirrorRule rule;
  final List<MirrorRuleTargetOption> targets;
  final Uint8List? previewPng;
  final Future<Uint8List?> Function()? loadPreview;
  final double previewAspectRatio;

  @override
  State<MirrorRuleConfigSheet> createState() => _MirrorRuleConfigSheetState();
}

class _MirrorRuleConfigSheetState extends State<MirrorRuleConfigSheet> {
  late final MirrorRuleConfigController _controller;

  static const _minOptions = [30, 60, 120, 300, 900, 1800];
  static const _heartbeatOptions = <int?>[null, 300, 900, 1800, 3600];
  static const _refreshModes = ['full', 'fast', 'partial'];
  static const _fullEveryOptions = [0, 5, 10, 20];

  @override
  void initState() {
    super.initState();
    _controller = MirrorRuleConfigController(
      initialRule: widget.rule,
      initialPreviewPng: widget.previewPng,
      loadPreview: widget.loadPreview,
    );
  }

  @override
  void didUpdateWidget(covariant MirrorRuleConfigSheet oldWidget) {
    super.didUpdateWidget(oldWidget);
    _controller.syncWidget(
      rule: widget.rule,
      previewPng: widget.previewPng,
      loadPreview: widget.loadPreview,
    );
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  void _save() {
    Navigator.of(context).pop(_controller.buildUpdatedRule());
  }

  @override
  Widget build(BuildContext context) {
    final maxH = MediaQuery.sizeOf(context).height * 0.88;
    return ListenableBuilder(
      listenable: _controller,
      builder: (context, _) {
        final selected = _controller.selectedTargets;
        final knownTargets = <MirrorRuleTargetOption>[
          ...widget.targets,
          for (final key in selected)
            if (!widget.targets.any((t) => t.deviceKey == key))
              MirrorRuleTargetOption(deviceKey: key, friendlyName: key),
        ];

        return ConstrainedBox(
          constraints: BoxConstraints(maxHeight: maxH),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              MirrorRuleSheetHeader(
                title: widget.rule.label,
                onClose: () => Navigator.of(context).pop(),
              ),
              const Divider(height: 1),
              Flexible(
                child: SingleChildScrollView(
                  padding: const EdgeInsets.fromLTRB(20, 14, 20, 16),
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      MirrorRuleTargetsSection(
                        targets: knownTargets,
                        selectedTargets: selected,
                        onToggle: _controller.toggleTarget,
                      ),
                      const SizedBox(height: 16),
                      MirrorRuleIntervalChoiceSection(
                        title: 'Update Cadence',
                        subtitle:
                            'How often to refresh your display when something changes.',
                        options: _minOptions,
                        selected: _controller.minIntervalSeconds,
                        onSelect: _controller.setMinIntervalSeconds,
                      ),
                      const SizedBox(height: 14),
                      Material(
                        color: StudioColors.canvas,
                        shape: RoundedRectangleBorder(
                          borderRadius: BorderRadius.circular(12),
                          side: const BorderSide(color: StudioColors.hairline),
                        ),
                        clipBehavior: Clip.antiAlias,
                        child: Theme(
                          data: Theme.of(context).copyWith(
                            dividerColor: Colors.transparent,
                          ),
                          child: ExpansionTile(
                            key: const ValueKey('mirror_rule_advanced_options'),
                            initiallyExpanded: _controller.watchRegion != null,
                            tilePadding: const EdgeInsets.symmetric(
                              horizontal: 12,
                              vertical: 2,
                            ),
                            childrenPadding: const EdgeInsets.fromLTRB(
                              12,
                              0,
                              12,
                              12,
                            ),
                            title: const Text(
                              'Advanced options',
                              style: TextStyle(
                                fontSize: 13,
                                fontWeight: FontWeight.w600,
                                color: StudioColors.charcoal,
                              ),
                            ),
                            subtitle: const Text(
                              'Watch region, heartbeat & e-paper refresh mode',
                              style: TextStyle(
                                fontSize: 11.5,
                                color: StudioColors.mutedInk,
                              ),
                            ),
                            children: [
                              MirrorRuleTriggerSection(
                                controller: _controller,
                                previewAspectRatio: widget.previewAspectRatio,
                              ),
                              const SizedBox(height: 14),
                              MirrorRuleHeartbeatChoiceSection(
                                options: _heartbeatOptions,
                                selected: _controller.maxIntervalSeconds,
                                onSelect: _controller.setMaxIntervalSeconds,
                              ),
                              const SizedBox(height: 14),
                              MirrorRuleRefreshStyleSection(
                                refreshModes: _refreshModes,
                                fullEveryOptions: _fullEveryOptions,
                                refreshMode: _controller.refreshMode,
                                fullRefreshEvery: _controller.fullRefreshEvery,
                                onSelectMode: _controller.setRefreshMode,
                                onSelectFullEvery:
                                    _controller.setFullRefreshEvery,
                              ),
                            ],
                          ),
                        ),
                      ),
                    ],
                  ),
                ),
              ),
              const Divider(height: 1),
              Padding(
                padding: const EdgeInsets.fromLTRB(20, 10, 20, 14),
                child: Row(
                  children: [
                    Expanded(
                      child: FilledButton(
                        onPressed: _save,
                        child: const Text('Save Rule'),
                      ),
                    ),
                  ],
                ),
              ),
            ],
          ),
        );
      },
    );
  }
}
