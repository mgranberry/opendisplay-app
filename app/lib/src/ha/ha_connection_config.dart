import 'dart:convert';

import 'package:flutter/foundation.dart';

import '../platform/local_fs.dart';
import '../platform/web_indexed_db.dart';

/// Wraps a Home Assistant Long-Lived Access Token (LLAT) so it is never
/// leaked via `toString()`, logs, diagnostics, or exported YAML/JSON.
@immutable
class RedactedHaToken {
  const RedactedHaToken(String secret) : _secret = secret;

  static const RedactedHaToken empty = RedactedHaToken('');

  final String _secret;

  bool get isEmpty => _secret.trim().isEmpty;
  bool get isNotEmpty => !isEmpty;

  /// Returns the HTTP `Authorization` header value (`Bearer <token>`).
  /// Callers must pass this directly to HTTP headers and never log it.
  String get authorizationHeaderValue => 'Bearer ${_secret.trim()}';

  /// Safe UI hint showing only that a token is set (never exposing secret bytes).
  String get maskedHint => isEmpty ? 'Not set' : '•••••••••••• (saved)';

  /// Internal serialization helper used solely by [StudioHaConnectionStore]
  /// for local-only persistence on the user's device.
  String toLocalStorageSecret() => _secret.trim();

  @override
  String toString() => 'RedactedHaToken(***)';

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is RedactedHaToken && _secret == other._secret;

  @override
  int get hashCode => _secret.hashCode;
}

/// Validation result for a user-supplied Home Assistant base URL.
@immutable
class HaBaseUrlValidation {
  const HaBaseUrlValidation._({this.normalizedUrl, this.error, this.warning});

  const HaBaseUrlValidation.valid(String normalizedUrl, {String? warning})
    : this._(normalizedUrl: normalizedUrl, warning: warning);

  const HaBaseUrlValidation.invalid(String error) : this._(error: error);

  final String? normalizedUrl;
  final String? error;
  final String? warning;

  bool get isValid => normalizedUrl != null && error == null;
}

/// Normalizes and validates a Home Assistant base URL (strips trailing `/`,
/// requires `http://` or `https://` with a non-empty host, and detects
/// browser mixed-content when Studio runs on `https://` while HA is `http://`).
HaBaseUrlValidation validateHaBaseUrl(String raw, {String? browserOrigin}) {
  final trimmed = raw.trim();
  if (trimmed.isEmpty) {
    return const HaBaseUrlValidation.invalid(
      'Enter your Home Assistant URL (e.g. http://homeassistant.local:8123).',
    );
  }
  final uri = Uri.tryParse(trimmed);
  if (uri == null ||
      (uri.scheme != 'http' && uri.scheme != 'https') ||
      uri.host.isEmpty) {
    return const HaBaseUrlValidation.invalid(
      'URL must start with http:// or https:// and include a hostname.',
    );
  }
  final cleanedPath = uri.path.endsWith('/') && uri.path.length > 1
      ? uri.path.replaceAll(RegExp(r'/+$'), '')
      : (uri.path == '/' ? '' : uri.path);
  final normalized = Uri(
    scheme: uri.scheme,
    host: uri.host,
    port: uri.hasPort ? uri.port : null,
    path: cleanedPath,
  ).toString();

  String? warning;
  if (browserOrigin != null && browserOrigin.startsWith('https://')) {
    final isLocalHost =
        uri.host == 'localhost' || uri.host == '127.0.0.1' || uri.host == '::1';
    if (uri.scheme == 'http' && !isLocalHost) {
      warning =
          'This browser tab is loaded over HTTPS while Home Assistant is '
          'plain HTTP. Browsers block mixed-content fetch requests unless '
          'Home Assistant is reached over HTTPS (e.g. Nabu Casa or reverse proxy).';
    }
  }

  return HaBaseUrlValidation.valid(normalized, warning: warning);
}

/// Returns the canonical origin (`scheme://host:effectivePort`) for a Home
/// Assistant base URL, normalizing scheme/host case and explicit default ports
/// (`80` for `http`, `443` for `https`). Returns `null` if [rawUrl] is invalid.
String? canonicalHaOrigin(String rawUrl) {
  final uri = Uri.tryParse(rawUrl.trim());
  if (uri == null ||
      (uri.scheme != 'http' && uri.scheme != 'https') ||
      uri.host.isEmpty) {
    return null;
  }
  final scheme = uri.scheme.toLowerCase();
  final host = uri.host.toLowerCase();
  final port = uri.hasPort ? uri.port : (scheme == 'https' ? 443 : 80);
  return '$scheme://$host:$port';
}

/// Resolves the bearer token to use for [targetBaseUrl] given an optional
/// [savedConfig] and the user's [enteredToken].
///
/// A saved token is ONLY reused when [enteredToken] is blank AND
/// [targetBaseUrl] has the exact same canonical origin (scheme, host, and
/// effective port) as [savedConfig]. Changing scheme, host, or port requires
/// explicit fresh credential entry so the saved bearer token is never leaked
/// to a different endpoint or downgraded from HTTPS to HTTP.
RedactedHaToken resolveHaTokenForTargetUrl({
  required String targetBaseUrl,
  required String enteredToken,
  required HaConnectionConfig? savedConfig,
}) {
  final trimmed = enteredToken.trim();
  if (trimmed.isNotEmpty) {
    return RedactedHaToken(trimmed);
  }
  if (savedConfig != null &&
      savedConfig.token.isNotEmpty &&
      savedConfig.matchesOriginOf(targetBaseUrl)) {
    return savedConfig.token;
  }
  return RedactedHaToken.empty;
}

