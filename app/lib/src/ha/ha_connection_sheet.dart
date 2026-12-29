// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../theme/studio_theme.dart';
import 'ha_connection_config.dart';
import 'ha_dashboard_controller.dart';
import 'ha_rest_client.dart';
import 'ha_web_origin.dart';

/// Inline Web CORS helper card displaying a 1-tap copyable `configuration.yaml`
/// snippet whenever browser fetch fails due to CORS or mixed-content rules.
class HaCorsHelperCard extends StatelessWidget {
  const HaCorsHelperCard({
    super.key,
    required this.message,
    required this.snippet,
  });

  final String message;
  final String snippet;

  @override
  Widget build(BuildContext context) {
    return Container(
      key: const ValueKey('ha_cors_helper_card'),
      padding: const EdgeInsets.all(12),
      decoration: BoxDecoration(
        color: StudioColors.terracottaSoft,
        borderRadius: BorderRadius.circular(StudioRadii.control),
        border: Border.all(color: StudioColors.terracotta),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              const Icon(
                Icons.warning_amber_rounded,
                size: 18,
                color: StudioColors.terracotta,
              ),
              const SizedBox(width: 8),
              const Expanded(
                child: Text(
                  'Home Assistant CORS / Browser Access',
                  style: TextStyle(
                    fontWeight: FontWeight.w700,
                    fontSize: 13,
                    color: StudioColors.charcoal,
                  ),
                ),
              ),
              TextButton.icon(
                key: const ValueKey('ha_copy_cors_snippet_btn'),
                onPressed: () {
                  Clipboard.setData(ClipboardData(text: snippet));
                  ScaffoldMessenger.of(context).showSnackBar(
                    const SnackBar(
                      content: Text('Copied configuration.yaml CORS snippet'),
                    ),
                  );
                },
                icon: const Icon(Icons.copy, size: 15),
                label: const Text('Copy YAML'),
              ),
            ],
          ),
          const SizedBox(height: 6),
          Text(
            message,
            style: const TextStyle(
              fontSize: 12,
              color: StudioColors.secondaryInk,
            ),
          ),
          const SizedBox(height: 8),
          Container(
            width: double.infinity,
            padding: const EdgeInsets.all(10),
            decoration: BoxDecoration(
              color: StudioColors.charcoal,
              borderRadius: BorderRadius.circular(8),
            ),
            child: SelectableText(
              snippet,
              style: const TextStyle(
                fontFamily: 'monospace',
                fontSize: 12,
                color: StudioColors.onBezelInk,
              ),
            ),
          ),
        ],
      ),
    );
  }
}

/// Modal dialog/sheet for configuring Home Assistant Base URL + Long-Lived
/// Access Token (LLAT). Stored locally only; token is wrapped in
/// [RedactedHaToken] and never exported into YAML or logs.
class HaConnectionDialog extends StatefulWidget {
  const HaConnectionDialog({super.key, required this.controller});

  final HaDashboardController controller;

  @override
  State<HaConnectionDialog> createState() => _HaConnectionDialogState();
}

class _HaConnectionDialogState extends State<HaConnectionDialog> {
  late final TextEditingController _urlController;
  late final TextEditingController _tokenController;
  bool _obscureToken = true;
  bool _submitting = false;
  bool _isSameSavedOrigin = false;
  String? _localError;
  String? _mixedContentWarning;
  String? _corsSnippet;

  @override
  void initState() {
    super.initState();
    final cfg = widget.controller.config;
    _urlController = TextEditingController(
      text: cfg?.baseUrl ?? 'http://homeassistant.local:8123',
    );
    _tokenController = TextEditingController();
    _validateUrlPreview();
  }

  @override
  void dispose() {
    _urlController.dispose();
    _tokenController.dispose();
    super.dispose();
  }

  void _validateUrlPreview() {
    final res = validateHaBaseUrl(
      _urlController.text,
      browserOrigin: currentBrowserOrigin(),
    );
    final saved = widget.controller.config;
    final sameOrigin =
        saved != null &&
        saved.token.isNotEmpty &&
        res.normalizedUrl != null &&
        saved.matchesOriginOf(res.normalizedUrl!);
    setState(() {
      _mixedContentWarning = res.warning;
      _isSameSavedOrigin = sameOrigin;
    });
  }

