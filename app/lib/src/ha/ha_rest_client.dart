import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:http/http.dart' as http;

import 'ha_connection_config.dart';
import 'ha_web_origin.dart';

/// Parsed entity snapshot from Home Assistant `GET /api/states`.
@immutable
class HaEntityState {
  const HaEntityState({
    required this.entityId,
    required this.state,
    this.attributes = const {},
  });

  factory HaEntityState.fromJson(Map<String, dynamic> json) {
    final rawAttrs = json['attributes'];
    final attrs = rawAttrs is Map
        ? Map<String, Object?>.unmodifiable(
            rawAttrs.map((k, v) => MapEntry(k.toString(), v)),
          )
        : const <String, Object?>{};
    return HaEntityState(
      entityId: (json['entity_id'] ?? '').toString(),
      state: (json['state'] ?? '').toString(),
      attributes: attrs,
    );
  }

  final String entityId;
  final String state;
  final Map<String, Object?> attributes;

  String get domain {
    final dot = entityId.indexOf('.');
    return dot > 0 ? entityId.substring(0, dot) : 'unknown';
  }

  String get friendlyName {
    final raw = attributes['friendly_name'];
    if (raw is String && raw.trim().isNotEmpty) return raw.trim();
    return entityId;
  }

  String? get unitOfMeasurement {
    final raw = attributes['unit_of_measurement'];
    if (raw is String && raw.trim().isNotEmpty) return raw.trim();
    return null;
  }

  String? get deviceClass {
    final raw = attributes['device_class'];
    if (raw is String && raw.trim().isNotEmpty) return raw.trim();
    return null;
  }

  String get formattedStateWithUnit {
    final unit = unitOfMeasurement;
    if (unit == null) return state;
    return '$state$unit';
  }

  Object? attributeValue(String key) => attributes[key];
}

/// Auto-discovered OpenDisplay device from Home Assistant's device registry
/// via `POST /api/template` (`integration_entities('opendisplay')`).
@immutable
class HaOpenDisplayDevice {
  const HaOpenDisplayDevice({required this.deviceId, required this.name});

  final String deviceId;
  final String name;

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is HaOpenDisplayDevice &&
          deviceId == other.deviceId &&
          name == other.name;

  @override
  int get hashCode => Object.hash(deviceId, name);
}

/// Parsed response from `POST /api/services/opendisplay/drawcustom?return_response`.
@immutable
class HaDrawcustomReceipt {
  const HaDrawcustomReceipt({
    required this.status,
    this.expiresAt,
    this.results = const {},
  });

  /// `"delivered"`, `"queued"`, or `"dry_run"`.
  final String status;

  /// ISO-8601 UTC timestamp when `status == "queued"`.
  final String? expiresAt;

  /// Per-device receipt map from HA's `service_response.results`.
  final Map<String, Object?> results;

  bool get isDelivered => status == 'delivered';
  bool get isQueued => status == 'queued';
  bool get isDryRun => status == 'dry_run';

  String get humanSummary {
    if (isDelivered) {
      return 'Delivered immediately to your OpenDisplay tag via Home Assistant.';
    }
    if (isQueued) {
      final exp = expiresAt;
      if (exp != null && exp.isNotEmpty) {
        final parsed = DateTime.tryParse(exp)?.toLocal();
        if (parsed != null) {
          final hh = parsed.hour.toString().padLeft(2, '0');
          final mm = parsed.minute.toString().padLeft(2, '0');
          return 'Queued in Home Assistant for next tag wake (expires $hh:$mm).';
        }
        return 'Queued in Home Assistant for next tag wake (expires $exp).';
      }
      return 'Queued in Home Assistant for next tag wake.';
    }
    if (isDryRun) {
      return 'Dry run complete — preview updated in Home Assistant without BLE wake.';
    }
    return 'Home Assistant drawcustom returned status "$status".';
  }
}

