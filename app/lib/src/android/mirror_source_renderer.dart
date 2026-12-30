import 'dart:typed_data';

import '../mock/studio_mocks.dart';
import 'mirror_rules.dart';
import 'notification_mirror_bridge.dart';
import 'widget_layout_composer.dart';

/// Closed outcome algebra for pure mirror source rendering (`OD-161` item 3).
///
/// Renderers accept immutable inputs and return one of these four typed
/// outcomes. They have zero access to [MirrorRuleStore], delivery claims, or
/// BLE upload controllers, making claim mutation or uploads from a renderer a
/// compile-time impossibility.
sealed class SourceRenderOutcome {
  const SourceRenderOutcome();
}

final class SourceRenderReady extends SourceRenderOutcome {
  const SourceRenderReady({
    required this.png,
    this.includedNotifications = false,
  });

  final Uint8List png;
  final bool includedNotifications;
}

final class SourceRenderUnchanged extends SourceRenderOutcome {
  const SourceRenderUnchanged({required this.reason});

  final String reason;
}

final class SourceRenderTemporarilyUnavailable extends SourceRenderOutcome {
  const SourceRenderTemporarilyUnavailable({
    required this.reason,
    this.retryDelayMs = 5000,
  });

  final String reason;
  final int retryDelayMs;
}

final class SourceRenderExhausted extends SourceRenderOutcome {
  const SourceRenderExhausted({required this.reason});

  final String reason;
}

/// Callback type for fetching notification binary assets during rendering.
typedef NotificationAssetLoader = Future<NotificationAssets?> Function(
  String key,
);

/// Callback type for capturing a single Android AppWidget bitmap snapshot.
typedef WidgetSnapshotCapturer = Future<Uint8List?> Function({
  required int appWidgetId,
  required int width,
  required int height,
  required double scaleFactor,
  required double targetDensity,
});

/// Optional themed widget snapshot capturer supporting explicit light/dark/system themes.
typedef ThemedWidgetSnapshotCapturer = Future<Uint8List?> Function({
  required int appWidgetId,
  required int width,
  required int height,
  double scaleFactor,
  double targetDensity,
  String themeMode,
});

/// Pure notification source renderer (`OD-161` item 3).
Future<SourceRenderOutcome> renderNotificationRuleSource({
  required MirrorRule rule,
  required List<CapturedNotification> capturedNotifs,
  required MirrorPrivacyFilter effectivePrivacy,
  required int width,
  required int height,
  required NotificationAssetLoader getNotificationAssets,
}) async {
  final match = CapturedNotification.selectBestForPackage(
    capturedNotifs,
    rule.sourceId,
  );
  if (match == null) {
    return const SourceRenderUnchanged(reason: 'no matching notification');
  }
  // Never fall back to a mismatched picture-only card when a custom
  // RemoteViews (e.g., Dexcom G7) temporarily failed to inflate.
  if (effectivePrivacy == MirrorPrivacyFilter.full &&
      match.expectsRemoteView &&
      !match.hasRemoteView) {
    if (match.remoteViewRecaptureExhausted) {
      return const SourceRenderExhausted(
        reason: 'RemoteViews recapture exhausted',
      );
    }
    return const SourceRenderTemporarilyUnavailable(
      reason: 'waiting for RemoteViews',
    );
  }
  NotificationAssets? assets;
  if (effectivePrivacy == MirrorPrivacyFilter.full &&
      (match.hasVisuals || match.hasLargeIcon)) {
    assets = await getNotificationAssets(match.key);
    // Capture-race guard: if metadata promised a RemoteView but the asset
    // disappeared/replaced before lookup, defer rather than sending text.
    if (match.hasRemoteView &&
        (assets == null || assets.remoteViewPng == null)) {
      return const SourceRenderTemporarilyUnavailable(
        reason: 'remoteView asset missing on lookup',
      );
    }
  }
  final png = await renderNotificationCardPng(
    match,
    width: width,
    height: height,
    privacyFilter: effectivePrivacy,
    assets: assets,
  );
  if (png.isEmpty) {
    return const SourceRenderUnchanged(reason: 'empty notification render');
  }
  return SourceRenderReady(png: png, includedNotifications: true);
}

/// Pure widget source renderer (`OD-161` item 3).
Future<SourceRenderOutcome> renderWidgetRuleSource({
  required MirrorRule rule,
  required int width,
  required int height,
  required double targetDensity,
  required WidgetSnapshotCapturer captureWidgetSnapshot,
}) async {
  final appWidgetId = int.tryParse(rule.sourceId);
  if (appWidgetId == null) {
    return const SourceRenderUnchanged(reason: 'invalid widget source id');
  }
  final png = await captureWidgetSnapshot(
    appWidgetId: appWidgetId,
    width: width,
    height: height,
    scaleFactor: 1.0,
    targetDensity: targetDensity,
  );
  if (png == null || png.isEmpty) {
    return const SourceRenderUnchanged(reason: 'empty widget snapshot');
  }
  return SourceRenderReady(png: png);
}

