part of 'transport_runner.dart';

extension _TransportRunnerRouting on TransportRunner {
  static String _lanCooldownKey(LanEndpoint endpoint) =>
      '${endpoint.host}:${endpoint.port}';

  void _markLanEndpointFailedImpl(LanEndpoint endpoint) {
    _failedLanCooldowns[_lanCooldownKey(endpoint)] = _clock().add(
      TransportRunner.lanFailureCooldown,
    );
  }

  void _clearLanCooldownImpl(LanEndpoint endpoint) {
    _failedLanCooldowns.remove(_lanCooldownKey(endpoint));
  }

  void _clearAllLanCooldownsImpl() {
    _failedLanCooldowns.clear();
  }

  bool _isLanEndpointInCooldownImpl(LanEndpoint? endpoint) {
    if (endpoint == null) return false;
    final key = _lanCooldownKey(endpoint);
    final until = _failedLanCooldowns[key];
    if (until == null) return false;
    if (!_clock().isBefore(until)) {
      _failedLanCooldowns.remove(key);
      return false;
    }
    return true;
  }

  TransportTargetBinding _resolveBindingImpl(String keyOrTargetId) {
    final resolution = _registry.resolveTarget(keyOrTargetId);
    final canonical = resolution.targetId ?? keyOrTargetId;

    String? bleAddress;
    var bleReachable = false;
    int? bleRssi;

    final pendingLan = _pendingLanEndpointFor(keyOrTargetId);
    LanEndpoint? lanEndpoint = pendingLan;
    var lanReachable = pendingLan != null;
    var lanIsManual = false;

    for (final route in resolution.routes) {
      if (route.kind == RegistryRouteKind.ble) {
        if (bleAddress == null || (route.reachable && !bleReachable)) {
          bleAddress = route.address;
          bleReachable = route.reachable;
          bleRssi = route.rssi ?? bleRssi;
        } else if (route.reachable &&
            route.rssi != null &&
            (bleRssi == null || route.rssi! > bleRssi)) {
          bleRssi = route.rssi;
        }
      } else if ((route.kind == RegistryRouteKind.lan ||
              route.kind == RegistryRouteKind.manualLan) &&
          route.lanEndpoint != null) {
        final isManual = route.kind == RegistryRouteKind.manualLan;
        if (lanEndpoint == null ||
            (route.reachable && !lanReachable) ||
            (isManual && !lanReachable && !lanIsManual)) {
          lanEndpoint = route.lanEndpoint;
          lanReachable = route.reachable;
          lanIsManual = isManual;
        } else if (route.reachable &&
            lanReachable &&
            lanEndpoint.isThreadLink &&
            !route.lanEndpoint!.isThreadLink) {
          // Prefer Wi-Fi LAN over Thread LAN when both are live.
          lanEndpoint = route.lanEndpoint;
          lanIsManual = isManual;
        }
      }
    }

    // Fallback BLE address for provisional/transient BLE keys or `lan:<MAC>`
    // dual-route keys carrying a verified hardware MAC (`OD-183`).
    if (bleAddress == null) {
      if (!keyOrTargetId.startsWith('lan:')) {
        bleAddress = keyOrTargetId;
      } else {
        bleAddress = normalizeHardwareMac(
          resolution.hardwareId ?? keyOrTargetId,
        );
      }
    }

    return TransportTargetBinding(
      requestedKey: keyOrTargetId,
      canonicalTargetId: canonical,
      resolutionStatus: resolution.status,
      membershipGeneration: resolution.membershipGeneration,
      profileRevision: resolution.profileRevision,
      bindingRevision: resolution.bindingRevision,
      bleAddress: bleAddress,
      bleReachable: bleReachable,
      bleRssi: bleRssi,
      lanEndpoint: lanEndpoint,
      lanReachable: lanReachable,
      lanIsManual: lanIsManual,
      conflictReason: resolution.conflictReason,
    );
  }

