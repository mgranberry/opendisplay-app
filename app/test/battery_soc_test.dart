// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/battery/battery_soc.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/widgets/display_studio_card.dart';

import 'support/rust_mirror_store_test_helper.dart';

void main() {
  setUpAll(ensureTestRustLib);

  test(
    'estimateBatteryPercent matches od-proto curves for all 5 chemistries',
    () {
      // LiIon (1) and unknown/unset default to LiIon.
      expect(
        estimateBatteryPercent(
          batteryMv: 3790,
          capacityEstimatorWire: CapacityEstimatorWire.liIon,
        ),
        50,
      );
      expect(estimateBatteryPercent(batteryMv: 3790), 50);
      expect(
        estimateBatteryPercent(batteryMv: 3790, capacityEstimatorWire: 0),
        50,
      );

      // Lifepo4 (2): 3.27 V is 50%, 3.15 V is still healthy (>10%).
      expect(
        estimateBatteryPercent(
          batteryMv: 3270,
          capacityEstimatorWire: CapacityEstimatorWire.lifepo4,
        ),
        50,
      );

      // Supercap (3): 3.75 V is 50%.
      expect(
        estimateBatteryPercent(
          batteryMv: 3750,
          capacityEstimatorWire: CapacityEstimatorWire.supercap,
        ),
        50,
      );

      // LithiumPrimary (4): 3.0 V is 100%, 2.8 V is 50%, 2.6 V is 0%.
      expect(
        estimateBatteryPercent(
          batteryMv: 3000,
          capacityEstimatorWire: CapacityEstimatorWire.lithiumPrimary,
        ),
        100,
      );
      expect(
        estimateBatteryPercent(
          batteryMv: 2800,
          capacityEstimatorWire: CapacityEstimatorWire.lithiumPrimary,
        ),
        50,
      );
      expect(
        estimateBatteryPercent(
          batteryMv: 2600,
          capacityEstimatorWire: CapacityEstimatorWire.lithiumPrimary,
        ),
        0,
      );

      // SeeedLiIon (5): 3.75 V is 50%, 4.15 V is 100%.
      expect(
        estimateBatteryPercent(
          batteryMv: 3750,
          capacityEstimatorWire: CapacityEstimatorWire.seeedLiIon,
        ),
        50,
      );
      expect(
        estimateBatteryPercent(
          batteryMv: 4150,
          capacityEstimatorWire: CapacityEstimatorWire.seeedLiIon,
        ),
        100,
      );
    },
  );

  test(
    'estimateBatteryPercent returns null for USB mode or missing/zero voltage',
    () {
      expect(estimateBatteryPercent(batteryMv: null), isNull);
      expect(estimateBatteryPercent(batteryMv: 0), isNull);
      expect(
        estimateBatteryPercent(
          batteryMv: 4100,
          capacityEstimatorWire: CapacityEstimatorWire.liIon,
          powerModeWire: PowerModeWire.usb,
        ),
        isNull,
      );
    },
  );

  test(
    'batteryMinSafeWriteMv exposes per-chemistry cutoffs and USB bypass',
    () {
      expect(
        batteryMinSafeWriteMv(
          capacityEstimatorWire: CapacityEstimatorWire.liIon,
          powerModeWire: PowerModeWire.battery,
        ),
        3350,
      );
      expect(
        batteryMinSafeWriteMv(
          capacityEstimatorWire: CapacityEstimatorWire.lifepo4,
          powerModeWire: PowerModeWire.battery,
        ),
        2750,
      );
      expect(
        batteryMinSafeWriteMv(
          capacityEstimatorWire: CapacityEstimatorWire.lithiumPrimary,
          powerModeWire: PowerModeWire.battery,
        ),
        2620,
      );
      expect(
        batteryMinSafeWriteMv(
          capacityEstimatorWire: CapacityEstimatorWire.liIon,
          powerModeWire: PowerModeWire.usb,
        ),
        0,
      );
    },
  );

  testWidgets(
    'DisplayStudioCard displays chemistry-aware % + mV and USB indicator',
    (tester) async {
      Widget buildCard({
        required int? batteryMv,
        int? capacityEstimatorWire,
        int? powerModeWire,
        bool usbPowered = false,
      }) {
        return MaterialApp(
          home: Scaffold(
            body: SingleChildScrollView(
              padding: const EdgeInsets.all(16),
              child: DisplayStudioCard(
                tag: frb_ble.DiscoveredDisplay(
                  deviceKey: 'AA:BB:CC:DD:EE:FF',
                  scanGeneration: BigInt.one,
                  localName: 'Shelf Tag',
                  rssi: -55,
                  hasMsd: true,
                  batteryMv: batteryMv,
                  temperatureC: 22,
                ),
                isSelected: false,
                isClaimed: true,
                isProbing: false,
                isUploadingThis: false,
                anyUploading: false,
                capacityEstimatorWire: capacityEstimatorWire,
                powerModeWire: powerModeWire,
                usbPowered: usbPowered,
                onSelect: () {},
                onClaim: () {},
                onIgnore: () {},
                onPickPhoto: () {},
                onRotate: () {},
                onToggleFitMode: () {},
                onToggleAutoContrast: (_) {},
                onAlgorithmChanged: (_) {},
                onDriveModeChanged: (_) {},
                onPrevPhoto: () {},
                onNextPhoto: () {},
                onSend: () {},
                onCancelUpload: () {},
                onDismissReport: () {},
              ),
            ),
          ),
        );
      }

      // LithiumPrimary (CR2450) at 2800 mV -> compact 50% + battery_3_bar icon, mV in tooltip.
      await tester.pumpWidget(
        buildCard(
          batteryMv: 2800,
          capacityEstimatorWire: CapacityEstimatorWire.lithiumPrimary,
        ),
      );
      expect(
        find.byKey(const ValueKey('display_battery_pill')),
        findsOneWidget,
      );
      expect(find.text('50%'), findsOneWidget);
      expect(find.byIcon(Icons.battery_3_bar), findsOneWidget);
      expect(find.byTooltip('50% (2800mV)'), findsOneWidget);

      // Lifepo4 at 3270 mV -> compact 50% + mV in tooltip.
      await tester.pumpWidget(
        buildCard(
          batteryMv: 3270,
          capacityEstimatorWire: CapacityEstimatorWire.lifepo4,
        ),
      );
      expect(find.text('50%'), findsOneWidget);
      expect(find.byTooltip('50% (3270mV)'), findsOneWidget);

      // Active USB power shows compact USB icon + label, mV in tooltip.
      await tester.pumpWidget(
        buildCard(
          batteryMv: 4120,
          capacityEstimatorWire: CapacityEstimatorWire.liIon,
          usbPowered: true,
        ),
      );
      expect(
        find.byKey(const ValueKey('display_battery_pill')),
        findsOneWidget,
      );
      expect(find.text('USB'), findsOneWidget);
      expect(find.byIcon(Icons.usb), findsOneWidget);
      expect(find.byTooltip('USB powered (4120mV)'), findsOneWidget);
    },
  );
}
