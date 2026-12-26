part of 'device_registry.dart';

extension _DeviceRegistryAliasApply on DeviceRegistry {
  _AppliedCommand _applyRecordVerifiedAlias(
    DeviceRegistrySnapshot current,
    RecordVerifiedAliasCommand cmd,
  ) {
    final hw = cmd.hardwareId.trim();
    if (hw.isEmpty || cmd.deviceKey.trim().isEmpty) {
      return const _AppliedCommand(
        error: RegistryError(
          code: RegistryErrorCode.invalidInput,
          message: 'deviceKey and hardwareId must not be empty',
        ),
      );
    }
    final list = List<RememberedTarget>.from(current.targets);
    final hwIdx = list.indexWhere(
      (t) =>
          t.hardwareId == hw ||
          (t.hardwareId == null &&
              normalizeHardwareMac(t.legacyDeviceKey) == hw),
    );
    final keyIdx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));

    if (keyIdx < 0 && hwIdx < 0) {
      return const _AppliedCommand(rejectedReason: 'not_remembered');
    }

    // Single target matched (either by key, by hardwareId, or both point to same target).
    if (keyIdx < 0 || hwIdx < 0 || keyIdx == hwIdx) {
      final idx = hwIdx >= 0 ? hwIdx : keyIdx;
      final existing = list[idx];
      if (existing.hardwareId != null && existing.hardwareId != hw) {
        // Conflicting hardware evidence on the same key: flag conflict!
        final flagged = existing.copyWith(
          identityConflict: true,
          conflictReason:
              'Key "${cmd.deviceKey}" presented conflicting hardwareId "$hw" vs "${existing.hardwareId}"',
          bindingRevision: existing.bindingRevision + 1,
        );
        list[idx] = flagged;
        return _AppliedCommand(
          next: DeviceRegistrySnapshot(
            revision: current.revision,
            nextMembershipGeneration: current.nextMembershipGeneration,
            targets: List.unmodifiable(list),
            extraRootFields: current.extraRootFields,
          ),
          targetId: flagged.targetId,
          membershipGeneration: flagged.membershipGeneration,
          profileRevision: flagged.profileRevision,
        );
      }

      final aliases = List<String>.from(existing.verifiedAliases);
      if (cmd.deviceKey != existing.targetId &&
          cmd.deviceKey != existing.legacyDeviceKey &&
          !aliases.contains(cmd.deviceKey)) {
        aliases.add(cmd.deviceKey);
      }
      final routes = List<VerifiedRouteBinding>.from(existing.verifiedRoutes);
      if (cmd.route != null) {
        _upsertVerifiedRoute(routes, cmd.route!);
      }

      final updated = existing.copyWith(
        hardwareId: hw,
        verifiedAliases: List.unmodifiable(aliases),
        verifiedRoutes: List.unmodifiable(routes),
        bindingRevision: existing.bindingRevision + 1,
      );
      list[idx] = updated;
      return _AppliedCommand(
        next: DeviceRegistrySnapshot(
          revision: current.revision,
          nextMembershipGeneration: current.nextMembershipGeneration,
          targets: List.unmodifiable(list),
          extraRootFields: current.extraRootFields,
        ),
        targetId: updated.targetId,
        membershipGeneration: updated.membershipGeneration,
        profileRevision: updated.profileRevision,
      );
    }

    // Two distinct remembered targets are proven to share the same verified hardwareId.
    // Merge defensively: if user preferences conflict, preserve both records and flag conflict!
    final primary = list[hwIdx];
    final secondary = list[keyIdx];
    final labelsConflict =
        primary.userLabel != null &&
        secondary.userLabel != null &&
        primary.userLabel != secondary.userLabel;
    final prefsConflict =
        primary.claimed != secondary.claimed ||
        primary.ignored != secondary.ignored ||
        labelsConflict;

    if (prefsConflict) {
      const reason =
          'Verified hardware alias links two remembered targets with conflicting user preferences';
      list[hwIdx] = primary.copyWith(
        identityConflict: true,
        conflictReason: reason,
        bindingRevision: primary.bindingRevision + 1,
      );
      list[keyIdx] = secondary.copyWith(
        identityConflict: true,
        conflictReason: reason,
        bindingRevision: secondary.bindingRevision + 1,
      );
      return _AppliedCommand(
        next: DeviceRegistrySnapshot(
          revision: current.revision,
          nextMembershipGeneration: current.nextMembershipGeneration,
          targets: List.unmodifiable(list),
          extraRootFields: current.extraRootFields,
        ),
        targetId: primary.targetId,
        membershipGeneration: primary.membershipGeneration,
        profileRevision: primary.profileRevision,
      );
    }

    // Compatible preferences: consolidate secondary aliases & routes into primary.
    final mergedAliases =
        <String>{
            ...primary.verifiedAliases,
            secondary.legacyDeviceKey,
            ...secondary.verifiedAliases,
            cmd.deviceKey,
          }
          ..remove(primary.targetId)
          ..remove(primary.legacyDeviceKey);

    final mergedRoutes = List<VerifiedRouteBinding>.from(
      primary.verifiedRoutes,
    );
    for (final r in secondary.verifiedRoutes) {
      _upsertVerifiedRoute(mergedRoutes, r);
    }
    if (cmd.route != null) {
      _upsertVerifiedRoute(mergedRoutes, cmd.route!);
    }

    final mergedConfig = secondary.cachedConfig != null
        ? DeviceRegistry.mergeCachedConfig(
            primary.cachedConfig,
            secondary.cachedConfig!,
          )
        : primary.cachedConfig;
    final configChanged = !_DeviceRegistryProjection._configsEqual(
      primary.cachedConfig,
      mergedConfig,
    );

    final consolidated = primary.copyWith(
      hardwareId: hw,
      verifiedAliases: List.unmodifiable(mergedAliases),
      verifiedRoutes: List.unmodifiable(mergedRoutes),
      userLabel: primary.userLabel ?? secondary.userLabel,
      observedLocalName:
          primary.observedLocalName ?? secondary.observedLocalName,
      manualLanEndpoint:
          primary.manualLanEndpoint ?? secondary.manualLanEndpoint,
      cachedConfig: mergedConfig,
      profileRevision: configChanged
          ? primary.profileRevision + 1
          : primary.profileRevision,
      bindingRevision: primary.bindingRevision + 1,
    );
    list[hwIdx] = consolidated;
    list.removeAt(keyIdx);
    return _AppliedCommand(
      next: DeviceRegistrySnapshot(
        revision: current.revision,
        nextMembershipGeneration: current.nextMembershipGeneration,
        targets: List.unmodifiable(list),
        extraRootFields: current.extraRootFields,
      ),
      targetId: consolidated.targetId,
      membershipGeneration: consolidated.membershipGeneration,
      profileRevision: consolidated.profileRevision,
    );
  }

  static void _upsertVerifiedRoute(
    List<VerifiedRouteBinding> routes,
    VerifiedRouteBinding incoming,
  ) {
    final existingIdx = routes.indexWhere(
      (r) => r.kind == incoming.kind && r.address == incoming.address,
    );
    if (existingIdx >= 0) {
      routes[existingIdx] = incoming;
    } else {
      routes.add(incoming);
    }
  }
}
