// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import 'src/android/background_mirror_runner.dart';
import 'src/android/mirror_rules.dart';
import 'src/android/notification_mirror_bridge.dart';
import 'src/android/quick_send_bridge.dart';
import 'src/android/widget_mirror_bridge.dart';
import 'src/ble/universal_ble_adapter.dart';
import 'src/bridge/studio_bridge.dart';
import 'src/bridge/studio_prefs_controller.dart';
import 'src/editor/photo_editor_controller.dart';
import 'src/intake/desktop_quick_input.dart';
import 'src/intake/desktop_studio_shortcuts.dart';
import 'src/intake/image_intake.dart';
import 'src/mock/studio_mocks.dart';
import 'src/platform/studio_platform_config.dart';
import 'src/providers/studio_providers.dart';
import 'src/screens/automate_screen.dart';
import 'src/screens/display_screen_widgets.dart';
import 'src/screens/settings_screen.dart';
import 'src/screens/studio_screen.dart';
import 'src/screens/tags_screen.dart';
import 'src/shell/last_sent_preview_store.dart';
import 'src/shell/studio_shell.dart';
import 'src/shell/studio_shell_controller.dart';
import 'src/shell/studio_shell_routes.dart';
import 'src/theme/studio_theme.dart';

/// Top-level headless entrypoint invoked by Android's `MirrorBackgroundService`.
@pragma('vm:entry-point')
Future<void> backgroundMirrorEntrypoint() => runBackgroundMirror();

void main(List<String> args) {
  final startup = parseDesktopStartupArgs(args);
  runApp(
    OpenDisplayStudioApp(
      platformConfig: StudioPlatformConfig.forCurrentPlatform(
        initialFileArgs: startup.filePaths,
        watchedFolderPath: startup.watchedFolderPath,
      ),
    ),
  );
}

class OpenDisplayStudioApp extends StatelessWidget {
  const OpenDisplayStudioApp({
    super.key,
    this.platformConfig,
    this.capabilities,
    this.initialDestination = StudioDestination.studio,
    this.bridge,
    this.bleController,
    this.intakeController,
    this.mockStore,
    this.prefsController,
    this.lastSentPreviewStore,
    this.autoDiscoverOnBoot,
    this.quickSendDriver,
    this.notificationMirrorDriver,
    this.widgetMirrorDriver,
    this.mirrorRuleStore,
    this.editorDraftController,
  });

  final StudioPlatformConfig? platformConfig;
  final StudioCapabilities? capabilities;
  final StudioDestination initialDestination;
  final StudioBridge? bridge;
  final BleBridgeController? bleController;
  final ImageIntakeController? intakeController;
  final StudioMockStore? mockStore;
  final StudioPrefsController? prefsController;
  final LastSentPreviewStore? lastSentPreviewStore;
  final bool? autoDiscoverOnBoot;
  final QuickSendDriver? quickSendDriver;
  final NotificationMirrorDriver? notificationMirrorDriver;
  final WidgetMirrorDriver? widgetMirrorDriver;
  final MirrorRuleStore? mirrorRuleStore;
  final PhotoEditorController? editorDraftController;

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: 'OpenDisplay Studio',
      debugShowCheckedModeBanner: false,
      theme: buildStudioTheme(),
      home: StudioShellPage(
        platformConfig: platformConfig,
        capabilities: capabilities,
        initialDestination: initialDestination,
        bridge: bridge,
        bleController: bleController,
        intakeController: intakeController,
        mockStore: mockStore,
        prefsController: prefsController,
        lastSentPreviewStore: lastSentPreviewStore,
        autoDiscoverOnBoot: autoDiscoverOnBoot,
        quickSendDriver: quickSendDriver,
        notificationMirrorDriver: notificationMirrorDriver,
        widgetMirrorDriver: widgetMirrorDriver,
        mirrorRuleStore: mirrorRuleStore,
        editorDraftController: editorDraftController,
      ),
    );
  }
}

