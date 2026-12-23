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

/// Pure destination resolver for the 3-tab mobile shell (`Studio`, `Displays`,
/// `Automate` + top-bar Settings gear) and responsive desktop rail.
abstract final class StudioNavigationResolver {
  static List<StudioDestination> visibleDestinations({
    required StudioCapabilities capabilities,
    required bool isDesktop,
  }) {
    if (isDesktop) {
      return const [
        StudioDestination.studio,
        StudioDestination.tags,
        StudioDestination.mirror,
        StudioDestination.settings,
      ];
    }

    return const [
      StudioDestination.studio,
      StudioDestination.tags,
      StudioDestination.mirror,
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
    } else if (destination == StudioDestination.widgets) {
      effective = StudioDestination.mirror;
    } else if (destination == StudioDestination.settings && !isDesktop) {
      effective = StudioDestination.settings;
    } else {
      effective = StudioDestination.studio;
    }

    final selectedIndex = visible.indexOf(effective);
    final title = _titleFor(effective, isDesktop: isDesktop);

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

  static String _titleFor(StudioDestination dest, {required bool isDesktop}) {
    return switch (dest) {
      StudioDestination.studio =>
        isDesktop ? 'OpenDisplay Studio' : 'OpenDisplay',
      StudioDestination.tags => 'Displays',
      StudioDestination.widgets || StudioDestination.mirror => 'Automate',
      StudioDestination.presets => 'Studio',
      StudioDestination.settings => 'Settings',
    };
  }
}
