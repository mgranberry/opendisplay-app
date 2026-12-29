part of 'device_registry.dart';

extension _DeviceRegistryProjection on DeviceRegistry {
  RememberedTarget? _findRememberedTargetImpl(String keyOrTargetId) {
    final matches = _findRememberedMatches(_snapshot.targets, keyOrTargetId);
    if (matches.length == 1) return matches.first;
    return null;
  }

  static List<RememberedTarget> _findRememberedMatches(
    List<RememberedTarget> targets,
    String keyOrTargetId,
  ) {
    final matches = <RememberedTarget>[];
    for (final t in targets) {
      if (t.matchesKey(keyOrTargetId)) {
        matches.add(t);
      }
    }
    return matches;
  }

  bool _isHeardImpl(String key) {
    final now = _clock();
    if (_observationTable.isKeyHeardAt(key, now)) return true;
    final target = findRememberedTarget(key);
    if (target == null) {
      final hwId = normalizeHardwareMac(key);
      if (hwId != null) {
        for (final obs in _observationTable.activeObservationsAt(now)) {
          final obsHw = obs.hardwareId ?? normalizeHardwareMac(obs.deviceKey);
          if (obsHw == hwId &&
              _observationTable.isKeyHeardAt(obs.deviceKey, now)) {
            return true;
          }
        }
      }
      return false;
    }
    if (_observationTable.isKeyHeardAt(target.legacyDeviceKey, now)) {
      return true;
    }
    for (final alias in target.verifiedAliases) {
      if (_observationTable.isKeyHeardAt(alias, now)) return true;
    }
    for (final route in target.verifiedRoutes) {
      if (_observationTable.isKeyHeardAt(route.address, now)) return true;
    }
    final effectiveHwId =
        target.hardwareId ?? normalizeHardwareMac(target.legacyDeviceKey);
    if (effectiveHwId != null &&
        _companionPresentMacs.contains(effectiveHwId)) {
      return true;
    }
    if (effectiveHwId != null) {
      for (final obs in _observationTable.activeObservationsAt(now)) {
        final obsHw = obs.hardwareId ?? normalizeHardwareMac(obs.deviceKey);
        if (obsHw == effectiveHwId &&
            _observationTable.isKeyHeardAt(obs.deviceKey, now)) {
          return true;
        }
      }
    }
    return false;
  }

  LanEndpoint? _lanEndpointForImpl(String key) {
    final target = findRememberedTarget(key);
    if (target != null) {
      if (target.manualLanEndpoint != null) return target.manualLanEndpoint;
      // Prefer live active mDNS observations over persisted verifiedRoutes so
      // DHCP IP rotations take effect immediately without latching old IPs.
      final obs = activeObservationFor(target.legacyDeviceKey);
      if (obs?.lanEndpoint != null) return obs!.lanEndpoint;
      for (final alias in target.verifiedAliases) {
        final aliasObs = activeObservationFor(alias);
        if (aliasObs?.lanEndpoint != null) return aliasObs!.lanEndpoint;
      }
      if (target.hardwareId != null) {
        final now = _clock();
        for (final o in _observationTable.activeObservationsAt(now)) {
          if (o.hardwareId == target.hardwareId && o.lanEndpoint != null) {
            return o.lanEndpoint;
          }
        }
      }
      for (var i = target.verifiedRoutes.length - 1; i >= 0; i--) {
        final route = target.verifiedRoutes[i];
        if (route.lanEndpoint != null) return route.lanEndpoint;
      }
    }
    final direct = activeObservationFor(key);
    if (direct?.lanEndpoint != null) return direct!.lanEndpoint;
    final hwId = direct?.hardwareId ?? normalizeHardwareMac(key);
    if (hwId != null) {
      final now = _clock();
      for (final o in _observationTable.activeObservationsAt(now)) {
        if (o.hardwareId == hwId && o.lanEndpoint != null) {
          return o.lanEndpoint;
        }
      }
    }
    return null;
  }

  LanEndpoint? _reachableLanEndpointForImpl(String key) {
    final res = resolveTarget(key);
    LanEndpoint? best;
    for (final r in res.routes) {
      if ((r.kind != RegistryRouteKind.lan &&
              r.kind != RegistryRouteKind.manualLan) ||
          !r.reachable ||
          r.lanEndpoint == null) {
        continue;
      }
      final ep = r.lanEndpoint!;
      if (best == null) {
        best = ep;
      } else if (best.isThreadLink && !ep.isThreadLink) {
        best = ep;
      } else if (best.linkClass == null &&
          ep.linkClass != null &&
          best.isThreadLink == ep.isThreadLink) {
        best = ep;
      }
    }
    return best;
  }

