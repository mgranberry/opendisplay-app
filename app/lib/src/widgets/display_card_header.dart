part of 'display_studio_card.dart';

extension _DisplayCardHeader on _DisplayStudioCardState {
  Widget _buildHeader(
    frb_ble.DiscoveredDisplay tag,
    frb_ble.ProbedDisplayConfig? cfg,
    int effectiveWire,
  ) {
    final name = _resolvedTitle(tag, cfg);
    final diag = _diagonalLabel(cfg);
    final hwDetails = _hardwareDetails(cfg);
    final batteryPill = _buildBatteryPill(tag);

    Widget subtitleWidget;
    if (widget.isUploadingThis) {
      subtitleWidget = Text(
        _humanPhase(widget.progress?.stage),
        style: const TextStyle(
          fontSize: 12.5,
          fontWeight: FontWeight.w600,
          color: StudioColors.terracotta,
        ),
      );
    } else if (widget.isProbing) {
      subtitleWidget = const Row(
        children: [
          SizedBox(
            width: 10,
            height: 10,
            child: CircularProgressIndicator(
              strokeWidth: 1.8,
              color: StudioColors.terracotta,
            ),
          ),
          SizedBox(width: 6),
          Text(
            'Reading display…',
            style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
          ),
        ],
      );
    } else if (cfg != null && cfg.panelWidth > 0) {
      final dots = _paletteDots(effectiveWire);
      final specLine = [
        ?diag,
        '${cfg.panelWidth} × ${cfg.panelHeight}',
        _schemeLabel(effectiveWire),
      ].join(' · ');
      subtitleWidget = Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Flexible(
                child: Text(
                  specLine,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    fontSize: 12,
                    color: StudioColors.mutedInk,
                  ),
                ),
              ),
              const SizedBox(width: 6),
              for (final c in dots)
                Container(
                  width: 7,
                  height: 7,
                  margin: const EdgeInsets.only(right: 3),
                  decoration: BoxDecoration(
                    color: c,
                    shape: BoxShape.circle,
                    border: Border.all(
                      color: StudioColors.hairline,
                      width: 0.7,
                    ),
                  ),
                ),
            ],
          ),
          if (hwDetails != null) ...[
            const SizedBox(height: 1),
            Text(
              hwDetails,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                fontSize: 11,
                color: StudioColors.mutedInk.withValues(alpha: 0.85),
              ),
            ),
          ],
        ],
      );
    } else {
      subtitleWidget = Text(
        widget.isHeard ? 'Nearby display' : 'Remembered · not heard yet',
        style: const TextStyle(fontSize: 12, color: StudioColors.mutedInk),
      );
    }

    final routeAvailability =
        widget.routeAvailability ??
        TransportRouteAvailability(
          bleConfigured:
              !widget.tag.deviceKey.startsWith('lan:') || !widget.isLan,
          bleAvailable: widget.isHeard && !widget.isLan,
          bleRssi: widget.isHeard ? tag.rssi : null,
          lanEndpoint: widget.lanEndpoint,
          lanAvailable: widget.isLan,
          preferredAutoRoute: widget.isLan
              ? 'lan'
              : (widget.isHeard ? 'ble' : null),
        );

    return Row(
      crossAxisAlignment: CrossAxisAlignment.center,
      children: [
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(
                children: [
                  Flexible(
                    child: Text(
                      name,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: const TextStyle(
                        fontSize: 16,
                        fontWeight: FontWeight.w600,
                        color: StudioColors.charcoal,
                      ),
                    ),
                  ),
                  const SizedBox(width: 8),
                  if (batteryPill != null) ...[
                    batteryPill,
                    const SizedBox(width: 6),
                  ],
                  if (widget.isClaimed)
                    Container(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 7,
                        vertical: 2,
                      ),
                      decoration: BoxDecoration(
                        color: StudioColors.sageSuccess.withValues(alpha: 0.12),
                        borderRadius: BorderRadius.circular(StudioRadii.pill),
                      ),
                      child: const Row(
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          Icon(
                            Icons.check_circle,
                            size: 11,
                            color: StudioColors.sageSuccess,
                          ),
                          SizedBox(width: 3),
                          Text(
                            'Claimed',
                            style: TextStyle(
                              fontSize: 10.5,
                              fontWeight: FontWeight.w600,
                              color: StudioColors.sageSuccess,
                            ),
                          ),
                        ],
                      ),
                    )
                  else
                    Container(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 7,
                        vertical: 2,
                      ),
                      decoration: BoxDecoration(
                        color: widget.isHeard
                            ? StudioColors.terracottaSoft
                            : StudioColors.pillSurface,
                        borderRadius: BorderRadius.circular(StudioRadii.pill),
                      ),
                      child: Text(
                        widget.isHeard ? 'Discovered' : 'Sleeping',
                        style: TextStyle(
                          fontSize: 10.5,
                          fontWeight: FontWeight.w600,
                          color: widget.isHeard
                              ? StudioColors.terracotta
                              : StudioColors.mutedInk,
                        ),
                      ),
                    ),
                ],
              ),
              if (routeAvailability.hasLan ||
                  routeAvailability.bleConfigured ||
                  _companion.state.supported) ...[
                const SizedBox(height: 5),
                Wrap(
                  spacing: 6,
                  runSpacing: 4,
                  crossAxisAlignment: WrapCrossAlignment.center,
                  children: [
                    TransportAvailabilityStrip(
                      availability: routeAvailability,
                      compact: true,
                      keyPrefix: 'display_route_${tag.deviceKey}',
                      onToggleRoute: widget.onToggleRoutePreference,
                    ),
                    if (_companion.state.supported)
                      InkWell(
                        onTap: _companion.state.busy
                            ? null
                            : () => unawaited(_companion.toggle()),
                        borderRadius: BorderRadius.circular(StudioRadii.pill),
                        child: Container(
                          padding: const EdgeInsets.symmetric(
                            horizontal: 7,
                            vertical: 2,
                          ),
                          decoration: BoxDecoration(
                            color: _companion.state.associated
                                ? StudioColors.sageSuccess.withValues(
                                    alpha: 0.14,
                                  )
                                : StudioColors.pillSurface,
                            borderRadius: BorderRadius.circular(
                              StudioRadii.pill,
                            ),
                            border: Border.all(
                              color: _companion.state.associated
                                  ? StudioColors.sageSuccess.withValues(
                                      alpha: 0.45,
                                    )
                                  : StudioColors.hairline,
                            ),
                          ),
                          child: Text(
                            _companion.state.busy
                                ? '...'
                                : _companion.state.associated
                                ? (_companion.state.present
                                      ? 'CDM · Ready'
                                      : 'CDM Paired')
                                : 'Pair BG',
                            style: TextStyle(
                              fontSize: 10,
                              fontWeight: FontWeight.w700,
                              color: _companion.state.associated
                                  ? StudioColors.sageSuccess
                                  : StudioColors.mutedInk,
                            ),
                          ),
                        ),
                      ),
                  ],
                ),
              ],
              const SizedBox(height: 4),
              subtitleWidget,
            ],
          ),
        ),
        const SizedBox(width: 8),
        _SignalBars(rssi: routeAvailability.bleAvailable ? tag.rssi : null),
      ],
    );
  }
}
