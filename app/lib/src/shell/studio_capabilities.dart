/// Semantic destinations shared across narrow (`< 768 px`) and wide (`>= 768 px`)
/// Studio shells.
enum StudioDestination {
  studio,
  widgets,
  mirror,
  tags,
  presets,
  settings,
}

/// Platform feature capabilities used to compose Studio navigation, screens,
/// and optional foreground workers without scattering platform checks through UI.
///
/// A supported feature whose runtime permission is denied remains `true` here so
/// the user retains a route to setup; an unsupported feature is `false` so no
/// route, controller, subscription, storage read, or timer is created for it.
class StudioCapabilities {
  const StudioCapabilities({
    this.notificationMirror = false,
    this.widgetMirror = false,
    this.quickSend = false,
    this.galleryInput = true,
    this.presets = true,
  });

  /// Full Android Studio capability set.
  const StudioCapabilities.android()
      : notificationMirror = true,
        widgetMirror = true,
        quickSend = true,
        galleryInput = true,
        presets = true;

  /// Portable Studio capability set (web, iOS, desktop without Android mirroring).
  const StudioCapabilities.portable()
      : notificationMirror = false,
        widgetMirror = false,
        quickSend = false,
        galleryInput = true,
        presets = true;

  final bool notificationMirror;
  final bool widgetMirror;
  final bool quickSend;
  final bool galleryInput;
  final bool presets;

  bool get hasAnyMirrorSource => notificationMirror || widgetMirror;
  bool get hasBothMirrorSources => notificationMirror && widgetMirror;

  StudioCapabilities copyWith({
    bool? notificationMirror,
    bool? widgetMirror,
    bool? quickSend,
    bool? galleryInput,
    bool? presets,
  }) {
    return StudioCapabilities(
      notificationMirror: notificationMirror ?? this.notificationMirror,
      widgetMirror: widgetMirror ?? this.widgetMirror,
      quickSend: quickSend ?? this.quickSend,
      galleryInput: galleryInput ?? this.galleryInput,
      presets: presets ?? this.presets,
    );
  }

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is StudioCapabilities &&
          notificationMirror == other.notificationMirror &&
          widgetMirror == other.widgetMirror &&
          quickSend == other.quickSend &&
          galleryInput == other.galleryInput &&
          presets == other.presets;

  @override
  int get hashCode => Object.hash(
    notificationMirror,
    widgetMirror,
    quickSend,
    galleryInput,
    presets,
  );
}

/// Single resolved navigation decision consumed by both shell chrome and body.
class ResolvedNavigation {
  const ResolvedNavigation({
    required this.requestedDestination,
    required this.visibleDestinations,
    required this.effectiveDestination,
    required this.selectedIndex,
    required this.title,
    required this.isDesktop,
    required this.isGroupedMirrorOnMobile,
  });

  final StudioDestination requestedDestination;
  final List<StudioDestination> visibleDestinations;
  final StudioDestination effectiveDestination;
  final int selectedIndex;
  final String title;
  final bool isDesktop;
  final bool isGroupedMirrorOnMobile;
}

/// Pure destination resolver ensuring navigation items, app-bar title, and
/// visible body always agree across capability sets, resizes, and route restores.
abstract final class StudioNavigationResolver {
  static List<StudioDestination> visibleDestinations({
    required StudioCapabilities capabilities,
    required bool isDesktop,
  }) {
    if (isDesktop) {
      return [
        StudioDestination.studio,
        if (capabilities.widgetMirror) StudioDestination.widgets,
        if (capabilities.notificationMirror) StudioDestination.mirror,
        StudioDestination.tags,
        if (capabilities.presets) StudioDestination.presets,
        StudioDestination.settings,
      ];
    }

    return [
      StudioDestination.studio,
      StudioDestination.tags,
      if (capabilities.hasBothMirrorSources)
        StudioDestination.mirror
      else if (capabilities.notificationMirror)
        StudioDestination.mirror
      else if (capabilities.widgetMirror)
        StudioDestination.widgets,
      StudioDestination.settings,
    ];
  }

  static ResolvedNavigation resolve({
    required StudioDestination destination,
    required StudioCapabilities capabilities,
    required bool isDesktop,
  }) {
    final visible = visibleDestinations(
      capabilities: capabilities,
      isDesktop: isDesktop,
    );
    final isGroupedMirrorOnMobile =
        !isDesktop && capabilities.hasBothMirrorSources;

    StudioDestination effective;
    if (visible.contains(destination)) {
      effective = destination;
    } else if (isGroupedMirrorOnMobile &&
        destination == StudioDestination.widgets) {
      effective = StudioDestination.mirror;
    } else {
      effective = StudioDestination.studio;
    }

    final selectedIndex = visible.indexOf(effective);
    final title = _titleFor(
      effective,
      isDesktop: isDesktop,
      isGroupedMirrorOnMobile: isGroupedMirrorOnMobile,
    );

    return ResolvedNavigation(
      requestedDestination: destination,
      visibleDestinations: visible,
      effectiveDestination: effective,
      selectedIndex: selectedIndex < 0 ? 0 : selectedIndex,
      title: title,
      isDesktop: isDesktop,
      isGroupedMirrorOnMobile: isGroupedMirrorOnMobile,
    );
  }

  static String _titleFor(
    StudioDestination dest, {
    required bool isDesktop,
    required bool isGroupedMirrorOnMobile,
  }) {
    return switch (dest) {
      StudioDestination.studio =>
        isDesktop ? 'OpenDisplay Studio' : 'OpenDisplay',
      StudioDestination.tags => isDesktop ? 'Tag Manager' : 'My Tags',
      StudioDestination.widgets => 'Widget Studio',
      StudioDestination.mirror =>
        isGroupedMirrorOnMobile ? 'Widgets & Mirror' : 'Notification Mirror',
      StudioDestination.presets => 'Presets & Profiles',
      StudioDestination.settings => 'Settings',
    };
  }
}
