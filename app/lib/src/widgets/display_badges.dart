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
/// `LAN`, or `BLE`), whether it is currently available, and optional tap-to-pin
/// route override (`OD-183`).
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
    this.pinned = false,
    this.tooltip,
    this.onTap,
  });

  factory TransportRouteBadge.forLan(
    LanEndpoint? endpoint, {
    Key? key,
    bool compact = false,
    bool available = true,
    bool preferred = false,
    bool pinned = false,
    String? tooltip,
    VoidCallback? onTap,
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
      pinned: pinned,
      tooltip:
          tooltip ??
          '${meta.label} · ${available ? 'Available' : 'Unavailable'}',
      onTap: onTap,
    );
  }

  factory TransportRouteBadge.ble({
    Key? key,
    bool compact = false,
    bool available = true,
    bool preferred = false,
    bool pinned = false,
    String? tooltip,
    VoidCallback? onTap,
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
      pinned: pinned,
      tooltip: tooltip ?? 'BLE · ${available ? 'Available' : 'Unavailable'}',
      onTap: onTap,
    );
  }

  final IconData icon;
  final String label;
  final Color? backgroundColor;
  final Color? foregroundColor;
  final bool compact;
  final bool available;
  final bool preferred;
  final bool pinned;
  final String? tooltip;
  final VoidCallback? onTap;

  @override
  Widget build(BuildContext context) {
    final bg = pinned
        ? (backgroundColor ?? StudioColors.terracottaSoft)
        : (available
              ? (backgroundColor ?? StudioColors.pillSurface)
              : StudioColors.pillSurface);
    final fg = (available || pinned)
        ? (foregroundColor ?? StudioColors.charcoal)
        : StudioColors.mutedInk.withValues(alpha: 0.72);
    final borderColor = pinned
        ? StudioColors.terracotta
        : (available
              ? fg.withValues(alpha: preferred ? 0.55 : 0.25)
              : StudioColors.hairline);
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
          width: pinned ? 1.5 : (available && preferred ? 1.2 : 1.0),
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
              fontWeight: (available || pinned)
                  ? FontWeight.w600
                  : FontWeight.w500,
              color: fg,
            ),
          ),
          if (pinned) ...[
            const SizedBox(width: 3),
            Icon(
              Icons.push_pin,
              size: compact ? 9.5 : 10.5,
              color: StudioColors.terracotta,
            ),
          ],
        ],
      ),
    );

    final interactive = onTap == null
        ? pill
        : InkWell(
            borderRadius: BorderRadius.circular(999),
            onTap: onTap,
            child: pill,
          );

    final semanticLabel =
        tooltip ?? '$label · ${available ? 'Available' : 'Unavailable'}';
    return Tooltip(
      message: semanticLabel,
      child: Semantics(
        label: semanticLabel,
        button: onTap != null,
        selected: pinned,
        child: interactive,
      ),
    );
  }
}

/// Shared availability strip rendering live vs. unavailable badges for a
/// device's configured `Thread`/`Wi-Fi`/`LAN` and `BLE` routes, with optional
/// tap-to-pin override on dual-route devices (`OD-183`).
class TransportAvailabilityStrip extends StatelessWidget {
  const TransportAvailabilityStrip({
    super.key,
    required this.availability,
    this.compact = true,
    this.keyPrefix,
    this.onToggleRoute,
  });

  final TransportRouteAvailability availability;
  final bool compact;
  final String? keyPrefix;

  /// Called with `'lan'` or `'ble'` when the user taps a pill on a dual-route
  /// device to pin/unpin that transport override.
  final ValueChanged<String>? onToggleRoute;

  bool get _canToggle =>
      onToggleRoute != null &&
      availability.hasLan &&
      availability.bleConfigured;

