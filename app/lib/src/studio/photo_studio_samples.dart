import 'dart:math' as math;
import 'dart:typed_data';

import '../mock/studio_mocks.dart';
import 'photo_studio_models.dart';

/// Generates deterministic sample RGBA8888 photos matching [kMockSamplePhotos]
/// so demo mode and tests render rich previews without asset-bundle I/O.
List<PhotoStudioSampleAsset> buildDefaultStudioSampleAssets({
  int width = 96,
  int height = 72,
}) {
  Uint8List makePortrait() {
    final buf = Uint8List(width * height * 4);
    for (var y = 0; y < height; y++) {
      for (var x = 0; x < width; x++) {
        final nx = x / width;
        final ny = y / height;
        final dx = nx - 0.5;
        final dy = ny - 0.55;
        final dist = math.sqrt(dx * dx + dy * dy);
        int r, g, b;
        if (dist < 0.24 && ny > 0.52 && ny < 0.78) {
          r = 198;
          g = 52;
          b = 44;
        } else if (dist < 0.34) {
          r = (224 - dist * 120).round().clamp(0, 255);
          g = (182 - dist * 130).round().clamp(0, 255);
          b = (138 - dist * 140).round().clamp(0, 255);
        } else {
          r = (140 + (1 - ny) * 70 + math.sin(nx * 9) * 18).round().clamp(
            0,
            255,
          );
          g = (132 + (1 - ny) * 65 + math.cos(ny * 7) * 16).round().clamp(
            0,
            255,
          );
          b = (102 + (1 - ny) * 55).round().clamp(0, 255);
        }
        final i = (y * width + x) * 4;
        buf[i] = r;
        buf[i + 1] = g;
        buf[i + 2] = b;
        buf[i + 3] = 255;
      }
    }
    return buf;
  }

  Uint8List makeMountainDusk() {
    final buf = Uint8List(width * height * 4);
    for (var y = 0; y < height; y++) {
      for (var x = 0; x < width; x++) {
        final nx = x / width;
        final ny = y / height;
        final ridge = 0.52 + 0.14 * math.sin(nx * 6.5) - 0.08 * math.cos(nx * 13);
        int r, g, b;
        if (ny < ridge) {
          r = (232 - ny * 70).round().clamp(0, 255);
          g = (150 - ny * 90).round().clamp(0, 255);
          b = (118 + ny * 60).round().clamp(0, 255);
        } else {
          r = (48 + (ny - ridge) * 40).round().clamp(0, 255);
          g = (52 + (ny - ridge) * 35).round().clamp(0, 255);
          b = (64 + (ny - ridge) * 45).round().clamp(0, 255);
        }
        final i = (y * width + x) * 4;
        buf[i] = r;
        buf[i + 1] = g;
        buf[i + 2] = b;
        buf[i + 3] = 255;
      }
    }
    return buf;
  }

  Uint8List makeBotanical() {
    final buf = Uint8List(width * height * 4);
    for (var y = 0; y < height; y++) {
      for (var x = 0; x < width; x++) {
        final nx = x / width;
        final ny = y / height;
        final stem = (nx - 0.5).abs() < 0.025 && ny > 0.18 && ny < 0.88;
        final leaf =
            ((nx - 0.5).abs() < 0.28 * math.sin(ny * math.pi)) &&
            ((y ~/ 6 + x ~/ 6) % 2 == 0);
        int r, g, b;
        if (stem) {
          r = 40;
          g = 72;
          b = 46;
        } else if (leaf) {
          r = 68;
          g = 114;
          b = 74;
        } else {
          r = 242;
          g = 238;
          b = 228;
        }
        final i = (y * width + x) * 4;
        buf[i] = r;
        buf[i + 1] = g;
        buf[i + 2] = b;
        buf[i + 3] = 255;
      }
    }
    return buf;
  }

  Uint8List makeSketch() {
    final buf = Uint8List(width * height * 4);
    for (var y = 0; y < height; y++) {
      for (var x = 0; x < width; x++) {
        final diag = ((x + y) % 10 == 0) || ((x - y).abs() % 14 == 0);
        final border = x < 6 || x >= width - 6 || y < 6 || y >= height - 6;
        final v = (diag || border) ? 34 : 244;
        final i = (y * width + x) * 4;
        buf[i] = v;
        buf[i + 1] = v;
        buf[i + 2] = (v - 4).clamp(0, 255);
        buf[i + 3] = 255;
      }
    }
    return buf;
  }

  final generators = [
    (makePortrait(), 0xFFC46A3B),
    (makeMountainDusk(), 0xFF9E5834),
    (makeBotanical(), 0xFF3E6B48),
    (makeSketch(), 0xFF1F1D1A),
  ];

  return [
    for (var i = 0; i < kMockSamplePhotos.length; i++)
      PhotoStudioSampleAsset(
        id: kMockSamplePhotos[i].id,
        title: kMockSamplePhotos[i].title,
        subtitle: kMockSamplePhotos[i].subtitle,
        width: width,
        height: height,
        rgba: generators[i].$1,
        accentColorValue: generators[i].$2,
        recommendedAlgorithm: kMockSamplePhotos[i].recommendedAlgorithm,
      ),
  ];
}
