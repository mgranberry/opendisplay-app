// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import '../widgets/studio_primitives.dart';
import 'studio_capabilities.dart';

export 'studio_capabilities.dart';

const List<StudioDestination> kMobileDestinations = [
  StudioDestination.studio,
  StudioDestination.tags,
  StudioDestination.mirror,
];

const List<StudioDestination> kDesktopDestinations = [
  StudioDestination.studio,
  StudioDestination.tags,
  StudioDestination.mirror,
  StudioDestination.settings,
];

/// Adaptive warm-paper Material 3 navigation shell:
/// - Mobile (`< 768 px`): 3 crisp bottom tabs (`Studio`, `Displays`, `Automate`)
///   plus a top-bar Settings gear icon.
/// - Desktop (`>= 768 px`): top bar + extended `NavigationRail`.
class StudioShell extends StatefulWidget {
  const StudioShell({
    super.key,
    required this.destination,
    required this.onDestinationChanged,
    this.capabilities = const StudioCapabilities.android(),
    required this.activeTagLabel,
    required this.activeTagConnected,
    required this.quickPresetTitle,
    required this.quickPresetSubtitle,
    required this.connectedFleetCount,
    required this.searchQuery,
    required this.onSearchChanged,
    required this.onAddClaimTag,
    required this.onActiveTagTap,
    this.onOpenSettings,
    this.isScanning = false,
    this.onScanPressed,
    this.body,
    this.bodyBuilder,
  }) : assert(
         body != null || bodyBuilder != null,
         'Either body or bodyBuilder must be provided',
       );

  final StudioDestination destination;
  final ValueChanged<StudioDestination> onDestinationChanged;
  final StudioCapabilities capabilities;
  final String? activeTagLabel;
  final bool activeTagConnected;
  final String? quickPresetTitle;
  final String? quickPresetSubtitle;
  final int connectedFleetCount;
  final String searchQuery;
  final ValueChanged<String> onSearchChanged;
  final VoidCallback onAddClaimTag;
  final VoidCallback onActiveTagTap;
  final VoidCallback? onOpenSettings;
  final bool isScanning;
  final VoidCallback? onScanPressed;
  final Widget? body;
  final Widget Function(BuildContext context, ResolvedNavigation nav)?
  bodyBuilder;

  @override
  State<StudioShell> createState() => _StudioShellState();
}

class _StudioShellState extends State<StudioShell> {
  late final TextEditingController _searchController = TextEditingController(
    text: widget.searchQuery,
  );

  @override
  void didUpdateWidget(covariant StudioShell oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (widget.searchQuery != _searchController.text) {
      _searchController.value = TextEditingValue(
        text: widget.searchQuery,
        selection: TextSelection.collapsed(offset: widget.searchQuery.length),
      );
    }
  }

  @override
  void dispose() {
    _searchController.dispose();
    super.dispose();
  }

  static ({IconData icon, IconData selectedIcon, String label}) _tabMeta(
    StudioDestination dest,
  ) {
    return switch (dest) {
      StudioDestination.studio => (
        icon: Icons.photo_outlined,
        selectedIcon: Icons.photo,
        label: 'Studio',
      ),
      StudioDestination.tags => (
        icon: Icons.devices_other_outlined,
        selectedIcon: Icons.devices_other,
        label: 'Displays',
      ),
      StudioDestination.widgets || StudioDestination.mirror => (
        icon: Icons.auto_awesome_outlined,
        selectedIcon: Icons.auto_awesome,
        label: 'Automate',
      ),
      StudioDestination.settings => (
        icon: Icons.settings_outlined,
        selectedIcon: Icons.settings,
        label: 'Settings',
      ),
      StudioDestination.presets => (
        icon: Icons.tune_outlined,
        selectedIcon: Icons.tune,
        label: 'Studio',
      ),
    };
  }

  final PageStorageBucket _pageStorageBucket = PageStorageBucket();

  @override
  Widget build(BuildContext context) {
    return LayoutBuilder(
      builder: (context, constraints) {
        final isDesktop = constraints.maxWidth >= StudioBreakpoints.desktop;
        final nav = StudioNavigationResolver.resolve(
          destination: widget.destination,
          capabilities: widget.capabilities,
          isDesktop: isDesktop,
        );
        final resolvedBody = widget.bodyBuilder != null
            ? widget.bodyBuilder!(context, nav)
            : widget.body!;
        if (isDesktop) {
          return _buildDesktopShell(context, nav, resolvedBody);
        }
        return _buildMobileShell(context, nav, resolvedBody);
      },
    );
  }

