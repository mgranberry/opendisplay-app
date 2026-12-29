part of 'device_registry_models.dart';

/// Lossless JSON codec supporting both legacy v1 (`claimed`/`ignored`/`devices`)
/// and versioned v2 (`schemaVersion`, `revision`, `nextMembershipGeneration`, `targets`).
class DeviceRegistryCodec {
  static const int currentSchemaVersion = 2;

  static const Set<String> _knownRootKeys = {
    'schemaVersion',
    'revision',
    'nextMembershipGeneration',
    'claimed',
    'ignored',
    'devices',
    'targets',
  };

  static const Set<String> _knownDeviceKeys = {
    'targetId',
    'deviceKey',
    'legacyDeviceKey',
    'membershipGeneration',
    'profileRevision',
    'bindingRevision',
    'hardwareId',
    'verifiedAliases',
    'verifiedRoutes',
    'claimed',
    'ignored',
    'userLabel',
    'localName',
    'hasMsd',
    'batteryMv',
    'temperatureC',
    'lanHost',
    'lanPort',
    'config',
    'identityConflict',
    'conflictReason',
  };

  static const Set<String> _knownConfigKeys = {
    'configReadOk',
    'panelWidth',
    'panelHeight',
    'colorSchemeWire',
    'hasCalibration',
    'friendlyName',
    'modelName',
    'manufacturerName',
    'deviceLocation',
    'activeWidthMm',
    'activeHeightMm',
    'screenDiagonalTenthsInch',
    'displayCount',
    'capacityEstimatorWire',
    'powerModeWire',
    'driveModes',
  };

  static DeviceRegistryDecodeResult decode(String? raw) {
    if (raw == null || raw.isEmpty) {
      return const DeviceRegistryDecodeResult(
        status: DeviceStoreStatus.absent,
        snapshot: DeviceRegistrySnapshot.empty,
      );
    }

    final Object? decoded;
    try {
      decoded = jsonDecode(raw);
    } catch (err) {
      return DeviceRegistryDecodeResult(
        status: DeviceStoreStatus.corrupted,
        errorMessage: 'Malformed JSON: $err',
      );
    }

    if (decoded is! Map<String, dynamic>) {
      return const DeviceRegistryDecodeResult(
        status: DeviceStoreStatus.corrupted,
        errorMessage: 'Root payload is not a JSON object',
      );
    }

    final rawVersion = decoded['schemaVersion'];
    if (rawVersion != null) {
      if (rawVersion is! int || rawVersion < 1) {
        return const DeviceRegistryDecodeResult(
          status: DeviceStoreStatus.corrupted,
          errorMessage: 'Invalid schemaVersion field',
        );
      }
      if (rawVersion > currentSchemaVersion) {
        return DeviceRegistryDecodeResult(
          status: DeviceStoreStatus.unsupportedSchema,
          errorMessage:
              'Unsupported registry schemaVersion $rawVersion (max supported: $currentSchemaVersion)',
        );
      }
      if (rawVersion == currentSchemaVersion) {
        return _decodeV2(decoded);
      }
    }

    // Legacy v1 format: { claimed: [...], ignored: [...], devices: [...] }
    return _decodeLegacyV1(decoded);
  }

