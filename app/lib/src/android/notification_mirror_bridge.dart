// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../mock/studio_mocks.dart';
import '../theme/studio_theme.dart';

/// Visual assets fetched on demand for one captured notification key.
@immutable
class NotificationAssets {
  const NotificationAssets({
    this.remoteViewPng,
    this.picturePng,
    this.largeIconPng,
  });

  /// Rendered `bigContentView` / `contentView` (e.g., Dexcom G7 card with
  /// reading, warning icon, and BG trend chart).
  final Uint8List? remoteViewPng;

  /// `Notification.EXTRA_PICTURE` / `EXTRA_PICTURE_ICON` chart or photo.
  final Uint8List? picturePng;

  /// Large notification icon (e.g., app/warning icon).
  final Uint8List? largeIconPng;

  bool get isEmpty =>
      remoteViewPng == null && picturePng == null && largeIconPng == null;

  factory NotificationAssets.fromMap(Map<Object?, Object?> map) {
    return NotificationAssets(
      remoteViewPng: map['remoteViewPng'] as Uint8List?,
      picturePng: map['picturePng'] as Uint8List?,
      largeIconPng: map['largeIconPng'] as Uint8List?,
    );
  }
}

/// Structured notification captured by Android `NotificationMirrorService`.
@immutable
class CapturedNotification {
  const CapturedNotification({
    required this.key,
    required this.packageName,
    required this.appLabel,
    required this.title,
    required this.text,
    required this.subText,
    required this.postTimeMs,
    this.sender,
    this.category,
    this.isOngoing = false,
    this.hasPicture = false,
    this.hasRemoteView = false,
    this.expectsRemoteView = false,
    this.remoteViewRecaptureExhausted = false,
    this.hasLargeIcon = false,
    this.contentFingerprint = '',
  });

  final String key;
  final String packageName;
  final String appLabel;

  /// Verified structured sender (e.g., `MessagingStyle` `Person.name`).
  /// Never populated from arbitrary `EXTRA_TITLE`.
  final String? sender;
  final String title;
  final String text;
  final String subText;
  final int postTimeMs;
  final String? category;
  final bool isOngoing;
  final bool hasPicture;
  final bool hasRemoteView;
  /// True when Android reports a custom `bigContentView` or `contentView`.
  /// If `expectsRemoteView && !hasRemoteView`, view inflation failed (e.g.,
  /// transient early connect) and callers should skip instead of falling back
  /// to a mismatched `picturePng`-only frame.
  final bool expectsRemoteView;
  /// True once bounded native recapture attempts for a missing custom
  /// RemoteViews have been exhausted without a healthy repost (`M3`).
  final bool remoteViewRecaptureExhausted;
  final bool hasLargeIcon;
  final String contentFingerprint;

  bool get hasVisuals => hasPicture || hasRemoteView;

  /// Picks the most informative captured notification for [packageName].
  ///
  /// Apps like Dexcom G7 post both a plain foreground-service keepalive
  /// ("Dexcom app is running", `hasRemoteView=false`) and the rich reading/
  /// graph card (`hasRemoteView=true`). Ranking by visual richness before
  /// recency ensures auto-mirror never downgrades to the keepalive banner.
  static CapturedNotification? selectBestForPackage(
    Iterable<CapturedNotification> items,
    String packageName,
  ) {
    CapturedNotification? best;
    var bestScore = -1;
    for (final n in items) {
      if (n.packageName != packageName) continue;
      final score =
          (n.hasRemoteView ? 16 : 0) +
          (n.expectsRemoteView ? 8 : 0) +
          (n.hasPicture ? 4 : 0) +
          (n.hasLargeIcon ? 2 : 0) +
          ((n.title.isNotEmpty || n.text.isNotEmpty) ? 1 : 0);
      if (best == null ||
          score > bestScore ||
          (score == bestScore && n.postTimeMs > best.postTimeMs)) {
        best = n;
        bestScore = score;
      }
    }
    return best;
  }