  Widget _buildMobileShell(
    BuildContext context,
    ResolvedNavigation nav,
    Widget resolvedBody,
  ) {
    final destinations = nav.visibleDestinations;

    return Scaffold(
      appBar: AppBar(
        titleSpacing: 16,
        title: Text(
          nav.title,
          maxLines: 1,
          overflow: TextOverflow.ellipsis,
          style: const TextStyle(fontWeight: FontWeight.w600, fontSize: 18),
        ),
        actions: [
          if (widget.onScanPressed != null)
            IconButton(
              tooltip: widget.isScanning
                  ? 'Stop scanning'
                  : 'Scan for displays',
              onPressed: widget.onScanPressed,
              icon: widget.isScanning
                  ? const SizedBox(
                      width: 18,
                      height: 18,
                      child: CircularProgressIndicator(
                        strokeWidth: 2,
                        color: StudioColors.terracotta,
                      ),
                    )
                  : const Icon(Icons.radar_rounded),
            ),
          if (widget.onOpenSettings != null)
            Padding(
              padding: const EdgeInsets.only(right: 6),
              child: IconButton(
                key: const ValueKey('studio_settings_gear_button'),
                tooltip: 'Settings',
                onPressed: widget.onOpenSettings,
                icon: const Icon(Icons.settings_outlined),
              ),
            ),
        ],
        bottom: const PreferredSize(
          preferredSize: Size.fromHeight(1),
          child: Divider(height: 1),
        ),
      ),
      body: PageStorage(
        bucket: _pageStorageBucket,
        child: AnimatedSwitcher(
          duration: const Duration(milliseconds: 160),
          switchInCurve: Curves.easeOut,
          switchOutCurve: Curves.easeIn,
          child: KeyedSubtree(
            key: ValueKey<StudioDestination>(nav.effectiveDestination),
            child: resolvedBody,
          ),
        ),
      ),
      bottomNavigationBar: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          const Divider(height: 1),
          NavigationBar(
            selectedIndex: nav.selectedIndex,
            onDestinationSelected: (idx) =>
                widget.onDestinationChanged(destinations[idx]),
            destinations: [
              for (final d in destinations)
                NavigationDestination(
                  icon: Icon(_tabMeta(d).icon),
                  selectedIcon: Icon(_tabMeta(d).selectedIcon),
                  label: _tabMeta(d).label,
                ),
            ],
          ),
        ],
      ),
    );
  }

  Widget _buildDesktopShell(
    BuildContext context,
    ResolvedNavigation nav,
    Widget resolvedBody,
  ) {
    final destinations = nav.visibleDestinations;

    return Scaffold(
      body: Column(
        children: [
          _buildDesktopTopBar(context),
          const Divider(height: 1),
          Expanded(
            child: Row(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                NavigationRail(
                  extended: true,
                  minExtendedWidth: 224,
                  selectedIndex: nav.selectedIndex,
                  onDestinationSelected: (idx) =>
                      widget.onDestinationChanged(destinations[idx]),
                  destinations: [
                    for (final d in destinations)
                      NavigationRailDestination(
                        icon: Icon(_tabMeta(d).icon),
                        selectedIcon: Icon(_tabMeta(d).selectedIcon),
                        label: Text(_tabMeta(d).label),
                      ),
                  ],
                  trailing: Expanded(
                    child: LayoutBuilder(
                      builder: (context, railConstraints) {
                        if (railConstraints.maxHeight < 110 ||
                            widget.quickPresetTitle == null ||
                            widget.quickPresetSubtitle == null) {
                          return const SizedBox.shrink();
                        }
                        return Align(
                          alignment: Alignment.bottomLeft,
                          child: Padding(
                            padding: const EdgeInsets.fromLTRB(12, 8, 12, 16),
                            child: _QuickPanelCard(
                              title: widget.quickPresetTitle!,
                              subtitle: widget.quickPresetSubtitle!,
                              onTap: widget.onActiveTagTap,
                            ),
                          ),
                        );
                      },
                    ),
                  ),
                ),
                const VerticalDivider(width: 1),
                Expanded(
                  child: PageStorage(
                    bucket: _pageStorageBucket,
                    child: AnimatedSwitcher(
                      duration: const Duration(milliseconds: 160),
                      switchInCurve: Curves.easeOut,
                      switchOutCurve: Curves.easeIn,
                      child: KeyedSubtree(
                        key: ValueKey<StudioDestination>(
                          nav.effectiveDestination,
                        ),
                        child: resolvedBody,
                      ),
                    ),
                  ),
                ),
              ],
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildDesktopTopBar(BuildContext context) {
    final width = MediaQuery.sizeOf(context).width;
    final showSearch = width >= 920;
    final showFleet = width >= 1060;
    return Container(
      color: StudioColors.canvas,
      padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 10),
      child: Row(
        children: [
          Container(
            width: 32,
            height: 32,
            decoration: BoxDecoration(
              color: StudioColors.terracotta,
              borderRadius: BorderRadius.circular(8),
            ),
            child: const Icon(
              Icons.dashboard_customize_outlined,
              color: Colors.white,
              size: 18,
            ),
          ),
          const SizedBox(width: 10),
          const Text(
            'OpenDisplay Studio',
            style: TextStyle(fontWeight: FontWeight.w600, fontSize: 16),
          ),
          if (showSearch) ...[
            const SizedBox(width: 12),
            Flexible(
              flex: 2,
              child: ConstrainedBox(
                constraints: const BoxConstraints(maxWidth: 210),
                child: TextField(
                  controller: _searchController,
                  onChanged: widget.onSearchChanged,
                  decoration: const InputDecoration(
                    hintText: 'Search displays...',
                    prefixIcon: Icon(Icons.search, size: 18),
                  ),
                ),
              ),
            ),
          ],
          const SizedBox(width: 10),
          Expanded(
            flex: 3,
            child: Align(
              alignment: Alignment.centerLeft,
              child: widget.activeTagLabel == null
                  ? const SizedBox.shrink()
                  : ActiveTagContextPill(
                      label: widget.activeTagLabel!,
                      connected: widget.activeTagConnected,
                      onTap: widget.onActiveTagTap,
                    ),
            ),
          ),
          const SizedBox(width: 10),
          OutlinedButton.icon(
            onPressed: widget.onAddClaimTag,
            icon: const Icon(Icons.add, size: 17),
            label: const Text('Add Display'),
          ),
          if (showFleet) ...[
            const SizedBox(width: 8),
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
              decoration: BoxDecoration(
                color: StudioColors.surfaceCard,
                borderRadius: BorderRadius.circular(StudioRadii.pill),
                border: Border.all(color: StudioColors.hairline),
              ),
              child: Row(
                mainAxisSize: MainAxisSize.min,
                children: [
                  const Icon(
                    Icons.hub_outlined,
                    size: 14,
                    color: StudioColors.sageSuccess,
                  ),
                  const SizedBox(width: 6),
                  Text(
                    'Displays (${widget.connectedFleetCount} Connected)',
                    style: const TextStyle(
                      fontSize: 12,
                      fontWeight: FontWeight.w500,
                      color: StudioColors.charcoal,
                    ),
                  ),
                ],
              ),
            ),
          ],
        ],
      ),
    );
  }
}

class _QuickPanelCard extends StatelessWidget {
  const _QuickPanelCard({
    required this.title,
    required this.subtitle,
    required this.onTap,
  });

  final String title;
  final String subtitle;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return SizedBox(
      width: 200,
      child: Card(
        child: InkWell(
          borderRadius: BorderRadius.circular(StudioRadii.card),
          onTap: onTap,
          child: Padding(
            padding: const EdgeInsets.all(12),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              mainAxisSize: MainAxisSize.min,
              children: [
                const Text(
                  'Active Display',
                  style: TextStyle(
                    fontSize: 11,
                    fontWeight: FontWeight.w600,
                    color: StudioColors.mutedInk,
                  ),
                ),
                const SizedBox(height: 6),
                Row(
                  children: [
                    const Icon(
                      Icons.tablet_outlined,
                      size: 16,
                      color: StudioColors.terracotta,
                    ),
                    const SizedBox(width: 6),
                    Expanded(
                      child: Text(
                        title,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 13,
                          fontWeight: FontWeight.w600,
                          color: StudioColors.charcoal,
                        ),
                      ),
                    ),
                  ],
                ),
                const SizedBox(height: 2),
                Text(
                  subtitle,
                  maxLines: 2,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    fontSize: 11.5,
                    color: StudioColors.mutedInk,
                  ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }
}
