// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'notification_mirror_bridge.dart';
import 'widget_mirror_bridge.dart';

/// Opens a searchable modal bottom sheet listing installed Android widget
/// providers. Returns the chosen provider name, `''` to fall back to the
/// system picker, or `null` if cancelled.
Future<String?> showAndroidWidgetPickerSheet({
  required BuildContext context,
  required List<InstalledWidgetProvider> providers,
}) {
  return showModalBottomSheet<String?>(
    context: context,
    isScrollControlled: true,
    builder: (ctx) => AndroidWidgetPickerSheet(providers: providers),
  );
}

/// Searchable bottom sheet for selecting an installed Android widget provider.
class AndroidWidgetPickerSheet extends StatefulWidget {
  const AndroidWidgetPickerSheet({super.key, required this.providers});

  final List<InstalledWidgetProvider> providers;

  @override
  State<AndroidWidgetPickerSheet> createState() =>
      _AndroidWidgetPickerSheetState();
}

class _AndroidWidgetPickerSheetState extends State<AndroidWidgetPickerSheet> {
  String _query = '';

  List<InstalledWidgetProvider> get _filteredProviders {
    final needle = _query.trim().toLowerCase();
    if (needle.isEmpty) return widget.providers;
    return widget.providers
        .where(
          (p) =>
              p.label.toLowerCase().contains(needle) ||
              p.packageName.toLowerCase().contains(needle),
        )
        .toList(growable: false);
  }

  @override
  Widget build(BuildContext context) {
    final filtered = _filteredProviders;
    final bottomInset = MediaQuery.viewInsetsOf(context).bottom;
    final maxHeight = (MediaQuery.sizeOf(context).height - bottomInset - 16)
        .clamp(120.0, 460.0);

    return SafeArea(
      child: Padding(
        padding: EdgeInsets.only(bottom: bottomInset),
        child: ConstrainedBox(
          constraints: BoxConstraints(maxHeight: maxHeight),
          child: SingleChildScrollView(
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                _PickerHeader(
                  onSystemPicker: () => Navigator.of(context).pop(''),
                ),
                Padding(
                  padding: const EdgeInsets.fromLTRB(16, 0, 16, 8),
                  child: TextField(
                    decoration: const InputDecoration(
                      hintText: 'Search widgets or apps…',
                      prefixIcon: Icon(Icons.search, size: 20),
                      isDense: true,
                      border: OutlineInputBorder(),
                    ),
                    onChanged: (v) => setState(() => _query = v),
                  ),
                ),
                const Divider(height: 1),
                if (filtered.isEmpty)
                  const Padding(
                    padding: EdgeInsets.all(24),
                    child: Center(
                      child: Text(
                        'No matching widgets found',
                        style: TextStyle(color: StudioColors.mutedInk),
                      ),
                    ),
                  )
                else
                  _ProviderList(
                    providers: filtered,
                    onSelect: (provider) => Navigator.of(context).pop(provider),
                  ),
              ],
            ),
          ),
        ),
      ),
    );
  }
}

class _PickerHeader extends StatelessWidget {
  const _PickerHeader({required this.onSystemPicker});

  final VoidCallback onSystemPicker;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.fromLTRB(16, 12, 16, 6),
      child: Row(
        children: [
          const Expanded(
            child: Text(
              'Choose Android Widget',
              style: TextStyle(fontSize: 16, fontWeight: FontWeight.w700),
            ),
          ),
          TextButton(
            onPressed: onSystemPicker,
            child: const Text('System picker'),
          ),
        ],
      ),
    );
  }
}

class _ProviderList extends StatelessWidget {
  const _ProviderList({required this.providers, required this.onSelect});

  final List<InstalledWidgetProvider> providers;
  final ValueChanged<String> onSelect;

  @override
  Widget build(BuildContext context) {
    return ListView.separated(
      shrinkWrap: true,
      physics: const NeverScrollableScrollPhysics(),
      itemCount: providers.length,
      separatorBuilder: (_, _) => const Divider(height: 1),
      itemBuilder: (_, index) {
        final p = providers[index];
        return ListTile(
          leading: const Icon(
            Icons.widgets_outlined,
            color: StudioColors.terracotta,
          ),
          title: Text(p.label),
          subtitle: Text(
            '${p.packageName} · ${p.minWidth}×${p.minHeight} dp',
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
          ),
          onTap: () => onSelect(p.provider),
        );
      },
    );
  }
}

/// Shows a dialog to pick an already-bound Android widget to add to the layout,
/// or invoke [onBindAnother] to bind a new widget.
Future<BoundAndroidWidget?> showAddWidgetToLayoutDialog({
  required BuildContext context,
  required List<BoundAndroidWidget> boundWidgets,
  required VoidCallback onBindAnother,
}) {
  return showDialog<BoundAndroidWidget>(
    context: context,
    builder: (ctx) => SimpleDialog(
      title: const Text('Add Widget to Layout'),
      children: [
        for (final w in boundWidgets)
          SimpleDialogOption(
            onPressed: () => Navigator.of(ctx).pop(w),
            child: Text(w.label),
          ),
        SimpleDialogOption(
          onPressed: () {
            Navigator.of(ctx).pop();
            onBindAnother();
          },
          child: const Text(
            '+ Bind another Android widget…',
            style: TextStyle(color: StudioColors.terracotta),
          ),
        ),
      ],
    ),
  );
}

/// Shows a dialog to pick a captured notification to place on the layout board.
Future<CapturedNotification?> showAddNotificationToLayoutDialog({
  required BuildContext context,
  required List<CapturedNotification> notifications,
}) {
  return showDialog<CapturedNotification>(
    context: context,
    builder: (ctx) => SimpleDialog(
      title: const Text('Add Notification to Layout'),
      children: [
        for (final n in notifications)
          SimpleDialogOption(
            onPressed: () => Navigator.of(ctx).pop(n),
            child: Text(
              n.title.isNotEmpty ? '${n.appLabel}: ${n.title}' : n.appLabel,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
            ),
          ),
      ],
    ),
  );
}
