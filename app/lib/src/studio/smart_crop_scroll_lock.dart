// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'smart_crop_controller.dart';
import 'smart_crop_models.dart';

/// Shared active-pointer tracker across all interactive lock zones in a
/// [SmartCropStudioPanel] (crop viewport, radial dial, flick-to-send bar).
///
/// Guarantees that multi-touch across zones never prematurely unlocks an
/// ancestor scroll view, and defers unlock notifications on widget disposal
/// via [scheduleMicrotask] so `setState()` is never called while the tree is
/// locked.
class SmartCropScrollLockTracker {
  SmartCropScrollLockTracker({this.onDragStateChanged});

  ValueChanged<bool>? onDragStateChanged;
  final Set<int> _activePointers = <int>{};

  bool get isLocked => _activePointers.isNotEmpty;

  void addPointer(int pointer) {
    final wasEmpty = _activePointers.isEmpty;
    _activePointers.add(pointer);
    if (wasEmpty) {
      onDragStateChanged?.call(true);
    }
  }

  void removePointer(int pointer, {bool deferNotify = false}) {
    if (_activePointers.remove(pointer) && _activePointers.isEmpty) {
      _notifyUnlocked(defer: deferNotify);
    }
  }

  void removeAll(Iterable<int> pointers, {bool deferNotify = false}) {
    final wasNonEmpty = _activePointers.isNotEmpty;
    for (final p in pointers) {
      _activePointers.remove(p);
    }
    if (wasNonEmpty && _activePointers.isEmpty) {
      _notifyUnlocked(defer: deferNotify);
    }
  }

  void _notifyUnlocked({required bool defer}) {
    final cb = onDragStateChanged;
    if (cb == null) return;
    if (defer) {
      scheduleMicrotask(() {
        if (_activePointers.isEmpty) {
          onDragStateChanged?.call(false);
        }
      });
    } else {
      cb(false);
    }
  }
}

/// Pointer-counted [Listener] that locks an ancestor scroll view immediately on
/// `onPointerDown` (before the gesture arena resolves) and unlocks cleanly on
/// `onPointerUp`, `onPointerCancel`, or disposal.
class PointerScrollLock extends StatefulWidget {
  const PointerScrollLock({
    super.key,
    required this.child,
    this.tracker,
    this.onDragStateChanged,
    this.onPointerUp,
    this.onPointerCancel,
  });

  final Widget child;
  final SmartCropScrollLockTracker? tracker;
  final ValueChanged<bool>? onDragStateChanged;
  final VoidCallback? onPointerUp;
  final VoidCallback? onPointerCancel;

  @override
  State<PointerScrollLock> createState() => _PointerScrollLockState();
}

class _PointerScrollLockState extends State<PointerScrollLock> {
  final Set<int> _localPointers = <int>{};
  SmartCropScrollLockTracker? _ownedTracker;

  SmartCropScrollLockTracker get _effectiveTracker =>
      widget.tracker ??
      (_ownedTracker ??= SmartCropScrollLockTracker(
        onDragStateChanged: widget.onDragStateChanged,
      ));

  @override
  void didUpdateWidget(covariant PointerScrollLock oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (_ownedTracker != null) {
      _ownedTracker!.onDragStateChanged = widget.onDragStateChanged;
    }
  }

  void _onPointerDown(PointerDownEvent event) {
    _localPointers.add(event.pointer);
    _effectiveTracker.addPointer(event.pointer);
  }

  void _onPointerUp(PointerUpEvent event) {
    if (_localPointers.remove(event.pointer)) {
      _effectiveTracker.removePointer(event.pointer);
      if (_localPointers.isEmpty) {
        widget.onPointerUp?.call();
      }
    }
  }

  void _onPointerCancel(PointerCancelEvent event) {
    if (_localPointers.remove(event.pointer)) {
      _effectiveTracker.removePointer(event.pointer);
      if (_localPointers.isEmpty) {
        widget.onPointerCancel?.call();
      }
    }
  }

