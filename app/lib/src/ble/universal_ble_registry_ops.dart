part of 'universal_ble_adapter.dart';

extension _BleControllerRegistryOps on BleBridgeController {
  /// Links a newly observed transport route (e.g., LAN mDNS `mac` matching a
  /// remembered BLE device) onto the existing canonical [RememberedTarget].
  /// Never writes to storage for unremembered transient devices.
  void _recordVerifiedAliasIfRemembered({
    required String deviceKey,
    required String hardwareId,
    VerifiedRouteBinding? route,
  }) {
    if (_disposed || _registry.readOnlyMembership) return;
    final matchingTarget = _registry.snapshot.targets
        .where(
          (t) =>
              t.matchesKey(deviceKey) ||
              t.hardwareId == hardwareId ||
              normalizeHardwareMac(t.legacyDeviceKey) == hardwareId,
        )
        .toList(growable: false);
    if (matchingTarget.isEmpty) return;
    // Unauthenticated BLE/mDNS discovery packets must never persist a durable
    // `identityConflict` against an already-verified target or conflicting user
    // preferences (which would brick all future sends).
    for (final t in matchingTarget) {
      if (t.hardwareId != null && t.hardwareId != hardwareId) {
        return;
      }
    }
    if (matchingTarget.length > 1) {
      final first = matchingTarget.first;
      final hasPrefConflict = matchingTarget
          .skip(1)
          .any(
            (other) =>
                first.claimed != other.claimed ||
                first.ignored != other.ignored ||
                (first.userLabel != null &&
                    other.userLabel != null &&
                    first.userLabel != other.userLabel),
          );
      if (hasPrefConflict) return;
    }
    final primary = matchingTarget.first;
    final alreadyKnown =
        matchingTarget.length == 1 &&
        primary.hardwareId == hardwareId &&
        (primary.targetId == deviceKey ||
            primary.legacyDeviceKey == deviceKey ||
            primary.verifiedAliases.contains(deviceKey)) &&
        (route == null || primary.verifiedRoutes.contains(route));
    if (alreadyKnown) return;
    unawaited(
      _enqueueRegistryOp(() async {
        await _registry.execute(
          RecordVerifiedAliasCommand(
            deviceKey: deviceKey,
            hardwareId: hardwareId,
            route: route,
          ),
        );
      }),
    );
  }

  void _recordProbedConfig({
    required String deviceKey,
    required int expectedMembershipGeneration,
    required frb_ble.ProbedDisplayConfig config,
    int? expectedProfileRevision,
  }) {
    if (config.panelWidth <= 0 || config.panelHeight <= 0) return;
    if (expectedMembershipGeneration <= 0) {
      // Transient (non-remembered) tag: keep config ephemeral in memory only.
      _transientConfigs[deviceKey] = DeviceRegistry.mergeCachedConfig(
        _transientConfigs[deviceKey],
        config,
      );
      return;
    }
    _enqueueRegistryOp(() async {
      final res = await _registry.execute(
        ApplyProbeMetadataCommand(
          deviceKey: deviceKey,
          expectedMembershipGeneration: expectedMembershipGeneration,
          expectedProfileRevision: expectedProfileRevision,
          config: config,
        ),
      );
      if (!_disposed && res.error != null) {
        _lastError = res.error!.message;
        _safeNotify();
      }
    });
  }

  Future<T> _enqueueRegistryOp<T>(Future<T> Function() op) {
    final completer = Completer<T>();
    _pendingRegistryOps = _pendingRegistryOps.catchError((_) {}).then((
      _,
    ) async {
      try {
        completer.complete(await op());
      } catch (err, st) {
        completer.completeError(err, st);
      }
    });
    return completer.future;
  }

  Future<void> _loadRememberedDevicesImpl() async {
    if (_disposed) return;
    await _pendingRegistryOps.catchError((_) {});
    if (_disposed) return;
    await _registry.load();
    if (_disposed) return;
    if (_selectedTargetId == null) {
      final visible = visibleTags;
      if (visible.isNotEmpty) {
        _selectedTargetId = visible.first.deviceKey;
        _selectedFallbackTag = visible.first;
      }
    }
    if (_registry.lastError != null) {
      _lastError = _registry.lastError!.message;
    }
    _safeNotify();
  }

  Future<void> _reloadRememberedDevicesImpl() async {
    if (_disposed) return;
    await _registry.reload();
    if (_disposed) return;
    if (_selectedTargetId != null &&
        _registry.findProjectedTag(_selectedTargetId!) == null) {
      final visible = visibleTags;
      _selectedTargetId = visible.isNotEmpty ? visible.first.deviceKey : null;
      _selectedFallbackTag = visible.isNotEmpty ? visible.first : null;
    }
    _safeNotify();
  }

