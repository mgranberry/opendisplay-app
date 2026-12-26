part of 'device_registry.dart';

class _AppliedCommand {
  const _AppliedCommand({
    this.next,
    this.targetId,
    this.membershipGeneration,
    this.profileRevision,
    this.rejectedReason,
    this.error,
  });

  final DeviceRegistrySnapshot? next;
  final String? targetId;
  final int? membershipGeneration;
  final int? profileRevision;
  final String? rejectedReason;
  final RegistryError? error;
}

extension _DeviceRegistryCommandsApply on DeviceRegistry {
  _AppliedCommand _applyCommand(
    DeviceRegistrySnapshot current,
    RegistryCommand command,
  ) {
    return switch (command) {
      ClaimTargetCommand c => _applyClaim(current, c),
      IgnoreTargetCommand c => _applyIgnore(current, c),
      RestoreIgnoredTargetCommand c => _applyRestoreIgnored(current, c),
      ForgetTargetCommand c => _applyForget(current, c),
      RenameTargetCommand c => _applyRename(current, c),
      SetManualLanEndpointCommand c => _applySetManualLan(current, c),
      ApplyProbeMetadataCommand c => _applyProbeMetadata(current, c),
      RecordVerifiedAliasCommand c => _applyRecordVerifiedAlias(current, c),
    };
  }

