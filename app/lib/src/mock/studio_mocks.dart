import 'package:flutter/foundation.dart';

/// Deterministic virtual tag profile for UI development & offline widget tests.
class MockTagProfile {
  const MockTagProfile({
    required this.id,
    required this.name,
    required this.panelLabel,
    required this.width,
    required this.height,
    required this.colorSchemeWire,
    required this.batteryPct,
    required this.connected,
    required this.lastUpdated,
    required this.rssi,
  });

  final String id;
  final String name;
  final String panelLabel;
  final int width;
  final int height;
  final int colorSchemeWire;
  final int batteryPct;
  final bool connected;
  final String lastUpdated;
  final int rssi;

  String get contextLabel => '$name · $panelLabel';
}

const List<MockTagProfile> kMockTags = [
  MockTagProfile(
    id: 'mock-living-room-bwr',
    name: 'Living Room Desk',
    panelLabel: '4.2" Red & Black',
    width: 400,
    height: 300,
    colorSchemeWire: 1,
    batteryPct: 88,
    connected: true,
    lastUpdated: '2 min ago',
    rssi: -52,
  ),
  MockTagProfile(
    id: 'mock-kitchen-spectra',
    name: 'Kitchen Fridge Tag',
    panelLabel: '7.3" Spectra 6',
    width: 800,
    height: 480,
    colorSchemeWire: 4,
    batteryPct: 94,
    connected: true,
    lastUpdated: '1 hour ago',
    rssi: -61,
  ),
  MockTagProfile(
    id: 'mock-entryway-mono',
    name: 'Entryway Key Tag',
    panelLabel: '2.9" Mono',
    width: 296,
    height: 128,
    colorSchemeWire: 0,
    batteryPct: 76,
    connected: false,
    lastUpdated: '3 hours ago',
    rssi: -74,
  ),
];

/// Deterministic sample photo preset for offline Studio previewing.
class MockSamplePhoto {
  const MockSamplePhoto({
    required this.id,
    required this.title,
    required this.subtitle,
    required this.recommendedAlgorithm,
  });

  final String id;
  final String title;
  final String subtitle;
  final String recommendedAlgorithm;
}

const List<MockSamplePhoto> kMockSamplePhotos = [
  MockSamplePhoto(
    id: 'warm-portrait',
    title: 'Warm Portrait',
    subtitle: 'Natural skin tones & soft foliage',
    recommendedAlgorithm: 'dizzy',
  ),
  MockSamplePhoto(
    id: 'mountain-dusk',
    title: 'Mountain Dusk',
    subtitle: 'High-dynamic sky & ridge contrast',
    recommendedAlgorithm: 'burkes',
  ),
  MockSamplePhoto(
    id: 'botanical-print',
    title: 'Botanical Print',
    subtitle: 'Crisp linework & deep greens',
    recommendedAlgorithm: 'ordered',
  ),
  MockSamplePhoto(
    id: 'high-contrast-sketch',
    title: 'High-Contrast Sketch',
    subtitle: '1-bit ink & paper texture',
    recommendedAlgorithm: 'floyd_steinberg',
  ),
];

/// Deterministic Deep Notification / Android Widget fixture for Phase 3/4 UI shells.
class MockMirrorFixture {
  const MockMirrorFixture({
    required this.id,
    required this.title,
    required this.headline,
    required this.detail,
    required this.targetTagName,
    required this.trendSeries,
  });

  final String id;
  final String title;
  final String headline;
  final String detail;
  final String targetTagName;
  final List<double> trendSeries;
}

const List<MockMirrorFixture> kMockMirrorFixtures = [
  MockMirrorFixture(
    id: 'dexcom-cgm',
    title: 'Dexcom CGM',
    headline: '142 mg/dL ↗',
    detail: 'Trending up · 3-Hour Graph · Target 70–180',
    targetTagName: 'Nightstand Tag',
    trendSeries: [118, 121, 124, 129, 134, 138, 142],
  ),
  MockMirrorFixture(
    id: 'ring-doorbell',
    title: 'Ring Doorbell',
    headline: 'Front Porch · Motion detected',
    detail: 'Snapshot ready for doorway e-paper frame',
    targetTagName: 'Entryway Key Tag',
    trendSeries: [],
  ),
  MockMirrorFixture(
    id: 'calendar-widget',
    title: 'Google Calendar & Clock Widget (4×2)',
    headline: '10:00 AM Design Review',
    detail: '12:30 PM Lunch with Team · 3:30 PM Project Sync',
    targetTagName: 'Kitchen Fridge Tag',
    trendSeries: [],
  ),
];

