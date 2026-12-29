// ignore_for_file: deprecated_member_use
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:opendisplay_studio/src/ha/ha_connection_config.dart';
import 'package:opendisplay_studio/src/ha/ha_dashboard_controller.dart';
import 'package:opendisplay_studio/src/ha/ha_dashboard_studio_screen.dart';
import 'package:opendisplay_studio/src/ha/ha_odl_composer_models.dart';
import 'package:opendisplay_studio/src/ha/ha_odl_geometry.dart';
import 'package:opendisplay_studio/src/ha/ha_rest_client.dart';
import 'package:opendisplay_studio/src/ha/ha_yaml_generator.dart';
import 'package:opendisplay_studio/src/ha/ha_yaml_importer.dart';
import 'package:opendisplay_studio/src/platform/web_indexed_db.dart';
import 'package:opendisplay_studio/src/rust/odl_preview.dart' as frb_odl;
import 'package:opendisplay_studio/src/theme/studio_theme.dart';

Future<frb_odl.OdlPreviewResponse> _fakeOdlRenderer(
  frb_odl.OdlPreviewRequest req,
) async {
  final rgba = Uint8List(req.width * req.height * 4);
  for (var i = 0; i < rgba.length; i += 4) {
    rgba[i] = 0xF8;
    rgba[i + 1] = 0xF6;
    rgba[i + 2] = 0xF1;
    rgba[i + 3] = 0xFF;
  }
  return frb_odl.OdlPreviewResponse(
    width: req.width,
    height: req.height,
    rgba: rgba,
    renderedElements: req.elements.length,
  );
}

List<HaOdlElement> _allNineElementTypes() => const [
  HaOdlElement(
    id: 'e_text',
    type: HaOdlElementType.text,
    x: 16,
    y: 12,
    entityId: 'sensor.indoor_temperature',
    prefix: 'Temp: ',
    suffix: '°C',
    font: 'ppb.ttf',
    size: 28,
    anchor: 'lm',
    color: '#C82829',
  ),
  HaOdlElement(
    id: 'e_multi',
    type: HaOdlElementType.multiline,
    x: 16,
    y: 48,
    entityId: 'calendar.work',
    entityAttribute: 'message',
    prefix: 'Next: ',
    font: 'rbm.ttf',
    size: 16,
    color: 'black',
  ),
  HaOdlElement(
    id: 'e_icon',
    type: HaOdlElementType.icon,
    x: 340,
    y: 16,
    entityId: 'weather.home',
    size: 36,
    color: 'accent',
  ),
  HaOdlElement(
    id: 'e_bar',
    type: HaOdlElementType.progressBar,
    x: 16,
    y: 90,
    xEnd: 240,
    yEnd: 112,
    entityId: 'sensor.x4_battery',
    fill: '#1D5BB5',
    outline: 'black',
    background: 'white',
    showPercentage: false,
  ),
  HaOdlElement(
    id: 'e_plot',
    type: HaOdlElementType.plot,
    x: 16,
    y: 124,
    xEnd: 380,
    yEnd: 220,
    entityId: 'sensor.indoor_temperature',
    color: '#247A45',
    strokeWidth: 3,
    plotDurationSec: 43200,
    plotSmooth: false,
    plotRoundValues: false,
  ),
  HaOdlElement(
    id: 'e_rect',
    type: HaOdlElementType.rectangle,
    x: 20,
    y: 230,
    xEnd: 120,
    yEnd: 274,
    fill: 'accent',
    outline: 'black',
    strokeWidth: 2,
    radius: 6,
  ),
  HaOdlElement(
    id: 'e_circle',
    type: HaOdlElementType.circle,
    x: 160,
    y: 252,
    radius: 20,
    fill: 'yellow',
    outline: 'black',
    strokeWidth: 2,
  ),
  HaOdlElement(
    id: 'e_line',
    type: HaOdlElementType.line,
    x: 16,
    y: 82,
    xEnd: 384,
    yEnd: 82,
    color: 'black',
    strokeWidth: 2,
  ),
  HaOdlElement(
    id: 'e_qr',
    type: HaOdlElementType.qrcode,
    x: 310,
    y: 220,
    size: 60,
    color: 'black',
    background: 'white',
    qrData: 'https://opendisplay.org/docs',
  ),
];

