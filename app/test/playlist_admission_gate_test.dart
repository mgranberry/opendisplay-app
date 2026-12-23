import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/gallery/playlist_transport.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;

import 'support/rust_mirror_store_test_helper.dart';

void main() {
  setUpAll(() async {
    await ensureTestRustLib();
  });

  test(
    'BleControllerAdmissionGate does not self-deadlock TransportRunner on Rust TargetLeaseRegistry',
    () {
      const targetId = 'e1:96:e3:fa:e5:ec';
      final gate = BleControllerAdmissionGate();
      final canonical = frb.canonicalizePhysicalTargetId(raw: targetId);

      // 1. Playlist scheduler acquires admission through BleControllerAdmissionGate.
      final first = gate.tryAcquire(
        targetId: targetId,
        jobId: 'playlist:slot:1',
        kind: HostJobKind.manualPlaylistSend,
      );
      expect(first.isAdmitted, isTrue);
      expect(gate.isTargetBusy(targetId), isTrue);

      // Concurrent playlist admission for the same target is denied.
      final concurrent = gate.tryAcquire(
        targetId: targetId,
        jobId: 'playlist:slot:2',
        kind: HostJobKind.scheduledPlaylist,
      );
      expect(concurrent.isAdmitted, isFalse);

      // 2. While playlist admission is held, TransportRunner acquires the
      //    authoritative Rust TargetLeaseRegistry lease under its own ownerId.
      final runnerOwner = frb.bleAllocateOwnerId();
      final runnerJob = frb.allocateJobId();
      final grant = frb.transportTryAcquireTargetLease(
        canonicalTargetId: canonical,
        ownerId: runnerOwner,
        attemptId: BigInt.one,
        jobId: runnerJob,
        routeKind: 'ble',
      );
      expect(grant.acquired, isTrue);

      // 3. Release playlist admission while TransportRunner still holds the Rust
      //    lease -> gate still sees target as busy via Rust TargetLeaseRegistry.
      first.lease!.release();
      expect(gate.isTargetBusy(targetId), isTrue);
      final whileRunnerActive = gate.tryAcquire(
        targetId: targetId,
        jobId: 'playlist:slot:3',
        kind: HostJobKind.scheduledPlaylist,
      );
      expect(whileRunnerActive.isAdmitted, isFalse);

      // 4. Once TransportRunner releases its Rust lease, target is idle again.
      frb.transportReleaseTargetLease(
        canonicalTargetId: canonical,
        ownerId: runnerOwner,
        attemptId: BigInt.one,
        connectionGeneration: grant.connectionGeneration,
      );
      frb.releaseJobId(jobId: runnerJob);
      expect(gate.isTargetBusy(targetId), isFalse);
    },
  );
}
