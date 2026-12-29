import 'package:flutter/foundation.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../bridge/studio_prefs_controller.dart';
import '../rust/prefs.dart' as frb_prefs;
import '../widgets/display_badges.dart';

/// Pure, immutable locale- and preference-aware formatter for temperatures and
/// clock timestamps across Studio, Fleet, Telemetry, and Schedules.
@immutable
class StudioUnitsFormatter {
  const StudioUnitsFormatter({
    required this.temperatureUnit,
    required this.clockFormat,
    this.countryCodeOverride,
    this.alwaysUse24HourFormat,
  });

  final String temperatureUnit;
  final String clockFormat;
  final String? countryCodeOverride;
  final bool? alwaysUse24HourFormat;

  bool get usesFahrenheit => prefersFahrenheit(
    countryCodeOverride: countryCodeOverride,
    temperatureUnitOverride: temperatureUnit,
  );

  bool get uses24HourClock => prefers24HourClock(
    countryCodeOverride: countryCodeOverride,
    clockFormatOverride: clockFormat,
    alwaysUse24HourFormat: alwaysUse24HourFormat,
  );

  String get tempUnitLabel => temperatureUnitLabel(
    countryCodeOverride: countryCodeOverride,
    temperatureUnitOverride: temperatureUnit,
  );

  double convertCelsius(double tempC) => convertTemperatureFromCelsius(
    tempC,
    countryCodeOverride: countryCodeOverride,
    temperatureUnitOverride: temperatureUnit,
  );

  String formatTemperature(num? tempC, {int fractionDigits = 0}) =>
      formatDeviceTemperature(
        tempC,
        countryCodeOverride: countryCodeOverride,
        temperatureUnitOverride: temperatureUnit,
        fractionDigits: fractionDigits,
      );

  String formatTime(DateTime timestamp, {bool includeSeconds = false}) =>
      formatClockTime(
        timestamp,
        countryCodeOverride: countryCodeOverride,
        clockFormatOverride: clockFormat,
        alwaysUse24HourFormat: alwaysUse24HourFormat,
        includeSeconds: includeSeconds,
      );

  String formatDateTime(DateTime timestamp) => formatClockDateTime(
    timestamp,
    countryCodeOverride: countryCodeOverride,
    clockFormatOverride: clockFormat,
    alwaysUse24HourFormat: alwaysUse24HourFormat,
  );

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is StudioUnitsFormatter &&
          temperatureUnit == other.temperatureUnit &&
          clockFormat == other.clockFormat &&
          countryCodeOverride == other.countryCodeOverride &&
          alwaysUse24HourFormat == other.alwaysUse24HourFormat;

  @override
  int get hashCode => Object.hash(
    temperatureUnit,
    clockFormat,
    countryCodeOverride,
    alwaysUse24HourFormat,
  );
}

/// Subscribes [ref] to an externally owned [ChangeNotifier] so widgets
/// watching this provider rebuild on notifications without taking ownership
/// of [ChangeNotifier.dispose].
T watchExternalChangeNotifier<T extends ChangeNotifier>(Ref ref, T notifier) {
  void listener() => ref.invalidateSelf();
  notifier.addListener(listener);
  ref.onDispose(() => notifier.removeListener(listener));
  return notifier;
}

/// Optional test/platform override for the system country code used when
/// `temperatureUnit == 'system'` or `clockFormat == 'system'`.
final studioLocaleCountryCodeProvider = Provider<String?>((ref) => null);

/// Optional test/platform override for `MediaQuery.alwaysUse24HourFormat`.
final studioAlwaysUse24HourFormatProvider = Provider<bool?>((ref) => null);

/// Single Riverpod SSOT for [StudioPrefsController] backed by Rust SQLite
/// `app_prefs`.
final studioPrefsControllerProvider = Provider<StudioPrefsController>((ref) {
  final controller = StudioPrefsController();
  ref.onDispose(controller.dispose);
  return watchExternalChangeNotifier(ref, controller);
});

/// Reactive view of the current [frb_prefs.StudioAppPrefs] snapshot.
final studioAppPrefsProvider = Provider<frb_prefs.StudioAppPrefs>((ref) {
  final controller = ref.watch(studioPrefsControllerProvider);
  void listener() => ref.invalidateSelf();
  controller.addListener(listener);
  ref.onDispose(() => controller.removeListener(listener));
  return controller.prefs;
}, dependencies: [studioPrefsControllerProvider]);

/// Reactive [StudioUnitsFormatter] derived from [studioAppPrefsProvider] and
/// locale overrides.
final studioUnitsFormatterProvider = Provider<StudioUnitsFormatter>(
  (ref) {
    final prefs = ref.watch(studioAppPrefsProvider);
    final countryCode = ref.watch(studioLocaleCountryCodeProvider);
    final always24h = ref.watch(studioAlwaysUse24HourFormatProvider);
    return StudioUnitsFormatter(
      temperatureUnit: prefs.temperatureUnit,
      clockFormat: prefs.clockFormat,
      countryCodeOverride: countryCode,
      alwaysUse24HourFormat: always24h,
    );
  },
  dependencies: [
    studioAppPrefsProvider,
    studioLocaleCountryCodeProvider,
    studioAlwaysUse24HourFormatProvider,
  ],
);