  static DeviceRegistryDecodeResult _decodeV2(Map<String, dynamic> decoded) {
    final revision = decoded['revision'];
    final nextGen = decoded['nextMembershipGeneration'];
    final targetsRaw = decoded['targets'];
    if (revision is! int ||
        revision < 0 ||
        nextGen is! int ||
        nextGen < 1 ||
        targetsRaw is! List) {
      return const DeviceRegistryDecodeResult(
        status: DeviceStoreStatus.corrupted,
        errorMessage: 'Invalid v2 registry header or targets list',
      );
    }

    final extraRoot = <String, dynamic>{
      for (final e in decoded.entries)
        if (!_knownRootKeys.contains(e.key)) e.key: e.value,
    };

    final targets = <RememberedTarget>[];
    var maxSeenGen = 0;
    for (final item in targetsRaw) {
      if (item is! Map<String, dynamic>) {
        return const DeviceRegistryDecodeResult(
          status: DeviceStoreStatus.corrupted,
          errorMessage: 'Target entry is not an object',
        );
      }
      final targetId = item['targetId'] as String?;
      final legacyKey =
          (item['legacyDeviceKey'] as String?) ??
          (item['deviceKey'] as String?) ??
          targetId;
      final memGen = item['membershipGeneration'];
      if (targetId == null ||
          targetId.isEmpty ||
          legacyKey == null ||
          legacyKey.isEmpty ||
          memGen is! int ||
          memGen < 1) {
        return const DeviceRegistryDecodeResult(
          status: DeviceStoreStatus.corrupted,
          errorMessage: 'Target entry missing required identity or generation',
        );
      }
      if (memGen > maxSeenGen) maxSeenGen = memGen;

      final aliases = <String>[];
      final rawAliases = item['verifiedAliases'];
      if (rawAliases is List) {
        for (final a in rawAliases) {
          if (a is String && a.isNotEmpty && !aliases.contains(a)) {
            aliases.add(a);
          }
        }
      }

      final routes = <VerifiedRouteBinding>[];
      final rawRoutes = item['verifiedRoutes'];
      if (rawRoutes is List) {
        for (final r in rawRoutes) {
          final parsed = VerifiedRouteBinding.fromJson(r);
          if (parsed != null && !routes.contains(parsed)) {
            routes.add(parsed);
          }
        }
      }

      LanEndpoint? manualLan;
      final lanHost = item['lanHost'] as String?;
      final lanPort = (item['lanPort'] as num?)?.toInt();
      if (lanHost != null && lanPort != null) {
        manualLan = LanEndpoint.tryParse(lanHost, lanPort);
      }

      final cfgResult = _decodeConfig(legacyKey, item['config']);
      final extraDevice = <String, dynamic>{
        for (final e in item.entries)
          if (!_knownDeviceKeys.contains(e.key)) e.key: e.value,
      };

      targets.add(
        RememberedTarget(
          targetId: targetId,
          legacyDeviceKey: legacyKey,
          membershipGeneration: memGen,
          profileRevision: (item['profileRevision'] as num?)?.toInt() ?? 0,
          bindingRevision: (item['bindingRevision'] as num?)?.toInt() ?? 0,
          hardwareId: item['hardwareId'] as String?,
          verifiedAliases: List.unmodifiable(aliases),
          verifiedRoutes: List.unmodifiable(routes),
          claimed: item['claimed'] as bool? ?? false,
          ignored: item['ignored'] as bool? ?? false,
          userLabel: item['userLabel'] as String?,
          observedLocalName: item['localName'] as String?,
          hasMsd: item['hasMsd'] as bool? ?? false,
          batteryMv: (item['batteryMv'] as num?)?.toInt(),
          temperatureC: (item['temperatureC'] as num?)?.toInt(),
          manualLanEndpoint: manualLan,
          cachedConfig: cfgResult.$1,
          identityConflict: item['identityConflict'] as bool? ?? false,
          conflictReason: item['conflictReason'] as String?,
          extraFields: Map.unmodifiable(extraDevice),
          configExtraFields: Map.unmodifiable(cfgResult.$2),
        ),
      );
    }

    final safeNextGen = nextGen > maxSeenGen ? nextGen : maxSeenGen + 1;
    return DeviceRegistryDecodeResult(
      status: DeviceStoreStatus.ok,
      snapshot: DeviceRegistrySnapshot(
        schemaVersion: currentSchemaVersion,
        revision: revision,
        nextMembershipGeneration: safeNextGen,
        targets: List.unmodifiable(targets),
        extraRootFields: Map.unmodifiable(extraRoot),
      ),
    );
  }

