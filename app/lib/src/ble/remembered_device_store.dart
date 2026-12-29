import 'dart:convert';

import 'package:flutter/foundation.dart' show kIsWeb;
import 'package:flutter/services.dart';

import '../bridge/web_storage_adapters.dart';
import 'device_registry_models.dart';

/// Legacy persistence contract for remembered displays, Claim/Ignore state,
/// and cached panel configs across app restarts.
///
/// New callers should use [DeviceRegistryStore], which distinguishes absent,
/// session-only, denied, and I/O-failed operations and supports revision-checked
/// commits. Existing [RememberedDeviceStore] implementations remain supported
/// via [LegacyRememberedDeviceStoreAdapter].
abstract class RememberedDeviceStore {
  Future<String?> loadJson();
  Future<void> saveJson(String json);
}

/// Typed load result from a [DeviceRegistryStore].
class DeviceStoreLoadResult {
  const DeviceStoreLoadResult({
    required this.status,
    this.rawJson,
    this.errorMessage,
  });

  final DeviceStoreStatus status;
  final String? rawJson;
  final String? errorMessage;
}

/// Typed commit result from a [DeviceRegistryStore].
class DeviceStoreCommitResult {
  const DeviceStoreCommitResult({
    required this.committed,
    required this.status,
    this.conflict = false,
    this.currentJson,
    this.errorMessage,
  });

  final bool committed;
  final DeviceStoreStatus status;
  final bool conflict;
  final String? currentJson;
  final String? errorMessage;
}

/// Durable or session-only storage boundary for [DeviceRegistry].
abstract class DeviceRegistryStore {
  /// Whether this store is intentionally non-durable (e.g. web/test session).
  bool get isSessionOnly;

  Future<DeviceStoreLoadResult> load();

  /// Atomically persists [json] if the currently durable revision equals
  /// [expectedRevision] (or if the durable store is currently absent / legacy v1
  /// when [expectedRevision] is `0`).
  ///
  /// Returns `conflict: true` along with `currentJson` when another writer
  /// committed a newer revision first.
  Future<DeviceStoreCommitResult> commit({
    required int expectedRevision,
    required int nextRevision,
    required String json,
  });
}

/// Explicitly session-only store that never pretends writes are durable.
class SessionOnlyDeviceStore implements DeviceRegistryStore {
  SessionOnlyDeviceStore([this._json]);

  String? _json;
  int _revision = 0;

  String? get rawJson => _json;

  @override
  bool get isSessionOnly => true;

  @override
  Future<DeviceStoreLoadResult> load() async {
    if (_json == null || _json!.isEmpty) {
      return const DeviceStoreLoadResult(status: DeviceStoreStatus.sessionOnly);
    }
    return DeviceStoreLoadResult(
      status: DeviceStoreStatus.sessionOnly,
      rawJson: _json,
    );
  }

  @override
  Future<DeviceStoreCommitResult> commit({
    required int expectedRevision,
    required int nextRevision,
    required String json,
  }) async {
    if (expectedRevision != _revision) {
      return DeviceStoreCommitResult(
        committed: false,
        status: DeviceStoreStatus.sessionOnly,
        conflict: true,
        currentJson: _json,
      );
    }
    _json = json;
    _revision = nextRevision;
    return const DeviceStoreCommitResult(
      committed: true,
      status: DeviceStoreStatus.sessionOnly,
    );
  }
}