  _AppliedCommand _applyClaim(
    DeviceRegistrySnapshot current,
    ClaimTargetCommand cmd,
  ) {
    if (cmd.deviceKey.trim().isEmpty) {
      return const _AppliedCommand(
        error: RegistryError(
          code: RegistryErrorCode.invalidInput,
          message: 'deviceKey must not be empty',
        ),
      );
    }
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));
    final obs = activeObservationFor(cmd.deviceKey);

    if (idx >= 0) {
      final existing = list[idx];
      final updated = existing.copyWith(
        claimed: true,
        ignored: false,
        observedLocalName:
            existing.observedLocalName ??
            cmd.observedLocalName ??
            obs?.localName,
        hasMsd: existing.hasMsd || (cmd.hasMsd ?? obs?.hasMsd ?? false),
        batteryMv: existing.batteryMv ?? cmd.batteryMv ?? obs?.batteryMv,
        temperatureC:
            existing.temperatureC ?? cmd.temperatureC ?? obs?.temperatureC,
        manualLanEndpoint:
            existing.manualLanEndpoint ??
            cmd.manualLanEndpoint ??
            obs?.lanEndpoint,
        hardwareId: existing.hardwareId ?? cmd.hardwareId ?? obs?.hardwareId,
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

    final gen = current.nextMembershipGeneration;
    final created = RememberedTarget(
      targetId: cmd.deviceKey,
      legacyDeviceKey: cmd.deviceKey,
      membershipGeneration: gen,
      bindingRevision: 1,
      hardwareId: cmd.hardwareId ?? obs?.hardwareId,
      claimed: true,
      ignored: false,
      observedLocalName: cmd.observedLocalName ?? obs?.localName,
      hasMsd: cmd.hasMsd ?? obs?.hasMsd ?? false,
      batteryMv: cmd.batteryMv ?? obs?.batteryMv,
      temperatureC: cmd.temperatureC ?? obs?.temperatureC,
      manualLanEndpoint: cmd.manualLanEndpoint ?? obs?.lanEndpoint,
    );
    list.add(created);
    return _AppliedCommand(
      next: DeviceRegistrySnapshot(
        revision: current.revision,
        nextMembershipGeneration: gen + 1,
        targets: List.unmodifiable(list),
        extraRootFields: current.extraRootFields,
      ),
      targetId: created.targetId,
      membershipGeneration: created.membershipGeneration,
      profileRevision: created.profileRevision,
    );
  }

  _AppliedCommand _applyIgnore(
    DeviceRegistrySnapshot current,
    IgnoreTargetCommand cmd,
  ) {
    if (cmd.deviceKey.trim().isEmpty) {
      return const _AppliedCommand(
        error: RegistryError(
          code: RegistryErrorCode.invalidInput,
          message: 'deviceKey must not be empty',
        ),
      );
    }
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));
    final obs = activeObservationFor(cmd.deviceKey);

    if (idx >= 0) {
      final existing = list[idx];
      final updated = existing.copyWith(
        claimed: false,
        ignored: true,
        observedLocalName:
            existing.observedLocalName ??
            cmd.observedLocalName ??
            obs?.localName,
        hasMsd: existing.hasMsd || (cmd.hasMsd ?? obs?.hasMsd ?? false),
        batteryMv: existing.batteryMv ?? cmd.batteryMv ?? obs?.batteryMv,
        temperatureC:
            existing.temperatureC ?? cmd.temperatureC ?? obs?.temperatureC,
        manualLanEndpoint:
            existing.manualLanEndpoint ??
            cmd.manualLanEndpoint ??
            obs?.lanEndpoint,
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

    final gen = current.nextMembershipGeneration;
    final created = RememberedTarget(
      targetId: cmd.deviceKey,
      legacyDeviceKey: cmd.deviceKey,
      membershipGeneration: gen,
      bindingRevision: 1,
      claimed: false,
      ignored: true,
      observedLocalName: cmd.observedLocalName ?? obs?.localName,
      hasMsd: cmd.hasMsd ?? obs?.hasMsd ?? false,
      batteryMv: cmd.batteryMv ?? obs?.batteryMv,
      temperatureC: cmd.temperatureC ?? obs?.temperatureC,
      manualLanEndpoint: cmd.manualLanEndpoint ?? obs?.lanEndpoint,
    );
    list.add(created);
    return _AppliedCommand(
      next: DeviceRegistrySnapshot(
        revision: current.revision,
        nextMembershipGeneration: gen + 1,
        targets: List.unmodifiable(list),
        extraRootFields: current.extraRootFields,
      ),
      targetId: created.targetId,
      membershipGeneration: created.membershipGeneration,
      profileRevision: created.profileRevision,
    );
  }

  _AppliedCommand _applyRestoreIgnored(
    DeviceRegistrySnapshot current,
    RestoreIgnoredTargetCommand cmd,
  ) {
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));
    if (idx < 0 || !list[idx].ignored) {
      return _AppliedCommand(
        targetId: idx >= 0 ? list[idx].targetId : null,
        rejectedReason: 'not_ignored',
      );
    }
    final updated = list[idx].copyWith(ignored: false);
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

  _AppliedCommand _applyForget(
    DeviceRegistrySnapshot current,
    ForgetTargetCommand cmd,
  ) {
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));
    if (idx < 0) {
      return const _AppliedCommand(rejectedReason: 'not_found');
    }
    final removed = list.removeAt(idx);
    // Keep nextMembershipGeneration monotonic (never decremented) so re-adding
    // the same target always receives a strictly higher generation.
    return _AppliedCommand(
      next: DeviceRegistrySnapshot(
        revision: current.revision,
        nextMembershipGeneration: current.nextMembershipGeneration,
        targets: List.unmodifiable(list),
        extraRootFields: current.extraRootFields,
      ),
      targetId: removed.targetId,
      membershipGeneration: removed.membershipGeneration,
      profileRevision: removed.profileRevision,
    );
  }

  _AppliedCommand _applyRename(
    DeviceRegistrySnapshot current,
    RenameTargetCommand cmd,
  ) {
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));
    if (idx < 0) {
      return const _AppliedCommand(rejectedReason: 'not_found');
    }
    final normalized = cmd.label?.trim();
    final nextLabel = (normalized == null || normalized.isEmpty)
        ? null
        : normalized;
    final updated = list[idx].copyWith(userLabel: nextLabel);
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

  _AppliedCommand _applySetManualLan(
    DeviceRegistrySnapshot current,
    SetManualLanEndpointCommand cmd,
  ) {
    final key = 'lan:${cmd.endpoint.host}:${cmd.endpoint.port}';
    final trimmedName = cmd.name?.trim();
    final hasCustomName = trimmedName != null && trimmedName.isNotEmpty;
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(key));

    if (idx >= 0) {
      final existing = list[idx];
      final updated = existing.copyWith(
        claimed: true,
        ignored: false,
        manualLanEndpoint: cmd.endpoint,
        userLabel: hasCustomName ? trimmedName : existing.userLabel,
        observedLocalName:
            existing.observedLocalName ??
            '${cmd.endpoint.host}:${cmd.endpoint.port}',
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

    final gen = current.nextMembershipGeneration;
    final created = RememberedTarget(
      targetId: key,
      legacyDeviceKey: key,
      membershipGeneration: gen,
      bindingRevision: 1,
      claimed: true,
      ignored: false,
      userLabel: hasCustomName ? trimmedName : null,
      observedLocalName: hasCustomName
          ? trimmedName
          : '${cmd.endpoint.host}:${cmd.endpoint.port}',
      manualLanEndpoint: cmd.endpoint,
    );
    list.add(created);
    return _AppliedCommand(
      next: DeviceRegistrySnapshot(
        revision: current.revision,
        nextMembershipGeneration: gen + 1,
        targets: List.unmodifiable(list),
        extraRootFields: current.extraRootFields,
      ),
      targetId: created.targetId,
      membershipGeneration: created.membershipGeneration,
      profileRevision: created.profileRevision,
    );
  }

  _AppliedCommand _applyProbeMetadata(
    DeviceRegistrySnapshot current,
    ApplyProbeMetadataCommand cmd,
  ) {
    if (cmd.config.panelWidth <= 0 || cmd.config.panelHeight <= 0) {
      return const _AppliedCommand(rejectedReason: 'invalid_profile');
    }
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));
    if (idx < 0) {
      // Probes can NEVER create membership or revive a forgotten target.
      return const _AppliedCommand(rejectedReason: 'not_remembered');
    }
    final existing = list[idx];
    if (existing.membershipGeneration != cmd.expectedMembershipGeneration) {
      // Stale generation (e.g. forgotten and re-added before delayed probe returned).
      return _AppliedCommand(
        targetId: existing.targetId,
        membershipGeneration: existing.membershipGeneration,
        profileRevision: existing.profileRevision,
        rejectedReason: 'stale_membership_generation',
      );
    }
    if (cmd.expectedProfileRevision != null &&
        existing.profileRevision > cmd.expectedProfileRevision!) {
      return _AppliedCommand(
        targetId: existing.targetId,
        membershipGeneration: existing.membershipGeneration,
        profileRevision: existing.profileRevision,
        rejectedReason: 'stale_profile_revision',
      );
    }

    final merged = DeviceRegistry.mergeCachedConfig(
      existing.cachedConfig,
      cmd.config,
    );
    final configChanged = !_DeviceRegistryProjection._configsEqual(
      existing.cachedConfig,
      merged,
    );

    var nextHardwareId = existing.hardwareId;
    var nextRoutes = existing.verifiedRoutes;
    var bindingChanged = false;

    if (cmd.hardwareId != null &&
        cmd.hardwareId!.isNotEmpty &&
        existing.hardwareId == null) {
      nextHardwareId = cmd.hardwareId;
      bindingChanged = true;
    }
    if (cmd.observedRoute != null &&
        !existing.verifiedRoutes.contains(cmd.observedRoute)) {
      nextRoutes = List.unmodifiable([
        ...existing.verifiedRoutes,
        cmd.observedRoute!,
      ]);
      bindingChanged = true;
    }

    if (!configChanged && !bindingChanged) {
      return _AppliedCommand(
        targetId: existing.targetId,
        membershipGeneration: existing.membershipGeneration,
        profileRevision: existing.profileRevision,
        rejectedReason: 'unchanged',
      );
    }

    // Notice: userLabel, claimed, ignored, and membershipGeneration are NEVER touched!
    final updated = existing.copyWith(
      cachedConfig: merged,
      profileRevision: configChanged
          ? existing.profileRevision + 1
          : existing.profileRevision,
      hardwareId: nextHardwareId,
      verifiedRoutes: nextRoutes,
      bindingRevision: bindingChanged
          ? existing.bindingRevision + 1
          : existing.bindingRevision,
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
}
