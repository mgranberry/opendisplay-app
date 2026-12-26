part of 'device_registry_models.dart';

/// Committed durable snapshot of the [DeviceRegistry].
class DeviceRegistrySnapshot {
  const DeviceRegistrySnapshot({
    this.schemaVersion = DeviceRegistryCodec.currentSchemaVersion,
    this.revision = 0,
    this.nextMembershipGeneration = 1,
    this.targets = const [],
    this.extraRootFields = const {},
  });

  final int schemaVersion;
  final int revision;
  final int nextMembershipGeneration;
  final List<RememberedTarget> targets;
  final Map<String, dynamic> extraRootFields;

  static const empty = DeviceRegistrySnapshot();
}

/// Result of decoding a persisted JSON string via [DeviceRegistryCodec].
class DeviceRegistryDecodeResult {
  const DeviceRegistryDecodeResult({
    required this.status,
    this.snapshot,
    this.wasLegacySchema = false,
    this.errorMessage,
  });

  final DeviceStoreStatus status;
  final DeviceRegistrySnapshot? snapshot;
  final bool wasLegacySchema;
  final String? errorMessage;

  bool get isValid =>
      status == DeviceStoreStatus.ok || status == DeviceStoreStatus.absent;
}

/// Key-scoped commands applied through [DeviceRegistry].
sealed class RegistryCommand {
  const RegistryCommand();
}

class ClaimTargetCommand extends RegistryCommand {
  const ClaimTargetCommand({
    required this.deviceKey,
    this.observedLocalName,
    this.hasMsd,
    this.batteryMv,
    this.temperatureC,
    this.manualLanEndpoint,
    this.hardwareId,
  });

  final String deviceKey;
  final String? observedLocalName;
  final bool? hasMsd;
  final int? batteryMv;
  final int? temperatureC;
  final LanEndpoint? manualLanEndpoint;
  final String? hardwareId;
}

class IgnoreTargetCommand extends RegistryCommand {
  const IgnoreTargetCommand({
    required this.deviceKey,
    this.observedLocalName,
    this.hasMsd,
    this.batteryMv,
    this.temperatureC,
    this.manualLanEndpoint,
  });

  final String deviceKey;
  final String? observedLocalName;
  final bool? hasMsd;
  final int? batteryMv;
  final int? temperatureC;
  final LanEndpoint? manualLanEndpoint;
}

class RestoreIgnoredTargetCommand extends RegistryCommand {
  const RestoreIgnoredTargetCommand({required this.deviceKey});
  final String deviceKey;
}

class ForgetTargetCommand extends RegistryCommand {
  const ForgetTargetCommand({required this.deviceKey});
  final String deviceKey;
}

class RenameTargetCommand extends RegistryCommand {
  const RenameTargetCommand({
    required this.deviceKey,
    required this.label,
  });

  final String deviceKey;
  final String? label;
}

class SetManualLanEndpointCommand extends RegistryCommand {
  const SetManualLanEndpointCommand({
    required this.endpoint,
    this.name,
  });

  final LanEndpoint endpoint;
  final String? name;
}

/// Metadata-only command submitted by a probe or upload completion.
/// Cannot create membership, overwrite [RememberedTarget.userLabel], or mutate
/// `claimed` / `ignored` state. Rejected if [expectedMembershipGeneration] does
/// not match the current remembered record.
class ApplyProbeMetadataCommand extends RegistryCommand {
  const ApplyProbeMetadataCommand({
    required this.deviceKey,
    required this.expectedMembershipGeneration,
    required this.config,
    this.expectedProfileRevision,
    this.hardwareId,
    this.observedRoute,
  });

  final String deviceKey;
  final int expectedMembershipGeneration;
  final frb_ble.ProbedDisplayConfig config;
  final int? expectedProfileRevision;
  final String? hardwareId;
  final VerifiedRouteBinding? observedRoute;
}

/// Associates verified host identity/alias evidence with a target.
/// Reconciles compatible targets or flags a preference conflict without
/// silently overwriting user choices.
class RecordVerifiedAliasCommand extends RegistryCommand {
  const RecordVerifiedAliasCommand({
    required this.deviceKey,
    required this.hardwareId,
    this.route,
  });

  final String deviceKey;
  final String hardwareId;
  final VerifiedRouteBinding? route;
}

/// Outcome of executing a [RegistryCommand].
class RegistryMutationResult {
  const RegistryMutationResult({
    required this.committed,
    required this.revision,
    this.targetId,
    this.membershipGeneration,
    this.profileRevision,
    this.rejectedReason,
    this.error,
  });

  final bool committed;
  final int revision;
  final String? targetId;
  final int? membershipGeneration;
  final int? profileRevision;
  final String? rejectedReason;
  final RegistryError? error;

  bool get isOk => error == null && rejectedReason == null;
}