/// Android SharedPreferences-backed store over a Flutter MethodChannel.
///
/// Uses the process-wide serialized `commitDevices` method on Android so
/// foreground and headless Flutter engines cannot clobber each other's commits,
/// and surfaces storage failures instead of silently swallowing them.
class MethodChannelRememberedDeviceStore
    implements RememberedDeviceStore, DeviceRegistryStore {
  MethodChannelRememberedDeviceStore({
    MethodChannel? channel,
  }) : _channel = channel ?? const MethodChannel(_channelName);

  static const String _channelName = 'org.opendisplay.studio/device_store';
  final MethodChannel _channel;
  bool _missingPluginDetected = false;

  @override
  bool get isSessionOnly => _missingPluginDetected;

  @override
  Future<String?> loadJson() async {
    final result = await load();
    return result.rawJson;
  }

  @override
  Future<void> saveJson(String json) async {
    await _channel.invokeMethod<bool>('save', {'json': json});
  }

  @override
  Future<DeviceStoreLoadResult> load() async {
    try {
      final raw = await _channel.invokeMethod<String>('load');
      _missingPluginDetected = false;
      if (raw == null || raw.isEmpty) {
        return const DeviceStoreLoadResult(status: DeviceStoreStatus.absent);
      }
      return DeviceStoreLoadResult(
        status: DeviceStoreStatus.ok,
        rawJson: raw,
      );
    } on MissingPluginException {
      _missingPluginDetected = true;
      return const DeviceStoreLoadResult(
        status: DeviceStoreStatus.sessionOnly,
        errorMessage: 'Platform device store channel unavailable (session-only)',
      );
    } on PlatformException catch (err) {
      final denied =
          err.code == 'permission_denied' || err.code == 'storage_denied';
      return DeviceStoreLoadResult(
        status: denied ? DeviceStoreStatus.denied : DeviceStoreStatus.ioError,
        errorMessage: err.message ?? err.code,
      );
    }
  }

  @override
  Future<DeviceStoreCommitResult> commit({
    required int expectedRevision,
    required int nextRevision,
    required String json,
  }) async {
    try {
      final raw = await _channel.invokeMethod<dynamic>('commitDevices', {
        'expectedRevision': expectedRevision,
        'nextRevision': nextRevision,
        'json': json,
      });
      _missingPluginDetected = false;
      if (raw is Map) {
        final committed = raw['committed'] as bool? ?? false;
        final conflict = raw['conflict'] as bool? ?? false;
        final currentJson = raw['currentJson'] as String?;
        final error = raw['error'] as String?;
        if (committed) {
          return const DeviceStoreCommitResult(
            committed: true,
            status: DeviceStoreStatus.ok,
          );
        }
        if (conflict) {
          return DeviceStoreCommitResult(
            committed: false,
            status: DeviceStoreStatus.ok,
            conflict: true,
            currentJson: currentJson,
            errorMessage: error,
          );
        }
        return DeviceStoreCommitResult(
          committed: false,
          status: DeviceStoreStatus.ioError,
          errorMessage: error ?? 'Device store commit rejected',
        );
      }
      return const DeviceStoreCommitResult(
        committed: false,
        status: DeviceStoreStatus.ioError,
        errorMessage: 'Unexpected response from commitDevices',
      );
    } on MissingPluginException {
      _missingPluginDetected = true;
      return const DeviceStoreCommitResult(
        committed: true,
        status: DeviceStoreStatus.sessionOnly,
        errorMessage: 'Platform device store channel unavailable (session-only)',
      );
    } on PlatformException catch (err) {
      final denied =
          err.code == 'permission_denied' || err.code == 'storage_denied';
      return DeviceStoreCommitResult(
        committed: false,
        status: denied ? DeviceStoreStatus.denied : DeviceStoreStatus.ioError,
        errorMessage: err.message ?? err.code,
      );
    }
  }
}

/// In-memory store implementing both [RememberedDeviceStore] and
/// [DeviceRegistryStore] with revision-checked CAS commits for deterministic
/// unit, multi-client, and widget tests.
class MemoryRememberedDeviceStore
    implements RememberedDeviceStore, DeviceRegistryStore {
  MemoryRememberedDeviceStore([this._json]);

  String? _json;

  String? get rawJson => _json;

  /// Replaces the raw persisted payload directly (for test fault/corruption injection).
  void overwriteRawForTest(String? raw) {
    _json = raw;
  }

  @override
  bool get isSessionOnly => false;

  int _currentStoredRevision() {
    final raw = _json;
    if (raw == null || raw.isEmpty) return 0;
    try {
      final decoded = jsonDecode(raw);
      if (decoded is Map<String, dynamic>) {
        final rev = decoded['revision'];
        if (rev is int && rev >= 0) return rev;
      }
    } catch (_) {}
    return 0;
  }

  int _currentStoredSchemaVersion() {
    final raw = _json;
    if (raw == null || raw.isEmpty) return 0;
    try {
      final decoded = jsonDecode(raw);
      if (decoded is Map<String, dynamic>) {
        final v = decoded['schemaVersion'];
        if (v is int && v >= 1) return v;
      }
    } catch (_) {}
    return 1;
  }

  @override
  Future<String?> loadJson() async => _json;

  @override
  Future<void> saveJson(String json) async {
    // Reject legacy v1 whole-list saves after v2 cutover.
    if (_currentStoredSchemaVersion() >= DeviceRegistryCodec.currentSchemaVersion) {
      final decoded = jsonDecode(json);
      if (decoded is! Map<String, dynamic> ||
          (decoded['schemaVersion'] as int? ?? 1) <
              DeviceRegistryCodec.currentSchemaVersion) {
        throw StateError('Rejected legacy whole-list save after v2 cutover');
      }
    }
    _json = json;
  }

  @override
  Future<DeviceStoreLoadResult> load() async {
    if (_json == null || _json!.isEmpty) {
      return const DeviceStoreLoadResult(status: DeviceStoreStatus.absent);
    }
    return DeviceStoreLoadResult(
      status: DeviceStoreStatus.ok,
      rawJson: _json,
    );
  }

  @override
  Future<DeviceStoreCommitResult> commit({
    required int expectedRevision,
    required int nextRevision,
    required String json,
  }) async {
    final currentRev = _currentStoredRevision();
    if (expectedRevision != currentRev) {
      return DeviceStoreCommitResult(
        committed: false,
        status: DeviceStoreStatus.ok,
        conflict: true,
        currentJson: _json,
        errorMessage:
            'Revision mismatch: expected $expectedRevision, current $currentRev',
      );
    }
    _json = json;
    return const DeviceStoreCommitResult(
      committed: true,
      status: DeviceStoreStatus.ok,
    );
  }
}

