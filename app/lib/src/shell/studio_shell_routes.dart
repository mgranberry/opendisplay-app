// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../editor/photo_editor_controller.dart';
import '../editor/photo_editor_screen.dart';
import '../providers/studio_providers.dart';
import '../rust/ble.dart' as frb_ble;
import '../screens/settings_screen.dart';
import '../widgets/dither_loupe_controller.dart';
import 'split_loupe_route.dart';
import 'studio_shell_controller.dart';

/// Forwards the caller's existing [ProviderContainer] across pushed
/// [Navigator] routes (so SSOT providers like [fleetControllerProvider] are
/// never duplicated), falling back to a fresh [ProviderScope] only in bare
/// widget tests without an ancestor scope.
Widget _wrapWithInheritedProviderScope(
  BuildContext callerContext,
  StudioShellController shell, {
  required Widget child,
}) {
  final hasAncestorScope =
      callerContext
          .findAncestorWidgetOfExactType<UncontrolledProviderScope>() !=
      null;
  if (hasAncestorScope) {
    final container = ProviderScope.containerOf(callerContext, listen: false);
    return UncontrolledProviderScope(container: container, child: child);
  }
  return ProviderScope(
    overrides: buildStudioProviderOverrides(shell: shell),
    child: child,
  );
}

/// Pushes the full-screen [SplitLoupeRoute] bound to [shell]'s active intake
/// image and display target.
Future<void> openStudioSplitLoupe(
  BuildContext context,
  StudioShellController shell,
) async {
  final bytes = shell.intake.selectedBytes;
  if (!context.mounted || bytes == null || bytes.isEmpty) return;
  final target = shell.resolvedBleTarget();
  final width = target?.width ?? shell.intake.targetWidth;
  final height = target?.height ?? shell.intake.targetHeight;
  final scheme = shell.colorModeWire == 0xFF
      ? (target?.colorSchemeWire ?? shell.intake.targetColorSchemeWire)
      : shell.colorModeWire;

  await Navigator.of(context).push(
    MaterialPageRoute<void>(
      builder: (_) => _wrapWithInheritedProviderScope(
        context,
        shell,
        child: ListenableBuilder(
          listenable: shell,
          builder: (_, _) => SplitLoupeRoute(
            encodedBytes: bytes,
            panelWidth: width,
            panelHeight: height,
            colorSchemeWire: scheme,
            initialParams: DitherLoupeParams(
              exposure: shell.intake.exposure,
              contrast: shell.intake.contrast,
              saturation: shell.intake.saturation,
              toneMapKnee: shell.intake.toneMapKnee,
              algorithm: shell.intake.algorithm,
              autoContrast: shell.intake.autoContrast,
              rotationDeg: shell.intake.rotationDeg,
              fitMode: shell.intake.fitMode,
            ),
            onParamsChanged: (p) => unawaited(
              shell.intake.setToneAdjustments(
                exposure: p.exposure,
                contrast: p.contrast,
                saturation: p.saturation,
                toneMapKnee: p.toneMapKnee,
                algorithm: p.algorithm,
                autoContrast: p.autoContrast,
              ),
            ),
            canSend: shell.ble.selectedTag != null,
            onSend: () => shell.sendToSelectedTag(),
            ble: shell.ble,
            deviceKey: shell.ble.selectedTag?.deviceKey,
            displayName: shell.ble.selectedTag != null
                ? shell.ble.displayNameForKey(shell.ble.selectedTag!.deviceKey)
                : null,
          ),
        ),
      ),
    ),
  );
}

/// Creates a shell-scoped [PhotoEditorController] whose draft state (photo,
/// crop, rotation, tone sliders, and selected preset) survives `768 px`
/// breakpoint changes and tab switches to `Displays` (`FE-2`).
PhotoEditorController createStudioPhotoEditorDraftController(
  StudioShellController shell, {
  String? initialDeviceKey,
}) {
  return PhotoEditorController(
    ble: shell.ble,
    intake: shell.intake,
    initialDeviceKey: initialDeviceKey,
    initialPrefs: shell.prefs.prefs,
    onSendCompleted:
        ({
          required String deviceKey,
          required int width,
          required int height,
          required int colorSchemeWire,
          required String algorithm,
          required String paletteId,
          required String fingerprintHex,
          required Uint8List? previewRgba,
        }) => shell.lastSentStore.recordSent(
          deviceKey: deviceKey,
          width: width,
          height: height,
          colorSchemeWire: colorSchemeWire,
          algorithm: algorithm,
          paletteId: paletteId,
          fingerprintHex: fingerprintHex,
          previewRgba: previewRgba,
        ),
  );
}

/// Pushes [PhotoEditorScreen] wired to [shell]'s real BLE controller, intake
/// controller, preferences, and last-sent preview store. When [draftController]
/// is provided, the active editor draft survives route pops, tab switches, and
/// `768 px` responsive breakpoint transitions.
Future<void> openStudioPhotoEditor(
  BuildContext context,
  StudioShellController shell,
  frb_ble.DiscoveredDisplay? tag, {
  bool autoPickOnEmpty = false,
  PhotoEditorController? draftController,
}) async {
  if (!context.mounted) return;
  if (draftController != null && tag != null) {
    final matching = draftController.panels
        .where((p) => p.deviceKey == tag.deviceKey)
        .firstOrNull;
    if (matching != null && matching.id != draftController.selectedPanel.id) {
      unawaited(draftController.selectPanel(matching.id));
    }
  }
  await Navigator.of(context).push(
    MaterialPageRoute<void>(
      builder: (_) => _wrapWithInheritedProviderScope(
        context,
        shell,
        child: PhotoEditorScreen(
          ble: shell.ble,
          intake: shell.intake,
          controller: draftController,
          initialDeviceKey: tag?.deviceKey,
          initialPrefs: shell.prefs.prefs,
          autoPickOnEmpty: autoPickOnEmpty,
          onSendCompleted:
              ({
                required String deviceKey,
                required int width,
                required int height,
                required int colorSchemeWire,
                required String algorithm,
                required String paletteId,
                required String fingerprintHex,
                required Uint8List? previewRgba,
              }) => shell.lastSentStore.recordSent(
                deviceKey: deviceKey,
                width: width,
                height: height,
                colorSchemeWire: colorSchemeWire,
                algorithm: algorithm,
                paletteId: paletteId,
                fingerprintHex: fingerprintHex,
                previewRgba: previewRgba,
              ),
        ),
      ),
    ),
  );
}

/// Pushes the mobile [SettingsScreen] route.
Future<void> openStudioSettingsPage(
  BuildContext context,
  StudioShellController shell, {
  required void Function(String message) onShowSnack,
}) async {
  if (!context.mounted) return;
  await Navigator.of(context).push(
    MaterialPageRoute<void>(
      builder: (routeContext) => _wrapWithInheritedProviderScope(
        context,
        shell,
        child: Scaffold(
          appBar: AppBar(
            title: const Text('Settings'),
            bottom: const PreferredSize(
              preferredSize: Size.fromHeight(1),
              child: Divider(height: 1),
            ),
          ),
          body: ListenableBuilder(
            listenable: shell,
            builder: (context, _) => SettingsScreen(
              wide: MediaQuery.sizeOf(context).width >= 820,
              controller: shell.controller,
              ble: shell.ble,
              decodedPreview: shell.controllerPreviewSlot.image,
              prefsController: shell.prefs,
              capabilities: shell.capabilities,
              onShowSnack: onShowSnack,
            ),
          ),
        ),
      ),
    ),
  );
}
