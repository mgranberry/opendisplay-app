// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../ble/universal_ble_adapter.dart';
import '../fleet/fleet_controller.dart';
import 'display_screen_widgets.dart';
import 'fleet_screen.dart';

/// Tag Manager screen — delegates to the responsive `OD-50` [FleetScreen] while
/// keeping zero Android imports and preserving the existing navigation contract.
class TagsScreen extends StatelessWidget {
  const TagsScreen({
    super.key,
    required this.ble,
    required this.cardCallbacks,
    required this.searchQuery,
    required this.onSearchChanged,
    required this.showInlineSearch,
    this.fleetController,
    this.onSendPhotoToDisplay,
  });

  final BleBridgeController ble;
  final DisplayCardViewCallbacks cardCallbacks;
  final String searchQuery;
  final ValueChanged<String> onSearchChanged;
  final bool showInlineSearch;
  final FleetController? fleetController;
  final ValueChanged<String>? onSendPhotoToDisplay;

  @override
  Widget build(BuildContext context) {
    return FleetScreen(
      ble: ble,
      cardCallbacks: cardCallbacks,
      searchQuery: searchQuery,
      onSearchChanged: onSearchChanged,
      showInlineSearch: showInlineSearch,
      fleetController: fleetController,
      onSendPhotoToDisplay: onSendPhotoToDisplay,
    );
  }
}