  BigInt _nowMsBigInt() => BigInt.from(_clock().millisecondsSinceEpoch);

  /// Evaluates live BLE and LAN/Thread/Wi-Fi availability and route selection
  /// via the single Rust policy owner (`od_host::route_policy`, `OD-183`).
  frb.TransportRouteDecision _evaluateRustRoute(
    TransportTargetBinding binding,
    TransportRoutePreference preference,
  ) {
    final bleConfigured =
        binding.bleAddress != null && binding.bleAddress!.isNotEmpty;
    final lanEndpoint = binding.lanEndpoint;
    final lanInCooldown = isLanEndpointInCooldown(lanEndpoint);
    if (RustLib.instance.initialized) {
      return frb.evaluateTransportRoute(
        targetId: binding.canonicalTargetId,
        bleConfigured: bleConfigured,
        bleReachable: binding.bleReachable,
        bleRssi: binding.bleRssi,
        lanHost: lanEndpoint?.host,
        lanLinkClass: lanEndpoint?.linkClass?.name,
        lanReachable: binding.lanReachable,
        lanInCooldown: lanInCooldown,
        preference: preference.name,
        nowMs: _nowMsBigInt(),
      );
    }
    // Minimal fallback only when a pure Dart unit/widget test runs without
    // loading the native `od_bridge` dynamic library.
    final bleAvailable = bleConfigured && binding.bleReachable;
    final lanAvailable =
        lanEndpoint != null && binding.lanReachable && !lanInCooldown;
    final autoLive = lanAvailable ? 'lan' : (bleAvailable ? 'ble' : null);
    final selected = switch (preference) {
      TransportRoutePreference.ble => bleConfigured ? 'ble' : null,
      TransportRoutePreference.lan => lanEndpoint != null ? 'lan' : null,
      TransportRoutePreference.auto =>
        autoLive ??
            (lanEndpoint != null && !lanInCooldown
                ? 'lan'
                : (bleConfigured
                      ? 'ble'
                      : (lanEndpoint != null ? 'lan' : null))),
    };
    return frb.TransportRouteDecision(
      bleConfigured: bleConfigured,
      bleAvailable: bleAvailable,
      bleRssi: bleAvailable ? binding.bleRssi : null,
      bleStrongSignal: false,
      lanConfigured: lanEndpoint != null,
      lanAvailable: lanAvailable,
      lanInCooldown: lanInCooldown,
      lanIsThread: lanEndpoint?.linkClass == LanLinkClass.thread,
      temporaryOverride: null,
      preferredAutoRoute: autoLive,
      selectedRoute: selected,
    );
  }

  TransportRoutePreference _routePreferenceForImpl(String keyOrTargetId) {
    final pinned = routeAvailabilityFor(keyOrTargetId).pinnedRoute;
    return switch (pinned) {
      'ble' => TransportRoutePreference.ble,
      'lan' => TransportRoutePreference.lan,
      _ => TransportRoutePreference.auto,
    };
  }

  TransportRoutePreference _toggleRoutePreferenceImpl(
    String keyOrTargetId,
    TransportRoutePreference target,
  ) {
    final canonical = resolveBinding(keyOrTargetId).canonicalTargetId;
    final nextStr = RustLib.instance.initialized
        ? frb.toggleTransportRouteOverride(
            targetId: canonical,
            routeKind: target.name,
            nowMs: _nowMsBigInt(),
          )
        : null;
    _onStateChanged();
    return switch (nextStr) {
      'ble' => TransportRoutePreference.ble,
      'lan' => TransportRoutePreference.lan,
      _ => TransportRoutePreference.auto,
    };
  }

  void _notifyRustRouteFallback(
    TransportTargetBinding binding,
    String fallbackRoute,
  ) {
    if (!RustLib.instance.initialized) return;
    frb.notifyTransportRouteFallback(
      targetId: binding.canonicalTargetId,
      fallbackRoute: fallbackRoute,
      nowMs: _nowMsBigInt(),
    );
    _onStateChanged();
  }

