// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../ble/universal_ble_adapter.dart';
import '../bridge/studio_prefs_controller.dart';
import '../editor/photo_editor_controller.dart' show kStandardDitherMethods;
import '../fleet/claim_tag_sheet.dart';
import '../fleet/fleet_controller.dart';
import '../fleet/fleet_models.dart';
import '../gallery/playlist_runtime.dart';
import '../shell/studio_capabilities.dart';
import '../theme/studio_theme.dart';
import '../widgets/studio_primitives.dart';
import 'display_screen_widgets.dart';

const List<(String id, String label)> kStudioTonePresetOptions = [
  ('auto', 'Auto'),
  ('balanced', 'Balanced'),
  ('vivid', 'Vivid'),
  ('portrait', 'Portrait'),
  ('crisp_bw', 'Crisp B&W'),
];

const List<(String id, String label)> kStudioFitModeOptions = [
  ('cover', 'Cover'),
  ('contain', 'Contain'),
  ('stretch', 'Stretch'),
];

/// Section 1: Appearance & Units (`OD-188`).
class SettingsAppearanceSection extends StatelessWidget {
  const SettingsAppearanceSection({super.key, required this.prefsController});

  final StudioPrefsController prefsController;

  @override
  Widget build(BuildContext context) {
    final prefs = prefsController.prefs;
    return StudioCardSection(
      title: 'Appearance & Units',
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          const _SettingLabel('Temperature Unit'),
          const SizedBox(height: 8),
          SegmentedButton<String>(
            key: const ValueKey('settings_temp_unit_segmented'),
            segments: const [
              ButtonSegment(value: 'system', label: Text('System')),
              ButtonSegment(value: 'f', label: Text('°F')),
              ButtonSegment(value: 'c', label: Text('°C')),
            ],
            selected: {prefs.temperatureUnit},
            onSelectionChanged: (sel) {
              if (sel.isNotEmpty) {
                unawaited(prefsController.setTemperatureUnit(sel.first));
              }
            },
          ),
          const Divider(height: 22),
          const _SettingLabel('Clock Format'),
          const SizedBox(height: 8),
          SegmentedButton<String>(
            key: const ValueKey('settings_clock_format_segmented'),
            segments: const [
              ButtonSegment(value: 'system', label: Text('System')),
              ButtonSegment(value: '12h', label: Text('12h')),
              ButtonSegment(value: '24h', label: Text('24h')),
            ],
            selected: {prefs.clockFormat},
            onSelectionChanged: (sel) {
              if (sel.isNotEmpty) {
                unawaited(prefsController.setClockFormat(sel.first));
              }
            },
          ),
          const Divider(height: 22),
          const _SettingLabel('Default Photo Framing'),
          const SizedBox(height: 8),
          SegmentedButton<String>(
            key: const ValueKey('settings_fit_mode_segmented'),
            segments: [
              for (final (id, label) in kStudioFitModeOptions)
                ButtonSegment(value: id, label: Text(label)),
            ],
            selected: {prefs.defaultFitMode},
            onSelectionChanged: (sel) {
              if (sel.isNotEmpty) {
                unawaited(prefsController.setDefaultFitMode(sel.first));
              }
            },
          ),
          const Divider(height: 22),
          const _SettingLabel('Default Tone Preset'),
          const SizedBox(height: 8),
          Wrap(
            spacing: 6,
            runSpacing: 6,
            children: [
              for (final (id, label) in kStudioTonePresetOptions)
                ChoiceChip(
                  key: ValueKey('settings_tone_$id'),
                  label: Text(label),
                  selected: prefs.defaultTonePreset == id,
                  onSelected: (_) =>
                      unawaited(prefsController.setDefaultTonePreset(id)),
                ),
            ],
          ),
          const Divider(height: 22),
          const _SettingLabel('Default Dither Method'),
          const SizedBox(height: 8),
          Wrap(
            spacing: 6,
            runSpacing: 6,
            children: [
              for (final alg in kStandardDitherMethods)
                ChoiceChip(
                  key: ValueKey('settings_dither_${alg.id}'),
                  label: Text(alg.name),
                  selected: prefs.defaultDitherMethod == alg.id,
                  onSelected: (_) =>
                      unawaited(prefsController.setDefaultDitherMethod(alg.id)),
                ),
            ],
          ),
          const Divider(height: 22),
          Row(
            children: [
              const Expanded(child: _SettingLabel('Default DBS Passes')),
              Text(
                '${prefs.defaultDbsPasses}',
                key: const ValueKey('settings_dbs_passes_value'),
                style: const TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w700,
                  color: StudioColors.terracotta,
                ),
              ),
            ],
          ),
          Slider(
            key: const ValueKey('settings_dbs_passes_slider'),
            value: prefs.defaultDbsPasses.clamp(0, 10).toDouble(),
            min: 0,
            max: 10,
            divisions: 10,
            activeColor: StudioColors.terracotta,
            onChanged: (v) =>
                unawaited(prefsController.setDefaultDbsPasses(v.round())),
          ),
          SwitchListTile(
            key: const ValueKey('settings_show_telemetry_switch'),
            contentPadding: EdgeInsets.zero,
            dense: true,
            title: const Text('Show Telemetry Charts'),
            subtitle: const Text(
              'Display persisted battery and temperature sparklines',
            ),
            value: prefs.showTelemetryCharts,
            onChanged: (v) =>
                unawaited(prefsController.setShowTelemetryCharts(v)),
          ),
        ],
      ),
    );
  }
}

