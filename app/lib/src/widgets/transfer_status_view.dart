import 'dart:math' as math;

import '../rust/ble.dart' as frb_ble;

/// Visual tone for a transfer status presentation.
enum TransferTone { active, success, neutral, warning, error }

/// Mutually exclusive transfer phase modeled with Dart 3 `sealed class`.
sealed class TransferStatusPhase {
  const TransferStatusPhase();
}

final class TransferIdle extends TransferStatusPhase {
  const TransferIdle();
}

final class TransferActive extends TransferStatusPhase {
  const TransferActive({
    this.jobId,
    required this.stage,
    required this.label,
    required this.detail,
    required this.ackedFraction,
    required this.sentFraction,
    required this.refreshing,
  });

  final BigInt? jobId;
  final String stage;
  final String label;
  final String detail;
  final double ackedFraction;
  final double sentFraction;
  final bool refreshing;
}

final class TransferCompleted extends TransferStatusPhase {
  const TransferCompleted({required this.message});

  final String message;
}

final class TransferCancelled extends TransferStatusPhase {
  const TransferCancelled({required this.message});

  final String message;
}

final class TransferUncertain extends TransferStatusPhase {
  const TransferUncertain({required this.message});

  final String message;
}

final class TransferFailed extends TransferStatusPhase {
  const TransferFailed({required this.message});

  final String message;
}

/// Pure, immutable presenter converting BLE/LAN progress and session reports
/// into a single monotonic UI snapshot shared across all Studio send surfaces.
class TransferStatusSnapshot {
  const TransferStatusSnapshot._({
    required this.phase,
    required this.tone,
    required this.percent,
  });

  static const TransferStatusSnapshot idle = TransferStatusSnapshot._(
    phase: TransferIdle(),
    tone: TransferTone.neutral,
    percent: 0,
  );

  final TransferStatusPhase phase;
  final TransferTone tone;
  final int percent;

  bool get isIdle => phase is TransferIdle;
  bool get isActive => phase is TransferActive;
  bool get hasReport =>
      phase is TransferCompleted ||
      phase is TransferCancelled ||
      phase is TransferUncertain ||
      phase is TransferFailed;

  factory TransferStatusSnapshot.failed({required String message}) {
    final trimmed = message.trim();
    return TransferStatusSnapshot._(
      phase: TransferFailed(
        message: trimmed.isNotEmpty ? trimmed : 'Transfer did not complete',
      ),
      tone: TransferTone.error,
      percent: 0,
    );
  }

  factory TransferStatusSnapshot.fromBle({
    required frb_ble.TransferProgressEvent? progress,
    required bool isUploading,
    required frb_ble.TransferSessionReport? report,
    String? displayName,
    TransferStatusSnapshot? previous,
  }) {
    if (isUploading) {
      return _fromActiveProgress(progress, previous: previous);
    }
    if (report != null) {
      return _fromReport(report, displayName: displayName);
    }
    return idle;
  }

  static TransferStatusSnapshot _fromActiveProgress(
    frb_ble.TransferProgressEvent? prog, {
    TransferStatusSnapshot? previous,
  }) {
    final stage = prog?.stage ?? 'connecting';
    final stageFloor = _defaultFractionForStage(stage);
    final rawAcked = (prog != null && prog.fraction.isFinite)
        ? prog.fraction.clamp(0.0, 1.0)
        : stageFloor;
    final prevFloor = switch (previous?.phase) {
      TransferActive(jobId: final prevJobId, ackedFraction: final p)
          when p.isFinite &&
              prevJobId != null &&
              prog?.jobId != null &&
              prevJobId == prog!.jobId =>
        p.clamp(0.0, 1.0),
      _ => 0.0,
    };
    final ackedFraction = math
        .max(rawAcked, math.max(stageFloor, prevFloor))
        .clamp(0.0, 1.0);
    final totalBytes = math.max(0, prog?.totalBytes.toInt() ?? 0);
    final bytesSent = math.max(0, prog?.bytesSent.toInt() ?? 0);
    final ackCap = totalBytes > 0 ? totalBytes : bytesSent;
    final bytesAcked = math.max(0, prog?.bytesAcked.toInt() ?? 0).clamp(
      0,
      ackCap,
    );

    final double sentFraction;
    if (stage == 'uploading' && totalBytes > 0) {
      final rawSent = 0.25 + (bytesSent / totalBytes).clamp(0.0, 1.0) * 0.67;
      final upper = math.max(ackedFraction, 0.92).clamp(0.0, 1.0);
      sentFraction = rawSent.clamp(ackedFraction, upper);
    } else {
      sentFraction = ackedFraction;
    }

    final label = labelForStage(stage);
    // Show byte counts ONLY during active uploading; keep refreshing/setup
    // stages clean so "48.0 / 48.0 KB acked" never gets stuck at 92%.
    final String detail;
    if (stage == 'uploading' && totalBytes > 0) {
      final pendingBytes = (bytesSent - bytesAcked).clamp(0, totalBytes);
      detail = _formatByteProgress(bytesAcked, totalBytes, pendingBytes);
    } else {
      detail = label;
    }

    return TransferStatusSnapshot._(
      phase: TransferActive(
        jobId: prog?.jobId,
        stage: stage,
        label: label,
        detail: detail,
        ackedFraction: ackedFraction,
        sentFraction: sentFraction,
        refreshing: stage == 'refreshing',
      ),
      tone: TransferTone.active,
      percent: (ackedFraction * 100).round(),
    );
  }