  List<frb_ble.DiscoveredDisplay> get _projectedTagsImpl {
    final now = _clock();

    final out = <frb_ble.DiscoveredDisplay>[];
    final coveredObsKeys = <String>{};

    for (final t in _snapshot.targets) {
      DiscoveryObservation? bestObs;
      int? bestRssi;
      void considerObs(DiscoveryObservation obs) {
        coveredObsKeys.add(obs.deviceKey);
        if (obs.rssi != null && (bestRssi == null || obs.rssi! > bestRssi!)) {
          bestRssi = obs.rssi;
        }
        if (bestObs == null || obs.observedAt.isAfter(bestObs!.observedAt)) {
          bestObs = obs;
        }
      }

      void consider(String k) {
        coveredObsKeys.add(k);
        final obs = _observationTable.observationAt(k, now);
        if (obs != null) {
          considerObs(obs);
        }
      }

      consider(t.targetId);
      consider(t.legacyDeviceKey);
      for (final a in t.verifiedAliases) {
        consider(a);
      }
      for (final r in t.verifiedRoutes) {
        consider(r.address);
      }
      final effectiveHw =
          t.hardwareId ?? normalizeHardwareMac(t.legacyDeviceKey);
      if (effectiveHw != null) {
        for (final obs in _observationTable.activeObservationsAt(now)) {
          final obsHw = obs.hardwareId ?? normalizeHardwareMac(obs.deviceKey);
          if (obsHw == effectiveHw) {
            considerObs(obs);
          }
        }
      }

      final heard = isHeard(t.legacyDeviceKey);
      out.add(
        frb_ble.DiscoveredDisplay(
          deviceKey: t.legacyDeviceKey,
          scanGeneration: bestObs?.scanGeneration ?? BigInt.zero,
          localName: t.effectiveName ?? bestObs?.localName,
          rssi: heard ? (bestRssi ?? bestObs?.rssi) : null,
          hasMsd: bestObs?.hasMsd ?? t.hasMsd,
          batteryMv: bestObs?.batteryMv ?? t.batteryMv,
          temperatureC: bestObs?.temperatureC ?? t.temperatureC,
        ),
      );
    }

    // Group remaining transient observations by verified hardwareId so a
    // single physical display discovered over both BLE and LAN projects as one
    // unified card (preferring the BLE key as the primary deviceKey while
    // retaining all routes via lanEndpointFor / resolveTarget).
    final transientByHw = <String, List<DiscoveryObservation>>{};
    final unkeyedTransient = <DiscoveryObservation>[];
    for (final obs in _observationTable.activeObservationsAt(now)) {
      if (coveredObsKeys.contains(obs.deviceKey)) continue;
      final hw = obs.hardwareId;
      if (hw != null && hw.isNotEmpty) {
        // Also fold into a remembered target if hardwareId matches.
        final rememberedMatch = _snapshot.targets
            .where((t) => t.hardwareId == hw)
            .toList(growable: false);
        if (rememberedMatch.length == 1) {
          continue;
        }
        transientByHw.putIfAbsent(hw, () => []).add(obs);
      } else {
        unkeyedTransient.add(obs);
      }
    }

    for (final group in transientByHw.values) {
      final bleObs = group
          .where((o) => o.source == RegistryRouteKind.ble)
          .firstOrNull;
      final primary = bleObs ?? group.first;
      String? localName = primary.localName;
      int? rssi = primary.rssi;
      var hasMsd = primary.hasMsd;
      int? batteryMv = primary.batteryMv;
      int? temperatureC = primary.temperatureC;
      BigInt scanGen = primary.scanGeneration ?? BigInt.zero;
      for (final o in group) {
        localName ??= o.localName;
        rssi ??= o.rssi;
        hasMsd = hasMsd || o.hasMsd;
        batteryMv ??= o.batteryMv;
        temperatureC ??= o.temperatureC;
        final og = o.scanGeneration;
        if (og != null && og > scanGen) scanGen = og;
      }
      out.add(
        frb_ble.DiscoveredDisplay(
          deviceKey: primary.deviceKey,
          scanGeneration: scanGen,
          localName: localName,
          rssi: rssi,
          hasMsd: hasMsd,
          batteryMv: batteryMv,
          temperatureC: temperatureC,
        ),
      );
    }

    for (final obs in unkeyedTransient) {
      out.add(obs.toDiscoveredTag());
    }

    return List.unmodifiable(out);
  }