/// Section 2: Transports & Discovery (`OD-188`).
class SettingsTransportsSection extends StatelessWidget {
  const SettingsTransportsSection({
    super.key,
    required this.ble,
    required this.onShowSnack,
  });

  final BleBridgeController ble;
  final ValueChanged<String> onShowSnack;

  @override
  Widget build(BuildContext context) {
    final ignoredTags = ble.ignoredTags;
    final ignoredCount = ignoredTags.length;
    return StudioCardSection(
      title: 'Transports & Discovery',
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Icon(
                ble.isScanning ? Icons.bluetooth_searching : Icons.bluetooth,
                size: 18,
                color: StudioColors.terracotta,
              ),
              const SizedBox(width: 8),
              Expanded(
                child: Text(
                  'BLE: ${ble.isScanning ? 'Scanning' : 'Idle'} · '
                  '${ble.visibleTags.length} display${ble.visibleTags.length == 1 ? '' : 's'} visible',
                  key: const ValueKey('settings_ble_status_text'),
                  style: const TextStyle(
                    fontSize: 13,
                    fontWeight: FontWeight.w500,
                    color: StudioColors.charcoal,
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 12),
          Wrap(
            spacing: 8,
            runSpacing: 8,
            children: [
              FilledButton.icon(
                key: const ValueKey('settings_scan_toggle_button'),
                onPressed: () {
                  if (ble.isScanning) {
                    unawaited(ble.stopScan());
                  } else {
                    unawaited(ble.startScan());
                  }
                },
                icon: Icon(
                  ble.isScanning ? Icons.stop : Icons.search,
                  size: 16,
                ),
                label: Text(ble.isScanning ? 'Stop Scan' : 'Scan Displays'),
              ),
              OutlinedButton.icon(
                key: const ValueKey('settings_add_lan_button'),
                onPressed: () async {
                  final result =
                      await showDialog<({String host, int port, String? name})>(
                        context: context,
                        builder: (_) => const AddLanDisplayDialog(),
                      );
                  if (result != null) {
                    ble.addLanEndpoint(
                      host: result.host,
                      port: result.port,
                      name: result.name,
                    );
                    onShowSnack(
                      'Added LAN display ${result.host}:${result.port}',
                    );
                  }
                },
                icon: const Icon(Icons.lan_outlined, size: 16),
                label: const Text('Add LAN Display'),
              ),
              if (ignoredCount > 0)
                OutlinedButton.icon(
                  key: const ValueKey('settings_restore_ignored_button'),
                  onPressed: () {
                    for (final tag in List.of(ignoredTags)) {
                      ble.restoreIgnoredTag(tag.deviceKey);
                    }
                    onShowSnack('Restored $ignoredCount ignored display(s)');
                  },
                  icon: const Icon(Icons.restore, size: 16),
                  label: Text('Restore Ignored ($ignoredCount)'),
                ),
            ],
          ),
        ],
      ),
    );
  }
}

/// Section 3: Vault & Security (`OD-188`).
class SettingsVaultSection extends StatelessWidget {
  const SettingsVaultSection({
    super.key,
    required this.fleet,
    required this.ble,
  });

  final FleetController fleet;
  final BleBridgeController ble;

