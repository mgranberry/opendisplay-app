import 'dart:async';

import 'package:flutter/services.dart';

/// Platform abstraction for the Android Quick-Send Tile (`OD-43`).
abstract class QuickSendDriver {
  Future<bool> consumePendingQuickSend();
  Stream<void> get quickSendEvents;
  Future<void> updateTileState({
    required String? targetName,
    required String state,
  });
}

/// MethodChannel / EventChannel implementation talking to `MainActivity.kt`
/// and `QuickSendTileService.kt`.
class MethodChannelQuickSendDriver implements QuickSendDriver {
  MethodChannelQuickSendDriver({
    MethodChannel? methodChannel,
    EventChannel? eventChannel,
  }) : _methodChannel =
           methodChannel ??
           const MethodChannel('org.opendisplay.studio/quick_send'),
       _eventChannel =
           eventChannel ??
           const EventChannel('org.opendisplay.studio/quick_send_events');

  final MethodChannel _methodChannel;
  final EventChannel _eventChannel;

  @override
  Future<bool> consumePendingQuickSend() async {
    try {
      final res = await _methodChannel.invokeMethod<bool>(
        'consumePendingQuickSend',
      );
      return res ?? false;
    } on MissingPluginException {
      return false;
    } on PlatformException {
      return false;
    }
  }

  @override
  Stream<void> get quickSendEvents {
    return _eventChannel.receiveBroadcastStream().map((_) {});
  }

  @override
  Future<void> updateTileState({
    required String? targetName,
    required String state,
  }) async {
    try {
      await _methodChannel.invokeMethod<bool>('updateTileState', {
        'targetName': targetName,
        'state': state,
      });
    } on MissingPluginException {
      // Non-Android / unit test host.
    } on PlatformException {
      // Best-effort tile sync.
    }
  }
}