  static DeviceRegistryDecodeResult _decodeLegacyV1(
    Map<String, dynamic> decoded,
  ) {
    final claimedRaw = decoded['claimed'];
    final ignoredRaw = decoded['ignored'];
    final devicesRaw = decoded['devices'];

    if ((claimedRaw != null && claimedRaw is! List) ||
        (ignoredRaw != null && ignoredRaw is! List) ||
        (devicesRaw != null && devicesRaw is! List)) {
      return const DeviceRegistryDecodeResult(
        status: DeviceStoreStatus.corrupted,
        errorMessage: 'Legacy v1 fields have invalid types',
      );
    }

    // Must look like a v1 payload if any keys are present and none are recognized.
    if (claimedRaw == null && ignoredRaw == null && devicesRaw == null) {
      if (decoded.isEmpty) {
        return const DeviceRegistryDecodeResult(
          status: DeviceStoreStatus.ok,
          snapshot: DeviceRegistrySnapshot.empty,
          wasLegacySchema: true,
        );
      }
      return const DeviceRegistryDecodeResult(
        status: DeviceStoreStatus.corrupted,
        errorMessage: 'Unrecognized registry payload structure',
      );
    }

    final claimed = <String>{};
    if (claimedRaw is List) {
      for (final k in claimedRaw) {
        if (k is String && k.isNotEmpty) claimed.add(k);
      }
    }
    final ignored = <String>{};
    if (ignoredRaw is List) {
      for (final k in ignoredRaw) {
        if (k is String && k.isNotEmpty) ignored.add(k);
      }
    }

    final extraRoot = <String, dynamic>{
      for (final e in decoded.entries)
        if (!_knownRootKeys.contains(e.key)) e.key: e.value,
    };

    final targetsByKey = <String, RememberedTarget>{};
    var nextGen = 1;

    if (devicesRaw is List) {
      for (final item in devicesRaw) {
        if (item is! Map<String, dynamic>) continue;
        final key = item['deviceKey'] as String?;
        if (key == null || key.isEmpty) continue;
        if (targetsByKey.containsKey(key)) continue;

        LanEndpoint? manualLan;
        final lanHost = item['lanHost'] as String?;
        final lanPort = (item['lanPort'] as num?)?.toInt();
        if (lanHost != null && lanPort != null) {
          manualLan = LanEndpoint.tryParse(lanHost, lanPort);
        }

        final cfgResult = _decodeConfig(key, item['config']);
        final extraDevice = <String, dynamic>{
          for (final e in item.entries)
            if (!_knownDeviceKeys.contains(e.key)) e.key: e.value,
        };

        final gen = nextGen++;
        targetsByKey[key] = RememberedTarget(
          targetId: key,
          legacyDeviceKey: key,
          membershipGeneration: gen,
          profileRevision: cfgResult.$1 != null ? 1 : 0,
          bindingRevision: 1,
          claimed: claimed.contains(key),
          ignored: ignored.contains(key),
          observedLocalName: item['localName'] as String?,
          hasMsd: item['hasMsd'] as bool? ?? false,
          batteryMv: (item['batteryMv'] as num?)?.toInt(),
          temperatureC: (item['temperatureC'] as num?)?.toInt(),
          manualLanEndpoint: manualLan,
          cachedConfig: cfgResult.$1,
          extraFields: Map.unmodifiable(extraDevice),
          configExtraFields: Map.unmodifiable(cfgResult.$2),
        );
      }
    }

    // Preserve any claimed/ignored keys that had no corresponding device entry.
    for (final key in {...claimed, ...ignored}) {
      if (targetsByKey.containsKey(key)) continue;
      final gen = nextGen++;
      targetsByKey[key] = RememberedTarget(
        targetId: key,
        legacyDeviceKey: key,
        membershipGeneration: gen,
        bindingRevision: 1,
        claimed: claimed.contains(key),
        ignored: ignored.contains(key),
      );
    }

    return DeviceRegistryDecodeResult(
      status: DeviceStoreStatus.ok,
      wasLegacySchema: true,
      snapshot: DeviceRegistrySnapshot(
        schemaVersion: currentSchemaVersion,
        revision: 0,
        nextMembershipGeneration: nextGen,
        targets: List.unmodifiable(targetsByKey.values),
        extraRootFields: Map.unmodifiable(extraRoot),
      ),
    );
  }

  static (frb_ble.ProbedDisplayConfig?, Map<String, dynamic>) _decodeConfig(
    String deviceKey,
    Object? rawCfg,
  ) {
    if (rawCfg is! Map<String, dynamic>) {
      return (null, const {});
    }
    final pw = (rawCfg['panelWidth'] as num?)?.toInt() ?? 0;
    final ph = (rawCfg['panelHeight'] as num?)?.toInt() ?? 0;
    if (pw <= 0 || ph <= 0) {
      return (null, const {});
    }
    final modesJson = rawCfg['driveModes'];
    final modes = <frb_ble.DisplayDriveMode>[];
    if (modesJson is List) {
      for (final m in modesJson) {
        if (m is! Map<String, dynamic>) continue;
        modes.add(
          frb_ble.DisplayDriveMode(
            modeIndex: (m['modeIndex'] as num?)?.toInt() ?? 0,
            colorSchemeWire: (m['colorSchemeWire'] as num?)?.toInt() ?? 0,
            passes: (m['passes'] as num?)?.toInt() ?? 1,
            supported: m['supported'] as bool? ?? true,
            name: m['name'] as String? ?? '',
          ),
        );
      }
    }
    final extraCfg = <String, dynamic>{
      for (final e in rawCfg.entries)
        if (!_knownConfigKeys.contains(e.key)) e.key: e.value,
    };
    final cfg = frb_ble.ProbedDisplayConfig(
      deviceKey: deviceKey,
      configReadOk: rawCfg['configReadOk'] as bool? ?? true,
      panelWidth: pw,
      panelHeight: ph,
      colorSchemeWire: (rawCfg['colorSchemeWire'] as num?)?.toInt() ?? 0,
      hasCalibration: rawCfg['hasCalibration'] as bool? ?? false,
      driveModes: List.unmodifiable(modes),
      friendlyName: rawCfg['friendlyName'] as String?,
      modelName: rawCfg['modelName'] as String?,
      manufacturerName: rawCfg['manufacturerName'] as String?,
      deviceLocation: rawCfg['deviceLocation'] as String?,
      activeWidthMm: (rawCfg['activeWidthMm'] as num?)?.toInt() ?? 0,
      activeHeightMm: (rawCfg['activeHeightMm'] as num?)?.toInt() ?? 0,
      screenDiagonalTenthsInch:
          (rawCfg['screenDiagonalTenthsInch'] as num?)?.toInt() ?? 0,
      displayCount: (rawCfg['displayCount'] as num?)?.toInt() ?? 0,
      capacityEstimatorWire: (rawCfg['capacityEstimatorWire'] as num?)?.toInt(),
      powerModeWire: (rawCfg['powerModeWire'] as num?)?.toInt(),
    );
    return (cfg, extraCfg);
  }