  TransportRouteAvailability _routeAvailabilityForImpl(String keyOrTargetId) {
    final binding = resolveBinding(keyOrTargetId);
    final d = _evaluateRustRoute(binding, TransportRoutePreference.auto);
    // Hide stale auto-discovered mDNS/Thread LAN badges on BLE-capable devices
    // that are no longer advertising in DNS-SD. Keep manual LAN endpoints and
    // LAN-only devices visible so offline state remains actionable.
    final showLan =
        binding.lanReachable || binding.lanIsManual || !d.bleConfigured;
    return TransportRouteAvailability(
      bleConfigured: d.bleConfigured,
      bleAvailable: d.bleAvailable,
      bleRssi: d.bleRssi,
      bleStrongSignal: d.bleStrongSignal,
      lanEndpoint: showLan ? binding.lanEndpoint : null,
      lanConfigured: showLan && d.lanConfigured,
      lanAvailable: showLan && d.lanAvailable,
      lanInCooldown: showLan && d.lanInCooldown,
      preferredAutoRoute: d.preferredAutoRoute,
      pinnedRoute: showLan ? d.temporaryOverride : null,
    );
  }

  ({String? routeKind, String? error}) _selectRoute(
    TransportTargetBinding binding,
    TransportRoutePreference preference,
  ) {
    final decision = _evaluateRustRoute(binding, preference);
    if (decision.selectedRoute != null) {
      return (routeKind: decision.selectedRoute, error: null);
    }
    return switch (preference) {
      TransportRoutePreference.ble => (
        routeKind: null,
        error: 'forced BLE route unavailable for ${binding.canonicalTargetId}',
      ),
      TransportRoutePreference.lan => (
        routeKind: null,
        error: 'forced LAN route unavailable for ${binding.canonicalTargetId}',
      ),
      TransportRoutePreference.auto => (
        routeKind: null,
        error: 'no reachable route for ${binding.canonicalTargetId}',
      ),
    };
  }

  bool _canSendDirectRgbaImpl(
    String keyOrTargetId, {
    required int width,
    required int height,
  }) {
    if (_simulated || width <= 0 || height <= 0) return false;
    final binding = resolveBinding(keyOrTargetId);
    if (binding.isBlockedByIdentity) return false;
    final choice = _selectRoute(binding, TransportRoutePreference.auto);
    if (choice.routeKind != 'ble') return false;
    final cached =
        _cachedConfigFor(keyOrTargetId) ??
        (binding.canonicalTargetId != keyOrTargetId
            ? _cachedConfigFor(binding.canonicalTargetId)
            : null) ??
        (binding.bleAddress != null &&
                binding.bleAddress != keyOrTargetId &&
                binding.bleAddress != binding.canonicalTargetId
            ? _cachedConfigFor(binding.bleAddress!)
            : null);
    return cached != null &&
        cached.panelWidth == width &&
        cached.panelHeight == height;
  }

  bool _canAutoFallbackFromLan(
    TransportAttempt attempt,
    TransportTargetBinding binding,
    TransportRoutePreference preference, {
    required bool lanTransferStarted,
    String? errorMessage,
  }) {
    if (preference != TransportRoutePreference.auto) return false;
    if (attempt.routeKind != 'lan') return false;
    if (lanTransferStarted) return false;
    if (_closing || attempt.cancelled || attempt.isRetiringOrRetired) {
      return false;
    }
    if (binding.bleAddress == null || binding.bleAddress!.isEmpty) {
      return false;
    }
    if (errorMessage != null) {
      final lower = errorMessage.toLowerCase();
      if (lower.contains('cancelled') ||
          lower.contains('busy') ||
          lower.contains('target_recovering')) {
        return false;
      }
    }
    return true;
  }
}