  @override
  Widget build(BuildContext context) {
    final devices = fleet.vault.devices;
    final claimedCount = devices
        .where((d) => d.claimState == FleetClaimState.claimed)
        .length;
    final sec2Slots = devices
        .where((d) => d.authProtocol == FleetAuthProtocol.sec2Ecdh)
        .length;
    final legacySlots = devices
        .where((d) => d.authProtocol == FleetAuthProtocol.v1Challenge)
        .length;

    return StudioCardSection(
      title: 'Vault & Security',
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(
            'Claimed devices: $claimedCount · SEC2: $sec2Slots · Legacy v1: $legacySlots',
            key: const ValueKey('settings_vault_summary_text'),
            style: const TextStyle(
              fontSize: 13,
              fontWeight: FontWeight.w500,
              color: StudioColors.charcoal,
            ),
          ),
          const SizedBox(height: 10),
          OutlinedButton.icon(
            key: const ValueKey('settings_claim_tag_button'),
            onPressed: () {
              final candidates = [
                for (final tag in ble.visibleTags)
                  FleetTagEntry(
                    deviceKey: tag.deviceKey,
                    hardwareKey: fleet.canonicalizeTargetId(tag.deviceKey),
                    displayName: ble.displayNameForKey(tag.deviceKey),
                    panelSubtitle: tag.deviceKey,
                    connected: true,
                    bleReachable: !tag.deviceKey.startsWith('lan:'),
                    lanReachable: tag.deviceKey.startsWith('lan:'),
                    isUploading: ble.isUploadingDevice(tag.deviceKey),
                    isProbing:
                        ble.isProbing && ble.probingDeviceKey == tag.deviceKey,
                    claimState: ble.isClaimed(tag.deviceKey)
                        ? FleetClaimState.claimed
                        : FleetClaimState.unclaimed,
                    authProtocol: FleetAuthProtocol.none,
                    compatibility: const FleetCompatibility(),
                    telemetry: fleet.telemetryFor(
                      fleet.canonicalizeTargetId(tag.deviceKey),
                    ),
                  ),
              ];
              unawaited(
                showModalBottomSheet<void>(
                  context: context,
                  isScrollControlled: true,
                  builder: (_) => AddAndClaimTagSheet(
                    fleet: fleet,
                    candidates: candidates,
                    isScanning: ble.isScanning,
                    onScanToggle: () => unawaited(
                      ble.isScanning ? ble.stopScan() : ble.startScan(),
                    ),
                    onClaimSucceeded: (entry) => ble.claimTag(entry.deviceKey),
                  ),
                ),
              );
            },
            icon: const Icon(Icons.verified_user_outlined, size: 16),
            label: const Text('Claim New Tag'),
          ),
        ],
      ),
    );
  }
}

/// Section 4: Background Mirroring & Schedules (`OD-188`).
class SettingsAutomationSummarySection extends StatelessWidget {
  const SettingsAutomationSummarySection({
    super.key,
    required this.capabilities,
    required this.playlistRuntime,
  });

  final StudioCapabilities capabilities;
  final PlaylistRuntime? playlistRuntime;

  @override
  Widget build(BuildContext context) {
    final hasTimer = playlistRuntime?.hasActiveTimer ?? false;
    final armedDeadline = playlistRuntime?.armedDeadlineUtc;

    return StudioCardSection(
      title: 'Background Mirroring & Schedules',
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          ValueListenableBuilder<String>(
            valueListenable: studioClockFormat,
            builder: (context, clockPref, _) => Text(
              hasTimer && armedDeadline != null
                  ? 'Playlist scheduler active · next run ${formatClockTime(armedDeadline.toLocal(), clockFormatOverride: clockPref)}'
                  : 'Playlist scheduler ready (no active timer armed)',
              key: const ValueKey('settings_playlists_summary_text'),
              style: const TextStyle(
                fontSize: 13,
                fontWeight: FontWeight.w500,
                color: StudioColors.charcoal,
              ),
            ),
          ),
          if (capabilities.hasAnyMirrorSource) ...[
            const SizedBox(height: 8),
            const Row(
              key: ValueKey('settings_android_mirror_status'),
              children: [
                Icon(
                  Icons.notifications_active_outlined,
                  size: 16,
                  color: StudioColors.sageSuccess,
                ),
                SizedBox(width: 6),
                Expanded(
                  child: Text(
                    'Android Mirroring available — configure rules & widget boards in Automate.',
                    style: TextStyle(
                      fontSize: 12,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                ),
              ],
            ),
          ],
        ],
      ),
    );
  }
}

class _SettingLabel extends StatelessWidget {
  const _SettingLabel(this.text);

  final String text;

  @override
  Widget build(BuildContext context) {
    return Text(
      text,
      style: const TextStyle(
        fontSize: 13,
        fontWeight: FontWeight.w600,
        color: StudioColors.charcoal,
      ),
    );
  }
}
