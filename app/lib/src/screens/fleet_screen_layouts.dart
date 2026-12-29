part of 'fleet_screen.dart';

extension _FleetScreenLayouts on _FleetScreenState {
  Widget _buildMobileFleet(
    BuildContext context,
    List<FleetTagEntry> allEntries,
    List<FleetTagEntry> entries,
  ) {
    final ble = widget.ble;
    return RefreshIndicator(
      color: StudioColors.terracotta,
      onRefresh: () async {
        await Future.wait([
          ble.discoverAndPrefetchConfigs(requestPermissions: true),
          _fleet.refresh(),
        ]);
      },
      child: ListView(
        key: const ValueKey('tags_view'),
        physics: const AlwaysScrollableScrollPhysics(),
        padding: const EdgeInsets.all(16),
        children: [
          if (widget.showInlineSearch) ...[
            TextField(
              controller: _searchController,
              onChanged: widget.onSearchChanged,
              decoration: const InputDecoration(
                hintText: 'Search your tags...',
                prefixIcon: Icon(Icons.search, size: 18),
              ),
            ),
            const SizedBox(height: 12),
          ],
          DisplayPermissionBanner(
            status: ble.status,
            onRetry: () => unawaited(
              ble.discoverAndPrefetchConfigs(requestPermissions: true),
            ),
          ),
          if (ble.lastError != null) ...[
            Padding(
              padding: const EdgeInsets.only(bottom: 10),
              child: Text(
                ble.lastError!,
                style: const TextStyle(
                  fontSize: 12,
                  color: StudioColors.crimsonAccent,
                ),
              ),
            ),
          ],
          if (entries.isEmpty) ...[
            EmptyDisplaysCard(
              isScanning: ble.isScanning,
              onScan: () => unawaited(
                ble.discoverAndPrefetchConfigs(requestPermissions: true),
              ),
            ),
            const SizedBox(height: 12),
            Center(
              child: Wrap(
                spacing: 8,
                runSpacing: 8,
                alignment: WrapAlignment.center,
                children: [
                  OutlinedButton.icon(
                    key: const ValueKey('add_claim_new_tag_card'),
                    onPressed: () => unawaited(_openClaimSheet(allEntries)),
                    icon: const Icon(Icons.verified_user_outlined, size: 17),
                    label: const Text('Claim / Import Key'),
                  ),
                  OutlinedButton.icon(
                    onPressed: () => unawaited(_showAddLanDialog()),
                    icon: const Icon(Icons.lan_outlined, size: 17),
                    label: const Text('Add LAN Display'),
                  ),
                ],
              ),
            ),
          ] else ...[
            _buildAddClaimCard(allEntries),
            const SizedBox(height: 8),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                OutlinedButton.icon(
                  onPressed: () => unawaited(_showAddLanDialog()),
                  icon: const Icon(Icons.lan_outlined, size: 17),
                  label: const Text('Add LAN Display'),
                ),
                OutlinedButton.icon(
                  key: const ValueKey('fleet_scan_toggle_button'),
                  onPressed: ble.isScanning
                      ? () => unawaited(ble.stopScan())
                      : () => unawaited(
                          ble.discoverAndPrefetchConfigs(
                            requestPermissions: true,
                          ),
                        ),
                  icon: Icon(
                    ble.isScanning ? Icons.stop : Icons.radar_rounded,
                    size: 17,
                  ),
                  label: Text(ble.isScanning ? 'Stop Scan' : 'Scan'),
                ),
              ],
            ),
            const SizedBox(height: 12),
            for (final entry in entries) ...[
              _FleetTagCard(
                entry: entry,
                ble: ble,
                cardCallbacks: widget.cardCallbacks,
                onOpenInStudio: widget.onSendPhotoToDisplay != null
                    ? () => widget.onSendPhotoToDisplay!(entry.deviceKey)
                    : null,
                onOpenTelemetryVault: () =>
                    unawaited(_openDeviceVaultSheet(entry)),
              ),
              const SizedBox(height: 12),
            ],
            BottomScanButton(
              isScanning: ble.isScanning,
              onStartScan: () => unawaited(
                ble.discoverAndPrefetchConfigs(requestPermissions: true),
              ),
              onStopScan: () => unawaited(ble.stopScan()),
            ),
          ],
          IgnoredDisplaysSection(
            ignoredTags: ble.ignoredTags,
            onRestore: ble.restoreIgnoredTag,
          ),
        ],
      ),
    );
  }

  Widget _buildDesktopFleet(
    BuildContext context,
    List<FleetTagEntry> allEntries,
    List<FleetTagEntry> entries,
  ) {
    final ble = widget.ble;
    return Row(
      key: const ValueKey('tags_view'),
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Expanded(
          child: ListView(
            padding: const EdgeInsets.all(20),
            children: [
              Wrap(
                spacing: 12,
                runSpacing: 10,
                crossAxisAlignment: WrapCrossAlignment.center,
                alignment: WrapAlignment.spaceBetween,
                children: [
                  const Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(
                        'My Tag Fleet & Claiming',
                        style: TextStyle(
                          fontSize: 20,
                          fontWeight: FontWeight.w700,
                          color: StudioColors.charcoal,
                        ),
                      ),
                      SizedBox(height: 2),
                      Text(
                        'Live telemetry, FW 3.0 SEC2 claiming, and protected key vault status',
                        style: TextStyle(
                          fontSize: 12.5,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                    ],
                  ),
                  Wrap(
                    spacing: 8,
                    runSpacing: 8,
                    children: [
                      OutlinedButton.icon(
                        onPressed: () => unawaited(_showAddLanDialog()),
                        icon: const Icon(Icons.lan_outlined, size: 17),
                        label: const Text('Add LAN Display'),
                      ),
                      FilledButton.icon(
                        onPressed: () =>
                            unawaited(_openClaimSheet(allEntries)),
                        icon: const Icon(Icons.add_circle_outline, size: 17),
                        label: const Text('Add & Claim New Tag'),
                      ),
                    ],
                  ),
                ],
              ),
              const SizedBox(height: 16),
              DisplayPermissionBanner(
                status: ble.status,
                onRetry: () => unawaited(
                  ble.discoverAndPrefetchConfigs(requestPermissions: true),
                ),
              ),
              if (entries.isEmpty)
                EmptyDisplaysCard(
                  isScanning: ble.isScanning,
                  onScan: () => unawaited(
                    ble.discoverAndPrefetchConfigs(requestPermissions: true),
                  ),
                )
              else
                GridView.builder(
                  shrinkWrap: true,
                  physics: const NeverScrollableScrollPhysics(),
                  gridDelegate: const SliverGridDelegateWithFixedCrossAxisCount(
                    crossAxisCount: 2,
                    crossAxisSpacing: 14,
                    mainAxisSpacing: 14,
                    mainAxisExtent: 276,
                  ),
                  itemCount: entries.length + 1,
                  itemBuilder: (context, idx) {
                    if (idx == entries.length) {
                      return _buildDesktopScanClaimTile(allEntries);
                    }
                    final entry = entries[idx];
                    return _FleetTagCard(
                      entry: entry,
                      ble: ble,
                      cardCallbacks: widget.cardCallbacks,
                      compactGrid: true,
                      onOpenInStudio: widget.onSendPhotoToDisplay != null
                          ? () => widget.onSendPhotoToDisplay!(entry.deviceKey)
                          : null,
                      onOpenTelemetryVault: () =>
                          unawaited(_openDeviceVaultSheet(entry)),
                    );
                  },
                ),
              const SizedBox(height: 14),
              IgnoredDisplaysSection(
                ignoredTags: ble.ignoredTags,
                onRestore: ble.restoreIgnoredTag,
              ),
            ],
          ),
        ),
        const VerticalDivider(width: 1),
        SizedBox(
          width: 300,
          child: _DesktopFleetSidebar(
            entries: allEntries,
            vault: _fleet.vault,
            isScanning: ble.isScanning,
            onSelectEntry: (e) => unawaited(_openDeviceVaultSheet(e)),
          ),
        ),
      ],
    );
  }

  Widget _buildAddClaimCard(List<FleetTagEntry> allEntries) {
    final ble = widget.ble;
    return Card(
      key: const ValueKey('add_claim_new_tag_card'),
      color: StudioColors.terracottaSoft,
      child: ListTile(
        leading: CircleAvatar(
          backgroundColor: StudioColors.terracotta,
          child: Icon(
            ble.isScanning ? Icons.bluetooth_searching : Icons.bluetooth,
            color: Colors.white,
            size: 20,
          ),
        ),
        title: const Text(
          'Add & Claim New Tag',
          style: TextStyle(fontWeight: FontWeight.w600),
        ),
        subtitle: Text(
          ble.isScanning
              ? 'Scanning nearby tags (${allEntries.length} known) · Tap to claim'
              : 'Pair a new tag nearby · FW 3.0 SEC2 vault claiming',
          style: const TextStyle(fontSize: 12),
        ),
        trailing: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            ScanningPulseIndicator(active: ble.isScanning),
            const SizedBox(width: 4),
            const Icon(Icons.chevron_right, color: StudioColors.terracotta),
          ],
        ),
        onTap: () => unawaited(_openClaimSheet(allEntries)),
      ),
    );
  }

  Widget _buildDesktopScanClaimTile(List<FleetTagEntry> allEntries) {
    return InkWell(
      borderRadius: BorderRadius.circular(StudioRadii.card),
      onTap: () => unawaited(_openClaimSheet(allEntries)),
      child: Container(
        decoration: BoxDecoration(
          color: StudioColors.terracottaSoft,
          borderRadius: BorderRadius.circular(StudioRadii.card),
          border: Border.all(
            color: StudioColors.terracotta.withValues(alpha: 0.4),
          ),
        ),
        padding: const EdgeInsets.all(20),
        child: const Column(
          mainAxisAlignment: MainAxisAlignment.center,
          children: [
            CircleAvatar(
              radius: 24,
              backgroundColor: StudioColors.terracotta,
              child: Icon(Icons.qr_code_scanner, color: Colors.white, size: 24),
            ),
            SizedBox(height: 12),
            Text(
              'Scan & Claim Tag',
              style: TextStyle(
                fontSize: 15,
                fontWeight: FontWeight.w700,
                color: StudioColors.charcoal,
              ),
            ),
            SizedBox(height: 4),
            Text(
              'Pair a nearby tag with protected FW 3.0 SEC2 keys',
              textAlign: TextAlign.center,
              style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
            ),
          ],
        ),
      ),
    );
  }
}
