import '../rust/api.dart' as frb;
import '../rust/frb_generated.dart' show RustLib;

/// Wire `PowerOption.power_mode` values from `od-proto`.
abstract final class PowerModeWire {
  static const int battery = 1;
  static const int usb = 2;
  static const int solar = 3;
}

/// Wire `PowerOption.capacity_estimator` values from `od-proto`.
abstract final class CapacityEstimatorWire {
  static const int liIon = 1;
  static const int lifepo4 = 2;
  static const int supercap = 3;
  static const int lithiumPrimary = 4;
  static const int seeedLiIon = 5;
}

/// Estimate battery state-of-charge percentage (`0..=100`) using the shared
/// `od-proto` chemistry curves exposed through `od-bridge`.
///
/// Returns `null` when [batteryMv] is absent or `<= 0`, when [powerModeWire] is
/// [PowerModeWire.usb], or when the native Rust bridge has not been initialized
/// (such as in pure Dart widget tests without an FFI library).
///
/// Unknown or unset (`null` / `0`) [capacityEstimatorWire] defaults to
/// [CapacityEstimatorWire.liIon], matching Home Assistant and `od-proto`.
int? estimateBatteryPercent({
  required int? batteryMv,
  int? capacityEstimatorWire,
  int? powerModeWire,
}) {
  if (batteryMv == null || batteryMv <= 0) return null;
  if (powerModeWire == PowerModeWire.usb) return null;
  if (!RustLib.instance.initialized) return null;
  final clampedMv = batteryMv > 0xFFFF ? 0xFFFF : batteryMv;
  final estWire = (capacityEstimatorWire ?? 0).clamp(0, 0xFF);
  return frb.batterySocPercent(
    capacityEstimatorWire: estWire,
    batteryMv: clampedMv,
  );
}

/// Return the chemistry-aware minimum safe write voltage (mV) from `od-proto`
/// (`0` when [powerModeWire] is [PowerModeWire.usb]), or `null` if the native
/// Rust bridge is not initialized.
int? batteryMinSafeWriteMv({
  int? capacityEstimatorWire,
  int? powerModeWire,
}) {
  if (!RustLib.instance.initialized) return null;
  final estWire = (capacityEstimatorWire ?? 0).clamp(0, 0xFF);
  final modeWire = (powerModeWire ?? PowerModeWire.battery).clamp(0, 0xFF);
  return frb.batteryMinSafeWriteMv(
    capacityEstimatorWire: estWire,
    powerModeWire: modeWire,
  );
}