/// Classified error categories for Home Assistant REST API calls.
enum HaErrorKind {
  unauthorized,
  corsOrNetwork,
  mixedContent,
  httpError,
  invalidResponse,
  validation,
}

/// Structured exception thrown by [HaRestClient] with optional Web CORS
/// `configuration.yaml` guidance.
class HaClientException implements Exception {
  const HaClientException({
    required this.kind,
    required this.message,
    this.statusCode,
    this.corsConfigSnippet,
  });

  final HaErrorKind kind;
  final String message;
  final int? statusCode;
  final String? corsConfigSnippet;

  @override
  String toString() => 'HaClientException($kind): $message';
}

/// Builds a copy-pasteable Home Assistant `configuration.yaml` CORS block for
/// Web Studio browsers.
String buildHaCorsYamlSnippet(String? browserOrigin) {
  final origin = (browserOrigin == null || browserOrigin.trim().isEmpty)
      ? 'https://your-studio-origin.example'
      : browserOrigin.trim();
  return 'http:\n  cors_allowed_origins:\n    - "$origin"';
}

/// Jinja2 template sent to `POST /api/template` to auto-discover every
/// Home Assistant `device_id` belonging to the `opendisplay` integration.
const String kDiscoverOpenDisplayDevicesTemplate =
    "{% set devs = integration_entities('opendisplay') | map('device_id') | reject('none') | unique | list %}"
    '['
    '{% for d in devs %}'
    '{"device_id": {{ d | to_json }}, "name": {{ (device_attr(d, \'name_by_user\') or device_attr(d, \'name\') or d) | to_json }}}'
    '{% if not loop.last %},{% endif %}'
    '{% endfor %}'
    ']';

/// Cross-platform Home Assistant REST API client (`package:http`: `dart:io` on
/// Native, browser `fetch` on Web) with injectable [http.Client] for tests.
class HaRestClient {
  HaRestClient({
    http.Client? client,
    bool? isWeb,
    String? browserOrigin,
    this.timeout = const Duration(seconds: 15),
  }) : _client = client ?? http.Client(),
       _ownsClient = client == null,
       _isWeb = isWeb ?? kIsWeb,
       _browserOrigin = browserOrigin ?? currentBrowserOrigin();

  final http.Client _client;
  final bool _ownsClient;
  final bool _isWeb;
  final String? _browserOrigin;
  final Duration timeout;

  void close() {
    if (_ownsClient) {
      _client.close();
    }
  }

  Map<String, String> _headers(HaConnectionConfig config) => {
    'Authorization': config.token.authorizationHeaderValue,
    'Content-Type': 'application/json',
    'Accept': 'application/json',
  };

  Uri _endpoint(HaConnectionConfig config, String path) {
    final validation = validateHaBaseUrl(
      config.baseUrl,
      browserOrigin: _isWeb ? _browserOrigin : null,
    );
    if (!validation.isValid) {
      throw HaClientException(
        kind: HaErrorKind.validation,
        message: validation.error ?? 'Invalid Home Assistant URL.',
      );
    }
    if (config.token.isEmpty) {
      throw const HaClientException(
        kind: HaErrorKind.validation,
        message: 'Enter a Home Assistant Long-Lived Access Token.',
      );
    }
    return Uri.parse('${validation.normalizedUrl}$path');
  }

  HaClientException _classifyTransportError(
    Object err,
    HaConnectionConfig config,
  ) {
    final validation = validateHaBaseUrl(
      config.baseUrl,
      browserOrigin: _isWeb ? _browserOrigin : null,
    );
    if (_isWeb) {
      final snippet = buildHaCorsYamlSnippet(_browserOrigin);
      if (validation.warning != null) {
        return HaClientException(
          kind: HaErrorKind.mixedContent,
          message:
              'Browser blocked the request (likely HTTPS -> HTTP mixed content '
              'or missing CORS). ${validation.warning!}',
          corsConfigSnippet: snippet,
        );
      }
      return HaClientException(
        kind: HaErrorKind.corsOrNetwork,
        message:
            'Browser fetch failed. Add this Studio origin to '
            'cors_allowed_origins in Home Assistant configuration.yaml and '
            'restart Home Assistant.',
        corsConfigSnippet: snippet,
      );
    }
    return HaClientException(
      kind: HaErrorKind.corsOrNetwork,
      message: 'Could not reach Home Assistant: $err',
    );
  }