  List<frb_ble.DiscoveredDisplay> get _visibleTagsImpl {
    final visible = projectedTags
        .where((tag) => !isIgnored(tag.deviceKey))
        .toList();
    visible.sort((a, b) {
      final aClaimed = isClaimed(a.deviceKey) ? 0 : 1;
      final bClaimed = isClaimed(b.deviceKey) ? 0 : 1;
      return aClaimed.compareTo(bClaimed);
    });
    return List.unmodifiable(visible);
  }

  frb_ble.DiscoveredDisplay? _findProjectedTagImpl(String keyOrTargetId) {
    final target = findRememberedTarget(keyOrTargetId);
    final lookupKey = target?.legacyDeviceKey ?? keyOrTargetId;
    for (final tag in projectedTags) {
      if (tag.deviceKey == lookupKey) return tag;
    }
    return null;
  }

  static frb_ble.ProbedDisplayConfig _mergeCachedConfigImpl(
    frb_ble.ProbedDisplayConfig? prev,
    frb_ble.ProbedDisplayConfig next,
  ) {
    if (prev == null) return next;
    final keepPrevScheme = !next.configReadOk && prev.configReadOk;
    return frb_ble.ProbedDisplayConfig(
      deviceKey: prev.deviceKey.isNotEmpty ? prev.deviceKey : next.deviceKey,
      configReadOk: next.configReadOk || prev.configReadOk,
      panelWidth: next.panelWidth > 0 ? next.panelWidth : prev.panelWidth,
      panelHeight: next.panelHeight > 0 ? next.panelHeight : prev.panelHeight,
      colorSchemeWire: keepPrevScheme
          ? prev.colorSchemeWire
          : next.colorSchemeWire,
      hasCalibration: next.hasCalibration || prev.hasCalibration,
      driveModes: next.driveModes.isNotEmpty
          ? next.driveModes
          : prev.driveModes,
      friendlyName: (next.friendlyName?.isNotEmpty ?? false)
          ? next.friendlyName
          : prev.friendlyName,
      modelName: (next.modelName?.isNotEmpty ?? false)
          ? next.modelName
          : prev.modelName,
      manufacturerName: (next.manufacturerName?.isNotEmpty ?? false)
          ? next.manufacturerName
          : prev.manufacturerName,
      deviceLocation: (next.deviceLocation?.isNotEmpty ?? false)
          ? next.deviceLocation
          : prev.deviceLocation,
      activeWidthMm: next.activeWidthMm > 0
          ? next.activeWidthMm
          : prev.activeWidthMm,
      activeHeightMm: next.activeHeightMm > 0
          ? next.activeHeightMm
          : prev.activeHeightMm,
      screenDiagonalTenthsInch: next.screenDiagonalTenthsInch > 0
          ? next.screenDiagonalTenthsInch
          : prev.screenDiagonalTenthsInch,
      displayCount: next.displayCount > 0
          ? next.displayCount
          : prev.displayCount,
      capacityEstimatorWire:
          next.capacityEstimatorWire ?? prev.capacityEstimatorWire,
      powerModeWire: next.powerModeWire ?? prev.powerModeWire,
    );
  }

  static bool _configsEqual(
    frb_ble.ProbedDisplayConfig? a,
    frb_ble.ProbedDisplayConfig? b,
  ) {
    if (identical(a, b)) return true;
    if (a == null || b == null) return false;
    if (a.configReadOk != b.configReadOk ||
        a.panelWidth != b.panelWidth ||
        a.panelHeight != b.panelHeight ||
        a.colorSchemeWire != b.colorSchemeWire ||
        a.hasCalibration != b.hasCalibration ||
        a.friendlyName != b.friendlyName ||
        a.modelName != b.modelName ||
        a.manufacturerName != b.manufacturerName ||
        a.deviceLocation != b.deviceLocation ||
        a.activeWidthMm != b.activeWidthMm ||
        a.activeHeightMm != b.activeHeightMm ||
        a.screenDiagonalTenthsInch != b.screenDiagonalTenthsInch ||
        a.displayCount != b.displayCount ||
        a.capacityEstimatorWire != b.capacityEstimatorWire ||
        a.powerModeWire != b.powerModeWire ||
        a.driveModes.length != b.driveModes.length) {
      return false;
    }
    for (var i = 0; i < a.driveModes.length; i++) {
      final ma = a.driveModes[i];
      final mb = b.driveModes[i];
      if (ma.modeIndex != mb.modeIndex ||
          ma.colorSchemeWire != mb.colorSchemeWire ||
          ma.passes != mb.passes ||
          ma.supported != mb.supported ||
          ma.name != mb.name) {
        return false;
      }
    }
    return true;
  }
}
