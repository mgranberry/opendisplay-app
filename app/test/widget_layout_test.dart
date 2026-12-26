// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/android/widget_layout_composer.dart';
import 'package:opendisplay_studio/src/widgets/widget_layout_editor.dart';

class _InMemoryLayoutPersistence implements WidgetLayoutPersistence {
  String? stored;

  @override
  Future<String?> loadJson() async => stored;

  @override
  Future<void> saveJson(String json) async {
    stored = json;
  }
}

Future<Uint8List> _solidPng(int w, int h, Color color) async {
  final recorder = ui.PictureRecorder();
  final canvas = Canvas(recorder);
  canvas.drawRect(
    Rect.fromLTWH(0, 0, w.toDouble(), h.toDouble()),
    Paint()..color = color,
  );
  final pic = recorder.endRecording();
  final img = await pic.toImage(w, h);
  final bytes = await img.toByteData(format: ui.ImageByteFormat.png);
  img.dispose();
  pic.dispose();
  return bytes!.buffer.asUint8List();
}

void main() {
  test('WidgetLayoutItem clamps move, resize, and pixelRect bounds', () {
    const item = WidgetLayoutItem(
      id: 'w1',
      kind: LayoutItemKind.widget,
      sourceId: '7',
      label: 'Clock',
      x: 0.1,
      y: 0.2,
      w: 0.5,
      h: 0.4,
    );

    final movedFar = item.moveBy(10.0, -10.0);
    expect(movedFar.x, closeTo(0.5, 1e-6));
    expect(movedFar.y, closeTo(0.0, 1e-6));

    final shrunk = item.resizeBy(-1.0, -1.0);
    expect(shrunk.w, closeTo(WidgetLayoutItem.minWidth, 1e-6));
    expect(shrunk.h, closeTo(WidgetLayoutItem.minHeight, 1e-6));

    final expanded = item.resizeBy(2.0, 2.0);
    expect(expanded.w, closeTo(0.9, 1e-6));
    expect(expanded.h, closeTo(0.8, 1e-6));

    final px = item.pixelRect(800, 480);
    expect(px.left, 80);
    expect(px.top, 96);
    expect(px.width, 400);
    expect(px.height, 192);

    // Regression: floating-point edge at (1,1) with min size must never throw.
    final edgeItem = const WidgetLayoutItem(
      id: 'edge',
      kind: LayoutItemKind.widget,
      sourceId: '8',
      label: 'Edge',
      x: 1.0,
      y: 1.0,
      w: WidgetLayoutItem.minWidth,
      h: WidgetLayoutItem.minHeight,
    ).normalized();
    final edgeResized = edgeItem.resizeBy(0.1, 0.1);
    expect(edgeResized.w, greaterThanOrEqualTo(WidgetLayoutItem.minWidth));
    expect(edgeResized.h, greaterThanOrEqualTo(WidgetLayoutItem.minHeight));
  });

  test('WidgetLayoutBoard z-order and WidgetLayoutStore persistence', () async {
    final persistence = _InMemoryLayoutPersistence();
    final store = WidgetLayoutStore(persistence: persistence);
    await store.load();

    final a = const WidgetLayoutItem(
      id: 'a',
      kind: LayoutItemKind.widget,
      sourceId: '1',
      label: 'A',
      x: 0.0,
      y: 0.0,
      w: 0.5,
      h: 0.5,
    );
    final b = const WidgetLayoutItem(
      id: 'b',
      kind: LayoutItemKind.notification,
      sourceId: 'com.dexcom.g7',
      label: 'Dexcom',
      x: 0.4,
      y: 0.4,
      w: 0.6,
      h: 0.6,
    );
    var board = store.defaultBoard.upsertItem(a).upsertItem(b);
    expect(board.items.map((e) => e.id).toList(), ['a', 'b']);

    board = board.bringToFront('a');
    expect(board.items.map((e) => e.id).toList(), ['b', 'a']);

    board = board.sendToBack('a');
    expect(board.items.map((e) => e.id).toList(), ['a', 'b']);

    await store.saveBoard(board);
    final reloaded = WidgetLayoutStore(persistence: persistence);
    await reloaded.load();
    expect(reloaded.defaultBoard.items.length, 2);
    expect(reloaded.defaultBoard.items[1].sourceId, 'com.dexcom.g7');

    store.dispose();
    reloaded.dispose();
  });

  test('MirrorRule round-trips layout rule kind', () {
    final rule = MirrorRule(
      id: MirrorRule.layoutId('default'),
      kind: MirrorRuleKind.layout,
      sourceId: 'default',
      label: 'Dashboard Layout',
      targetDeviceKeys: const ['AA:BB:CC:DD:EE:01', 'AA:BB:CC:DD:EE:02'],
    );
    final parsed = MirrorRule.fromJson(rule.toJson());
    expect(parsed.kind, MirrorRuleKind.layout);
    expect(parsed.targetDeviceKeys.length, 2);
    expect(parsed.sourceId, 'default');
  });

  test('composeLayoutPng produces exact dimensions', () async {
    final redPng = await _solidPng(20, 20, const Color(0xFFFF0000));
    final board = WidgetLayoutBoard(
      id: 'default',
      name: 'Test',
      items: const [
        WidgetLayoutItem(
          id: 'w1',
          kind: LayoutItemKind.widget,
          sourceId: '1',
          label: 'Widget 1',
          x: 0.0,
          y: 0.0,
          w: 0.5,
          h: 1.0,
        ),
      ],
    );
    final out = await composeLayoutPng(
      board,
      width: 400,
      height: 300,
      itemPngs: {'w1': redPng},
    );
    expect(out.isNotEmpty, isTrue);
    final codec = await ui.instantiateImageCodec(out);
    final frame = await codec.getNextFrame();
    expect(frame.image.width, 400);
    expect(frame.image.height, 300);
    frame.image.dispose();
    codec.dispose();
  });

  testWidgets('WidgetLayoutEditorCard supports drag move and corner resize', (
    tester,
  ) async {
    var currentBoard = WidgetLayoutBoard(
      id: 'default',
      name: 'Test Board',
      items: const [
        WidgetLayoutItem(
          id: 'w1',
          kind: LayoutItemKind.widget,
          sourceId: '1',
          label: 'Calendar',
          x: 0.0,
          y: 0.0,
          w: 0.4,
          h: 0.4,
        ),
      ],
    );

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: StatefulBuilder(
            builder: (context, setState) => SingleChildScrollView(
              child: WidgetLayoutEditorCard(
                board: currentBoard,
                panelWidth: 800,
                panelHeight: 480,
                metrics: const DisplayMetricsSpec(
                  panelWidth: 800,
                  panelHeight: 480,
                  activeWidthMm: 163,
                  activeHeightMm: 98,
                  screenDiagonalTenthsInch: 75,
                ),
                itemPreviews: const {},
                autoRuleEnabled: false,
                onBoardChanged: (next) {
                  setState(() => currentBoard = next);
                },
                onAddWidget: () {},
                onAddNotification: () {},
                onRefreshPreviews: () {},
                onSendLayout: () {},
                onToggleAutoRule: (_) {},
              ),
            ),
          ),
        ),
      ),
    );

    expect(find.text('Calendar'), findsOneWidget);
    await tester.tap(find.text('Calendar'));
    await tester.pumpAndSettle();

    // Drag the resize handle smoothly across multiple launcher grid cells.
    final handleCenter = tester.getCenter(
      find.byKey(const ValueKey('resize-w1')),
    );
    final tile = find.byKey(const ValueKey('layout-item-w1'));
    final initialWidth = tester.widget<AnimatedPositioned>(tile).width!;
    final gesture = await tester.startGesture(handleCenter);
    for (int i = 0; i < 10; i++) {
      await gesture.moveBy(const Offset(24, 18));
      await tester.pump(const Duration(milliseconds: 16));
    }
    final liveTile = tester.widget<AnimatedPositioned>(
      find.byKey(const ValueKey('layout-item-w1')),
    );
    expect(liveTile.width!, greaterThan(initialWidth));
    expect(currentBoard.items.single.w, 0.4);
    await gesture.up();
    await tester.pumpAndSettle();
    expect(currentBoard.items.first.w, greaterThan(0.45));
    expect(currentBoard.items.first.h, greaterThan(0.45));

    // Tap preset chip to snap cleanly to Right ½.
    await tester.ensureVisible(find.text('Right ½'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Right ½'));
    await tester.pumpAndSettle();
    expect(currentBoard.items.first.x, closeTo(0.5, 1e-6));
    expect(currentBoard.items.first.w, closeTo(0.5, 1e-6));
    expect(currentBoard.items.first.h, closeTo(1.0, 1e-6));
  });

  test('DisplayMetricsSpec scales grid and density by physical tag size', () {
    const en04 = DisplayMetricsSpec(
      panelWidth: 800,
      panelHeight: 480,
      activeWidthMm: 163,
      activeHeightMm: 98,
      screenDiagonalTenthsInch: 75,
    );
    const x4 = DisplayMetricsSpec(
      panelWidth: 800,
      panelHeight: 480,
      activeWidthMm: 93,
      activeHeightMm: 56,
      screenDiagonalTenthsInch: 43,
    );
    expect(en04.gridColumns, 12);
    expect(en04.gridRows, 8);
    expect(x4.gridColumns, 7);
    expect(x4.gridRows, 5);
    expect(en04.gridColumns, greaterThan(x4.gridColumns));
    expect(en04.gridRows, greaterThan(x4.gridRows));
    expect(x4.effectiveDensity, greaterThan(en04.effectiveDensity));
    expect(en04.summaryLabel, contains('7.5″'));
    expect(x4.summaryLabel, contains('4.3″'));
  });

  testWidgets(
    'Full-screen Layout Stage blocks Send after a failed/conflicted commit and succeeds once resolved',
    (tester) async {
      await tester.binding.setSurfaceSize(const Size(900, 1200));
      addTearDown(() => tester.binding.setSurfaceSize(null));

      final initialBoard = WidgetLayoutBoard(
        id: 'default',
        name: 'Dashboard',
        generation: 2,
        items: const [
          WidgetLayoutItem(
            id: 'tile-1',
            kind: LayoutItemKind.widget,
            sourceId: '10',
            label: 'Clock',
            x: 0.0,
            y: 0.0,
            w: 0.5,
            h: 0.5,
          ),
        ],
      );

      var failNextCommit = true;
      final delayed = Completer<void>();
      var sendCalls = 0;
      final seenGenerations = <int>[];
      var serverGen = 2;

      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: SingleChildScrollView(
              child: WidgetLayoutEditorCard(
                board: initialBoard,
                panelWidth: 800,
                panelHeight: 480,
                itemPreviews: const {},
                onBoardChanged: (_) {},
                onCommitBoard: (draft) async {
                  seenGenerations.add(draft.generation);
                  if (failNextCommit) return null; // conflict/failure!
                  if (seenGenerations.length == 3) await delayed.future;
                  serverGen++;
                  return draft.copyWith(generation: serverGen);
                },
                onAddWidget: () {},
                onAddNotification: () {},
                onRefreshPreviews: () {},
                onSendLayout: () => sendCalls++,
                autoRuleEnabled: false,
                onToggleAutoRule: (_) {},
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      // Open full-screen Layout Stage.
      await tester.tap(find.byTooltip('Expand full-screen editor'));
      await tester.pumpAndSettle();
      expect(find.text('Layout Stage'), findsOneWidget);

      // Select tile and tap 'Full' preset -> commit fails (returns null).
      await tester.tap(find.text('Clock'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Full'));
      await tester.pumpAndSettle();
      expect(seenGenerations, [2]);

      // Tapping Send after a failed commit MUST NOT call onSendLayout or pop!
      await tester.tap(find.text('Send'));
      await tester.pumpAndSettle();
      expect(sendCalls, 0);
      expect(find.text('Layout Stage'), findsOneWidget);

      final preview = find.text('Preview & Send');
      await tester.ensureVisible(preview);
      await tester.pumpAndSettle();
      await tester.tap(preview);
      await tester.pumpAndSettle();
      expect(sendCalls, 0);
      expect(find.text('Layout Stage'), findsOneWidget);
      await tester.ensureVisible(find.text('Left ½'));
      await tester.pumpAndSettle();

      // Subsequent successful commits advance generation cleanly and re-enable Send.
      failNextCommit = false;
      await tester.tap(find.text('Left ½'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Right ½'));
      await tester.pumpAndSettle();
      expect(seenGenerations, [2, 2, 3]);

      await tester.ensureVisible(preview);
      await tester.pumpAndSettle();
      await tester.tap(preview);
      await tester.pump();
      expect(sendCalls, 0);
      await tester.tap(find.text('Send'));
      delayed.complete();
      await tester.pumpAndSettle();
      expect(sendCalls, 1);
    },
  );

  test(
    'composeLayoutPng alpha-blends transparent top tile without erasing underlying tile',
    () async {
      // Bottom tile: solid black 64x64.
      final recBottom = ui.PictureRecorder();
      final cBottom = ui.Canvas(recBottom);
      cBottom.drawRect(
        const ui.Rect.fromLTWH(0, 0, 64, 64),
        ui.Paint()..color = const ui.Color(0xFF000000),
      );
      final imgBottom = await recBottom.endRecording().toImage(64, 64);
      final bottomPng = (await imgBottom.toByteData(
        format: ui.ImageByteFormat.png,
      ))!.buffer.asUint8List();
      imgBottom.dispose();

      // Top tile: fully transparent 64x64 with only a small red dot in corner (0..8, 0..8).
      final recTop = ui.PictureRecorder();
      final cTop = ui.Canvas(recTop);
      cTop.drawRect(
        const ui.Rect.fromLTWH(0, 0, 8, 8),
        ui.Paint()..color = const ui.Color(0xFFFF0000),
      );
      final imgTop = await recTop.endRecording().toImage(64, 64);
      final topPng = (await imgTop.toByteData(
        format: ui.ImageByteFormat.png,
      ))!.buffer.asUint8List();
      imgTop.dispose();

      final board = WidgetLayoutBoard(
        id: 'alpha-test',
        name: 'Alpha Test',
        items: const [
          WidgetLayoutItem(
            id: 'bottom',
            kind: LayoutItemKind.widget,
            sourceId: '1',
            label: 'Bottom',
            x: 0,
            y: 0,
            w: 1,
            h: 1,
          ),
          WidgetLayoutItem(
            id: 'top',
            kind: LayoutItemKind.widget,
            sourceId: '2',
            label: 'Top',
            x: 0,
            y: 0,
            w: 1,
            h: 1,
          ),
        ],
      );

      final composed = await composeLayoutPng(
        board,
        width: 64,
        height: 64,
        itemPngs: {'bottom': bottomPng, 'top': topPng},
      );
      final codec = await ui.instantiateImageCodec(composed);
      final frame = await codec.getNextFrame();
      final rgba = (await frame.image.toByteData(
        format: ui.ImageByteFormat.rawRgba,
      ))!.buffer.asUint8List();
      frame.image.dispose();
      codec.dispose();

      // Pixel (4, 4) should be red from top tile.
      final redIdx = (4 * 64 + 4) * 4;
      expect(rgba[redIdx], 255);
      expect(rgba[redIdx + 1], 0);
      expect(rgba[redIdx + 2], 0);
      expect(rgba[redIdx + 3], 255);

      // Pixel (32, 32) is transparent in top tile -> MUST show black from bottom tile, NOT white!
      final midIdx = (32 * 64 + 32) * 4;
      expect(rgba[midIdx], 0);
      expect(rgba[midIdx + 1], 0);
      expect(rgba[midIdx + 2], 0);
      expect(rgba[midIdx + 3], 255);
    },
  );

  test(
    'WidgetLayoutEditorController initializes draft on edge resize, snaps on finish, and ignores post-dispose mutations',
    () {
      const item = WidgetLayoutItem(
        id: 'w1',
        kind: LayoutItemKind.widget,
        sourceId: '1',
        label: 'Clock',
        x: 0.2,
        y: 0.2,
        w: 0.4,
        h: 0.4,
      );
      final board = WidgetLayoutBoard(id: 'b', name: 'B', items: const [item]);
      const metrics = DisplayMetricsSpec(
        panelWidth: 800,
        panelHeight: 480,
        activeWidthMm: 163,
        activeHeightMm: 98,
        screenDiagonalTenthsInch: 75,
      );

      final ctrl = WidgetLayoutEditorController();
      var notifyCount = 0;
      ctrl.addListener(() => notifyCount++);

      // Edge resize initializes draft immediately on beginResize.
      ctrl.beginResize(board, item);
      expect(ctrl.activeItemId, 'w1');
      expect(ctrl.selectedItemId, 'w1');
      ctrl.updateResize(
        board,
        item,
        WidgetLayoutResizeEdge.left,
        -0.1,
        0.0,
        metrics,
      );
      final draft = ctrl.itemById(board, 'w1')!;
      expect(draft.x, closeTo(0.1, 1e-6));
      expect(draft.w, closeTo(0.5, 1e-6));

      final snapped = ctrl.finishGesture(board, item, metrics)!;
      expect(ctrl.activeItemId, isNull);
      expect(snapped.w, greaterThan(0.4));

      // External board deletion clears active/selected state and finishGesture
      // returns null without resurrecting the deleted item.
      ctrl.beginDrag(item);
      final emptyBoard = WidgetLayoutBoard(id: 'b', name: 'B', items: const []);
      ctrl.syncWithBoard(emptyBoard);
      expect(ctrl.selectedItemId, isNull);
      expect(ctrl.activeItemId, isNull);
      expect(ctrl.itemById(emptyBoard, 'w1'), isNull);
      expect(ctrl.finishGesture(emptyBoard, item, metrics), isNull);

      // Post-dispose calls must be safe no-ops with zero notifications.
      final beforeDispose = notifyCount;
      ctrl.dispose();
      ctrl.cycleGridPreset();
      ctrl.setSnapToGrid(false);
      ctrl.beginDrag(item);
      expect(notifyCount, beforeDispose);
    },
  );
}