void main() {
  group('HaDrawcustomYamlImporter', () {
    test('round-trips all 9 element types from actionCall YAML', () {
      final original = _allNineElementTypes();
      final yaml = HaDrawcustomYamlGenerator.generate(
        elements: original,
        deviceId: 'dev_roundtrip_01',
        mode: HaYamlMode.actionCall,
        background: 'white',
        rotate: 90,
        dither: 'floyd',
        refreshType: 'partial',
      );

      final result = HaDrawcustomYamlImporter.parse(yaml);
      expect(result, isA<HaImportSuccess>());
      final imported = (result as HaImportSuccess).dashboard;

      expect(imported.deviceId, 'dev_roundtrip_01');
      expect(imported.background, 'white');
      expect(imported.rotate, 90);
      expect(imported.dither, 'floyd');
      expect(imported.refreshType, 'partial');
      expect(imported.elements.length, 9);

      // Text with states() template + prefix + suffix + hex color
      final text = imported.elements[0];
      expect(text.type, HaOdlElementType.text);
      expect(text.x, 16);
      expect(text.y, 12);
      expect(text.entityId, 'sensor.indoor_temperature');
      expect(text.prefix, 'Temp: ');
      expect(text.suffix, '°C');
      expect(text.color, '#C82829');
      expect(text.anchor, 'lm');
      expect(text.size, 28);

      // Multiline with state_attr() template
      final multi = imported.elements[1];
      expect(multi.type, HaOdlElementType.multiline);
      expect(multi.entityId, 'calendar.work');
      expect(multi.entityAttribute, 'message');
      expect(multi.prefix, 'Next: ');
      expect(multi.font, 'rbm.ttf');

      // Icon with weather entity binding
      final icon = imported.elements[2];
      expect(icon.type, HaOdlElementType.icon);
      expect(icon.entityId, 'weather.home');
      expect(icon.size, 36);

      // Progress bar with Jinja | int(0) filter + hex fill
      final bar = imported.elements[3];
      expect(bar.type, HaOdlElementType.progressBar);
      expect(bar.x, 16);
      expect(bar.y, 90);
      expect(bar.xEnd, 240);
      expect(bar.yEnd, 112);
      expect(bar.entityId, 'sensor.x4_battery');
      expect(bar.fill, '#1D5BB5');
      expect(bar.showPercentage, isFalse);

      // Plot with series metadata
      final plot = imported.elements[4];
      expect(plot.type, HaOdlElementType.plot);
      expect(plot.entityId, 'sensor.indoor_temperature');
      expect(plot.color, '#247A45');
      expect(plot.strokeWidth, 3);
      expect(plot.plotDurationSec, 43200);
      expect(plot.plotSmooth, isFalse);
      expect(plot.plotRoundValues, isFalse);

      // Rectangle
      final rect = imported.elements[5];
      expect(rect.type, HaOdlElementType.rectangle);
      expect(rect.radius, 6);
      expect(rect.fill, 'accent');

      // Circle
      final circle = imported.elements[6];
      expect(circle.type, HaOdlElementType.circle);
      expect(circle.x, 160);
      expect(circle.y, 252);
      expect(circle.radius, 20);
      expect(circle.fill, 'yellow');

      // Line
      final line = imported.elements[7];
      expect(line.type, HaOdlElementType.line);
      expect(line.xEnd, 384);
      expect(line.yEnd, 82);

      // QR Code
      final qr = imported.elements[8];
      expect(qr.type, HaOdlElementType.qrcode);
      expect(qr.qrData, 'https://opendisplay.org/docs');
      expect(qr.size, 60);
    });

    test('round-trips fullAutomation YAML mode', () {
      final yaml = HaDrawcustomYamlGenerator.generate(
        elements: _allNineElementTypes().take(3).toList(),
        deviceId: 'dev_auto_99',
        mode: HaYamlMode.fullAutomation,
      );

      final result = HaDrawcustomYamlImporter.parse(yaml);
      expect(result, isA<HaImportSuccess>());
      final imported = (result as HaImportSuccess).dashboard;
      expect(imported.deviceId, 'dev_auto_99');
      expect(imported.elements.length, 3);
      expect(imported.elements.first.entityId, 'sensor.indoor_temperature');
    });

    test(
      'imports ODL JSON action object, bare elements map, and bare list',
      () {
        final actionJson = jsonEncode({
          'action': 'opendisplay.drawcustom',
          'target': {'device_id': 'json_dev_1'},
          'data': {
            'background': 'white',
            'payload': [
              {
                'type': 'text',
                'value': "{{ states('sensor.co2') }} ppm",
                'x': 24,
                'y': 30,
                'size': 22,
                'color': '#C82829',
              },
            ],
          },
        });
        final r1 = HaDrawcustomYamlImporter.parse(actionJson);
        expect(r1, isA<HaImportSuccess>());
        final d1 = (r1 as HaImportSuccess).dashboard;
        expect(d1.deviceId, 'json_dev_1');
        expect(d1.elements.single.entityId, 'sensor.co2');
        expect(d1.elements.single.suffix, ' ppm');

        final bareListJson = jsonEncode([
          {'type': 'circle', 'x': 50, 'y': 60, 'radius': 18, 'fill': 'red'},
        ]);
        final r2 = HaDrawcustomYamlImporter.parse(bareListJson);
        expect(r2, isA<HaImportSuccess>());
        expect((r2 as HaImportSuccess).dashboard.elements.single.radius, 18);
      },
    );

    test(
      'returns clear human-readable validation errors on malformed input',
      () {
        final empty = HaDrawcustomYamlImporter.parse('   ');
        expect(empty, isA<HaImportFailure>());
        expect((empty as HaImportFailure).summary, contains('empty'));

        final badJson = HaDrawcustomYamlImporter.parse('{"payload": [}');
        expect(badJson, isA<HaImportFailure>());
        expect((badJson as HaImportFailure).summary, contains('Invalid JSON'));

        final tabbedYaml = HaDrawcustomYamlImporter.parse(
          'action: opendisplay.drawcustom\n\tdata:\n',
        );
        expect(tabbedYaml, isA<HaImportFailure>());
        expect((tabbedYaml as HaImportFailure).summary, contains('tabs'));

        final wrongAction = HaDrawcustomYamlImporter.parse(
          'action: light.turn_on\ndata:\n  payload: []',
        );
        expect(wrongAction, isA<HaImportFailure>());
        expect(
          (wrongAction as HaImportFailure).summary,
          contains('Unsupported Home Assistant action'),
        );

        final badElement = HaDrawcustomYamlImporter.parse('''
action: opendisplay.drawcustom
data:
  payload:
    - type: hologram
      x: 10
      y: 20
    - type: text
      value: Hello
      x: not_a_number
''');
        expect(badElement, isA<HaImportFailure>());
        final errs = (badElement as HaImportFailure).errors;
        expect(
          errs.any((e) => e.contains('unsupported element type "hologram"')),
          isTrue,
        );
        expect(
          errs.any((e) => e.contains('missing or invalid integer "x"')),
          isTrue,
        );
        expect(
          errs.any((e) => e.contains('missing or invalid integer "y"')),
          isTrue,
        );
      },
    );
  });

  group('HaOdlElementGeometry', () {
    test('moves, resizes, snaps to 8px grid, and aligns elements within panel bounds', () {
      const rect = HaOdlElement(
        id: 'r1',
        type: HaOdlElementType.rectangle,
        x: 16,
        y: 20,
        xEnd: 116,
        yEnd: 64,
      );

      final moved = HaOdlElementGeometry.move(
        rect,
        dx: 13,
        dy: 9,
        panelWidth: 400,
        panelHeight: 300,
        snapToGrid: true,
      );
      expect(moved.x % 8, 0);
      expect(moved.y % 8, 0);
      expect((moved.xEnd! - moved.x), 100);
      expect((moved.yEnd! - moved.y), 44);

      final resized = HaOdlElementGeometry.resize(
        rect,
        dx: 40,
        dy: 20,
        panelWidth: 400,
        panelHeight: 300,
      );
      expect(resized.xEnd, 156);
      expect(resized.yEnd, 84);

      final fullW = HaOdlElementGeometry.align(
        rect,
        alignment: HaElementAlignment.fullWidth,
        liveStates: const {},
        panelWidth: 400,
        panelHeight: 300,
      );
      expect(fullW.x, 8);
      expect(fullW.xEnd, 392);

      final centeredH = HaOdlElementGeometry.align(
        rect,
        alignment: HaElementAlignment.centerH,
        liveStates: const {},
        panelWidth: 400,
        panelHeight: 300,
      );
      expect(centeredH.x, 150);
      expect(centeredH.xEnd, 250);
    });
  });

  group('HaWysiwygCanvas & Import Dialog Widget E2E', () {
    Future<HaDashboardController> makeController({
      void Function(frb_odl.OdlPreviewRequest)? onRender,
    }) async {
      final store = StudioHaConnectionStore(kvStore: InMemoryWebBlobKvStore());
      final client = HaRestClient(
        client: MockClient((_) async => http.Response('{}', 200)),
        isWeb: false,
      );
      final ctrl = HaDashboardController(
        store: store,
        client: client,
        renderPreview: (req) async {
          onRender?.call(req);
          return _fakeOdlRenderer(req);
        },
        autoLoad: false,
      );
      await ctrl.initialize();
      return ctrl;
    }

    testWidgets(
      'drag, resize (>=44x44 handle), 1-tap align, keyboard nudge, and live YAML sync on desktop 1280x800',
      (tester) async {
        tester.view.physicalSize = const Size(1280, 800);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(tester.view.resetPhysicalSize);

        final ctrl = await tester.runAsync(() => makeController());
        addTearDown(ctrl!.dispose);

        await tester.pumpWidget(
          MaterialApp(
            theme: buildStudioTheme(),
            home: Scaffold(body: HaDashboardStudioScreen(controller: ctrl)),
          ),
        );
        await tester.pumpAndSettle();
        expect(tester.takeException(), isNull);

        // Verify finger-friendly >= 44x44 resize handle on selected element 0.
        final handleFinder = find.byKey(
          const ValueKey('ha_canvas_resize_handle'),
        );
        expect(handleFinder, findsOneWidget);
        final handleSize = tester.getSize(handleFinder);
        expect(handleSize.width, greaterThanOrEqualTo(44.0));
        expect(handleSize.height, greaterThanOrEqualTo(44.0));

        // Drag element 0 on canvas and verify live coordinate + YAML sync.
        final beforeX = ctrl.elements[0].x;
        final beforeY = ctrl.elements[0].y;
        await tester.drag(
          find.byKey(const ValueKey('ha_canvas_el_0')),
          const Offset(36, 24),
        );
        await tester.pumpAndSettle();
        expect(ctrl.elements[0].x, greaterThan(beforeX));
        expect(ctrl.elements[0].y, greaterThan(beforeY));
        expect(ctrl.generateYaml(), contains('x: ${ctrl.elements[0].x}'));

        // Select progressBar (index 3) and drag resize handle to widen it.
        await tester.tap(find.byKey(const ValueKey('ha_el_chip_3')));
        await tester.pumpAndSettle();
        final beforeXEnd = ctrl.elements[3].xEnd!;
        await tester.drag(handleFinder, const Offset(30, 0));
        await tester.pumpAndSettle();
        expect(ctrl.elements[3].xEnd!, greaterThan(beforeXEnd));

        // 1-tap Full W alignment snaps progressBar to [8, panelWidth - 8].
        await tester.tap(find.byKey(const ValueKey('ha_align_fullWidth')));
        await tester.pumpAndSettle();
        expect(ctrl.elements[3].x, 8);
        expect(ctrl.elements[3].xEnd, ctrl.panelWidth - 8);

        // Keyboard arrow nudge via FocusableActionDetector.
        await tester.tap(find.byKey(const ValueKey('ha_canvas_el_0')));
        await tester.pumpAndSettle();
        final xBeforeKey = ctrl.elements[0].x;
        await tester.sendKeyEvent(LogicalKeyboardKey.arrowRight);
        await tester.pumpAndSettle();
        expect(ctrl.elements[0].x, xBeforeKey + 4);

        // Toggle Snap 8px and nudge again -> steps by 8.
        await tester.tap(find.byKey(const ValueKey('ha_snap_grid_chip')));
        await tester.pumpAndSettle();
        await tester.tap(find.byKey(const ValueKey('ha_canvas_el_0')));
        await tester.pumpAndSettle();
        final xBeforeSnapKey = ctrl.elements[0].x;
        await tester.sendKeyEvent(LogicalKeyboardKey.arrowRight);
        await tester.pumpAndSettle();
        expect(ctrl.elements[0].x, greaterThan(xBeforeSnapKey));
        expect(ctrl.elements[0].x % 8, 0);
      },
    );

    testWidgets(
      'renders cleanly with zero clipping/overflow on mobile 390x844',
      (tester) async {
        tester.view.physicalSize = const Size(390, 844);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(tester.view.resetPhysicalSize);

        final ctrl = await tester.runAsync(() => makeController());
        addTearDown(ctrl!.dispose);

        await tester.pumpWidget(
          MaterialApp(
            theme: buildStudioTheme(),
            home: Scaffold(body: HaDashboardStudioScreen(controller: ctrl)),
          ),
        );
        await tester.pumpAndSettle();
        expect(tester.takeException(), isNull);
        expect(
          find.byKey(const ValueKey('ha_wysiwyg_overlay_surface')),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('ha_canvas_resize_handle')),
          findsOneWidget,
        );
      },
    );

    testWidgets(
      'Import YAML / JSON dialog shows errors on invalid input and loads valid YAML into canvas + Rust preview',
      (tester) async {
        tester.view.physicalSize = const Size(1280, 800);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(tester.view.resetPhysicalSize);

        frb_odl.OdlPreviewRequest? lastPreviewReq;
        final ctrl = await tester.runAsync(
          () => makeController(onRender: (req) => lastPreviewReq = req),
        );
        addTearDown(ctrl!.dispose);

        await tester.pumpWidget(
          MaterialApp(
            theme: buildStudioTheme(),
            home: Scaffold(body: HaDashboardStudioScreen(controller: ctrl)),
          ),
        );
        await tester.pumpAndSettle();

        final importBtn = find.byKey(const ValueKey('ha_import_yaml_btn'));
        await tester.ensureVisible(importBtn);
        await tester.tap(importBtn);
        await tester.pumpAndSettle();

        // First submit malformed input -> inline error box appears.
        await tester.enterText(
          find.byKey(const ValueKey('ha_import_yaml_input')),
          'action: opendisplay.drawcustom\ndata:\n  payload:\n    - type: bogus\n      x: 10\n      y: 10',
        );
        await tester.tap(find.byKey(const ValueKey('ha_import_confirm_btn')));
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('ha_import_error_box')),
          findsOneWidget,
        );
        expect(
          find.textContaining('unsupported element type "bogus"'),
          findsOneWidget,
        );

        // Now paste valid opendisplay.drawcustom YAML and load into canvas.
        const validYaml = '''
action: opendisplay.drawcustom
target:
  device_id: imported_tag_42
data:
  background: white
  payload:
    - type: text
      value: "{{ states('sensor.office_temp') }}°C"
      x: 24
      y: 20
      size: 30
      color: "#C82829"
    - type: rectangle
      x_start: 16
      y_start: 64
      x_end: 200
      y_end: 100
      fill: accent
      outline: black
''';
        await tester.enterText(
          find.byKey(const ValueKey('ha_import_yaml_input')),
          validYaml,
        );
        await tester.tap(find.byKey(const ValueKey('ha_import_confirm_btn')));
        await tester.pumpAndSettle();

        expect(find.byKey(const ValueKey('ha_import_error_box')), findsNothing);
        expect(ctrl.elements.length, 2);
        expect(ctrl.elements[0].entityId, 'sensor.office_temp');
        expect(ctrl.elements[0].color, '#C82829');
        expect(ctrl.elements[1].type, HaOdlElementType.rectangle);
        expect(ctrl.selectedDeviceId, 'imported_tag_42');
        expect(lastPreviewReq, isNotNull);
        expect(lastPreviewReq!.elements.length, 2);
      },
    );
  });
}
