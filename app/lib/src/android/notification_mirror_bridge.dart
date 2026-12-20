// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../mock/studio_mocks.dart';
import '../theme/studio_theme.dart';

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
    this.category,
    this.isOngoing = false,
    this.hasPicture = false,
  });

  final String key;
  final String packageName;
  final String appLabel;
  final String title;
  final String text;
  final String subText;
  final int postTimeMs;
  final String? category;
  final bool isOngoing;
  final bool hasPicture;

  factory CapturedNotification.fromMap(Map<Object?, Object?> map) {
    return CapturedNotification(
      key: (map['key'] as String?) ?? '',
      packageName: (map['packageName'] as String?) ?? '',
      appLabel: (map['appLabel'] as String?) ?? 'App',
      title: (map['title'] as String?) ?? '',
      text: (map['text'] as String?) ?? '',
      subText: (map['subText'] as String?) ?? '',
      postTimeMs: (map['postTimeMs'] as num?)?.toInt() ?? 0,
      category: map['category'] as String?,
      isOngoing: (map['isOngoing'] as bool?) ?? false,
      hasPicture: (map['hasPicture'] as bool?) ?? false,
    );
  }

  /// Formats headline/body respecting the active [MirrorPrivacyFilter].
  ({String headline, String body}) applyPrivacy(MirrorPrivacyFilter filter) {
    return switch (filter) {
      MirrorPrivacyFilter.full => (
        headline: title.isNotEmpty ? title : appLabel,
        body: text,
      ),
      MirrorPrivacyFilter.sender => (
        headline: title.isNotEmpty ? title : appLabel,
        body: 'Message content hidden',
      ),
      MirrorPrivacyFilter.icon => (
        headline: appLabel,
        body: 'New notification',
      ),
    };
  }
}

/// Platform abstraction for Android notification mirroring.
abstract class NotificationMirrorDriver {
  Future<bool> isAccessEnabled();
  Future<void> openAccessSettings();
  Future<List<CapturedNotification>> getCapturedNotifications();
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
      if (raw == null) return const [];
      return raw
          .whereType<Map<Object?, Object?>>()
          .map(CapturedNotification.fromMap)
          .toList(growable: false);
    } on MissingPluginException {
      return const [];
    } on PlatformException {
      return const [];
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
    final enabled = await driver.isAccessEnabled();
    if (_disposed) return;
    _accessEnabled = enabled;
    if (enabled) {
      final items = await driver.getCapturedNotifications();
      if (_disposed) return;
      _notifications = items;
    } else {
      _notifications = const [];
    }
    _safeNotify();
  }

  Future<void> openAccessSettings() async {
    await driver.openAccessSettings();
  }

  Future<void> clear() async {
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

/// Renders a high-contrast e-paper notification card at exact pixel dimensions
/// and returns PNG bytes ready for OpenDisplay's Rust dithering pipeline.
Future<Uint8List> renderNotificationCardPng(
  CapturedNotification notification, {
  required int width,
  required int height,
  required MirrorPrivacyFilter privacyFilter,
}) async {
  final w = width.clamp(64, 1600);
  final h = height.clamp(64, 1600);
  final formatted = notification.applyPrivacy(privacyFilter);
  final recorder = ui.PictureRecorder();
  final canvas = Canvas(recorder, Rect.fromLTWH(0, 0, w.toDouble(), h.toDouble()));

  // Crisp paper background.
  canvas.drawRect(
    Rect.fromLTWH(0, 0, w.toDouble(), h.toDouble()),
    Paint()..color = const Color(0xFFFFFFFF),
  );

  final pad = (w * 0.05).clamp(8.0, 28.0);
  final headerHeight = (h * 0.18).clamp(24.0, 56.0);

  // Accent header strip.
  canvas.drawRect(
    Rect.fromLTWH(0, 0, w.toDouble(), headerHeight),
    Paint()..color = const Color(0xFF000000),
  );

  final appPainter = TextPainter(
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
  )..layout(maxWidth: w - pad * 2);
  appPainter.paint(
    canvas,
    Offset(pad, (headerHeight - appPainter.height) / 2),
  );

  // Headline.
  var cursorY = headerHeight + pad * 0.8;
  final titleFontSize = (h * 0.13).clamp(14.0, 38.0);
  final titlePainter = TextPainter(
    text: TextSpan(
      text: formatted.headline,
      style: TextStyle(
        color: const Color(0xFF000000),
        fontSize: titleFontSize,
        fontWeight: FontWeight.w800,
        height: 1.15,
      ),
    ),
    maxLines: 2,
    ellipsis: '…',
    textDirection: TextDirection.ltr,
  )..layout(maxWidth: w - pad * 2);
  titlePainter.paint(canvas, Offset(pad, cursorY));
  cursorY += titlePainter.height + pad * 0.5;

  // Accent divider bar (dithers cleanly as solid dark or crimson on BWR).
  canvas.drawRect(
    Rect.fromLTWH(pad, cursorY, (w - pad * 2) * 0.35, 3.0),
    Paint()..color = StudioColors.terracotta,
  );
  cursorY += 3.0 + pad * 0.6;

  // Body text.
  if (formatted.body.isNotEmpty && cursorY < h - pad) {
    final bodyFontSize = (h * 0.09).clamp(11.0, 24.0);
    final bodyPainter = TextPainter(
      text: TextSpan(
        text: formatted.body,
        style: TextStyle(
          color: const Color(0xFF1A1A1A),
          fontSize: bodyFontSize,
          fontWeight: FontWeight.w500,
          height: 1.3,
        ),
      ),
      maxLines: ((h - cursorY - pad) / (bodyFontSize * 1.3)).floor().clamp(1, 8),
      ellipsis: '…',
      textDirection: TextDirection.ltr,
    )..layout(maxWidth: w - pad * 2);
    bodyPainter.paint(canvas, Offset(pad, cursorY));
  }

  final picture = recorder.endRecording();
  ui.Image? image;
  try {
    image = await picture.toImage(w, h);
    final bytes = await image.toByteData(format: ui.ImageByteFormat.png);
    if (bytes == null) {
      throw StateError('Failed to encode notification card PNG');
    }
    return bytes.buffer.asUint8List();
  } finally {
    image?.dispose();
    picture.dispose();
  }
}
