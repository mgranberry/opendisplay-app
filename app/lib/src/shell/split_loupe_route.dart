// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import '../widgets/dither_loupe_controller.dart';
import '../widgets/split_curtain_dither_loupe.dart';
import '../widgets/studio_primitives.dart';

/// Route hosting the full-screen [SplitCurtainDitherLoupe] editor.
class SplitLoupeRoute extends StatefulWidget {
  const SplitLoupeRoute({
    super.key,
    required this.encodedBytes,
    required this.panelWidth,
    required this.panelHeight,
    required this.colorSchemeWire,
    required this.initialParams,
    required this.onParamsChanged,
    required this.canSend,
    required this.onSend,
  });

  final Uint8List encodedBytes;
  final int panelWidth;
  final int panelHeight;
  final int colorSchemeWire;
  final DitherLoupeParams initialParams;
  final ValueChanged<DitherLoupeParams> onParamsChanged;
  final bool canSend;
  final Future<bool> Function() onSend;

  @override
  State<SplitLoupeRoute> createState() => _SplitLoupeRouteState();
}

class _SplitLoupeRouteState extends State<SplitLoupeRoute> {
  late final DitherLoupeController _loupe;
  bool _sending = false;

  @override
  void initState() {
    super.initState();
    _loupe = DitherLoupeController(
      panelWidth: widget.panelWidth,
      panelHeight: widget.panelHeight,
      colorSchemeWire: widget.colorSchemeWire,
      initialParams: widget.initialParams,
      debounce: const Duration(milliseconds: 24),
      onParamsChanged: widget.onParamsChanged,
    );
    unawaited(_loupe.setEncodedSource(widget.encodedBytes));
  }

  @override
  void dispose() {
    _loupe.dispose();
    super.dispose();
  }

  Future<void> _handleSend() async {
    if (_sending || !widget.canSend) return;
    setState(() => _sending = true);
    try {
      final ok = await widget.onSend();
      if (mounted && ok) Navigator.of(context).pop();
    } finally {
      if (mounted) setState(() => _sending = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      key: const ValueKey('split_loupe_screen'),
      backgroundColor: StudioColors.canvas,
      appBar: AppBar(title: const Text('Split-Curtain Dither Loupe')),
      body: SingleChildScrollView(
        padding: const EdgeInsets.all(16),
        child: SplitCurtainDitherLoupe(
          controller: _loupe,
          footerAction: StudioPrimaryButton(
            label: _sending ? 'Sending…' : 'Send to Display',
            icon: Icons.send_rounded,
            busy: _sending,
            onPressed: (!widget.canSend || _sending)
                ? null
                : () => unawaited(_handleSend()),
          ),
        ),
      ),
    );
  }
}