  factory CapturedNotification.fromMap(Map<Object?, Object?> map) {
    final rawSender = (map['sender'] as String?)?.trim();
    return CapturedNotification(
      key: (map['key'] as String?) ?? '',
      packageName: (map['packageName'] as String?) ?? '',
      appLabel: (map['appLabel'] as String?) ?? 'App',
      sender: (rawSender == null || rawSender.isEmpty) ? null : rawSender,
      title: (map['title'] as String?) ?? '',
      text: (map['text'] as String?) ?? '',
      subText: (map['subText'] as String?) ?? '',
      postTimeMs: (map['postTimeMs'] as num?)?.toInt() ?? 0,
      category: map['category'] as String?,
      isOngoing: (map['isOngoing'] as bool?) ?? false,
      hasPicture: (map['hasPicture'] as bool?) ?? false,
      hasRemoteView: (map['hasRemoteView'] as bool?) ?? false,
      expectsRemoteView: (map['expectsRemoteView'] as bool?) ?? false,
      remoteViewRecaptureExhausted:
          (map['remoteViewRecaptureExhausted'] as bool?) ?? false,
      hasLargeIcon: (map['hasLargeIcon'] as bool?) ?? false,
      contentFingerprint: (map['contentFingerprint'] as String?) ?? '',
    );
  }

  /// Formats headline/body and visual-asset permission strictly respecting
  /// [MirrorPrivacyFilter]. Never leaks arbitrary medical/financial `title`
  /// strings under `sender` or `icon`.
  ({String headline, String body, bool allowVisualAssets}) applyPrivacy(
    MirrorPrivacyFilter filter,
  ) {
    return switch (filter) {
      MirrorPrivacyFilter.full => (
        headline: title.isNotEmpty ? title : appLabel,
        body: text,
        allowVisualAssets: true,
      ),
      MirrorPrivacyFilter.sender => (
        headline: sender ?? appLabel,
        body: sender != null ? 'Message content hidden' : 'Alert received',
        allowVisualAssets: false,
      ),
      MirrorPrivacyFilter.icon => (
        headline: appLabel,
        body: 'Notification received',
        allowVisualAssets: false,
      ),
    };
  }
}

/// Thrown when reading the live Android notification snapshot fails or returns
/// null (`M5`), distinguishing unavailability from a confirmed empty list.
class NotificationSnapshotUnavailableException implements Exception {
  const NotificationSnapshotUnavailableException([this.message]);

  final String? message;

  @override
  String toString() => message == null
      ? 'NotificationSnapshotUnavailableException'
      : 'NotificationSnapshotUnavailableException: $message';
}

/// Platform abstraction for Android notification mirroring.
abstract class NotificationMirrorDriver {
  Future<bool> isAccessEnabled();
  Future<void> openAccessSettings();
  Future<List<CapturedNotification>> getCapturedNotifications();
  Future<NotificationAssets?> getNotificationAssets(String key);
  Future<void> clearNotifications();
  Stream<List<CapturedNotification>> get notificationEvents;
}