  @override
  void dispose() {
    if (_localPointers.isNotEmpty) {
      final released = List<int>.of(_localPointers);
      _localPointers.clear();
      _effectiveTracker.removeAll(released, deferNotify: true);
    }
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return Listener(
      onPointerDown: _onPointerDown,
      onPointerUp: _onPointerUp,
      onPointerCancel: _onPointerCancel,
      child: widget.child,
    );
  }
}

/// Floating translucent dark pill bar (`Panel / 4:3 / 16:9 / 1:1`, `Fit`,
/// `Flip H`, `Flip V`) positioned cleanly beneath [SmartCropViewport].
class FloatingCropPillBar extends StatelessWidget {
  const FloatingCropPillBar({super.key, required this.controller});

  final SmartCropController controller;

  @override
  Widget build(BuildContext context) {
    final t = controller.transform;
    return Container(
      key: const ValueKey('smart_crop_floating_bar'),
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 5),
      decoration: BoxDecoration(
        color: Colors.black.withValues(alpha: 0.68),
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: Colors.white.withValues(alpha: 0.16)),
      ),
      child: SingleChildScrollView(
        scrollDirection: Axis.horizontal,
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            _BarAction(
              key: const ValueKey('crop_bar_panel_aspect'),
              icon: Icons.crop_rounded,
              label: t.aspectPreset.label,
              active: t.fitMode == SmartCropFitMode.cover,
              onTap: () {
                const cycle = [
                  SmartCropAspectPreset.panel,
                  SmartCropAspectPreset.ratio4x3,
                  SmartCropAspectPreset.ratio16x9,
                  SmartCropAspectPreset.ratio1x1,
                ];
                final idx = cycle.indexOf(t.aspectPreset);
                final next = cycle[(idx + 1) % cycle.length];
                unawaited(controller.setAspectPreset(next));
              },
            ),
            _BarDivider(),
            _BarAction(
              key: const ValueKey('crop_bar_fit_contain'),
              icon: Icons.fit_screen_rounded,
              label: 'Fit',
              active: t.fitMode == SmartCropFitMode.contain,
              onTap: () => unawaited(
                controller.setFitMode(
                  t.fitMode == SmartCropFitMode.contain
                      ? SmartCropFitMode.cover
                      : SmartCropFitMode.contain,
                ),
              ),
            ),
            _BarDivider(),
            _BarAction(
              key: const ValueKey('crop_bar_flip_h'),
              icon: Icons.flip_rounded,
              label: 'Flip H',
              active: t.flipHorizontal,
              onTap: () => unawaited(controller.toggleFlipHorizontal()),
            ),
            _BarDivider(),
            _BarAction(
              key: const ValueKey('crop_bar_flip_v'),
              icon: Icons.swap_vert_rounded,
              label: 'Flip V',
              active: t.flipVertical,
              onTap: () => unawaited(controller.toggleFlipVertical()),
            ),
          ],
        ),
      ),
    );
  }
}

class _BarDivider extends StatelessWidget {
  @override
  Widget build(BuildContext context) {
    return Container(
      width: 1,
      height: 16,
      margin: const EdgeInsets.symmetric(horizontal: 6),
      color: Colors.white.withValues(alpha: 0.2),
    );
  }
}

class _BarAction extends StatelessWidget {
  const _BarAction({
    super.key,
    required this.icon,
    required this.label,
    required this.active,
    required this.onTap,
  });

  final IconData icon;
  final String label;
  final bool active;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(6),
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 3),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(
              icon,
              size: 14,
              color: active ? StudioColors.terracottaBright : Colors.white,
            ),
            const SizedBox(width: 4),
            Text(
              label,
              style: TextStyle(
                fontSize: 11.5,
                fontWeight: active ? FontWeight.w600 : FontWeight.w500,
                color: active ? StudioColors.terracottaBright : Colors.white,
              ),
            ),
          ],
        ),
      ),
    );
  }
}
