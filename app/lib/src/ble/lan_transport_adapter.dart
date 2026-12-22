import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../rust/lan.dart' as frb_lan;

/// Abstract LAN transport adapter so tests can inject deterministic barriers
/// and fakes without opening real TCP sockets (`OD-149` / `OD-161` Item 6).
///
/// The adapter performs probe/upload I/O only; target admission and lease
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
}