class MethodChannelNotificationMirrorDriver
    implements NotificationMirrorDriver {
  MethodChannelNotificationMirrorDriver({
    MethodChannel? methodChannel,
    EventChannel? eventChannel,
  }) : _methodChannel =
           methodChannel ??
           const MethodChannel('org.opendisplay.studio/notification_mirror'),
       _eventChannel =
           eventChannel ??
           const EventChannel(
             'org.opendisplay.studio/notification_mirror_events',
           );

  final MethodChannel _methodChannel;
  final EventChannel _eventChannel;

  @override
  Future<bool> isAccessEnabled() async {
    try {
      return await _methodChannel.invokeMethod<bool>('isAccessEnabled') ??
          false;
    } on MissingPluginException {
      return false;
    } on PlatformException {
      return false;
    }
  }

  @override
  Future<void> openAccessSettings() async {
    try {
      await _methodChannel.invokeMethod<bool>('openAccessSettings');
    } on MissingPluginException {
      // Non-Android / unit test host.
    } on PlatformException {
      // Best-effort settings launch.
    }
  }

  @override
  Future<List<CapturedNotification>> getCapturedNotifications() async {
    try {
      final raw = await _methodChannel.invokeMethod<List<Object?>>(
        'getCapturedNotifications',
      );
      if (raw == null) {
        throw const NotificationSnapshotUnavailableException('null reply');
      }
      return raw
          .whereType<Map<Object?, Object?>>()
          .map(CapturedNotification.fromMap)
          .toList(growable: false);
    } on MissingPluginException catch (e) {
      throw NotificationSnapshotUnavailableException(e.message);
    } on PlatformException catch (e) {
      throw NotificationSnapshotUnavailableException(e.message);
    }
  }

  @override
  Future<NotificationAssets?> getNotificationAssets(String key) async {
    try {
      final raw = await _methodChannel.invokeMethod<Map<Object?, Object?>>(
        'getNotificationAssets',
        {'key': key},
      );
      if (raw == null) return null;
      return NotificationAssets.fromMap(raw);
    } on MissingPluginException {
      return null;
    } on PlatformException {
      return null;
    }
  }

  @override
  Future<void> clearNotifications() async {
    try {
      await _methodChannel.invokeMethod<bool>('clearNotifications');
    } on MissingPluginException {
      // Non-Android / unit test host.
    } on PlatformException {
      // Ignore on unsupported hosts.
    }
  }

  @override
  Stream<List<CapturedNotification>> get notificationEvents {
    return _eventChannel.receiveBroadcastStream().map((event) {
      if (event is! List<Object?>) return const <CapturedNotification>[];
      return event
          .whereType<Map<Object?, Object?>>()
          .map(CapturedNotification.fromMap)
          .toList(growable: false);
    });
  }
}

/// Manages live notification access state and buffered captured notifications.
class NotificationMirrorController extends ChangeNotifier {
  NotificationMirrorController({required this.driver});

  final NotificationMirrorDriver driver;
  StreamSubscription<List<CapturedNotification>>? _sub;
  bool _accessEnabled = false;
  bool _disposed = false;
  int _generation = 0;
  List<CapturedNotification> _notifications = const [];

  bool get accessEnabled => _accessEnabled;
  List<CapturedNotification> get notifications => _notifications;

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  Future<void> initialize() async {
    await refresh();
    if (_disposed) return;
    _sub?.cancel();
    try {
      _sub = driver.notificationEvents.listen(
        (items) {
          if (_disposed) return;
          _generation++;
          _notifications = items;
          _safeNotify();
        },
        onError: (_) {},
      );
    } on MissingPluginException {
      // Non-Android host.
    }
  }

  Future<void> refresh() async {
    final gen = ++_generation;
    final enabled = await driver.isAccessEnabled();
    if (_disposed || gen != _generation) return;
    _accessEnabled = enabled;
    if (enabled) {
      try {
        final items = await driver.getCapturedNotifications();
        if (_disposed || gen != _generation) return;
        _notifications = items;
      } on NotificationSnapshotUnavailableException {
        if (_disposed || gen != _generation) return;
        _notifications = const [];
      }
    } else {
      _notifications = const [];
    }
    _safeNotify();
  }

  /// Fetches a live notification snapshot directly from [driver] (triggering
  /// bounded native RemoteViews recapture when eligible, `M3a`) while fencing
  /// disposal and newer stream generations without recursively notifying.
  ///
  /// Propagates [NotificationSnapshotUnavailableException] so callers (`M5`)
  /// defer work instead of treating a failed read as an empty list.
  Future<List<CapturedNotification>> fetchLiveNotifications() async {
    if (_disposed) return const [];
    if (!_accessEnabled) return const [];
    final gen = _generation;
    final items = await driver.getCapturedNotifications();
    if (_disposed) return const [];
    if (gen == _generation) {
      _notifications = items;
    }
    return _notifications;
  }

  Future<NotificationAssets?> getAssets(String key) async {
    if (_disposed) return null;
    return driver.getNotificationAssets(key);
  }

  Future<void> openAccessSettings() async {
    await driver.openAccessSettings();
  }