class StudioShellPage extends StatefulWidget {
  const StudioShellPage({
    super.key,
    this.platformConfig,
    this.capabilities,
    this.initialDestination = StudioDestination.studio,
    this.bridge,
    this.bleController,
    this.intakeController,
    this.mockStore,
    this.prefsController,
    this.lastSentPreviewStore,
    this.autoDiscoverOnBoot,
    this.quickSendDriver,
    this.notificationMirrorDriver,
    this.widgetMirrorDriver,
    this.mirrorRuleStore,
    this.editorDraftController,
  });

  final StudioPlatformConfig? platformConfig;
  final StudioCapabilities? capabilities;
  final StudioDestination initialDestination;
  final StudioBridge? bridge;
  final BleBridgeController? bleController;
  final ImageIntakeController? intakeController;
  final StudioMockStore? mockStore;
  final StudioPrefsController? prefsController;
  final LastSentPreviewStore? lastSentPreviewStore;
  final bool? autoDiscoverOnBoot;
  final QuickSendDriver? quickSendDriver;
  final NotificationMirrorDriver? notificationMirrorDriver;
  final WidgetMirrorDriver? widgetMirrorDriver;
  final MirrorRuleStore? mirrorRuleStore;
  final PhotoEditorController? editorDraftController;

  @override
  State<StudioShellPage> createState() => _StudioShellPageState();
}