  Future<void> _connect() async {
    final validation = validateHaBaseUrl(
      _urlController.text,
      browserOrigin: currentBrowserOrigin(),
    );
    if (!validation.isValid) {
      setState(() {
        _localError = validation.error;
        _corsSnippet = null;
      });
      return;
    }

    final savedConfig = widget.controller.config;
    final hasSavedToken = savedConfig?.token.isNotEmpty ?? false;
    final usingCachedToken = _tokenController.text.trim().isEmpty;
    final resolvedToken = resolveHaTokenForTargetUrl(
      targetBaseUrl: validation.normalizedUrl!,
      enteredToken: _tokenController.text,
      savedConfig: savedConfig,
    );
    if (resolvedToken.isEmpty) {
      final originChanged =
          hasSavedToken &&
          !savedConfig!.matchesOriginOf(validation.normalizedUrl!);
      setState(() {
        _localError = originChanged
            ? 'Server URL changed — enter a Long-Lived Access Token for the new Home Assistant server.'
            : 'Paste a Long-Lived Access Token from Home Assistant Profile -> Security.';
        _corsSnippet = null;
      });
      return;
    }

    setState(() {
      _submitting = true;
      _localError = null;
      _corsSnippet = null;
    });

    final ok = await widget.controller.connectAndRefresh(
      HaConnectionConfig(
        baseUrl: validation.normalizedUrl!,
        token: resolvedToken,
        defaultHaDeviceId: widget.controller.selectedDeviceId.isEmpty
            ? null
            : widget.controller.selectedDeviceId,
      ),
      usingCachedToken: usingCachedToken,
    );
    if (!mounted) return;
    if (ok) {
      Navigator.of(context).pop(true);
      return;
    }
    final status = widget.controller.connectionStatus;
    setState(() {
      _submitting = false;
      if (status is HaConnectionFailed) {
        _localError = status.message;
        _corsSnippet = status.corsConfigSnippet;
      } else {
        _localError = 'Connection failed.';
      }
    });
  }

  @override
  Widget build(BuildContext context) {
    final hasSavedToken = widget.controller.config?.token.isNotEmpty ?? false;
    final defaultCors = buildHaCorsYamlSnippet(currentBrowserOrigin());

    return AlertDialog(
      backgroundColor: StudioColors.surfaceCard,
      title: const Text('Connect Home Assistant'),
      content: SizedBox(
        width: 460,
        child: SingleChildScrollView(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              const Text(
                'Connect to browse live entities (/api/states), auto-discover '
                'OpenDisplay device_ids, and 1-tap test opendisplay.drawcustom. '
                'Credentials stay local on this device and are never included in copied YAML.',
                style: TextStyle(
                  fontSize: 12.5,
                  color: StudioColors.secondaryInk,
                ),
              ),
              const SizedBox(height: 14),
              TextField(
                key: const ValueKey('ha_base_url_field'),
                controller: _urlController,
                onChanged: (_) => _validateUrlPreview(),
                decoration: const InputDecoration(
                  labelText: 'Home Assistant Base URL',
                  hintText: 'http://homeassistant.local:8123',
                  border: OutlineInputBorder(),
                  isDense: true,
                ),
              ),
              if (_mixedContentWarning != null) ...[
                const SizedBox(height: 8),
                Text(
                  _mixedContentWarning!,
                  style: const TextStyle(
                    fontSize: 12,
                    color: StudioColors.amberWarning,
                  ),
                ),
              ],
              const SizedBox(height: 12),
              TextField(
                key: const ValueKey('ha_token_field'),
                controller: _tokenController,
                obscureText: _obscureToken,
                decoration: InputDecoration(
                  labelText: 'Long-Lived Access Token',
                  hintText: (hasSavedToken && _isSameSavedOrigin)
                      ? 'Leave blank to keep saved token'
                      : (hasSavedToken
                            ? 'Server changed — enter a token for the new server'
                            : 'Profile -> Security -> Long-Lived Access Tokens'),
                  border: const OutlineInputBorder(),
                  isDense: true,
                  suffixIcon: IconButton(
                    tooltip: _obscureToken ? 'Show token' : 'Hide token',
                    onPressed: () =>
                        setState(() => _obscureToken = !_obscureToken),
                    icon: Icon(
                      _obscureToken ? Icons.visibility : Icons.visibility_off,
                    ),
                  ),
                ),
              ),
              if (_localError != null) ...[
                const SizedBox(height: 12),
                if (_corsSnippet != null)
                  HaCorsHelperCard(
                    message: _localError!,
                    snippet: _corsSnippet!,
                  )
                else
                  Text(
                    _localError!,
                    style: const TextStyle(
                      fontSize: 12.5,
                      color: StudioColors.crimsonAccent,
                    ),
                  ),
              ],
              if (_corsSnippet == null) ...[
                const SizedBox(height: 12),
                ExpansionTile(
                  tilePadding: EdgeInsets.zero,
                  title: const Text(
                    'Web Browser CORS configuration.yaml helper',
                    style: TextStyle(fontSize: 12.5),
                  ),
                  children: [
                    HaCorsHelperCard(
                      message:
                          'When using OpenDisplay Studio in a web browser, '
                          'add this origin to Home Assistant configuration.yaml:',
                      snippet: defaultCors,
                    ),
                  ],
                ),
              ],
            ],
          ),
        ),
      ),
      actions: [
        if (hasSavedToken)
          TextButton(
            onPressed: _submitting
                ? null
                : () async {
                    await widget.controller.disconnectAndForget();
                    if (context.mounted) Navigator.of(context).pop(false);
                  },
            child: const Text('Forget Token'),
          ),
        TextButton(
          onPressed: _submitting ? null : () => Navigator.of(context).pop(),
          child: const Text('Cancel'),
        ),
        FilledButton(
          key: const ValueKey('ha_connect_submit_btn'),
          onPressed: _submitting ? null : _connect,
          child: _submitting
              ? const SizedBox(
                  width: 16,
                  height: 16,
                  child: CircularProgressIndicator(
                    strokeWidth: 2,
                    color: Colors.white,
                  ),
                )
              : const Text('Connect'),
        ),
      ],
    );
  }
}