  Future<void> clear() async {
    _generation++;
    await driver.clearNotifications();
    if (_disposed) return;
    _notifications = const [];
    _safeNotify();
  }

  @override
  void dispose() {
    _disposed = true;
    _sub?.cancel();
    _sub = null;
    super.dispose();
  }
}

Future<ui.Image?> _decodePng(Uint8List? bytes) async {
  if (bytes == null || bytes.isEmpty) return null;
  ui.Codec? codec;
  try {
    codec = await ui.instantiateImageCodec(bytes);
    final frame = await codec.getNextFrame();
    return frame.image;
  } catch (_) {
    return null;
  } finally {
    codec?.dispose();
  }
}

void _drawContain(Canvas canvas, ui.Image image, Rect dst) {
  final srcW = image.width.toDouble();
  final srcH = image.height.toDouble();
  if (srcW <= 0 || srcH <= 0 || dst.width <= 0 || dst.height <= 0) return;
  final scale = (dst.width / srcW).clamp(0.0, double.infinity);
  final scaleH = (dst.height / srcH).clamp(0.0, double.infinity);
  final fit = scale < scaleH ? scale : scaleH;
  final drawW = srcW * fit;
  final drawH = srcH * fit;
  final left = dst.left + (dst.width - drawW) / 2.0;
  final top = dst.top + (dst.height - drawH) / 2.0;
  canvas.drawImageRect(
    image,
    Rect.fromLTWH(0, 0, srcW, srcH),
    Rect.fromLTWH(left, top, drawW, drawH),
    Paint()..filterQuality = FilterQuality.high,
  );
}

