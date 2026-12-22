import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../rust/fleet.dart' as frb_fleet;
import '../rust/lan.dart' as frb_lan;

/// Abstract LAN transport adapter so tests can inject deterministic barriers
/// and fakes without opening real TCP sockets (`OD-149` / `OD-161` Item 6).
///
/// The adapter performs probe/upload/claim I/O only; target admission and lease
/// retirement remain owned by `TransportRunner`.
abstract class LanTransportAdapter {
  Future<frb_ble.ProbedDisplayConfig> probeTag({
    required BigInt jobId,
    required String host,
    required int port,
    required String deviceKey,
  });

  Stream<frb_ble.TransferProgressEvent> openProgressStream(BigInt jobId) =>
      const Stream.empty();

  Future<frb_ble.TransferSessionReport> runUploadSession({
    required frb_lan.LanUploadRequest req,
  });

  Future<frb_fleet.FleetClaimActionResult> claimDeviceSec2({
    required BigInt jobId,
    required String host,
    required int port,
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    required String routeKind,
    BigInt? sessionTtlMs,
    required BigInt nowMs,
  });
}

/// Default production LAN adapter backed by Rust `od-bridge`.
class RustLanTransportAdapter implements LanTransportAdapter {
  const RustLanTransportAdapter();

  @override
  Stream<frb_ble.TransferProgressEvent> openProgressStream(BigInt jobId) =>
      frb.openJobProgressStream(jobId: jobId);

  @override
  Future<frb_ble.ProbedDisplayConfig> probeTag({
    required BigInt jobId,
    required String host,
    required int port,
    required String deviceKey,
  }) => frb.lanProbeTag(
    jobId: jobId,
    host: host,
    port: port,
    deviceKey: deviceKey,
  );

  @override
  Future<frb_ble.TransferSessionReport> runUploadSession({
    required frb_lan.LanUploadRequest req,
  }) => frb.lanRunUploadSession(req: req);

  @override
  Future<frb_fleet.FleetClaimActionResult> claimDeviceSec2({
    required BigInt jobId,
    required String host,
    required int port,
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    required String routeKind,
    BigInt? sessionTtlMs,
    required BigInt nowMs,
  }) => frb.lanClaimDeviceSec2(
    jobId: jobId,
    host: host,
    port: port,
    deviceKey: deviceKey,
    displayName: displayName,
    firmwareVersion: firmwareVersion,
    routeKind: routeKind,
    sessionTtlMs: sessionTtlMs,
    nowMs: nowMs,
  );
}