  void _runOptimisticRegistryCommand({
    required int Function(int token) applyOverlay,
    required Future<RegistryMutationResult> Function() runUnlocked,
    required void Function(int token) clearOverlay,
  }) {
    final token = ++_nextOverlayToken;
    applyOverlay(token);
    _safeNotify();
    unawaited(
      _enqueueRegistryOp(() async {
        try {
          await runUnlocked();
        } finally {
          clearOverlay(token);
          _safeNotify();
        }
      }),
    );
  }

  void _selectIfUnset(String deviceKey) {
    if (_selectedTargetId != null) return;
    final found = _registry.findProjectedTag(deviceKey);
    if (found != null) {
      _selectedTargetId = found.deviceKey;
      _selectedFallbackTag = found;
    }
  }

  void _deselectAndCancelIfSelected(String deviceKey) {
    final canonical = _overlayKey(deviceKey);
    if (_selectedTargetId != deviceKey && _selectedTargetId != canonical) {
      return;
    }
    final visible = visibleTags;
    _selectedTargetId = visible.isNotEmpty ? visible.first.deviceKey : null;
    _selectedFallbackTag = visible.isNotEmpty ? visible.first : null;
    if (isProbing &&
        (probingDeviceKey == deviceKey || probingDeviceKey == canonical)) {
      unawaited(_runner.cancelInFlightProbe());
    }
  }

  Future<RegistryMutationResult> _claimTagUnlocked(String deviceKey) async {
    if (_disposed) {
      return RegistryMutationResult(
        committed: false,
        revision: _registry.revision,
        rejectedReason: 'disposed',
      );
    }
    final res = await _registry.execute(
      ClaimTargetCommand(deviceKey: deviceKey),
    );
    if (_disposed) return res;
    if (res.committed) {
      final transientCfg = _transientConfigs.remove(deviceKey);
      if (transientCfg != null && (res.membershipGeneration ?? 0) > 0) {
        await _registry.execute(
          ApplyProbeMetadataCommand(
            deviceKey: deviceKey,
            expectedMembershipGeneration: res.membershipGeneration!,
            config: transientCfg,
          ),
        );
      }
      _selectIfUnset(deviceKey);
      if (!isUploading && !isScanning && cachedConfigFor(deviceKey) == null) {
        unawaited(probeTagByKey(deviceKey));
      }
    } else if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  }

  void _claimTagImpl(String deviceKey) {
    if (_disposed) return;
    final key = _overlayKey(deviceKey);
    _runOptimisticRegistryCommand(
      applyOverlay: (token) {
        _pendingIgnoreTokens.remove(key);
        _pendingRestoreTokens.remove(key);
        _pendingClaimTokens[key] = token;
        _selectIfUnset(deviceKey);
        return token;
      },
      runUnlocked: () => _claimTagUnlocked(deviceKey),
      clearOverlay: (token) {
        if (_pendingClaimTokens[key] == token) {
          _pendingClaimTokens.remove(key);
        }
      },
    );
  }

  Future<RegistryMutationResult> _ignoreTagUnlocked(String deviceKey) async {
    if (_disposed) {
      return RegistryMutationResult(
        committed: false,
        revision: _registry.revision,
        rejectedReason: 'disposed',
      );
    }
    final res = await _registry.execute(
      IgnoreTargetCommand(deviceKey: deviceKey),
    );
    if (_disposed) return res;
    if (res.committed) {
      _deselectAndCancelIfSelected(deviceKey);
    } else if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  }

  void _ignoreTagImpl(String deviceKey) {
    if (_disposed) return;
    final key = _overlayKey(deviceKey);
    _runOptimisticRegistryCommand(
      applyOverlay: (token) {
        _pendingClaimTokens.remove(key);
        _pendingRestoreTokens.remove(key);
        _pendingIgnoreTokens[key] = token;
        _deselectAndCancelIfSelected(deviceKey);
        return token;
      },
      runUnlocked: () => _ignoreTagUnlocked(deviceKey),
      clearOverlay: (token) {
        if (_pendingIgnoreTokens[key] == token) {
          _pendingIgnoreTokens.remove(key);
        }
      },
    );
  }

  Future<RegistryMutationResult> _restoreIgnoredTagUnlocked(
    String deviceKey,
  ) async {
    if (_disposed) {
      return RegistryMutationResult(
        committed: false,
        revision: _registry.revision,
        rejectedReason: 'disposed',
      );
    }
    final res = await _registry.execute(
      RestoreIgnoredTargetCommand(deviceKey: deviceKey),
    );
    if (_disposed) return res;
    if (res.committed) {
      _selectIfUnset(deviceKey);
    } else if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  }

