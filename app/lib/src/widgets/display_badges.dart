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
/// `LAN`, or `BLE`).
class TransportRouteBadge extends StatelessWidget {
  const TransportRouteBadge({
    super.key,
    required this.icon,
    required this.label,
    this.backgroundColor,
    this.foregroundColor,
    this.compact = false,
  });

  factory TransportRouteBadge.forLan(
    LanEndpoint? endpoint, {
    Key? key,
    bool compact = false,
  }) {
    final meta = resolveLanRouteBadgeMeta(endpoint);
    return TransportRouteBadge(
      key: key,
      icon: meta.icon,
      label: meta.label,
      backgroundColor: meta.backgroundColor,
      foregroundColor: meta.foregroundColor,
      compact: compact,
    );
  }

  factory TransportRouteBadge.ble({Key? key, bool compact = false}) {
    return TransportRouteBadge(
      key: key,
      icon: Icons.bluetooth,
      label: 'BLE',
      backgroundColor: StudioColors.pillSurface,
      foregroundColor: StudioColors.charcoal,
      compact: compact,
    );
  }

  final IconData icon;
  final String label;
  final Color? backgroundColor;
  final Color? foregroundColor;
  final bool compact;

  @override
  Widget build(BuildContext context) {
    final bg = backgroundColor ?? StudioColors.pillSurface;
    final fg = foregroundColor ?? StudioColors.charcoal;
    return Container(
      padding: EdgeInsets.symmetric(
        horizontal: compact ? 6 : 8,
        vertical: compact ? 2 : 3,
      ),
      decoration: BoxDecoration(
        color: bg,
        borderRadius: BorderRadius.circular(999),
        border: Border.all(color: fg.withValues(alpha: 0.25)),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Icon(icon, size: compact ? 11 : 12, color: fg),
          const SizedBox(width: 4),
          Text(
            label,
            style: TextStyle(
              fontSize: compact ? 10.5 : 11,
              fontWeight: FontWeight.w600,
              color: fg,
            ),
          ),
        ],
      ),
    );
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

/// Returns `true` when the active system locale (or [countryCodeOverride])
/// defaults to Fahrenheit (`°F`).
bool prefersFahrenheit({String? countryCodeOverride}) {
  final code =
      (countryCodeOverride ?? PlatformDispatcher.instance.locale.countryCode)
          ?.trim()
          .toUpperCase();
  if (code == null || code.isEmpty) return false;
  return kFahrenheitCountryCodes.contains(code);
}

/// Returns `'°F'` or `'°C'` according to the system locale.
String temperatureUnitLabel({String? countryCodeOverride}) =>
    prefersFahrenheit(countryCodeOverride: countryCodeOverride) ? '°F' : '°C';

/// Converts a Celsius reading to the locale's preferred temperature scale.
double convertTemperatureFromCelsius(
  double tempC, {
  String? countryCodeOverride,
}) {
  if (prefersFahrenheit(countryCodeOverride: countryCodeOverride)) {
    return (tempC * 9.0 / 5.0) + 32.0;
  }
  return tempC;
}

/// Formats an integer or fractional Celsius device temperature into the
/// locale's preferred unit (`°F` for US/Fahrenheit locales, `°C` elsewhere).
String formatDeviceTemperature(
  num? tempC, {
  String? countryCodeOverride,
  int fractionDigits = 0,
}) {
  if (tempC == null) return '—';
  final useF = prefersFahrenheit(countryCodeOverride: countryCodeOverride);
  final value = useF ? (tempC.toDouble() * 9.0 / 5.0) + 32.0 : tempC.toDouble();
  final unit = useF ? '°F' : '°C';
  final formatted = fractionDigits <= 0
      ? value.round().toString()
      : value.toStringAsFixed(fractionDigits);
  return '$formatted$unit';
}