/// Adapts a legacy [RememberedDeviceStore] to [DeviceRegistryStore].
class LegacyRememberedDeviceStoreAdapter implements DeviceRegistryStore {
  LegacyRememberedDeviceStoreAdapter(this._inner);

  final RememberedDeviceStore _inner;

  @override
  bool get isSessionOnly => false;

  @override
  Future<DeviceStoreLoadResult> load() async {
    try {
      final raw = await _inner.loadJson();
      if (raw == null || raw.isEmpty) {
        return const DeviceStoreLoadResult(status: DeviceStoreStatus.absent);
      }
      return DeviceStoreLoadResult(
        status: DeviceStoreStatus.ok,
        rawJson: raw,
      );
    } catch (err) {
      return DeviceStoreLoadResult(
        status: DeviceStoreStatus.ioError,
        errorMessage: err.toString(),
      );
    }
  }

  @override
  Future<DeviceStoreCommitResult> commit({
    required int expectedRevision,
    required int nextRevision,
    required String json,
  }) async {
    try {
      final currentRaw = await _inner.loadJson();
      var currentRev = 0;
      if (currentRaw != null && currentRaw.isNotEmpty) {
        final decoded = DeviceRegistryCodec.decode(currentRaw);
        if (decoded.status == DeviceStoreStatus.corrupted ||
            decoded.status == DeviceStoreStatus.unsupportedSchema) {
          return DeviceStoreCommitResult(
            committed: false,
            status: decoded.status,
            errorMessage: decoded.errorMessage,
          );
        }
        currentRev = decoded.snapshot?.revision ?? 0;
      }
      if (expectedRevision != currentRev) {
        return DeviceStoreCommitResult(
          committed: false,
          status: DeviceStoreStatus.ok,
          conflict: true,
          currentJson: currentRaw,
        );
      }
      await _inner.saveJson(json);
      return const DeviceStoreCommitResult(
        committed: true,
        status: DeviceStoreStatus.ok,
      );
    } catch (err) {
      return DeviceStoreCommitResult(
        committed: false,
        status: DeviceStoreStatus.ioError,
        errorMessage: err.toString(),
      );
    }
  }
}

/// Normalizes an optional [RememberedDeviceStore] or [DeviceRegistryStore]
/// into a [DeviceRegistryStore].
DeviceRegistryStore resolveDeviceRegistryStore({
  DeviceRegistryStore? registryStore,
  RememberedDeviceStore? legacyStore,
  bool simulated = false,
}) {
  if (registryStore != null) return registryStore;
  if (legacyStore is DeviceRegistryStore) {
    return legacyStore as DeviceRegistryStore;
  }
  if (legacyStore != null) {
    return LegacyRememberedDeviceStoreAdapter(legacyStore);
  }
  if (simulated) {
    return SessionOnlyDeviceStore();
  }
  if (kIsWeb) {
    return IndexedDbDeviceRegistryStore();
  }
  return MethodChannelRememberedDeviceStore();
}