class _StudioShellPageState extends State<StudioShellPage>
    with WidgetsBindingObserver {
  late final StudioShellController _shell;
  PhotoEditorController? _ownedEditorDraft;

  PhotoEditorController _ensureEditorDraftController({
    String? initialDeviceKey,
  }) {
    final injected = widget.editorDraftController;
    if (injected != null) return injected;
    return _ownedEditorDraft ??= createStudioPhotoEditorDraftController(
      _shell,
      initialDeviceKey: initialDeviceKey,
    );
  }

  @override
  void initState() {
    super.initState();
    _shell = StudioShellController(
      platformConfig: widget.platformConfig,
      capabilities: widget.capabilities,
      initialDestination: widget.initialDestination,
      bridge: widget.bridge,
      bleController: widget.bleController,
      intakeController: widget.intakeController,
      mockStore: widget.mockStore,
      prefsController: widget.prefsController,
      lastSentPreviewStore: widget.lastSentPreviewStore,
      autoDiscoverOnBoot: widget.autoDiscoverOnBoot,
      quickSendDriver: widget.quickSendDriver,
      notificationMirrorDriver: widget.notificationMirrorDriver,
      widgetMirrorDriver: widget.widgetMirrorDriver,
      mirrorRuleStore: widget.mirrorRuleStore,
      onShowSnack: _showSnack,
    );
    _shell.intake.onBatchReport ??= (report) {
      if (report.hasRejections) {
        _showSnack(report.summaryMessage);
      }
    };
    WidgetsBinding.instance.addObserver(this);
    _shell.maybeAutoDiscoverOnBoot();
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    _shell.handleAppLifecycleState(state);
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    _ownedEditorDraft?.dispose();
    _ownedEditorDraft = null;
    _shell.dispose();
    super.dispose();
  }

  void _showSnack(String message) {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
      ..hideCurrentSnackBar()
      ..showSnackBar(SnackBar(content: Text(message)));
  }

  @override
  Widget build(BuildContext context) {
    return ProviderScope(
      overrides: buildStudioProviderOverrides(shell: _shell),
      child: ListenableBuilder(
        listenable: _shell,
        builder: (innerContext, _) {
          final cardCallbacks = DisplayCardViewCallbacks(
            ble: _shell.ble,
            intake: _shell.intake,
            allowGalleryInput: _shell.capabilities.galleryInput,
            colorModeWire: _shell.colorModeWire,
            selectedDriveMode: _shell.selectedDriveMode,
            decodedBlePreview: _shell.blePreviewSlot.image,
            dismissedReportJobIds: _shell.dismissedReportJobIds,
            lastSentPreviews: _shell.lastSentStore.previews,
            onDriveModeChanged: _shell.onDriveModeChanged,
            onSendToSelectedTag: () => unawaited(_shell.sendToSelectedTag()),
            onDismissReport: _shell.onDismissReport,
            onOpenLoupe: () =>
                unawaited(openStudioSplitLoupe(innerContext, _shell)),
            onOpenEditor: (tag, {bool autoPickOnEmpty = false}) => unawaited(
              openStudioPhotoEditor(
                innerContext,
                _shell,
                tag,
                autoPickOnEmpty: autoPickOnEmpty,
                draftController: _ensureEditorDraftController(
                  initialDeviceKey: tag.deviceKey,
                ),
              ),
            ),
            onOpenOfflineEditor: () => unawaited(
              openStudioPhotoEditor(
                innerContext,
                _shell,
                null,
                draftController: _ensureEditorDraftController(),
              ),
            ),
          );

          return DesktopStudioShortcuts(
            onPasteImage: () => unawaited(_shell.pasteImageFromClipboard()),
            onOpenPhoto: () {
              if (_shell.capabilities.galleryInput) {
                unawaited(_shell.intake.pickSingle());
              }
            },
            onToggleScan: _shell.toggleScan,
            onSendToSelectedTag: () => unawaited(_shell.sendToSelectedTag()),
            onFilesDropped: (paths) =>
                unawaited(_shell.ingestDroppedPaths(paths)),
            child: StudioShell(
              destination: _shell.destination,
              capabilities: _shell.capabilities,
              onDestinationChanged: (next) =>
                  _shell.setDestination(next, notifyMirror: true),
              activeTagLabel: _shell.activeTagLabel,
              activeTagConnected: _shell.activeTagConnected,
              quickPresetTitle: _shell.quickPresetTitle,
              quickPresetSubtitle: _shell.quickPresetSubtitle,
              connectedFleetCount: _shell.ble.visibleTags.length,
              searchQuery: _shell.mocks.searchQuery,
              onSearchChanged: _shell.mocks.setSearchQuery,
              isScanning: _shell.ble.isScanning,
              onOpenSettings: () => unawaited(
                openStudioSettingsPage(
                  innerContext,
                  _shell,
                  onShowSnack: _showSnack,
                ),
              ),
              onScanPressed: _shell.toggleScan,
              onAddClaimTag: _shell.openAddClaimTag,
              onActiveTagTap: () =>
                  _shell.setDestination(StudioDestination.tags),
              bodyBuilder: (context, nav) =>
                  _buildDestinationBody(context, nav, cardCallbacks),
            ),
          );
        },
      ),
    );
  }

  Widget _buildDestinationBody(
    BuildContext context,
    ResolvedNavigation nav,
    DisplayCardViewCallbacks cardCallbacks,
  ) {
    final width = MediaQuery.sizeOf(context).width;
    return switch (nav.effectiveDestination) {
      StudioDestination.studio || StudioDestination.presets => StudioScreen(
        ble: _shell.ble,
        cardCallbacks: cardCallbacks,
      ),
      StudioDestination.tags => TagsScreen(
        ble: _shell.ble,
        cardCallbacks: cardCallbacks,
        searchQuery: _shell.mocks.searchQuery,
        onSearchChanged: _shell.mocks.setSearchQuery,
        showInlineSearch: width < 920,
        onSendPhotoToDisplay: _shell.jumpToStudioForDisplay,
      ),
      StudioDestination.widgets || StudioDestination.mirror => AutomateScreen(
        playlistRuntime: _shell.playlistHost.ensureRuntime(),
        playlistId: 'studio-default',
        androidMirror: _shell.androidMirror,
        onOpenPreviewInStudio: _shell.openMirrorPreviewInStudio,
        onAddPlaylistPhoto: _shell.capabilities.galleryInput
            ? _shell.addPhotoToPlaylist
            : null,
      ),
      StudioDestination.settings => SettingsScreen(
        wide: width >= 820,
        controller: _shell.controller,
        ble: _shell.ble,
        decodedPreview: _shell.controllerPreviewSlot.image,
        prefsController: _shell.prefs,
        onShowSnack: _showSnack,
      ),
    };
  }
}
