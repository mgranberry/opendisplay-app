// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../mock/studio_mocks.dart';
import '../theme/studio_theme.dart';
import '../widgets/studio_primitives.dart';

/// Sample photo presets screen (OD-129 offline reference subjects).
/// Platform-agnostic, zero Android imports.
class PresetsScreen extends StatelessWidget {
  const PresetsScreen({super.key});

  @override
  Widget build(BuildContext context) {
    return ListView(
      key: const ValueKey('presets_view'),
      padding: const EdgeInsets.all(16),
      children: [
        StudioCardSection(
          title: 'Sample Photo Presets',
          subtitle: 'Offline reference subjects for dithering evaluation',
          child: Column(
            children: [
              for (final sample in kMockSamplePhotos) ...[
                ListTile(
                  contentPadding: EdgeInsets.zero,
                  leading: const Icon(
                    Icons.photo_library_outlined,
                    color: StudioColors.terracotta,
                  ),
                  title: Text(
                    sample.title,
                    style: const TextStyle(fontWeight: FontWeight.w600),
                  ),
                  subtitle: Text(
                    '${sample.subtitle} · Recommended: ${sample.recommendedAlgorithm}',
                    style: const TextStyle(fontSize: 12),
                  ),
                ),
                if (sample != kMockSamplePhotos.last) const Divider(height: 8),
              ],
            ],
          ),
        ),
      ],
    );
  }
}