  static TransferStatusSnapshot _fromReport(
    frb_ble.TransferSessionReport report, {
    String? displayName,
  }) {
    final target = (displayName != null && displayName.isNotEmpty)
        ? displayName
        : 'display';
    switch (report.outcome) {
      case 'completed':
        return TransferStatusSnapshot._(
          phase: TransferCompleted(message: 'Sent to $target'),
          tone: TransferTone.success,
          percent: 100,
        );
      case 'cancelled':
        return const TransferStatusSnapshot._(
          phase: TransferCancelled(message: 'Upload cancelled'),
          tone: TransferTone.neutral,
          percent: 0,
        );
      case 'uncertain':
        return const TransferStatusSnapshot._(
          phase: TransferUncertain(
            message: 'Display state uncertain — verify screen before resending',
          ),
          tone: TransferTone.warning,
          percent: 0,
        );
      case 'busy':
      case 'target_recovering':
        return const TransferStatusSnapshot._(
          phase: TransferFailed(
            message:
                'Display is busy with another transfer — try again in a moment',
          ),
          tone: TransferTone.error,
          percent: 0,
        );
      default:
        final rawErr = report.error ?? '';
        final message = rawErr.contains('StartRejected')
            ? 'Display is busy with another transfer — try again in a moment'
            : (rawErr.isNotEmpty ? rawErr : 'Transfer did not complete');
        return TransferStatusSnapshot._(
          phase: TransferFailed(message: message),
          tone: TransferTone.error,
          percent: 0,
        );
    }
  }

  static double _defaultFractionForStage(String stage) {
    return switch (stage) {
      'connecting' => 0.05,
      'negotiating' => 0.12,
      'reading_config' || 'probing' => 0.18,
      'dithering' => 0.22,
      'uploading' => 0.25,
      'refreshing' => 0.92,
      'completed' => 1.0,
      _ => 0.05,
    };
  }

  static String labelForStage(String stage) {
    return switch (stage) {
      'connecting' => 'Connecting…',
      'negotiating' => 'Negotiating…',
      'reading_config' || 'probing' => 'Reading display config…',
      'dithering' => 'Preparing image…',
      'uploading' => 'Uploading…',
      'refreshing' => 'Refreshing e-paper…',
      'completed' => 'Sent',
      'cancelled' => 'Upload cancelled',
      _ => 'Sending…',
    };
  }

  static String _formatByteProgress(
    int bytesAcked,
    int totalBytes,
    int pendingBytes,
  ) {
    if (totalBytes < 1024) {
      final pending = pendingBytes > 0 ? ' · $pendingBytes B pending' : '';
      return '$bytesAcked / $totalBytes B acked$pending';
    }
    final ackedKb = (bytesAcked / 1024).toStringAsFixed(1);
    final totalKb = (totalBytes / 1024).toStringAsFixed(1);
    final pending = pendingBytes > 0
        ? ' · ${(pendingBytes / 1024).toStringAsFixed(1)} KB pending'
        : '';
    return '$ackedKb / $totalKb KB acked$pending';
  }
}