  void _restoreIgnoredTagImpl(String deviceKey) {
    if (_disposed || !_isEffectivelyIgnored(deviceKey)) return;
    final key = _overlayKey(deviceKey);
    _runOptimisticRegistryCommand(
      applyOverlay: (token) {
        _pendingIgnoreTokens.remove(key);
        _pendingRestoreTokens[key] = token;
        _selectIfUnset(deviceKey);
        return token;
      },
      runUnlocked: () => _restoreIgnoredTagUnlocked(deviceKey),
      clearOverlay: (token) {
        if (_pendingRestoreTokens[key] == token) {
          _pendingRestoreTokens.remove(key);
        }
      },
    );
  }

  Future<RegistryMutationResult> _forgetTagImpl(String deviceKey) =>
      _enqueueRegistryOp(() async {
        if (_disposed) {
          return RegistryMutationResult(
            committed: false,
            revision: _registry.revision,
            rejectedReason: 'disposed',
          );
        }
        final canonical = _overlayKey(deviceKey);
        final res = await _registry.execute(
          ForgetTargetCommand(deviceKey: deviceKey),
        );
        if (_disposed) return res;
        if (res.committed) {
          _transientConfigs.remove(deviceKey);
          _transientConfigs.remove(canonical);
          _deselectAndCancelIfSelected(canonical);
        } else if (res.error != null) {
          _lastError = res.error!.message;
        }
        _safeNotify();
        return res;
      });

  Future<RegistryMutationResult> _renameTagImpl(
    String deviceKey,
    String? label,
  ) => _enqueueRegistryOp(() async {
    if (_disposed) {
      return RegistryMutationResult(
        committed: false,
        revision: _registry.revision,
        rejectedReason: 'disposed',
      );
    }
    final res = await _registry.execute(
      RenameTargetCommand(deviceKey: deviceKey, label: label),
    );
    if (_disposed) return res;
    if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  });

  Future<RegistryMutationResult> _addLanEndpointUnlocked({
    required String host,
    int port = 2446,
    String? name,
  }) async {
    if (_disposed) {
      return RegistryMutationResult(
        committed: false,
        revision: _registry.revision,
        rejectedReason: 'disposed',
      );
    }
    final endpoint = LanEndpoint.tryParse(host, port);
    if (endpoint == null) {
      return RegistryMutationResult(
        committed: false,
        revision: _registry.revision,
        error: const RegistryError(
          code: RegistryErrorCode.invalidInput,
          message: 'Invalid LAN host or port',
        ),
      );
    }
    final key = 'lan:${endpoint.host}:${endpoint.port}';
    final res = await _registry.execute(
      SetManualLanEndpointCommand(endpoint: endpoint, name: name),
    );
    if (_disposed) return res;
    if (res.committed) {
      _selectedTargetId = key;
      _selectedFallbackTag = _registry.findProjectedTag(key);
      _lastError = null;
      if (!isUploading) {
        unawaited(probeTagByKey(key, force: true));
      }
    } else if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  }

  bool _addLanEndpointImpl({
    required String host,
    int port = 2446,
    String? name,
  }) {
    if (_disposed) return false;
    final endpoint = LanEndpoint.tryParse(host, port);
    if (endpoint == null) return false;
    final key = 'lan:${endpoint.host}:${endpoint.port}';
    _runOptimisticRegistryCommand(
      applyOverlay: (token) {
        _pendingLanEndpoints[key] = (token: token, endpoint: endpoint);
        _pendingIgnoreTokens.remove(key);
        _pendingClaimTokens[key] = token;
        _selectedTargetId = key;
        _selectedFallbackTag = frb_ble.DiscoveredDisplay(
          deviceKey: key,
          scanGeneration: BigInt.zero,
          localName: (name != null && name.trim().isNotEmpty)
              ? name.trim()
              : '${endpoint.host}:${endpoint.port}',
          rssi: null,
          hasMsd: false,
        );
        _lastError = null;
        return token;
      },
      runUnlocked: () =>
          _addLanEndpointUnlocked(host: host, port: port, name: name),
      clearOverlay: (token) {
        if (_pendingLanEndpoints[key]?.token == token) {
          _pendingLanEndpoints.remove(key);
        }
        if (_pendingClaimTokens[key] == token) {
          _pendingClaimTokens.remove(key);
        }
      },
    );
    return true;
  }
}
