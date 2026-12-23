// ignore_for_file: deprecated_member_use
import 'dart:ui' show PlatformDispatcher;

import 'package:flutter/material.dart';

import '../ble/device_registry_models.dart';
import '../theme/studio_theme.dart';

/// Canonical human-readable label for a wire `ColorScheme` value (`od-imaging`).
String colorSchemeLabel(int wire) {
  return switch (wire) {
    0 => 'Mono',
    1 => 'BWR',
    2 => 'BWY',
    3 => 'BWRY',
    4 => 'Spectra 6',
    5 => 'Gray4',
    6 => 'Gray16',
    7 => '7-Color',
    10 => 'BWRY 16',
    _ => 'Scheme $wire',
  };
}

/// Visual metadata for a transport route badge (`Thread`, `Wi-Fi`, `LAN`, `BLE`).
@immutable
class TransportRouteBadgeMeta {
  const TransportRouteBadgeMeta({
    required this.icon,
    required this.label,
    required this.backgroundColor,
    required this.foregroundColor,
  });

  final IconData icon;
  final String label;
  final Color backgroundColor;
  final Color foregroundColor;
}

/// Resolves the canonical badge presentation for a LAN/Thread endpoint.
TransportRouteBadgeMeta resolveLanRouteBadgeMeta(LanEndpoint? endpoint) {
  if (endpoint != null && endpoint.isThreadLink) {
    return const TransportRouteBadgeMeta(
      icon: Icons.hub_outlined,
      label: 'Thread',
      backgroundColor: Color(0xFFE6F0F8),
      foregroundColor: Color(0xFF1F5D8A),
    );
  }
  if (endpoint != null && endpoint.linkClass == LanLinkClass.wifi) {
    return const TransportRouteBadgeMeta(
      icon: Icons.wifi,
      label: 'Wi-Fi',
      backgroundColor: Color(0xFFEAF3EC),
      foregroundColor: Color(0xFF2B6A44),
    );
  }
  return const TransportRouteBadgeMeta(
    icon: Icons.lan,
    label: 'LAN',
    backgroundColor: Color(0xFFEAF3EC),
    foregroundColor: Color(0xFF2B6A44),
  );
}

/// Human-readable label for a LAN/Thread endpoint (`Thread`, `Wi-Fi`, or `LAN`).
String lanRouteLabel(LanEndpoint? endpoint) =>
    resolveLanRouteBadgeMeta(endpoint).label;

/// Compact pill badge displaying a device's transport route (`Thread`, `Wi-Fi`,
/// `LAN`, or `BLE`) and whether that route is currently available (`OD-183`).
class TransportRouteBadge extends StatelessWidget {
  const TransportRouteBadge({
    super.key,
    required this.icon,
    required this.label,
    this.backgroundColor,
    this.foregroundColor,
    this.compact = false,
    this.available = true,
    this.preferred = false,
    this.tooltip,
  });

  factory TransportRouteBadge.forLan(
    LanEndpoint? endpoint, {
    Key? key,
    bool compact = false,
    bool available = true,
    bool preferred = false,
    String? tooltip,
  }) {
    final meta = resolveLanRouteBadgeMeta(endpoint);
    return TransportRouteBadge(
      key: key,
      icon: meta.icon,
      label: meta.label,
      backgroundColor: meta.backgroundColor,
      foregroundColor: meta.foregroundColor,
      compact: compact,
      available: available,
      preferred: preferred,
      tooltip:
          tooltip ??
          '${meta.label} · ${available ? 'Available' : 'Unavailable'}',
    );
  }

  factory TransportRouteBadge.ble({
    Key? key,
    bool compact = false,
    bool available = true,
    bool preferred = false,
    String? tooltip,
  }) {
    return TransportRouteBadge(
      key: key,
      icon: Icons.bluetooth,
      label: 'BLE',
      backgroundColor: const Color(0xFFEEECF8),
      foregroundColor: const Color(0xFF433A7D),
      compact: compact,
      available: available,
      preferred: preferred,
      tooltip: tooltip ?? 'BLE · ${available ? 'Available' : 'Unavailable'}',
    );
  }