/// Local Home Assistant connection configuration.
@immutable
class HaConnectionConfig {
  const HaConnectionConfig({
    required this.baseUrl,
    required this.token,
    this.defaultHaDeviceId,
  });

  final String baseUrl;
  final RedactedHaToken token;
  final String? defaultHaDeviceId;

  bool get isComplete => baseUrl.trim().isNotEmpty && token.isNotEmpty;

  /// Canonical origin (`scheme://host:effectivePort`) bound to this credential.
  String? get canonicalOrigin => canonicalHaOrigin(baseUrl);

  /// Returns `true` iff [otherBaseUrl] resolves to the exact same canonical
  /// origin (scheme, host, and effective port) as this saved configuration.
  bool matchesOriginOf(String otherBaseUrl) {
    final mine = canonicalOrigin;
    final other = canonicalHaOrigin(otherBaseUrl);
    return mine != null && other != null && mine == other;
  }

  String get displayHost {
    final uri = Uri.tryParse(baseUrl);
    if (uri == null || uri.host.isEmpty) return baseUrl;
    return uri.hasPort ? '${uri.host}:${uri.port}' : uri.host;
  }

  HaConnectionConfig copyWith({
    String? baseUrl,
    RedactedHaToken? token,
    String? defaultHaDeviceId,
    bool clearDefaultDeviceId = false,
  }) {
    return HaConnectionConfig(
      baseUrl: baseUrl ?? this.baseUrl,
      token: token ?? this.token,
      defaultHaDeviceId: clearDefaultDeviceId
          ? null
          : (defaultHaDeviceId ?? this.defaultHaDeviceId),
    );
  }

  /// Redacted diagnostic map (never includes token secret).
  Map<String, Object?> toRedactedDiagnosticMap() => {
    'baseUrl': baseUrl,
    'hasToken': token.isNotEmpty,
    'defaultHaDeviceId': defaultHaDeviceId,
  };

  @override
  String toString() =>
      'HaConnectionConfig(baseUrl: $baseUrl, token: $token, '
      'defaultHaDeviceId: $defaultHaDeviceId)';

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is HaConnectionConfig &&
          baseUrl == other.baseUrl &&
          token == other.token &&
          defaultHaDeviceId == other.defaultHaDeviceId;

  @override
  int get hashCode => Object.hash(baseUrl, token, defaultHaDeviceId);
}

/// Local-only persistence interface for [HaConnectionConfig].
abstract class HaConnectionStore {
  Future<HaConnectionConfig?> load();
  Future<void> save(HaConnectionConfig config);
  Future<void> clear();
}

/// Cross-platform local persistence for [HaConnectionConfig]:
/// - Web: IndexedDB (`StudioWebObjectStores.appPrefs`, key `ha_connection_v1`)
/// - Native (Linux/macOS/Windows/Android/iOS): atomic JSON file in Studio's
///   durable app data directory (`ha_connection_v1.json`)
/// - Unit tests: injectable [WebBlobKvStore] (e.g. [InMemoryWebBlobKvStore]).
class StudioHaConnectionStore implements HaConnectionStore {
  StudioHaConnectionStore({
    this.kvStore,
    this.storeName = StudioWebObjectStores.appPrefs,
    this.recordKey = 'ha_connection_v1',
    this.nativeFilePath,
  });

  final WebBlobKvStore? kvStore;
  final String storeName;
  final String recordKey;
  final String? nativeFilePath;

  bool get _useKvStore => kvStore != null || kIsWeb;

  WebBlobKvStore get _resolvedKv => kvStore ?? getPlatformWebBlobKvStore();

  String get _resolvedNativePath =>
      nativeFilePath ??
      '${resolveDefaultStudioDataDirSync()}/ha_connection_v1.json';

  @override
  Future<HaConnectionConfig?> load() async {
    try {
      final raw = _useKvStore
          ? await _resolvedKv.getString(storeName, recordKey)
          : readLocalFileStringSync(_resolvedNativePath);
      if (raw == null || raw.trim().isEmpty) return null;
      final decoded = jsonDecode(raw);
      if (decoded is! Map<String, dynamic>) return null;
      final baseUrl = (decoded['baseUrl'] as String? ?? '').trim();
      final token = decoded['token'] as String? ?? '';
      final deviceId = (decoded['defaultHaDeviceId'] as String?)?.trim();
      if (baseUrl.isEmpty && token.isEmpty) return null;
      return HaConnectionConfig(
        baseUrl: baseUrl,
        token: RedactedHaToken(token),
        defaultHaDeviceId: (deviceId == null || deviceId.isEmpty)
            ? null
            : deviceId,
      );
    } catch (_) {
      return null;
    }
  }

  @override
  Future<void> save(HaConnectionConfig config) async {
    final encoded = jsonEncode({
      'schemaVersion': 1,
      'baseUrl': config.baseUrl.trim(),
      'token': config.token.toLocalStorageSecret(),
      'defaultHaDeviceId': config.defaultHaDeviceId,
    });
    if (_useKvStore) {
      await _resolvedKv.putString(storeName, recordKey, encoded);
    } else {
      writeLocalFileStringAtomicSync(_resolvedNativePath, encoded);
    }
  }

  @override
  Future<void> clear() async {
    if (_useKvStore) {
      await _resolvedKv.delete(storeName, recordKey);
    } else {
      deleteLocalFileIfExistsSync(_resolvedNativePath);
    }
  }
}