  String _lanTooltip() {
    final name = lanRouteLabel(availability.lanEndpoint);
    if (availability.isLanPinned) {
      final state = availability.lanAvailable ? 'Available' : 'Unavailable';
      return '$name · Preferred ($state · tap for Auto)';
    }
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
    final rssi = availability.bleRssi;
    final signal = rssi == null
        ? ''
        : availability.bleStrongSignal
        ? ' ($rssi dBm, strong)'
        : ' ($rssi dBm)';
    if (availability.isBlePinned) {
      final state = availability.bleAvailable
          ? 'Available$signal'
          : 'Unavailable';
      return 'BLE · Preferred ($state · tap for Auto)';
    }
    if (availability.bleAvailable) {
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
          pinned: availability.isLanPinned,
          tooltip: _lanTooltip(),
          onTap: _canToggle ? () => onToggleRoute!('lan') : null,
        ),
      if (availability.bleConfigured)
        TransportRouteBadge.ble(
          key: prefix != null ? ValueKey('${prefix}_ble_badge') : null,
          compact: compact,
          available: availability.bleAvailable,
          preferred: availability.isBlePreferred,
          pinned: availability.isBlePinned,
          tooltip: _bleTooltip(),
          onTap: _canToggle ? () => onToggleRoute!('ble') : null,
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

/// ISO 3166-1 alpha-2 country codes that commonly default to 12-hour clocks
/// when no explicit platform `alwaysUse24HourFormat` signal is supplied.
const Set<String> kTwelveHourCountryCodes = {
  'US',
  'CA',
  'AU',
  'NZ',
  'PH',
  'IN',
  'EG',
  'SA',
  'CO',
  'MY',
};

/// Active clock format preference synced from Rust SQLite `app_prefs`:
/// `'system'`, `'12h'`, or `'24h'`.
final ValueNotifier<String> studioClockFormat = ValueNotifier<String>('system');

/// Active telemetry charts visibility preference synced from Rust SQLite
/// `app_prefs`.
final ValueNotifier<bool> studioShowTelemetryCharts = ValueNotifier<bool>(true);

/// Updates the process-wide telemetry charts visibility preference.
void setStudioShowTelemetryCharts(bool show) {
  if (studioShowTelemetryCharts.value != show) {
    studioShowTelemetryCharts.value = show;
  }
}

/// Updates the process-wide clock format preference (`'system'`, `'12h'`, `'24h'`).
void setStudioClockFormat(String format) {
  final normalized = switch (format.trim().toLowerCase()) {
    '12h' || '12' => '12h',
    '24h' || '24' => '24h',
    _ => 'system',
  };
  if (studioClockFormat.value != normalized) {
    studioClockFormat.value = normalized;
  }
}

/// Returns `true` when 24-hour clock formatting should be used according to
/// [clockFormatOverride] / [studioClockFormat], [alwaysUse24HourFormat], or
/// the system locale.
bool prefers24HourClock({
  String? countryCodeOverride,
  String? clockFormatOverride,
  bool? alwaysUse24HourFormat,
}) {
  final pref = (clockFormatOverride ?? studioClockFormat.value)
      .trim()
      .toLowerCase();
  if (pref == '24h') return true;
  if (pref == '12h') return false;
  if (alwaysUse24HourFormat != null) return alwaysUse24HourFormat;
  final code =
      (countryCodeOverride ?? PlatformDispatcher.instance.locale.countryCode)
          ?.trim()
          .toUpperCase();
  if (code == null || code.isEmpty) return true;
  return !kTwelveHourCountryCodes.contains(code);
}

/// Formats a [DateTime] clock time (`HH:mm` or `h:mm AM/PM`) according to the
/// active clock format preference or system locale.
String formatClockTime(
  DateTime timestamp, {
  String? countryCodeOverride,
  String? clockFormatOverride,
  bool? alwaysUse24HourFormat,
  bool includeSeconds = false,
}) {
  final use24h = prefers24HourClock(
    countryCodeOverride: countryCodeOverride,
    clockFormatOverride: clockFormatOverride,
    alwaysUse24HourFormat: alwaysUse24HourFormat,
  );
  final minute = timestamp.minute.toString().padLeft(2, '0');
  final secondSuffix = includeSeconds
      ? ':${timestamp.second.toString().padLeft(2, '0')}'
      : '';
  if (use24h) {
    final hour = timestamp.hour.toString().padLeft(2, '0');
    return '$hour:$minute$secondSuffix';
  }
  final suffix = timestamp.hour >= 12 ? 'PM' : 'AM';
  final hour12 = timestamp.hour % 12 == 0 ? 12 : timestamp.hour % 12;
  return '$hour12:$minute$secondSuffix $suffix';
}

/// Formats a [DateTime] as a compact date + clock string (`M/D HH:mm` or
/// `M/D h:mm AM/PM`).
String formatClockDateTime(
  DateTime timestamp, {
  String? countryCodeOverride,
  String? clockFormatOverride,
  bool? alwaysUse24HourFormat,
}) {
  final time = formatClockTime(
    timestamp,
    countryCodeOverride: countryCodeOverride,
    clockFormatOverride: clockFormatOverride,
    alwaysUse24HourFormat: alwaysUse24HourFormat,
  );
  return '${timestamp.month}/${timestamp.day} $time';
}