  void _throwIfHttpError(http.Response response) {
    final status = response.statusCode;
    if (status >= 200 && status < 300) return;
    if (status == 401 || status == 403) {
      throw HaClientException(
        kind: HaErrorKind.unauthorized,
        statusCode: status,
        message:
            'Home Assistant rejected the access token (HTTP $status). '
            'Verify your Long-Lived Access Token.',
      );
    }
    String detail = response.body.trim();
    if (detail.length > 240) {
      detail = '${detail.substring(0, 240)}…';
    }
    throw HaClientException(
      kind: HaErrorKind.httpError,
      statusCode: status,
      message: detail.isEmpty
          ? 'Home Assistant returned HTTP $status.'
          : 'Home Assistant returned HTTP $status: $detail',
    );
  }

  /// Verifies connectivity and bearer token validity via `GET /api/`.
  Future<String> verifyConnection(HaConnectionConfig config) async {
    final uri = _endpoint(config, '/api/');
    final http.Response resp;
    try {
      resp = await _client.get(uri, headers: _headers(config)).timeout(timeout);
    } on TimeoutException {
      throw const HaClientException(
        kind: HaErrorKind.corsOrNetwork,
        message: 'Timed out waiting for Home Assistant /api/.',
      );
    } catch (err) {
      throw _classifyTransportError(err, config);
    }
    _throwIfHttpError(resp);
    try {
      final decoded = jsonDecode(resp.body);
      if (decoded is Map<String, dynamic> && decoded['message'] is String) {
        return decoded['message'] as String;
      }
    } catch (_) {
      // Fall through to invalidResponse.
    }
    throw const HaClientException(
      kind: HaErrorKind.invalidResponse,
      message: 'Unexpected response from Home Assistant /api/.',
    );
  }

  /// Fetches all live entity states via `GET /api/states`.
  Future<List<HaEntityState>> fetchStates(HaConnectionConfig config) async {
    final uri = _endpoint(config, '/api/states');
    final http.Response resp;
    try {
      resp = await _client.get(uri, headers: _headers(config)).timeout(timeout);
    } on TimeoutException {
      throw const HaClientException(
        kind: HaErrorKind.corsOrNetwork,
        message: 'Timed out fetching Home Assistant /api/states.',
      );
    } catch (err) {
      throw _classifyTransportError(err, config);
    }
    _throwIfHttpError(resp);
    try {
      final decoded = jsonDecode(resp.body);
      if (decoded is! List) {
        throw const FormatException('Expected JSON array from /api/states');
      }
      final states = <HaEntityState>[
        for (final item in decoded)
          if (item is Map<String, dynamic>) HaEntityState.fromJson(item),
      ]..sort((a, b) => a.entityId.compareTo(b.entityId));
      return states;
    } catch (err) {
      throw HaClientException(
        kind: HaErrorKind.invalidResponse,
        message: 'Failed to parse /api/states response: $err',
      );
    }
  }