  final IconData icon;
  final String label;
  final Color? backgroundColor;
  final Color? foregroundColor;
  final bool compact;
  final bool available;
  final bool preferred;
  final String? tooltip;

  @override
  Widget build(BuildContext context) {
    final bg = available
        ? (backgroundColor ?? StudioColors.pillSurface)
        : StudioColors.pillSurface;
    final fg = available
        ? (foregroundColor ?? StudioColors.charcoal)
        : StudioColors.mutedInk.withValues(alpha: 0.72);
    final borderColor = available
        ? fg.withValues(alpha: preferred ? 0.55 : 0.25)
        : StudioColors.hairline;
    final dotSize = compact ? 5.5 : 6.5;

    final pill = Container(
      padding: EdgeInsets.symmetric(
        horizontal: compact ? 6 : 8,
        vertical: compact ? 2 : 3,
      ),
      decoration: BoxDecoration(
        color: bg,
        borderRadius: BorderRadius.circular(999),
        border: Border.all(
          color: borderColor,
          width: available && preferred ? 1.2 : 1.0,
        ),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Container(
            width: dotSize,
            height: dotSize,
            decoration: BoxDecoration(
              shape: BoxShape.circle,
              color: available ? StudioColors.sageSuccess : Colors.transparent,
              border: available
                  ? null
                  : Border.all(
                      color: StudioColors.mutedInk.withValues(alpha: 0.55),
                      width: 1.1,
                    ),
            ),
          ),
          const SizedBox(width: 4),
          Icon(icon, size: compact ? 11 : 12, color: fg),
          const SizedBox(width: 3),
          Text(
            label,
            style: TextStyle(
              fontSize: compact ? 10.5 : 11,
              fontWeight: available ? FontWeight.w600 : FontWeight.w500,
              color: fg,
            ),
          ),
        ],
      ),
    );

    final semanticLabel =
        tooltip ?? '$label · ${available ? 'Available' : 'Unavailable'}';
    return Tooltip(
      message: semanticLabel,
      child: Semantics(label: semanticLabel, child: pill),
    );
  }
}

/// Shared availability strip rendering live vs. unavailable badges for a
/// device's configured `Thread`/`Wi-Fi`/`LAN` and `BLE` routes (`OD-183`).
class TransportAvailabilityStrip extends StatelessWidget {
  const TransportAvailabilityStrip({
    super.key,
    required this.availability,
    this.compact = true,
    this.keyPrefix,
  });

  final TransportRouteAvailability availability;
  final bool compact;
  final String? keyPrefix;

  String _lanTooltip() {
    final name = lanRouteLabel(availability.lanEndpoint);
    if (availability.lanAvailable) {
      return availability.isLanPreferred
          ? '$name · Available (active route)'
          : '$name · Available';
    }
    if (availability.lanInCooldown) {
      return '$name · Unavailable (retry cooldown)';
    }
    return '$name · Unavailable';
  }

  String _bleTooltip() {
    if (availability.bleAvailable) {
      final rssi = availability.bleRssi;
      final signal = rssi == null
          ? ''
          : availability.bleStrongSignal
          ? ' ($rssi dBm, strong)'
          : ' ($rssi dBm)';
      final suffix = availability.isBlePreferred ? ' · active route' : '';
      return 'BLE · Available$signal$suffix';
    }
    return 'BLE · Unavailable';
  }

