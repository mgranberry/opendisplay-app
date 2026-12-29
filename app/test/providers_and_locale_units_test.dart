import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/bridge/studio_prefs_controller.dart';
import 'package:opendisplay_studio/src/providers/studio_providers.dart';
import 'package:opendisplay_studio/src/rust/prefs.dart' as frb_prefs;

void main() {
  group('Riverpod StudioUnitsFormatter & Locale Units (P2a)', () {
    test('formats temperature & 12h/24h clock from prefs and locale', () async {
      final prefsController = StudioPrefsController(
        loadPrefs: () async => kDefaultStudioAppPrefs,
        savePrefs: (p) async => p,
      );
      addTearDown(prefsController.dispose);

      final container = ProviderContainer(
        overrides: buildStudioProviderOverrides(
          prefsController: prefsController,
          countryCodeOverride: 'US',
        ),
      );
      addTearDown(container.dispose);

      final sampleTime = DateTime(2026, 7, 19, 14, 5);

      // System + US locale -> Fahrenheit and 12h clock.
      var units = container.read(studioUnitsFormatterProvider);
      expect(units.usesFahrenheit, isTrue);
      expect(units.uses24HourClock, isFalse);
      expect(units.formatTemperature(20), '68°F');
      expect(units.formatTime(sampleTime), '2:05 PM');
      expect(units.formatDateTime(sampleTime), '7/19 2:05 PM');

      // Explicit °C and 24h override updates provider reactively.
      await prefsController.setTemperatureUnit('c');
      await prefsController.setClockFormat('24h');

      units = container.read(studioUnitsFormatterProvider);
      expect(units.usesFahrenheit, isFalse);
      expect(units.uses24HourClock, isTrue);
      expect(units.formatTemperature(20), '20°C');
      expect(units.formatTime(sampleTime), '14:05');
      expect(units.formatDateTime(sampleTime), '7/19 14:05');
    });

    test('DE locale defaults to Celsius and 24h when set to system', () {
      final container = ProviderContainer(
        overrides: [
          studioLocaleCountryCodeProvider.overrideWithValue('DE'),
          studioPrefsControllerProvider.overrideWith((ref) {
            final c = StudioPrefsController(
              loadPrefs: () async => kDefaultStudioAppPrefs,
              savePrefs: (p) async => p,
              initialPrefs: const frb_prefs.StudioAppPrefs(
                temperatureUnit: 'system',
                clockFormat: 'system',
                defaultDitherMethod: 'atkinson',
                defaultDbsPasses: 2,
                defaultTonePreset: 'auto',
                defaultFitMode: 'cover',
                showTelemetryCharts: true,
              ),
            );
            ref.onDispose(c.dispose);
            return watchExternalChangeNotifier(ref, c);
          }),
        ],
      );
      addTearDown(container.dispose);

      final units = container.read(studioUnitsFormatterProvider);
      expect(units.usesFahrenheit, isFalse);
      expect(units.uses24HourClock, isTrue);
      expect(units.formatTemperature(25), '25°C');
      expect(units.formatTime(DateTime(2026, 7, 19, 9, 7)), '09:07');
    });

    test('provider-owned watchExternalChangeNotifier survives mutations without self-disposing', () async {
      final container = ProviderContainer(
        overrides: [
          studioPrefsControllerProvider.overrideWith((ref) {
            final c = StudioPrefsController(
              loadPrefs: () async => kDefaultStudioAppPrefs,
              savePrefs: (p) async => p,
            );
            ref.onDispose(c.dispose);
            return watchExternalChangeNotifier(ref, c);
          }),
        ],
      );
      addTearDown(container.dispose);

      final firstInstance = container.read(studioPrefsControllerProvider);
      await firstInstance.setClockFormat('24h');
      await firstInstance.setTemperatureUnit('c');

      expect(
        identical(container.read(studioPrefsControllerProvider), firstInstance),
        isTrue,
      );
      expect(container.read(studioAppPrefsProvider).clockFormat, '24h');
      expect(container.read(studioAppPrefsProvider).temperatureUnit, 'c');
    });

    test('dismissedReportJobIdsProvider tracks and clears dismissals', () {
      final container = ProviderContainer();
      addTearDown(container.dispose);

      final notifier = container.read(dismissedReportJobIdsProvider.notifier);
      expect(container.read(dismissedReportJobIdsProvider), isEmpty);

      notifier.dismiss('aa:bb:cc:dd:ee:01', 42);
      expect(container.read(dismissedReportJobIdsProvider), {
        'aa:bb:cc:dd:ee:01': 42,
      });

      notifier.clear('aa:bb:cc:dd:ee:01');
      expect(container.read(dismissedReportJobIdsProvider), isEmpty);
    });
  });
}