  /// Auto-discovers real Home Assistant `opendisplay` `device_id`s and friendly
  /// names via `POST /api/template`.
  Future<List<HaOpenDisplayDevice>> discoverOpenDisplayDevices(
    HaConnectionConfig config,
  ) async {
    final uri = _endpoint(config, '/api/template');
    final http.Response resp;
    try {
      resp = await _client
          .post(
            uri,
            headers: _headers(config),
            body: jsonEncode({'template': kDiscoverOpenDisplayDevicesTemplate}),
          )
          .timeout(timeout);
    } on TimeoutException {
      throw const HaClientException(
        kind: HaErrorKind.corsOrNetwork,
        message: 'Timed out querying Home Assistant /api/template.',
      );
    } catch (err) {
      throw _classifyTransportError(err, config);
    }
    _throwIfHttpError(resp);
    final body = resp.body.trim();
    if (body.isEmpty) return const [];
    try {
      final decoded = jsonDecode(body);
      if (decoded is! List) return const [];
      final devices = <HaOpenDisplayDevice>[];
      final seen = <String>{};
      for (final item in decoded) {
        if (item is! Map) continue;
        final id = (item['device_id'] ?? '').toString().trim();
        if (id.isEmpty || !seen.add(id)) continue;
        final name = (item['name'] ?? id).toString().trim();
        devices.add(
          HaOpenDisplayDevice(deviceId: id, name: name.isEmpty ? id : name),
        );
      }
      devices.sort((a, b) => a.name.compareTo(b.name));
      return devices;
    } catch (_) {
      return const [];
    }
  }

  /// Fetches real historical numeric samples for [entityId] over the past
  /// [durationSec] seconds via `GET /api/history/period/<iso>?filter_entity_id=...`.
  ///
  /// Returns downsampled integer values (up to [maxSamples] points) suitable
  /// for Rust ODL plot previewing, or an empty list if no numeric history exists.
  Future<List<int>> fetchEntityHistory(
    HaConnectionConfig config,
    String entityId, {
    int durationSec = 86400,
    int maxSamples = 40,
  }) async {
    final trimmed = entityId.trim();
    if (trimmed.isEmpty) return const [];
    final clampedSec = durationSec.clamp(300, 30 * 86400);
    final start = DateTime.now()
        .toUtc()
        .subtract(Duration(seconds: clampedSec))
        .toIso8601String();
    final encodedStart = Uri.encodeComponent(start);
    final encodedId = Uri.encodeQueryComponent(trimmed);
    final uri = _endpoint(
      config,
      '/api/history/period/$encodedStart?filter_entity_id=$encodedId&minimal_response&no_attributes',
    );
    final http.Response resp;
    try {
      resp = await _client.get(uri, headers: _headers(config)).timeout(timeout);
    } on TimeoutException {
      return const [];
    } catch (_) {
      return const [];
    }
    if (resp.statusCode < 200 || resp.statusCode >= 300) return const [];
    try {
      final decoded = jsonDecode(resp.body);
      if (decoded is! List || decoded.isEmpty) return const [];
      final series = decoded.first;
      if (series is! List) return const [];
      final rawValues = <double>[];
      for (final point in series) {
        if (point is! Map) continue;
        final rawState = point['state']?.toString().trim();
        if (rawState == null || rawState.isEmpty) continue;
        final parsed = double.tryParse(rawState);
        if (parsed != null && parsed.isFinite) {
          rawValues.add(parsed);
        }
      }
      if (rawValues.isEmpty) return const [];
      final cap = maxSamples.clamp(4, 120);
      final sampled = <double>[];
      if (rawValues.length <= cap) {
        sampled.addAll(rawValues);
      } else {
        for (var i = 0; i < cap; i++) {
          final idx = ((i * (rawValues.length - 1)) / (cap - 1)).round();
          sampled.add(rawValues[idx]);
        }
      }
      // Scale by 10 when values span a narrow fractional range (e.g. 20.1..21.8°C)
      // so integer Rust ODL plots preserve smooth sub-degree curves.
      final minV = sampled.reduce((a, b) => a < b ? a : b);
      final maxV = sampled.reduce((a, b) => a > b ? a : b);
      final scale = (maxV - minV) < 10.0 ? 10.0 : 1.0;
      return sampled.map((v) => (v * scale).round()).toList(growable: false);
    } catch (_) {
      return const [];
    }
  }