  static String encode(DeviceRegistrySnapshot snapshot) {
    final payload = <String, dynamic>{
      ...snapshot.extraRootFields,
      'schemaVersion': currentSchemaVersion,
      'revision': snapshot.revision,
      'nextMembershipGeneration': snapshot.nextMembershipGeneration,
      'targets': [for (final t in snapshot.targets) _encodeTarget(t)],
    };
    return jsonEncode(payload);
  }

  static Map<String, dynamic> _encodeTarget(RememberedTarget t) {
    final map = <String, dynamic>{
      ...t.extraFields,
      'targetId': t.targetId,
      'legacyDeviceKey': t.legacyDeviceKey,
      'deviceKey': t.legacyDeviceKey,
      'membershipGeneration': t.membershipGeneration,
      'profileRevision': t.profileRevision,
      'bindingRevision': t.bindingRevision,
      'claimed': t.claimed,
      'ignored': t.ignored,
      'hasMsd': t.hasMsd,
      if (t.hardwareId != null) 'hardwareId': t.hardwareId,
      if (t.verifiedAliases.isNotEmpty) 'verifiedAliases': t.verifiedAliases,
      if (t.verifiedRoutes.isNotEmpty)
        'verifiedRoutes': [for (final r in t.verifiedRoutes) r.toJson()],
      if (t.userLabel != null) 'userLabel': t.userLabel,
      if (t.observedLocalName != null) 'localName': t.observedLocalName,
      if (t.batteryMv != null) 'batteryMv': t.batteryMv,
      if (t.temperatureC != null) 'temperatureC': t.temperatureC,
      if (t.manualLanEndpoint != null) ...{
        'lanHost': t.manualLanEndpoint!.host,
        'lanPort': t.manualLanEndpoint!.port,
      },
      if (t.identityConflict) 'identityConflict': true,
      if (t.conflictReason != null) 'conflictReason': t.conflictReason,
      if (t.cachedConfig != null)
        'config': _encodeConfig(t.cachedConfig!, t.configExtraFields),
    };
    return map;
  }

  static Map<String, dynamic> _encodeConfig(
    frb_ble.ProbedDisplayConfig cfg,
    Map<String, dynamic> extraFields,
  ) {
    return <String, dynamic>{
      ...extraFields,
      'configReadOk': cfg.configReadOk,
      'panelWidth': cfg.panelWidth,
      'panelHeight': cfg.panelHeight,
      'colorSchemeWire': cfg.colorSchemeWire,
      'hasCalibration': cfg.hasCalibration,
      if (cfg.friendlyName != null) 'friendlyName': cfg.friendlyName,
      if (cfg.modelName != null) 'modelName': cfg.modelName,
      if (cfg.manufacturerName != null)
        'manufacturerName': cfg.manufacturerName,
      if (cfg.deviceLocation != null) 'deviceLocation': cfg.deviceLocation,
      'activeWidthMm': cfg.activeWidthMm,
      'activeHeightMm': cfg.activeHeightMm,
      'screenDiagonalTenthsInch': cfg.screenDiagonalTenthsInch,
      'displayCount': cfg.displayCount,
      if (cfg.capacityEstimatorWire != null)
        'capacityEstimatorWire': cfg.capacityEstimatorWire,
      if (cfg.powerModeWire != null) 'powerModeWire': cfg.powerModeWire,
      'driveModes': [
        for (final m in cfg.driveModes)
          <String, dynamic>{
            'modeIndex': m.modeIndex,
            'colorSchemeWire': m.colorSchemeWire,
            'passes': m.passes,
            'supported': m.supported,
            'name': m.name,
          },
      ],
    };
  }
}