/// Renders a high-contrast e-paper notification card at exact pixel dimensions
/// and returns PNG bytes ready for OpenDisplay's Rust dithering pipeline.
///
/// - Under [MirrorPrivacyFilter.full], if [assets] contains a captured
///   `remoteViewPng` (such as Dexcom G7's custom reading + warning icon + BG
///   history graph), it is fitted directly onto the white e-paper canvas.
/// - Otherwise, if [assets] contains `picturePng` (`BigPictureStyle`), the
///   header, metric/headline, and embedded chart image are composed together.
/// - Under `sender` or `icon` privacy modes, NO visual assets and NO arbitrary
///   `title` text are rendered.
Future<Uint8List> renderNotificationCardPng(
  CapturedNotification notification, {
  required int width,
  required int height,
  required MirrorPrivacyFilter privacyFilter,
  NotificationAssets? assets,
}) async {
  final w = width.clamp(64, 1600);
  final h = height.clamp(64, 1600);
  final formatted = notification.applyPrivacy(privacyFilter);
  final recorder = ui.PictureRecorder();
  final canvas = Canvas(
    recorder,
    Rect.fromLTWH(0, 0, w.toDouble(), h.toDouble()),
  );

  // Crisp paper background.
  canvas.drawRect(
    Rect.fromLTWH(0, 0, w.toDouble(), h.toDouble()),
    Paint()..color = const Color(0xFFFFFFFF),
  );

  ui.Image? remoteViewImage;
  ui.Image? pictureImage;
  ui.Image? iconImage;
  TextPainter? appPainter;
  TextPainter? titlePainter;
  TextPainter? bodyPainter;

  ui.Picture? recorded;
  ui.Image? renderedImage;
  try {
    if (formatted.allowVisualAssets && assets != null) {
      remoteViewImage = await _decodePng(assets.remoteViewPng);
      if (remoteViewImage == null) {
        pictureImage = await _decodePng(assets.picturePng);
        iconImage = await _decodePng(assets.largeIconPng);
      }
    }

    if (remoteViewImage != null) {
      // Exact custom notification layout (e.g., Dexcom G7: header, red
      // warning icon, "--- mg/dL", and BG trend chart).
      final margin = (w * 0.02).clamp(4.0, 12.0);
      _drawContain(
        canvas,
        remoteViewImage,
        Rect.fromLTWH(margin, margin, w - margin * 2, h - margin * 2),
      );
    } else {
      final pad = (w * 0.05).clamp(8.0, 28.0);
      final headerHeight = (h * 0.16).clamp(24.0, 52.0);

      // Accent header strip.
      canvas.drawRect(
        Rect.fromLTWH(0, 0, w.toDouble(), headerHeight),
        Paint()..color = const Color(0xFF000000),
      );

      var headerTextLeft = pad;
      if (iconImage != null) {
        final iconSize = (headerHeight - 8.0).clamp(16.0, 40.0);
        _drawContain(
          canvas,
          iconImage,
          Rect.fromLTWH(
            pad,
            (headerHeight - iconSize) / 2,
            iconSize,
            iconSize,
          ),
        );
        headerTextLeft += iconSize + 8.0;
      }

      appPainter = TextPainter(
        text: TextSpan(
          text: notification.appLabel.toUpperCase(),
          style: TextStyle(
            color: const Color(0xFFFFFFFF),
            fontSize: (headerHeight * 0.44).clamp(11.0, 22.0),
            fontWeight: FontWeight.w700,
            letterSpacing: 1.0,
          ),
        ),
        maxLines: 1,
        ellipsis: '…',
        textDirection: TextDirection.ltr,
      )..layout(maxWidth: (w - headerTextLeft - pad).clamp(1.0, w.toDouble()));
      appPainter.paint(
        canvas,
        Offset(headerTextLeft, (headerHeight - appPainter.height) / 2),
      );

      // Headline / reading.
      var cursorY = headerHeight + pad * 0.6;
      final titleFontSize = pictureImage != null
          ? (h * 0.11).clamp(14.0, 32.0)
          : (h * 0.13).clamp(14.0, 38.0);
      titlePainter = TextPainter(
        text: TextSpan(
          text: formatted.headline,
          style: TextStyle(
            color: const Color(0xFF000000),
            fontSize: titleFontSize,
            fontWeight: FontWeight.w800,
            height: 1.12,
          ),
        ),
        maxLines: pictureImage != null ? 1 : 2,
        ellipsis: '…',
        textDirection: TextDirection.ltr,
      )..layout(maxWidth: w - pad * 2);
      titlePainter.paint(canvas, Offset(pad, cursorY));
      cursorY += titlePainter.height + pad * 0.4;

      // Accent divider bar.
      canvas.drawRect(
        Rect.fromLTWH(pad, cursorY, (w - pad * 2) * 0.35, 3.0),
        Paint()..color = StudioColors.terracotta,
      );
      cursorY += 3.0 + pad * 0.45;

      // Embedded chart / picture fills remaining height when present.
      if (pictureImage != null && cursorY < h - pad) {
        _drawContain(
          canvas,
          pictureImage,
          Rect.fromLTWH(pad, cursorY, w - pad * 2, h - cursorY - pad),
        );
      } else if (formatted.body.isNotEmpty && cursorY < h - pad) {
        final bodyFontSize = (h * 0.09).clamp(11.0, 24.0);
        bodyPainter = TextPainter(
          text: TextSpan(
            text: formatted.body,
            style: TextStyle(
              color: const Color(0xFF1A1A1A),
              fontSize: bodyFontSize,
              fontWeight: FontWeight.w500,
              height: 1.3,
            ),
          ),
          maxLines: ((h - cursorY - pad) / (bodyFontSize * 1.3)).floor().clamp(
            1,
            8,
          ),
          ellipsis: '…',
          textDirection: TextDirection.ltr,
        )..layout(maxWidth: w - pad * 2);
        bodyPainter.paint(canvas, Offset(pad, cursorY));
      }
    }

    recorded = recorder.endRecording();
    renderedImage = await recorded.toImage(w, h);
    final bytes = await renderedImage.toByteData(format: ui.ImageByteFormat.png);
    if (bytes == null) {
      throw StateError('Failed to encode notification card PNG');
    }
    return bytes.buffer.asUint8List();
  } finally {
    appPainter?.dispose();
    titlePainter?.dispose();
    bodyPainter?.dispose();
    remoteViewImage?.dispose();
    pictureImage?.dispose();
    iconImage?.dispose();
    renderedImage?.dispose();
    recorded?.dispose();
  }
}
