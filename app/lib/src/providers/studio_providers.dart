import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../ble/universal_ble_adapter.dart';
import '../bridge/studio_prefs_controller.dart';
import '../fleet/fleet_controller.dart';
import '../intake/image_intake.dart';
import '../shell/last_sent_preview_store.dart';
import '../shell/studio_shell_controller.dart';
import 'prefs_and_locale_provider.dart';
import 'shell_and_mirror_providers.dart';
import 'transport_and_fleet_providers.dart';

export 'prefs_and_locale_provider.dart';
export 'shell_and_mirror_providers.dart';
export 'transport_and_fleet_providers.dart';

/// Builds [ProviderScope] overrides binding an already-constructed
/// [StudioShellController] (and/or test-injected controllers) into the
/// Riverpod provider graph without double-disposing externally owned
/// controllers.
List<Override> buildStudioProviderOverrides({
  StudioShellController? shell,
  StudioPrefsController? prefsController,
  BleBridgeController? bleController,
  FleetController? fleetController,
  ImageIntakeController? intakeController,
  LastSentPreviewStore? lastSentPreviewStore,
  String? countryCodeOverride,
  bool? alwaysUse24HourFormat,
}) {
  final effectivePrefs = prefsController ?? shell?.prefs;
  final effectiveBle = bleController ?? shell?.ble;
  final effectiveIntake = intakeController ?? shell?.intake;
  final effectiveLastSent = lastSentPreviewStore ?? shell?.lastSentStore;
  return [
    if (shell != null)
      studioShellControllerProvider.overrideWith(
        (ref) => watchExternalChangeNotifier(ref, shell),
      ),
    if (effectivePrefs != null)
      studioPrefsControllerProvider.overrideWith(
        (ref) => watchExternalChangeNotifier(ref, effectivePrefs),
      ),
    if (effectiveBle != null)
      bleBridgeControllerProvider.overrideWith(
        (ref) => watchExternalChangeNotifier(ref, effectiveBle),
      ),
    if (fleetController != null)
      fleetControllerProvider.overrideWith(
        (ref) => watchExternalChangeNotifier(ref, fleetController),
      ),
    if (effectiveIntake != null)
      imageIntakeControllerProvider.overrideWith(
        (ref) => watchExternalChangeNotifier(ref, effectiveIntake),
      ),
    if (effectiveLastSent != null)
      lastSentPreviewStoreProvider.overrideWith(
        (ref) => watchExternalChangeNotifier(ref, effectiveLastSent),
      ),
    if (countryCodeOverride != null)
      studioLocaleCountryCodeProvider.overrideWithValue(countryCodeOverride),
    if (alwaysUse24HourFormat != null)
      studioAlwaysUse24HourFormatProvider.overrideWithValue(
        alwaysUse24HourFormat,
      ),
  ];
}
