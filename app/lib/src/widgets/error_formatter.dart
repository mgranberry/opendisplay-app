import 'package:flutter/foundation.dart';

/// Centralized user-facing error formatter for OpenDisplay Studio.
///
/// Unwraps FRB `AnyhowException(...)`, strips Rust stack traces / backtraces
/// and Dart `Exception:` / `StateError:` prefixes, and maps common transport,
/// BLE, LAN, timeout, and cancellation failures into concise 1-line messages.
/// Always logs the full raw error via [debugPrint] in debug/profile builds.
String formatStudioError(Object error, {String? context}) {
  final raw = error.toString().trim();
  if (context != null && context.isNotEmpty) {
    debugPrint('[StudioError:$context] $raw');
  } else {
    debugPrint('[StudioError] $raw');
  }

  final cleaned = _extractCoreMessage(raw);
  final mapped = _mapKnownError(cleaned);
  if (mapped != null) {
    return mapped;
  }
  if (cleaned.isEmpty) {
    return 'Something went wrong. Please try again.';
  }
  return cleaned;
}

String _extractCoreMessage(String raw) {
  var msg = raw.trim();

  // Unwrap FRB AnyhowException(...) or FrbException wrappers.
  final anyhowMatch = RegExp(r'^AnyhowException\(([\s\S]*?)\)$')
      .firstMatch(msg);
  if (anyhowMatch != null) {
    msg = anyhowMatch.group(1)!.trim();
  }

  // Strip Rust backtrace / stack backtrace tails.
  for (final marker in const <String>[
    '\nStack backtrace:',
    '\nBacktrace:',
    '\n\nStack backtrace:',
    '\n   0:',
    '\n  0:',
  ]) {
    final idx = msg.indexOf(marker);
    if (idx >= 0) {
      msg = msg.substring(0, idx).trim();
    }
  }

  // Keep only the first non-empty line if multiple lines remain.
  final lines = msg
      .split('\n')
      .map((l) => l.trim())
      .where((l) => l.isNotEmpty)
      .toList(growable: false);
  msg = lines.isEmpty ? '' : lines.first;

  // Strip common Dart/Rust exception prefixes repeatedly.
  final prefixPattern = RegExp(
    r'^(?:Bad state:\s*|StateError:\s*|FormatException:\s*|ArgumentError(?:\s*\([^)]*\))?:\s*|Invalid argument(?:\s*\([^)]*\))?:\s*|Exception:\s*|PlatformException\([^,]+,\s*|Error:\s*)',
    caseSensitive: false,
  );
  for (var i = 0; i < 3; i++) {
    final next = msg.replaceFirst(prefixPattern, '').trim();
    if (next == msg) break;
    msg = next;
  }

  // Strip trailing PlatformException closing tuple if present.
  if (raw.startsWith('PlatformException(') && msg.contains(', null')) {
    msg = msg.split(', null').first.trim();
  }

  return msg;
}

String? _mapKnownError(String cleaned) {
  final lower = cleaned.toLowerCase();
  if (lower.isEmpty) return null;

  if (lower.contains('uncertainoutcome') ||
      lower.contains('uncertain_outcome')) {
    return 'Display state is uncertain — check the screen before resending.';
  }
  if (lower.contains('cancelled') ||
      lower.contains('canceled') ||
      lower.contains('user_cancelled')) {
    return 'Operation cancelled.';
  }
  if (lower.contains('timed out') ||
      lower.contains('timeout') ||
      lower.contains('deadline exceeded')) {
    return 'Connection timed out. Make sure the display is awake and nearby.';
  }
  if (lower.contains('bluetooth') &&
      (lower.contains('off') ||
          lower.contains('disabled') ||
          lower.contains('poweredoff'))) {
    return 'Bluetooth is turned off. Enable Bluetooth and try again.';
  }
  if (lower.contains('permission') &&
      (lower.contains('denied') || lower.contains('missing'))) {
    return 'Required Bluetooth or network permission was denied.';
  }
  if (lower.contains('connection refused') ||
      lower.contains('host unreachable') ||
      lower.contains('network is unreachable') ||
      lower.contains('no route to host')) {
    return 'Could not reach the display over the network.';
  }
  if (lower.contains('auth_required') ||
      lower.contains('auth required') ||
      lower.contains('authentication failed') ||
      lower.contains('unauthorized') ||
      lower.contains('missing key') ||
      lower.contains('no local key')) {
    return 'Display authentication failed. Check the saved device key.';
  }
  if (lower.contains('target_busy') ||
      lower.contains('target lease') ||
      lower.contains('lease busy') ||
      lower.contains('already active')) {
    return 'Another operation is already running on this display.';
  }
  if (lower.contains('disconnected') ||
      lower.contains('gatt') && lower.contains('error') ||
      lower.contains('broken pipe') ||
      lower.contains('connection reset')) {
    return 'Lost connection to the display. Please try again.';
  }
  return null;
}
