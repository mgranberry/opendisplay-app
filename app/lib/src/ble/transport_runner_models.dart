part of 'transport_runner.dart';

enum TransportRoutePreference {
  /// Host/controller default policy (LAN when configured, otherwise BLE).
  auto,

  /// Require BLE; fail with typed `route_unavailable` rather than falling back.
  ble,

  /// Require LAN; fail with typed `route_unavailable` rather than falling back.
  lan,
}

/// Lifecycle state of a single transport attempt (`OD-149`).
enum TransportAttemptState {
  requested,
  admitted,
  connecting,
  transferring,
  retiring,
  retired,
}

/// Sealed target-lease lifecycle for a single [TransportAttempt] (`OD-196`).
sealed class TransportLeaseState {
  const TransportLeaseState();
}

final class TransportLeaseNotAcquired extends TransportLeaseState {
  const TransportLeaseNotAcquired();
}

final class TransportLeaseHeld extends TransportLeaseState {
  const TransportLeaseHeld();
}

final class TransportLeaseReleased extends TransportLeaseState {
  const TransportLeaseReleased();
}

/// Engine-independent platform owner registration channel (`OD-149`).
///
/// Registers this controller's Rust `ownerId` with Android's
/// `TransportOwnerFencingRegistry` so destroying a headless Flutter engine
/// automatically retires its Rust leases even if Dart `dispose()` never runs.
abstract class TransportOwnerFencingChannel {
  /// Registers `ownerId` with the platform fencing registry and returns `true`
  /// only when the platform explicitly acknowledges ownership.
  Future<bool> registerOwner(BigInt ownerId);
  Future<void> unregisterOwner(BigInt ownerId);
}

/// Explicit no-op adapter for platforms without an engine-independent owner
/// fencing registry (desktop/web). Android always uses
/// [MethodChannelTransportOwnerFencing] and requires acknowledgement (`B2`).
class UnsupportedPlatformTransportOwnerFencing
    implements TransportOwnerFencingChannel {
  const UnsupportedPlatformTransportOwnerFencing();

  @override
  Future<bool> registerOwner(BigInt ownerId) async => true;

  @override
  Future<void> unregisterOwner(BigInt ownerId) async {}
}

TransportOwnerFencingChannel defaultTransportOwnerFencingChannel() {
  if (!kIsWeb && defaultTargetPlatform == TargetPlatform.android) {
    return const MethodChannelTransportOwnerFencing();
  }
  return const UnsupportedPlatformTransportOwnerFencing();
}

class MethodChannelTransportOwnerFencing
    implements TransportOwnerFencingChannel {
  const MethodChannelTransportOwnerFencing([
    this._channel = const MethodChannel('org.opendisplay.studio/device_store'),
  ]);

  final MethodChannel _channel;

  @override
  Future<bool> registerOwner(BigInt ownerId) async {
    if (ownerId <= BigInt.zero) return false;
    final ack = await _channel.invokeMethod<bool>('registerTransportOwner', {
      'ownerId': ownerId.toInt(),
    });
    return ack == true;
  }

  @override
  Future<void> unregisterOwner(BigInt ownerId) async {
    if (ownerId <= BigInt.zero) return;
    try {
      await _channel.invokeMethod<bool>('unregisterTransportOwner', {
        'ownerId': ownerId.toInt(),
      });
    } catch (_) {
      // Engine may already be shutting down.
    }
  }
}

/// Resolved target binding derived from OD-148 [DeviceRegistry.resolveTarget].
class TransportTargetBinding {
  const TransportTargetBinding({
    required this.requestedKey,
    required this.canonicalTargetId,
    required this.resolutionStatus,
    required this.membershipGeneration,
    required this.profileRevision,
    required this.bindingRevision,
    this.bleAddress,
    this.bleReachable = false,
    this.bleRssi,
    this.lanEndpoint,
    this.lanReachable = false,
    this.lanIsManual = false,
    this.conflictReason,
  });

  final String requestedKey;
  final String canonicalTargetId;
  final TargetResolutionStatus resolutionStatus;
  final int membershipGeneration;
  final int profileRevision;
  final int bindingRevision;
  final String? bleAddress;
  final bool bleReachable;
  final int? bleRssi;
  final LanEndpoint? lanEndpoint;
  final bool lanReachable;
  final bool lanIsManual;
  final String? conflictReason;

  bool get isBlockedByIdentity =>
      resolutionStatus == TargetResolutionStatus.ambiguous ||
      resolutionStatus == TargetResolutionStatus.conflicted;
}

/// Typed metadata delta emitted by [TransportRunner] for OD-148 [DeviceRegistry].
class TransportProbeMetadataDelta {
  const TransportProbeMetadataDelta({
    required this.deviceKey,
    required this.expectedMembershipGeneration,
    required this.config,
    this.expectedProfileRevision,
  });

  final String deviceKey;
  final int expectedMembershipGeneration;
  final int? expectedProfileRevision;
  final frb_ble.ProbedDisplayConfig config;
}

/// Captures the full ownership tuple for a single probe or upload attempt.
class TransportAttempt {
  TransportAttempt({
    required this.attemptId,
    required this.requestedKey,
    required this.canonicalTargetId,
    required this.routeKind,
    required this.isProbe,
    this.bleAddress,
    this.lanEndpoint,
  });

  final BigInt attemptId;
  final String requestedKey;
  final String canonicalTargetId;
  String routeKind;
  final bool isProbe;
  final String? bleAddress;
  final LanEndpoint? lanEndpoint;

  TransportAttemptState state = TransportAttemptState.requested;
  bool cancelled = false;

  BigInt? jobId;
  BigInt connectionGeneration = BigInt.zero;
  TransportLeaseState leaseState = const TransportLeaseNotAcquired();
  bool jobIdReleased = false;

  /// Compatibility getters over [leaseState].
  bool get leaseAcquired => leaseState is! TransportLeaseNotAcquired;
  bool get leaseReleased => leaseState is TransportLeaseReleased;

  void markLeaseAcquired() {
    leaseState = const TransportLeaseHeld();
  }

  void markLeaseReleased() {
    leaseState = const TransportLeaseReleased();
  }

  BleAttemptLink? bleLink;

  Future<void>? _retirementFuture;
  String? retirementReason;

  bool get isRetiringOrRetired =>
      state == TransportAttemptState.retiring ||
      state == TransportAttemptState.retired;
}

class _CancelledTransportException implements Exception {
  const _CancelledTransportException();
  @override
  String toString() => 'cancelled';
}

class _BusyTransportException implements Exception {
  const _BusyTransportException({this.recovering = false});
  final bool recovering;
  @override
  String toString() => recovering ? 'target_recovering' : 'device busy';
}

sealed class _ProbeSlot {
  const _ProbeSlot();
}

final class _ProbeIdle extends _ProbeSlot {
  const _ProbeIdle();
}

final class _ProbeActive extends _ProbeSlot {
  const _ProbeActive({
    required this.deviceKey,
    required this.attempt,
    required this.future,
  });
  final String deviceKey;
  final TransportAttempt attempt;
  final Future<void> future;
}
