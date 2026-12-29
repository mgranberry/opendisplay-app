part of 'display_studio_card.dart';

class _FloatingFramePill extends StatelessWidget {
  const _FloatingFramePill({
    required this.icon,
    required this.label,
    required this.onTap,
  });

  final IconData icon;
  final String label;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return Material(
      color: StudioColors.charcoal.withValues(alpha: 0.72),
      borderRadius: BorderRadius.circular(StudioRadii.pill),
      child: InkWell(
        borderRadius: BorderRadius.circular(StudioRadii.pill),
        onTap: onTap,
        child: Padding(
          padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(icon, size: 14, color: Colors.white),
              const SizedBox(width: 5),
              Text(
                label,
                style: const TextStyle(
                  fontSize: 11.5,
                  fontWeight: FontWeight.w600,
                  color: Colors.white,
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }
}

class _SignalBars extends StatelessWidget {
  const _SignalBars({required this.rssi});

  final int? rssi;

  @override
  Widget build(BuildContext context) {
    final strength = rssi == null
        ? 0
        : rssi! >= -62
        ? 4
        : rssi! >= -74
        ? 3
        : rssi! >= -85
        ? 2
        : 1;
    return Row(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.end,
      children: [
        for (var i = 1; i <= 4; i++)
          Container(
            width: 3.5,
            height: 4.0 + i * 3.0,
            margin: const EdgeInsets.only(left: 2),
            decoration: BoxDecoration(
              color: i <= strength
                  ? StudioColors.sageSuccess
                  : StudioColors.hairline,
              borderRadius: BorderRadius.circular(1.5),
            ),
          ),
      ],
    );
  }
}

class _EpaperChannelColorBars extends StatelessWidget {
  const _EpaperChannelColorBars({
    required this.channels,
    required this.aspectRatio,
    required this.label,
    required this.busy,
  });

  final List<Color> channels;
  final double aspectRatio;
  final String label;
  final bool busy;

  @override
  Widget build(BuildContext context) {
    return RepaintBoundary(
      child: Container(
        padding: const EdgeInsets.all(8),
        decoration: BoxDecoration(
          color: StudioColors.paperMat,
          borderRadius: BorderRadius.circular(12),
          border: Border.all(color: StudioColors.paperMatBorder),
        ),
        child: AspectRatio(
          aspectRatio: aspectRatio,
          child: Container(
            decoration: BoxDecoration(
              color: StudioColors.epaperSubstrate,
              borderRadius: BorderRadius.circular(4),
              border: Border.all(color: StudioColors.epaperInnerBorder),
            ),
            clipBehavior: Clip.antiAlias,
            child: Stack(
              fit: StackFit.expand,
              children: [
                Row(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    for (var i = 0; i < channels.length; i++)
                      Expanded(
                        child: Container(
                          decoration: BoxDecoration(
                            color: channels[i],
                            border: i < channels.length - 1
                                ? Border(
                                    right: BorderSide(
                                      color: StudioColors.charcoal.withValues(
                                        alpha: 0.08,
                                      ),
                                      width: 1,
                                    ),
                                  )
                                : null,
                          ),
                        ),
                      ),
                  ],
                ),
                DecoratedBox(
                  decoration: BoxDecoration(
                    gradient: LinearGradient(
                      begin: Alignment.topCenter,
                      end: Alignment.bottomCenter,
                      colors: [
                        const Color(0xFFF4F1EA).withValues(alpha: 0.06),
                        const Color(0xFF1F1D1A).withValues(alpha: 0.12),
                      ],
                    ),
                  ),
                ),
                Align(
                  alignment: Alignment.bottomCenter,
                  child: Padding(
                    padding: const EdgeInsets.only(bottom: 10),
                    child: Container(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 11,
                        vertical: 5,
                      ),
                      decoration: BoxDecoration(
                        color: const Color(0xFFFAF7F2).withValues(alpha: 0.90),
                        borderRadius: BorderRadius.circular(StudioRadii.pill),
                        border: Border.all(color: StudioColors.hairline),
                      ),
                      child: Row(
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          if (busy) ...[
                            const SizedBox(
                              width: 11,
                              height: 11,
                              child: CircularProgressIndicator(
                                strokeWidth: 1.8,
                                color: StudioColors.terracotta,
                              ),
                            ),
                            const SizedBox(width: 6),
                          ],
                          Flexible(
                            child: Text(
                              label,
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                              style: const TextStyle(
                                fontSize: 11.5,
                                fontWeight: FontWeight.w600,
                                color: StudioColors.charcoal,
                              ),
                            ),
                          ),
                        ],
                      ),
                    ),
                  ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }
}