enum MirrorPrivacyFilter { full, sender, icon }

/// Stateful offline mock store driving fleet, mirror, and preset views
/// when no physical BLE tags are attached.
class StudioMockStore extends ChangeNotifier {
  String _selectedTagId = kMockTags.first.id;
  String _searchQuery = '';
  bool _mirrorNotificationsEnabled = true;
  MirrorPrivacyFilter _privacyFilter = MirrorPrivacyFilter.full;
  bool _widgetMirrorEnabled = true;
  final Set<String> _activeFixtureIds = {'dexcom-cgm', 'ring-doorbell'};
  double _contrast = 0.72;
  double _gamma = 1.15;
  double _redAccentThreshold = 0.62;

  String get selectedTagId => _selectedTagId;
  String get searchQuery => _searchQuery;
  bool get mirrorNotificationsEnabled => _mirrorNotificationsEnabled;
  MirrorPrivacyFilter get privacyFilter => _privacyFilter;
  bool get widgetMirrorEnabled => _widgetMirrorEnabled;
  double get contrast => _contrast;
  double get gamma => _gamma;
  double get redAccentThreshold => _redAccentThreshold;

  MockTagProfile get selectedTag => kMockTags.firstWhere(
    (t) => t.id == _selectedTagId,
    orElse: () => kMockTags.first,
  );

  List<MockTagProfile> get filteredTags {
    final q = _searchQuery.trim().toLowerCase();
    if (q.isEmpty) return kMockTags;
    return kMockTags
        .where(
          (t) =>
              t.name.toLowerCase().contains(q) ||
              t.panelLabel.toLowerCase().contains(q),
        )
        .toList(growable: false);
  }

  int get connectedCount => kMockTags.where((t) => t.connected).length;

  bool isFixtureActive(String id) => _activeFixtureIds.contains(id);

  void selectTag(String id) {
    if (_selectedTagId == id) return;
    _selectedTagId = id;
    notifyListeners();
  }

  void setSearchQuery(String query) {
    if (_searchQuery == query) return;
    _searchQuery = query;
    notifyListeners();
  }

  void setMirrorNotificationsEnabled(bool enabled) {
    if (_mirrorNotificationsEnabled == enabled) return;
    _mirrorNotificationsEnabled = enabled;
    notifyListeners();
  }

  void setPrivacyFilter(MirrorPrivacyFilter filter) {
    if (_privacyFilter == filter) return;
    _privacyFilter = filter;
    notifyListeners();
  }

  void setWidgetMirrorEnabled(bool enabled) {
    if (_widgetMirrorEnabled == enabled) return;
    _widgetMirrorEnabled = enabled;
    notifyListeners();
  }

  /// Hydrates all three mirror policy fields in one atomic step so startup
  /// hydration never emits intermediate policy combinations (`OD-145` #1).
  void hydrateMirrorPolicy({
    required bool notificationsEnabled,
    required bool widgetsEnabled,
    required MirrorPrivacyFilter privacyFilter,
    bool notify = true,
  }) {
    final changed =
        _mirrorNotificationsEnabled != notificationsEnabled ||
        _widgetMirrorEnabled != widgetsEnabled ||
        _privacyFilter != privacyFilter;
    _mirrorNotificationsEnabled = notificationsEnabled;
    _widgetMirrorEnabled = widgetsEnabled;
    _privacyFilter = privacyFilter;
    if (notify && changed) {
      notifyListeners();
    }
  }

  void toggleFixture(String id, bool enabled) {
    if (enabled) {
      _activeFixtureIds.add(id);
    } else {
      _activeFixtureIds.remove(id);
    }
    notifyListeners();
  }

  void setContrast(double v) {
    _contrast = v;
    notifyListeners();
  }

  void setGamma(double v) {
    _gamma = v;
    notifyListeners();
  }

  void setRedAccentThreshold(double v) {
    _redAccentThreshold = v;
    notifyListeners();
  }
}