/// Pure layout source renderer (`OD-161` item 3).
///
/// Evaluates all tiles deterministically: any exhausted RemoteViews tile takes
/// precedence over a sibling transient widget failure (`M3b`), preventing
/// endless 5 s retries on an unrecoverable board.
Future<SourceRenderOutcome> renderLayoutRuleSource({
  required WidgetLayoutBoard? board,
  required MirrorPolicy policyAtStart,
  required List<CapturedNotification> capturedNotifs,
  required int width,
  required int height,
  required double targetDensity,
  required MirrorPrivacyFilter Function(
    MirrorPrivacyFilter,
    MirrorPrivacyFilter,
  )
  combinePrivacy,
  required NotificationAssetLoader getNotificationAssets,
  required WidgetSnapshotCapturer captureWidgetSnapshot,
  ThemedWidgetSnapshotCapturer? captureThemedWidgetSnapshot,
}) async {
  if (board == null || board.items.isEmpty) {
    return const SourceRenderUnchanged(reason: 'layout board missing or empty');
  }
  final itemPngs = <String, Uint8List>{};
  var transientLayoutTileFailure = false;
  var exhaustedLayoutTileFailure = false;
  var includedNotifications = false;

  for (final item in board.items) {
    final rect = item.pixelRect(width, height);
    if (item.kind == LayoutItemKind.widget) {
      final wid = int.tryParse(item.sourceId);
      if (wid == null) continue;
      final snap = captureThemedWidgetSnapshot != null
          ? await captureThemedWidgetSnapshot(
              appWidgetId: wid,
              width: rect.width,
              height: rect.height,
              scaleFactor: item.scaleFactor,
              targetDensity: targetDensity,
              themeMode: item.themeMode.name,
            )
          : await captureWidgetSnapshot(
              appWidgetId: wid,
              width: rect.width,
              height: rect.height,
              scaleFactor: item.scaleFactor,
              targetDensity: targetDensity,
            );
      if (snap != null && snap.isNotEmpty) {
        itemPngs[item.id] = snap;
      } else {
        transientLayoutTileFailure = true;
      }
    } else if (policyAtStart.notificationsEnabled) {
      final match = CapturedNotification.selectBestForPackage(
        capturedNotifs,
        item.sourceId,
      );
      if (match == null) continue;
      final itemPrivacy = combinePrivacy(
        policyAtStart.privacyFilter,
        item.privacyFilter,
      );
      final needsVisualAssets =
          itemPrivacy == MirrorPrivacyFilter.full &&
          (item.pieceKind == NotificationPieceKind.fullCard ||
              item.pieceKind == NotificationPieceKind.image);
      if (needsVisualAssets &&
          match.expectsRemoteView &&
          !match.hasRemoteView) {
        if (match.remoteViewRecaptureExhausted) {
          exhaustedLayoutTileFailure = true;
        } else {
          transientLayoutTileFailure = true;
        }
        continue;
      }
      NotificationAssets? assets;
      if (itemPrivacy == MirrorPrivacyFilter.full &&
          (match.hasVisuals || match.hasLargeIcon)) {
        assets = await getNotificationAssets(match.key);
        if (needsVisualAssets &&
            match.hasRemoteView &&
            (assets == null || assets.remoteViewPng == null)) {
          transientLayoutTileFailure = true;
          continue;
        }
      }
      itemPngs[item.id] = await renderNotificationPiecePng(
        match,
        width: rect.width,
        height: rect.height,
        pieceKind: item.pieceKind,
        textSlice: item.textSlice,
        privacyFilter: itemPrivacy,
        assets: assets,
      );
      includedNotifications = true;
    }
  }

  if (exhaustedLayoutTileFailure) {
    return const SourceRenderExhausted(
      reason: 'layout tile RemoteViews recapture exhausted',
    );
  }
  if (transientLayoutTileFailure && itemPngs.isEmpty) {
    return const SourceRenderTemporarilyUnavailable(
      reason: 'layout tile asset unavailable',
    );
  }
  if (itemPngs.isEmpty) {
    return const SourceRenderUnchanged(reason: 'no layout tiles rendered');
  }
  final png = await composeLayoutPng(
    board,
    width: width,
    height: height,
    itemPngs: itemPngs,
  );
  if (png.isEmpty) {
    return const SourceRenderUnchanged(reason: 'empty composed layout');
  }
  return SourceRenderReady(
    png: png,
    includedNotifications: includedNotifications,
  );
}
