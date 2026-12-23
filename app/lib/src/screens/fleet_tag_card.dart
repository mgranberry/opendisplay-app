part of 'fleet_screen.dart';

class _FleetTagCard extends StatelessWidget {
  const _FleetTagCard({
    required this.entry,
    required this.ble,
    required this.cardCallbacks,
    required this.onOpenTelemetryVault,
    this.compactGrid = false,
  });

  final FleetTagEntry entry;
  final BleBridgeController ble;
  final DisplayCardViewCallbacks cardCallbacks;
  final VoidCallback onOpenTelemetryVault;
  final bool compactGrid;

  @override
  Widget build(BuildContext context) {
    return ValueListenableBuilder<String>(
      valueListenable: studioTemperatureUnit,
      builder: (context, tempPref, _) {
        final telemetry = entry.telemetry;
        final lastSent = cardCallbacks.lastSentPreviews[entry.deviceKey];
        final batteryLabel = telemetry.latestBatteryPercent != null
            ? '${telemetry.latestBatteryPercent}% Battery'
            : telemetry.latestBatteryMv != null
            ? '${telemetry.latestBatteryMv}mV'
            : 'Battery —';
        final tempLabel = telemetry.latestTemperatureC != null
            ? formatDeviceTemperature(
                telemetry.latestTemperatureC,
                temperatureUnitOverride: tempPref,
              )
            : null;
        final statusParts = <String>[
          entry.connected ? 'Active' : 'Offline',
          batteryLabel,
          ?tempLabel,
          if (entry.lanReachable)
            entry.lanTransportLabel
          else if (entry.bleReachable)
            'BLE',
        ];

        return Card(
          key: ValueKey('fleet_tag_card_${entry.hardwareKey}'),
          child: InkWell(
            borderRadius: BorderRadius.circular(StudioRadii.card),
            onTap: onOpenTelemetryVault,
            child: Padding(
              padding: const EdgeInsets.all(14),
              child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                // Simulated e-paper live display thumbnail
                Container(
                  width: 68,
                  height: 54,
                  decoration: BoxDecoration(
                    color: StudioColors.epaperSubstrate,
                    borderRadius: BorderRadius.circular(8),
                    border: Border.all(color: StudioColors.hairline),
                  ),
                  clipBehavior: Clip.antiAlias,
                  child: lastSent != null
                      ? RawImage(image: lastSent.image, fit: BoxFit.cover)
                      : Center(
                          child: Icon(
                            Icons.photo_outlined,
                            size: 22,
                            color: StudioColors.mutedInk.withValues(alpha: 0.7),
                          ),
                        ),
                ),
                const SizedBox(width: 12),
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Row(
                        children: [
                          Expanded(
                            child: Text(
                              entry.displayName,
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                              style: const TextStyle(
                                fontSize: 15,
                                fontWeight: FontWeight.w700,
                                color: StudioColors.charcoal,
                              ),
                            ),
                          ),
                          _ClaimPill(
                            claimState: entry.claimState,
                            authProtocol: entry.authProtocol,
                          ),
                        ],
                      ),
                      const SizedBox(height: 2),
                      Text(
                        entry.panelSubtitle,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 12,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                      const SizedBox(height: 4),
                      Text(
                        statusParts.join(' · '),
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 12,
                          fontWeight: FontWeight.w500,
                          color: StudioColors.charcoal,
                        ),
                      ),
                      const SizedBox(height: 2),
                      Text(
                        telemetry.isStale
                            ? 'Stale telemetry · ${telemetry.ageLabel}'
                            : 'Updated ${telemetry.ageLabel}',
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: TextStyle(
                          fontSize: 11,
                          fontWeight: telemetry.isStale
                              ? FontWeight.w600
                              : FontWeight.w400,
                          color: telemetry.isStale
                              ? StudioColors.crimsonAccent
                              : StudioColors.mutedInk,
                        ),
                      ),
                    ],
                  ),
                ),
              ],
            ),
            const SizedBox(height: 10),
            // Per-device transport availability, compatibility & stale telemetry badges
            Wrap(
              spacing: 6,
              runSpacing: 4,
              crossAxisAlignment: WrapCrossAlignment.center,
              children: [
                TransportAvailabilityStrip(
                  key: ValueKey('transport_badge_${entry.hardwareKey}'),
                  availability:
                      entry.routeAvailability ??
                      TransportRouteAvailability(
                        bleConfigured: true,
                        bleAvailable: entry.bleReachable,
                        lanEndpoint: entry.lanEndpoint,
                        lanAvailable: entry.lanReachable,
                        preferredAutoRoute: entry.lanReachable
                            ? 'lan'
                            : (entry.bleReachable ? 'ble' : null),
                      ),
                  compact: true,
                  keyPrefix: 'fleet_route_${entry.hardwareKey}',
                  onToggleRoute: (routeKind) =>
                      ble.toggleRoutePreference(entry.deviceKey, routeKind),
                ),
                if (telemetry.isStale)
                  _TagBadge(
                    key: ValueKey('stale_badge_${entry.hardwareKey}'),
                    label: 'Stale telemetry',
                    color: StudioColors.crimsonAccent,
                  ),
                for (final badge in entry.compatibility.activeBadges)
                  _TagBadge(label: badge, color: StudioColors.terracotta),
                if (entry.vaultDevice != null &&
                    entry.vaultDevice!.keySlots.isNotEmpty)
                  _TagBadge(
                    label:
                        'Vault: ${entry.vaultDevice!.keySlots.length} slot${entry.vaultDevice!.keySlots.length == 1 ? '' : 's'}',
                    color: StudioColors.sageSuccess,
                  ),
              ],
            ),
            if (compactGrid) const Spacer() else const SizedBox(height: 10),
            // Action buttons matching Mockup 3 Screen 3 (`Update`, `Rotate`, `Settings` + `Telemetry & Vault`)
            Wrap(
              spacing: 8,
              runSpacing: 6,
              children: [
                OutlinedButton.icon(
                  onPressed: cardCallbacks.onSendToSelectedTag,
                  style: OutlinedButton.styleFrom(
                    visualDensity: VisualDensity.compact,
                    padding: const EdgeInsets.symmetric(
                      horizontal: 10,
                      vertical: 6,
                    ),
                  ),
                  icon: const Icon(Icons.refresh, size: 15),
                  label: const Text('Update', style: TextStyle(fontSize: 12)),
                ),
                OutlinedButton.icon(
                  onPressed: () =>
                      unawaited(cardCallbacks.intake.rotateClockwise()),
                  style: OutlinedButton.styleFrom(
                    visualDensity: VisualDensity.compact,
                    padding: const EdgeInsets.symmetric(
                      horizontal: 10,
                      vertical: 6,
                    ),
                  ),
                  icon: const Icon(Icons.rotate_right, size: 15),
                  label: const Text('Rotate', style: TextStyle(fontSize: 12)),
                ),
                OutlinedButton.icon(
                  key: ValueKey('telemetry_vault_button_${entry.hardwareKey}'),
                  onPressed: onOpenTelemetryVault,
                  style: OutlinedButton.styleFrom(
                    visualDensity: VisualDensity.compact,
                    padding: const EdgeInsets.symmetric(
                      horizontal: 10,
                      vertical: 6,
                    ),
                  ),
                  icon: const Icon(Icons.settings_outlined, size: 15),
                  label: const Text('Settings', style: TextStyle(fontSize: 12)),
                ),
              ],
            ),
          ],
        ),
      ),
      ),
    );
      },
    );
  }
}