  @override
  Widget build(BuildContext context) {
    final prefix = keyPrefix;
    final badges = <Widget>[
      if (availability.hasLan)
        TransportRouteBadge.forLan(
          availability.lanEndpoint,
          key: prefix != null ? ValueKey('${prefix}_lan_badge') : null,
          compact: compact,
          available: availability.lanAvailable,
          preferred: availability.isLanPreferred,
          tooltip: _lanTooltip(),
        ),
      if (availability.bleConfigured)
        TransportRouteBadge.ble(
          key: prefix != null ? ValueKey('${prefix}_ble_badge') : null,
          compact: compact,
          available: availability.bleAvailable,
          preferred: availability.isBlePreferred,
          tooltip: _bleTooltip(),
        ),
    ];
    if (badges.isEmpty) return const SizedBox.shrink();
    return Wrap(spacing: 6, runSpacing: 4, children: badges);
  }
}

/// ISO 3166-1 alpha-2 country codes that use Fahrenheit by default.
const Set<String> kFahrenheitCountryCodes = {
  'US',
  'BS',
  'KY',
  'LR',
  'PW',
  'FM',
  'MH',
};

/// Active temperature unit preference synced from Rust SQLite `app_prefs`:
/// `'system'`, `'f'`, or `'c'`.
final ValueNotifier<String> studioTemperatureUnit = ValueNotifier<String>(
  'system',
);

/// Updates the process-wide temperature unit preference (`'system'`, `'f'`, `'c'`).
void setStudioTemperatureUnit(String unit) {
  final normalized = switch (unit.trim().toLowerCase()) {
    'f' || 'fahrenheit' => 'f',
    'c' || 'celsius' => 'c',
    _ => 'system',
  };
  if (studioTemperatureUnit.value != normalized) {
    studioTemperatureUnit.value = normalized;
  }
}

/// Returns `true` when Fahrenheit (`°F`) should be used according to
/// [temperatureUnitOverride] / [studioTemperatureUnit] or the system locale.
bool prefersFahrenheit({
  String? countryCodeOverride,
  String? temperatureUnitOverride,
}) {
  final pref = (temperatureUnitOverride ?? studioTemperatureUnit.value)
      .trim()
      .toLowerCase();
  if (pref == 'f') return true;
  if (pref == 'c') return false;
  final code =
      (countryCodeOverride ?? PlatformDispatcher.instance.locale.countryCode)
          ?.trim()
          .toUpperCase();
  if (code == null || code.isEmpty) return false;
  return kFahrenheitCountryCodes.contains(code);
}

/// Returns `'°F'` or `'°C'` according to the active preference or locale.
String temperatureUnitLabel({
  String? countryCodeOverride,
  String? temperatureUnitOverride,
}) =>
    prefersFahrenheit(
      countryCodeOverride: countryCodeOverride,
      temperatureUnitOverride: temperatureUnitOverride,
    )
    ? '°F'
    : '°C';

/// Converts a Celsius reading to the active preferred temperature scale.
double convertTemperatureFromCelsius(
  double tempC, {
  String? countryCodeOverride,
  String? temperatureUnitOverride,
}) {
  if (prefersFahrenheit(
    countryCodeOverride: countryCodeOverride,
    temperatureUnitOverride: temperatureUnitOverride,
  )) {
    return (tempC * 9.0 / 5.0) + 32.0;
  }
  return tempC;
}

/// Formats an integer or fractional Celsius device temperature into the
/// active preferred unit (`°F` or `°C`).
String formatDeviceTemperature(
  num? tempC, {
  String? countryCodeOverride,
  String? temperatureUnitOverride,
  int fractionDigits = 0,
}) {
  if (tempC == null) return '—';
  final useF = prefersFahrenheit(
    countryCodeOverride: countryCodeOverride,
    temperatureUnitOverride: temperatureUnitOverride,
  );
  final value = useF ? (tempC.toDouble() * 9.0 / 5.0) + 32.0 : tempC.toDouble();
  final unit = useF ? '°F' : '°C';
  final formatted = fractionDigits <= 0
      ? value.round().toString()
      : value.toStringAsFixed(fractionDigits);
  return '$formatted$unit';
}
