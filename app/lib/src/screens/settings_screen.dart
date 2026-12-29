// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../ble/universal_ble_adapter.dart';
import '../bridge/studio_bridge.dart';
import '../bridge/studio_prefs_controller.dart';
import '../fleet/fleet_controller.dart';
import '../gallery/playlist_runtime.dart';
import '../providers/studio_providers.dart';
import '../shell/studio_capabilities.dart';
import '../theme/studio_theme.dart';
import '../widgets/studio_primitives.dart';
import 'settings_diagnostics_workbench.dart';
import 'settings_sections.dart';

/// Real Rust-persisted Studio Settings (`OD-188`) + collapsible Virtual
/// Scripted Device diagnostics workbench. Zero dead/placeholder toggles.
class SettingsScreen extends ConsumerWidget {
  const SettingsScreen({
    super.key,
    required this.wide,
    required this.controller,
    required this.ble,
    required this.decodedPreview,
    required this.prefsController,
    required this.onShowSnack,
    this.fleetController,
    this.capabilities,
    this.playlistRuntime,
  });

  final bool wide;
  final StudioUploadController controller;
  final BleBridgeController ble;
  final ui.Image? decodedPreview;
  final StudioPrefsController prefsController;
  final ValueChanged<String> onShowSnack;
  final FleetController? fleetController;
  final StudioCapabilities? capabilities;
  final PlaylistRuntime? playlistRuntime;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    // Watch Riverpod providers so changes propagate reactively even when
    // Settings is mounted via ProviderScope overrides.
    ref.watch(studioPrefsControllerProvider);
    ref.watch(bleBridgeControllerProvider);
    final FleetController activeFleet =
        fleetController ?? ref.watch(fleetControllerProvider);
    final StudioCapabilities activeCaps =
        capabilities ?? ref.watch(studioCapabilitiesProvider);
    final activePlaylistRuntime =
        playlistRuntime ?? ref.watch(playlistRuntimeProvider);

    return ListenableBuilder(
      listenable: Listenable.merge([
        prefsController,
        ble,
        activeFleet,
        ?activePlaylistRuntime,
      ]),
      builder: (context, _) {
        return ListView(
          key: const ValueKey('settings_view'),
          padding: const EdgeInsets.all(16),
          children: [
            StudioPageContainer(
              maxWidth: StudioPageWidths.singleColumn,
              child: SettingsAppearanceSection(
                prefsController: prefsController,
              ),
            ),
            const SizedBox(height: 12),
            StudioPageContainer(
              maxWidth: StudioPageWidths.singleColumn,
              child: SettingsTransportsSection(
                ble: ble,
                onShowSnack: onShowSnack,
              ),
            ),
            const SizedBox(height: 12),
            StudioPageContainer(
              maxWidth: StudioPageWidths.singleColumn,
              child: SettingsVaultSection(fleet: activeFleet, ble: ble),
            ),
            const SizedBox(height: 12),
            StudioPageContainer(
              maxWidth: StudioPageWidths.singleColumn,
              child: SettingsAutomationSummarySection(
                capabilities: activeCaps,
                playlistRuntime: activePlaylistRuntime,
              ),
            ),
            const SizedBox(height: 12),
            StudioPageContainer(
              maxWidth: wide ? 1040.0 : StudioPageWidths.singleColumn,
              child: StudioCardSection(
                title: 'Diagnostics',
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    if (ble.lastReport != null) ...[
                      ListTile(
                        key: const ValueKey(
                          'settings_copy_transfer_report_tile',
                        ),
                        contentPadding: EdgeInsets.zero,
                        leading: const Icon(
                          Icons.copy_all_outlined,
                          color: StudioColors.terracotta,
                        ),
                        title: const Text(
                          'Copy Last Transfer Report (JSON)',
                          style: TextStyle(
                            fontSize: 14,
                            fontWeight: FontWeight.w500,
                          ),
                        ),
                        subtitle: Text(
                          'Last upload: ${ble.lastReport!.outcome} · ${ble.lastReport!.e2EUs} µs',
                          style: const TextStyle(fontSize: 12),
                        ),
                        onTap: () {
                          final json = ble.exportLastReportJson();
                          if (json != null) {
                            unawaited(
                              Clipboard.setData(ClipboardData(text: json)),
                            );
                            onShowSnack('Transfer report copied to clipboard');
                          }
                        },
                      ),
                      const Divider(height: 12),
                    ],
                    ExpansionTile(
                      key: const ValueKey('settings_virtual_device_expansion'),
                      tilePadding: EdgeInsets.zero,
                      childrenPadding: const EdgeInsets.only(top: 8),
                      title: const Text(
                        'Virtual Scripted Device (Diagnostics)',
                        style: TextStyle(
                          fontSize: 13,
                          fontWeight: FontWeight.w600,
                          color: StudioColors.charcoal,
                        ),
                      ),
                      subtitle: const Text(
                        'Local Rust transfer & preview harness',
                        style: TextStyle(
                          fontSize: 12,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                      children: [
                        SettingsDiagnosticsWorkbench(
                          wide: wide,
                          controller: controller,
                          decodedPreview: decodedPreview,
                        ),
                      ],
                    ),
                  ],
                ),
              ),
            ),
          ],
        );
      },
    );
  }
}
