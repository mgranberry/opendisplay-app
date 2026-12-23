part of 'fleet_screen.dart';

class _DesktopFleetSidebar extends StatelessWidget {
  const _DesktopFleetSidebar({
    required this.entries,
    required this.vault,
    required this.isScanning,
    required this.onSelectEntry,
  });

  final List<FleetTagEntry> entries;
  final FleetVaultSnapshot vault;
  final bool isScanning;
  final ValueChanged<FleetTagEntry> onSelectEntry;

  @override
  Widget build(BuildContext context) {
    final bleCount = entries.where((e) => e.bleReachable).length;
    final threadCount = entries.where((e) => e.isThreadLink).length;
    final wifiCount = entries.where((e) => e.isWifiLink).length;
    final legacyLanCount = entries
        .where((e) => e.lanReachable && !e.isThreadLink && !e.isWifiLink)
        .length;
    final uploading = entries.where((e) => e.isUploading || e.isProbing).toList();

    return ColoredBox(
      color: StudioColors.surfaceCard,
      child: ListView(
        padding: const EdgeInsets.all(16),
        children: [
          const Text(
            'Tag Dispatch Queue',
            style: TextStyle(
              fontSize: 13.5,
              fontWeight: FontWeight.w700,
              color: StudioColors.charcoal,
            ),
          ),
          const SizedBox(height: 8),
          if (uploading.isEmpty)
            const Text(
              'Idle · Ready to dispatch to connected tags',
              style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
            )
          else
            for (final item in uploading) ...[
              ListTile(
                dense: true,
                contentPadding: EdgeInsets.zero,
                leading: const SizedBox(
                  width: 16,
                  height: 16,
                  child: CircularProgressIndicator(
                    strokeWidth: 2,
                    color: StudioColors.terracotta,
                  ),
                ),
                title: Text(
                  item.displayName,
                  style: const TextStyle(
                    fontSize: 12.5,
                    fontWeight: FontWeight.w600,
                  ),
                ),
                subtitle: Text(
                  '${item.isUploading ? 'Uploading frame…' : 'Probing config…'}'
                  ' · ${item.lanReachable ? item.lanTransportLabel : 'BLE'}',
                  style: const TextStyle(fontSize: 11.5),
                ),
              ),
            ],
          const Divider(height: 24),
          const Text(
            'BLE / Thread / Wi-Fi / Vault',
            style: TextStyle(
              fontSize: 13.5,
              fontWeight: FontWeight.w700,
              color: StudioColors.charcoal,
            ),
          ),
          const SizedBox(height: 8),
          _SidebarStatusRow(
            icon: Icons.bluetooth,
            label: 'BLE Reachable',
            value: isScanning ? '$bleCount (Scanning)' : '$bleCount',
          ),
          const SizedBox(height: 6),
          _SidebarStatusRow(
            icon: Icons.hub_outlined,
            label: 'Thread',
            value: '$threadCount',
          ),
          const SizedBox(height: 6),
          _SidebarStatusRow(
            icon: Icons.wifi,
            label: 'Wi-Fi',
            value: '$wifiCount',
          ),
          if (legacyLanCount > 0) ...[
            const SizedBox(height: 6),
            _SidebarStatusRow(
              icon: Icons.lan,
              label: 'LAN',
              value: '$legacyLanCount',
            ),
          ],
          const SizedBox(height: 6),
          _SidebarStatusRow(
            icon: Icons.verified_user_outlined,
            label: 'Vault Claimed',
            value: '${vault.claimedCount} (${vault.lockedCount} locked)',
          ),
          const Divider(height: 24),
          const Text(
            'Battery Health',
            style: TextStyle(
              fontSize: 13.5,
              fontWeight: FontWeight.w700,
              color: StudioColors.charcoal,
            ),
          ),
          const SizedBox(height: 10),
          if (entries.isEmpty)
            const Text(
              'No tags discovered yet',
              style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
            )
          else
            for (final entry in entries) ...[
              InkWell(
                borderRadius: BorderRadius.circular(8),
                onTap: () => onSelectEntry(entry),
                child: Padding(
                  padding: const EdgeInsets.symmetric(vertical: 4),
                  child: BatteryHealthBar(
                    label: entry.displayName,
                    batteryPercent: entry.telemetry.latestBatteryPercent,
                    batteryMv: entry.telemetry.latestBatteryMv,
                    isStale: entry.telemetry.isStale,
                  ),
                ),
              ),
              const SizedBox(height: 8),
            ],
        ],
      ),
    );
  }
}

class _SidebarStatusRow extends StatelessWidget {
  const _SidebarStatusRow({
    required this.icon,
    required this.label,
    required this.value,
  });

  final IconData icon;
  final String label;
  final String value;

  @override
  Widget build(BuildContext context) {
    return Row(
      children: [
        Icon(icon, size: 16, color: StudioColors.terracotta),
        const SizedBox(width: 8),
        Expanded(
          child: Text(
            label,
            style: const TextStyle(fontSize: 12, color: StudioColors.charcoal),
          ),
        ),
        Text(
          value,
          style: const TextStyle(
            fontSize: 12,
            fontWeight: FontWeight.w600,
            color: StudioColors.mutedInk,
          ),
        ),
      ],
    );
  }
}

class _ClaimPill extends StatelessWidget {
  const _ClaimPill({required this.claimState, required this.authProtocol});

  final FleetClaimState claimState;
  final FleetAuthProtocol authProtocol;

  @override
  Widget build(BuildContext context) {
    final color = switch (claimState) {
      FleetClaimState.claimed => StudioColors.sageSuccess,
      FleetClaimState.locked => StudioColors.crimsonAccent,
      FleetClaimState.unclaimed => StudioColors.mutedInk,
    };
    final label =
        claimState == FleetClaimState.claimed &&
            authProtocol == FleetAuthProtocol.sec2Ecdh
        ? 'Claimed (SEC2)'
        : claimState.label;
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 3),
      decoration: BoxDecoration(
        color: color.withValues(alpha: 0.12),
        borderRadius: BorderRadius.circular(StudioRadii.pill),
      ),
      child: Text(
        label,
        style: TextStyle(
          fontSize: 10.5,
          fontWeight: FontWeight.w600,
          color: color,
        ),
      ),
    );
  }
}

class _LanTransportBadge extends StatelessWidget {
  const _LanTransportBadge({super.key, required this.endpoint});

  final LanEndpoint? endpoint;

  @override
  Widget build(BuildContext context) {
    return TransportRouteBadge.forLan(endpoint, compact: true);
  }
}

class _TagBadge extends StatelessWidget {
  const _TagBadge({super.key, required this.label, required this.color});

  final String label;
  final Color color;

  @override
  Widget build(BuildContext context) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 2.5),
      decoration: BoxDecoration(
        color: color.withValues(alpha: 0.1),
        borderRadius: BorderRadius.circular(6),
        border: Border.all(color: color.withValues(alpha: 0.3)),
      ),
      child: Text(
        label,
        style: TextStyle(
          fontSize: 10.5,
          fontWeight: FontWeight.w600,
          color: color,
        ),
      ),
    );
  }
}
