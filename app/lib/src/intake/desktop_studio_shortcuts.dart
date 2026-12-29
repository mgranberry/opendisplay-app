import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';

class _PastePhotoIntent extends Intent {
  const _PastePhotoIntent();
}

class _OpenPhotoIntent extends Intent {
  const _OpenPhotoIntent();
}

class _ScanDisplaysIntent extends Intent {
  const _ScanDisplaysIntent();
}

class _SendPhotoIntent extends Intent {
  const _SendPhotoIntent();
}

/// Desktop keyboard shortcuts wrapper mounted around `StudioShell` (`OD-44`):
/// - `Ctrl+V` / `Cmd+V`: paste image (or copied image file path) into Studio
///   (yields to normal text paste whenever an `EditableText` has focus).
/// - `Ctrl+O` / `Cmd+O`: open photo via native file selector.
/// - `Ctrl+R` / `Cmd+R`: scan / refresh BLE & LAN displays.
/// - `Ctrl+Enter` / `Cmd+Enter`: send active photo to selected display.
class DesktopStudioShortcuts extends StatelessWidget {
  const DesktopStudioShortcuts({
    super.key,
    required this.child,
    required this.onPasteImage,
    required this.onOpenPhoto,
    required this.onToggleScan,
    required this.onSendToSelectedTag,
    this.onFilesDropped,
    this.useMetaModifier,
  });

  final Widget child;
  final VoidCallback onPasteImage;
  final VoidCallback onOpenPhoto;
  final VoidCallback onToggleScan;
  final VoidCallback onSendToSelectedTag;
  final ValueChanged<List<String>>? onFilesDropped;

  /// Optional override for testing macOS (`meta: true`) vs Linux/Windows
  /// (`control: true`) shortcut bindings.
  final bool? useMetaModifier;

  bool get _isMac =>
      useMetaModifier ??
      (!kIsWeb && defaultTargetPlatform == TargetPlatform.macOS);

  static bool _isEditableTextFocused() {
    final focusContext = FocusManager.instance.primaryFocus?.context;
    if (focusContext == null) return false;
    if (focusContext.widget is EditableText) return true;
    return focusContext.findAncestorWidgetOfExactType<EditableText>() != null;
  }

  @override
  Widget build(BuildContext context) {
    final useMeta = _isMac;
    final shortcuts = <ShortcutActivator, Intent>{
      SingleActivator(
        LogicalKeyboardKey.keyV,
        control: !useMeta,
        meta: useMeta,
      ): const _PastePhotoIntent(),
      SingleActivator(
        LogicalKeyboardKey.keyO,
        control: !useMeta,
        meta: useMeta,
      ): const _OpenPhotoIntent(),
      SingleActivator(
        LogicalKeyboardKey.keyR,
        control: !useMeta,
        meta: useMeta,
      ): const _ScanDisplaysIntent(),
      SingleActivator(
        LogicalKeyboardKey.enter,
        control: !useMeta,
        meta: useMeta,
      ): const _SendPhotoIntent(),
    };

    return Shortcuts(
      shortcuts: shortcuts,
      child: Actions(
        actions: <Type, Action<Intent>>{
          _PastePhotoIntent: CallbackAction<_PastePhotoIntent>(
            onInvoke: (_) {
              if (_isEditableTextFocused()) return null;
              onPasteImage();
              return null;
            },
          ),
          _OpenPhotoIntent: CallbackAction<_OpenPhotoIntent>(
            onInvoke: (_) {
              onOpenPhoto();
              return null;
            },
          ),
          _ScanDisplaysIntent: CallbackAction<_ScanDisplaysIntent>(
            onInvoke: (_) {
              onToggleScan();
              return null;
            },
          ),
          _SendPhotoIntent: CallbackAction<_SendPhotoIntent>(
            onInvoke: (_) {
              onSendToSelectedTag();
              return null;
            },
          ),
        },
        child: Focus(
          autofocus: true,
          child: onFilesDropped == null
              ? child
              : DragTarget<List<String>>(
                  onAcceptWithDetails: (details) =>
                      onFilesDropped!(details.data),
                  builder: (context, _, _) => child,
                ),
        ),
      ),
    );
  }
}