  /// Fetches live image bytes for a `dlimg` preview (supports HA-relative
  /// `/api/camera_proxy/...` or `/api/image_proxy/...` paths with Bearer auth
  /// as well as direct `http(s)://` URLs).
  Future<Uint8List?> fetchImageBytes(
    HaConnectionConfig config,
    String urlOrPath,
  ) async {
    final trimmed = urlOrPath.trim();
    if (trimmed.isEmpty) return null;
    final Uri uri;
    final Map<String, String> headers;
    if (trimmed.startsWith('/')) {
      uri = _endpoint(config, trimmed);
      headers = {'Authorization': config.token.authorizationHeaderValue};
    } else {
      final parsed = Uri.tryParse(trimmed);
      if (parsed == null ||
          (parsed.scheme != 'http' && parsed.scheme != 'https')) {
        return null;
      }
      uri = parsed;
      final base = validateHaBaseUrl(config.baseUrl);
      final isSameHost =
          base.isValid &&
          base.normalizedUrl != null &&
          Uri.tryParse(base.normalizedUrl!)?.host == parsed.host;
      headers = isSameHost
          ? {'Authorization': config.token.authorizationHeaderValue}
          : const {};
    }
    try {
      final resp = await _client.get(uri, headers: headers).timeout(timeout);
      if (resp.statusCode >= 200 &&
          resp.statusCode < 300 &&
          resp.bodyBytes.isNotEmpty) {
        return resp.bodyBytes;
      }
      return null;
    } catch (_) {
      return null;
    }
  }

  /// Sends a live `opendisplay.drawcustom` service call via
  /// `POST /api/services/opendisplay/drawcustom?return_response`.
  Future<HaDrawcustomReceipt> callDrawcustom(
    HaConnectionConfig config, {
    required List<String> deviceIds,
    required List<Map<String, Object?>> payload,
    String background = 'white',
    int rotate = 0,
    String dither = 'burkes',
    String refreshType = 'full',
    bool measuredPalette = true,
    bool dryRun = false,
  }) async {
    final cleanedIds = deviceIds
        .map((d) => d.trim())
        .where((d) => d.isNotEmpty)
        .toList(growable: false);
    if (cleanedIds.isEmpty) {
      throw const HaClientException(
        kind: HaErrorKind.validation,
        message: 'Select or enter a Home Assistant device_id before sending.',
      );
    }
    final uri = _endpoint(
      config,
      '/api/services/opendisplay/drawcustom?return_response',
    );
    final body = jsonEncode({
      'device_id': cleanedIds,
      'background': background,
      'rotate': rotate,
      'dither': dither,
      'refresh_type': refreshType,
      'measured_palette': measuredPalette,
      'dry-run': dryRun,
      'payload': payload,
    });

    final http.Response resp;
    try {
      resp = await _client
          .post(uri, headers: _headers(config), body: body)
          .timeout(const Duration(seconds: 60));
    } on TimeoutException {
      throw const HaClientException(
        kind: HaErrorKind.corsOrNetwork,
        message: 'Timed out waiting for Home Assistant drawcustom response.',
      );
    } catch (err) {
      throw _classifyTransportError(err, config);
    }
    _throwIfHttpError(resp);

    try {
      final decoded = jsonDecode(resp.body);
      Map<String, dynamic>? receiptMap;
      if (decoded is Map<String, dynamic>) {
        final sr = decoded['service_response'];
        if (sr is Map<String, dynamic>) {
          receiptMap = sr;
        } else {
          receiptMap = decoded;
        }
      }
      if (receiptMap == null) {
        return const HaDrawcustomReceipt(status: 'delivered');
      }
      final status = (receiptMap['status'] ?? 'delivered').toString();
      final expiresAt = receiptMap['expires_at']?.toString();
      final rawResults = receiptMap['results'];
      final results = rawResults is Map
          ? Map<String, Object?>.unmodifiable(
              rawResults.map((k, v) => MapEntry(k.toString(), v)),
            )
          : const <String, Object?>{};
      return HaDrawcustomReceipt(
        status: status,
        expiresAt: expiresAt,
        results: results,
      );
    } catch (_) {
      return const HaDrawcustomReceipt(status: 'delivered');
    }
  }
}
