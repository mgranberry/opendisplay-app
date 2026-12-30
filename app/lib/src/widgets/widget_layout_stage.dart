// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../android/widget_layout_composer.dart';
import '../theme/studio_theme.dart';
import 'widget_layout_editor.dart';

/// Full-screen layout editing stage hosting a [WidgetLayoutEditorCard] with
/// serialized draft commits and optimistic-concurrency conflict handling.
class FullScreenLayoutStage extends StatefulWidget {
  const FullScreenLayoutStage({super.key, required this.parentWidget});

  final WidgetLayoutEditorCard parentWidget;

  @override
  State<FullScreenLayoutStage> createState() => _FullScreenLayoutStageState();
}

class _FullScreenLayoutStageState extends State<FullScreenLayoutStage> {
  late WidgetLayoutBoard _board = widget.parentWidget.board;
  Future<void> _commitChain = Future<void>.value();
  int _committedGen = 0;
  bool _lastCommitFailed = false;
  bool _sending = false;

  @override
  void initState() {
    super.initState();
    _committedGen = _board.generation;
    widget.parentWidget.liveListenable?.addListener(_onLiveParentChanged);
  }

  @override
  void dispose() {
    widget.parentWidget.liveListenable?.removeListener(_onLiveParentChanged);
    super.dispose();
  }

  void _onLiveParentChanged() {
    if (!mounted) return;
    final liveBoard = widget.parentWidget.liveBoardProvider?.call();
    setState(() {
      if (liveBoard != null && liveBoard.generation >= _committedGen) {
        _board = liveBoard;
        _committedGen = liveBoard.generation;
      }
    });
  }

  void _showConflictBanner() {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
      ..hideCurrentSnackBar()
      ..showSnackBar(
        const SnackBar(
          content: Text(
            'Layout changed elsewhere — review latest version before sending',
          ),
        ),
      );
  }

  Future<WidgetLayoutBoard?> _commitDraft(WidgetLayoutBoard draft) {
    setState(() => _board = draft);
    final prev = _commitChain;
    final completer = Completer<WidgetLayoutBoard?>();
    _commitChain = completer.future.then((_) {}, onError: (_) {});

    prev.then((_) async {
      try {
        // Carry forward the latest generation acknowledged by this editor's own
        // prior successful commit (never blindly adopting an external conflict!).
        final toSave = draft.copyWith(generation: _committedGen);
        final commitFn = widget.parentWidget.onCommitBoard;
        if (commitFn != null) {
          final res = await commitFn(toSave);
          if (res != null) {
            _committedGen = res.generation;
            _lastCommitFailed = false;
            if (mounted) {
              setState(() {
                _board = _board.copyWith(generation: res.generation);
              });
            }
          } else {
            _lastCommitFailed = true;
            _showConflictBanner();
          }
          if (!completer.isCompleted) completer.complete(res);
        } else {
          _lastCommitFailed = false;
          widget.parentWidget.onBoardChanged(toSave);
          if (!completer.isCompleted) completer.complete(toSave);
        }
      } catch (_) {
        _lastCommitFailed = true;
        _showConflictBanner();
        if (!completer.isCompleted) completer.complete(null);
      }
    });
    return completer.future;
  }

  Future<void> _send() async {
    if (_sending) return;
    _sending = true;
    try {
      // An edit can join the queue while the previous commit is in flight.
      while (mounted) {
        final pending = _commitChain;
        await pending;
        if (!mounted) return;
        if (pending != _commitChain) continue;
        if (_lastCommitFailed) {
          _showConflictBanner();
          return;
        }
        if (_board.items.isEmpty || ModalRoute.of(context)?.isCurrent != true) {
          return;
        }
        widget.parentWidget.onSendLayout();
        if (mounted && ModalRoute.of(context)?.isCurrent == true) {
          Navigator.of(context).pop();
        }
        return;
      }
    } finally {
      _sending = false;
    }
  }

  @override
  Widget build(BuildContext context) {
    final p = widget.parentWidget;
    final itemPreviews = p.liveItemPreviewsProvider?.call() ?? p.itemPreviews;
    final isRefreshing = p.liveRefreshingProvider?.call() ?? p.isRefreshing;
    final autoRuleEnabled =
        p.liveAutoRuleEnabledProvider?.call() ?? p.autoRuleEnabled;
    return Scaffold(
      backgroundColor: StudioColors.canvas,
      appBar: AppBar(
        title: const Text('Layout Stage'),
        actions: [
          IconButton(
            tooltip: 'Refresh previews',
            icon: const Icon(Icons.refresh),
            onPressed: p.onRefreshPreviews,
          ),
          TextButton.icon(
            onPressed: _board.items.isEmpty ? null : _send,
            icon: const Icon(Icons.send_outlined, size: 18),
            label: const Text('Send'),
          ),
        ],
        bottom: const PreferredSize(
          preferredSize: Size.fromHeight(1),
          child: Divider(height: 1),
        ),
      ),
      body: SafeArea(
        child: SingleChildScrollView(
          padding: const EdgeInsets.all(16),
          child: WidgetLayoutEditorCard(
            board: _board,
            panelWidth: p.panelWidth,
            panelHeight: p.panelHeight,
            metrics: p.metrics,
            itemPreviews: itemPreviews,
            isRefreshing: isRefreshing,
            onBoardChanged: _commitDraft,
            onItemResized: p.onItemResized,
            onAddWidget: p.onAddWidget,
            onAddNotification: p.onAddNotification,
            onRefreshPreviews: p.onRefreshPreviews,
            onSendLayout: _send,
            autoRuleEnabled: autoRuleEnabled,
            onToggleAutoRule: p.onToggleAutoRule,
          ),
        ),
      ),
    );
  }
}

/// Subtle grid lines and intersection dots drawn behind the widget layout board.
class LauncherGridPainter extends CustomPainter {
  const LauncherGridPainter({required this.columns, required this.rows});

  final int columns;
  final int rows;

  @override
  void paint(Canvas canvas, Size size) {
    final linePaint = Paint()
      ..color = const Color(0x16000000)
      ..strokeWidth = 0.75;
    final dotPaint = Paint()..color = const Color(0x28000000);

    for (int i = 1; i < columns; i++) {
      final dx = size.width * (i / columns);
      canvas.drawLine(Offset(dx, 0), Offset(dx, size.height), linePaint);
    }
    for (int j = 1; j < rows; j++) {
      final dy = size.height * (j / rows);
      canvas.drawLine(Offset(0, dy), Offset(size.width, dy), linePaint);
    }
    for (int i = 1; i < columns; i++) {
      for (int j = 1; j < rows; j++) {
        canvas.drawCircle(
          Offset(size.width * (i / columns), size.height * (j / rows)),
          1.6,
          dotPaint,
        );
      }
    }
  }

  @override
  bool shouldRepaint(covariant LauncherGridPainter oldDelegate) =>
      oldDelegate.columns != columns || oldDelegate.rows != rows;
}
