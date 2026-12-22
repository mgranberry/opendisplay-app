import 'dart:math' as math;
import 'dart:typed_data';

import 'smart_crop_models.dart';

/// Pure, deterministic RGBA8888 smart-crop and saliency engine mirroring
/// `crates/od-photo/src/crop.rs` (`OD-56`).
///
/// Pipeline order before canonical palette dithering:
/// 1. EXIF orientation (`1..=8`)
/// 2. Device 90-degree rotation
/// 3. Flip horizontal / vertical
/// 4. Arbitrary radial user rotation (`-180..+180` deg CW)
/// 5. Saliency-guided or manual aspect crop
/// 6. Exact `panelWidth × panelHeight` bilinear resampling
abstract final class SmartCropEngine {
  static const int _saliencyGridMax = 64;

  /// Compute the Cover-mode normalized crop width/height fraction for
  /// [srcWidth] x [srcHeight] targeting [targetRatio].
  static (double, double) coverCropFraction(
    int srcWidth,
    int srcHeight,
    double targetRatio,
  ) {
    if (srcWidth <= 0 ||
        srcHeight <= 0 ||
        !targetRatio.isFinite ||
        targetRatio <= 0) {
      return (1.0, 1.0);
    }
    final srcRatio = srcWidth / srcHeight;
    if (srcRatio > targetRatio) {
      return ((targetRatio / srcRatio).clamp(0.01, 1.0), 1.0);
    }
    return (1.0, (srcRatio / targetRatio).clamp(0.01, 1.0));
  }

  /// Apply EXIF orientation tag (`1..=8`) to RGBA8888 pixels.
  static ({int width, int height, Uint8List rgba}) applyExifOrientation({
    required int width,
    required int height,
    required Uint8List rgba,
    int exifOrientation = 1,
  }) {
    if (width <= 0 || height <= 0 || rgba.length != width * height * 4) {
      return (width: width, height: height, rgba: rgba);
    }
    return switch (exifOrientation) {
      2 => (
        width: width,
        height: height,
        rgba: _flipRgba(width, height, rgba, flipH: true, flipV: false),
      ),
      3 => _rotateCardinal(width, height, rgba, 180),
      4 => (
        width: width,
        height: height,
        rgba: _flipRgba(width, height, rgba, flipH: false, flipV: true),
      ),
      5 => () {
        final rot = _rotateCardinal(width, height, rgba, 90);
        return (
          width: rot.width,
          height: rot.height,
          rgba: _flipRgba(
            rot.width,
            rot.height,
            rot.rgba,
            flipH: true,
            flipV: false,
          ),
        );
      }(),
      6 => _rotateCardinal(width, height, rgba, 90),
      7 => () {
        final rot = _rotateCardinal(width, height, rgba, 270);
        return (
          width: rot.width,
          height: rot.height,
          rgba: _flipRgba(
            rot.width,
            rot.height,
            rot.rgba,
            flipH: true,
            flipV: false,
          ),
        );
      }(),
      8 => _rotateCardinal(width, height, rgba, 270),
      _ => (width: width, height: height, rgba: Uint8List.fromList(rgba)),
    };
  }

  /// Apply EXIF orientation, device rotation, flip H/V, and radial user
  /// rotation (`-180..+180`) to produce the oriented source canvas on which
  /// the normalized [SmartCropRect] operates.
  static ({int width, int height, Uint8List rgba}) prepareOrientedSource({
    required int srcWidth,
    required int srcHeight,
    required Uint8List srcRgba,
    int exifOrientation = 1,
    int deviceRotationDeg = 0,
    bool flipHorizontal = false,
    bool flipVertical = false,
    double userRotationDeg = 0.0,
    int backgroundR = 255,
    int backgroundG = 255,
    int backgroundB = 255,
  }) {
    var cur = applyExifOrientation(
      width: srcWidth,
      height: srcHeight,
      rgba: srcRgba,
      exifOrientation: exifOrientation,
    );

    final normDev = ((deviceRotationDeg % 360) + 360) % 360;
    if (normDev == 90 || normDev == 180 || normDev == 270) {
      cur = _rotateCardinal(cur.width, cur.height, cur.rgba, normDev);
    }

    if (flipHorizontal || flipVertical) {
      cur = (
        width: cur.width,
        height: cur.height,
        rgba: _flipRgba(
          cur.width,
          cur.height,
          cur.rgba,
          flipH: flipHorizontal,
          flipV: flipVertical,
        ),
      );
    }

    if (userRotationDeg.abs() > 1e-6) {
      cur = _rotateArbitrary(
        cur.width,
        cur.height,
        cur.rgba,
        userRotationDeg,
        bgR: backgroundR,
        bgG: backgroundG,
        bgB: backgroundB,
      );
    }

    return cur;
  }

  /// Compute saliency focal center and optimal aspect-matched crop rectangle
  /// on an oriented RGBA8888 image.
  static SaliencyResult analyzeSaliency({
    required int width,
    required int height,
    required Uint8List rgba,
    required double targetAspectRatio,
  }) {
    final (normW, normH) = coverCropFraction(width, height, targetAspectRatio);
    if (width <= 0 || height <= 0 || rgba.length != width * height * 4) {
      return SaliencyResult(
        centerX: 0.5,
        centerY: 0.5,
        suggestedCrop: SmartCropRect(
          x: (1.0 - normW) * 0.5,
          y: (1.0 - normH) * 0.5,
          width: normW,
          height: normH,
        ),
        score: 0.0,
      );
    }

    final maxDim = math.max(width, height);
    final scale = math.min(1.0, _saliencyGridMax / maxDim);
    final gw = (width * scale).round().clamp(1, _saliencyGridMax);
    final gh = (height * scale).round().clamp(1, _saliencyGridMax);

    final luma = Float64List(gw * gh);
    final chroma = Float64List(gw * gh);
    var meanLuma = 0.0;

    for (var gy = 0; gy < gh; gy++) {
      final sy = ((gy + 0.5) * height / gh).floor().clamp(0, height - 1);
      for (var gx = 0; gx < gw; gx++) {
        final sx = ((gx + 0.5) * width / gw).floor().clamp(0, width - 1);
        final idx = (sy * width + sx) * 4;
        final r = rgba[idx] / 255.0;
        final g = rgba[idx + 1] / 255.0;
        final b = rgba[idx + 2] / 255.0;
        final y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        final maxC = math.max(r, math.max(g, b));
        final minC = math.min(r, math.min(g, b));
        luma[gy * gw + gx] = y;
        chroma[gy * gw + gx] = maxC - minC;
        meanLuma += y;
      }
    }
    meanLuma /= gw * gh;

    double sampleLuma(int x, int y) {
      final cx = x.clamp(0, gw - 1);
      final cy = y.clamp(0, gh - 1);
      return luma[cy * gw + cx];
    }

    final energy = Float64List(gw * gh);
    var totalEnergy = 0.0;
    var weightedX = 0.0;
    var weightedY = 0.0;

    for (var gy = 0; gy < gh; gy++) {
      for (var gx = 0; gx < gw; gx++) {
        final gxVal =
            -sampleLuma(gx - 1, gy - 1) +
            sampleLuma(gx + 1, gy - 1) -
            2.0 * sampleLuma(gx - 1, gy) +
            2.0 * sampleLuma(gx + 1, gy) -
            sampleLuma(gx - 1, gy + 1) +
            sampleLuma(gx + 1, gy + 1);
        final gyVal =
            -sampleLuma(gx - 1, gy - 1) -
            2.0 * sampleLuma(gx, gy - 1) -
            sampleLuma(gx + 1, gy - 1) +
            sampleLuma(gx - 1, gy + 1) +
            2.0 * sampleLuma(gx, gy + 1) +
            sampleLuma(gx + 1, gy + 1);
        final grad = math.sqrt(gxVal * gxVal + gyVal * gyVal);
        final contrast = (luma[gy * gw + gx] - meanLuma).abs();
        final sat = chroma[gy * gw + gx];

        final nx = (gx + 0.5) / gw;
        final ny = (gy + 0.5) / gh;
        final dx = nx - 0.5;
        final dy = ny - 0.5;
        final centerPrior =
            0.05 * (1.0 - math.min(1.0, math.sqrt(dx * dx + dy * dy)));

        final e = 0.55 * grad + 0.30 * contrast + 0.15 * sat + centerPrior;
        energy[gy * gw + gx] = e;
        totalEnergy += e;
        weightedX += nx * e;
        weightedY += ny * e;
      }
    }

    final winW = (normW * gw).round().clamp(1, gw);
    final winH = (normH * gh).round().clamp(1, gh);
    final stride = gw + 1;
    final satTbl = Float64List((gh + 1) * stride);
    for (var y = 0; y < gh; y++) {
      var rowSum = 0.0;
      for (var x = 0; x < gw; x++) {
        rowSum += energy[y * gw + x];
        satTbl[(y + 1) * stride + (x + 1)] =
            satTbl[y * stride + (x + 1)] + rowSum;
      }
    }

    var bestX = (gw - winW) ~/ 2;
    var bestY = (gh - winH) ~/ 2;
    var bestScore = -1.0;

    for (var y0 = 0; y0 <= gh - winH; y0++) {
      final y1 = y0 + winH;
      for (var x0 = 0; x0 <= gw - winW; x0++) {
        final x1 = x0 + winW;
        final sum =
            satTbl[y1 * stride + x1] -
            satTbl[y0 * stride + x1] -
            satTbl[y1 * stride + x0] +
            satTbl[y0 * stride + x0];
        if (sum > bestScore + 1e-12) {
          bestScore = sum;
          bestX = x0;
          bestY = y0;
        }
      }
    }

    final cropX = gw == winW
        ? 0.0
        : (bestX / (gw - winW)) * (1.0 - normW);
    final cropY = gh == winH
        ? 0.0
        : (bestY / (gh - winH)) * (1.0 - normH);

    final suggested = SmartCropRect(
      x: cropX.clamp(0.0, (1.0 - normW).clamp(0.0, 1.0)),
      y: cropY.clamp(0.0, (1.0 - normH).clamp(0.0, 1.0)),
      width: normW,
      height: normH,
    );

    final centerX = totalEnergy > 1e-12
        ? (weightedX / totalEnergy).clamp(0.0, 1.0)
        : 0.5;
    final centerY = totalEnergy > 1e-12
        ? (weightedY / totalEnergy).clamp(0.0, 1.0)
        : 0.5;

    return SaliencyResult(
      centerX: centerX,
      centerY: centerY,
      suggestedCrop: suggested,
      score: math.max(0.0, bestScore),
    );
  }

  /// Extract [cropRect] from an already-oriented RGBA8888 source and resample
  /// to exact [targetWidth] x [targetHeight] RGBA8888 pixels.
  static Uint8List cropAndResizeToExactPanel({
    required int srcWidth,
    required int srcHeight,
    required Uint8List srcRgba,
    required int targetWidth,
    required int targetHeight,
    required SmartCropRect cropRect,
    required SmartCropFitMode fitMode,
    int backgroundR = 255,
    int backgroundG = 255,
    int backgroundB = 255,
  }) {
    if (targetWidth <= 0 || targetHeight <= 0) {
      return Uint8List(0);
    }
    if (srcWidth <= 0 ||
        srcHeight <= 0 ||
        srcRgba.length != srcWidth * srcHeight * 4) {
      return _solidRgba(
        targetWidth,
        targetHeight,
        backgroundR,
        backgroundG,
        backgroundB,
      );
    }

    final clamped = cropRect.clamped(
      minExtent: 1.0 / math.max(srcWidth, srcHeight),
    );
    final cx = (clamped.x * srcWidth).floor().clamp(0, srcWidth - 1);
    final cy = (clamped.y * srcHeight).floor().clamp(0, srcHeight - 1);
    final cw = (clamped.width * srcWidth).round().clamp(1, srcWidth - cx);
    final ch = (clamped.height * srcHeight).round().clamp(1, srcHeight - cy);

    final cropped = _extractSubrect(srcWidth, srcRgba, cx, cy, cw, ch);

    if (fitMode == SmartCropFitMode.contain) {
      final scale = math.min(targetWidth / cw, targetHeight / ch);
      final scaledW = (cw * scale).round().clamp(1, targetWidth);
      final scaledH = (ch * scale).round().clamp(1, targetHeight);
      final resized = _resizeBilinear(cw, ch, cropped, scaledW, scaledH);
      final canvas = _solidRgba(
        targetWidth,
        targetHeight,
        backgroundR,
        backgroundG,
        backgroundB,
      );
      final ox = (targetWidth - scaledW) ~/ 2;
      final oy = (targetHeight - scaledH) ~/ 2;
      final rowBytes = scaledW * 4;
      for (var y = 0; y < scaledH; y++) {
        final srcOff = y * rowBytes;
        final dstOff = ((oy + y) * targetWidth + ox) * 4;
        canvas.setRange(dstOff, dstOff + rowBytes, resized, srcOff);
      }
      return canvas;
    }

    return _resizeBilinear(cw, ch, cropped, targetWidth, targetHeight);
  }

  static Uint8List _solidRgba(int w, int h, int r, int g, int b) {
    final out = Uint8List(w * h * 4);
    for (var i = 0; i < out.length; i += 4) {
      out[i] = r;
      out[i + 1] = g;
      out[i + 2] = b;
      out[i + 3] = 255;
    }
    return out;
  }

  static ({int width, int height, Uint8List rgba}) _rotateCardinal(
    int w,
    int h,
    Uint8List rgba,
    int degCw,
  ) {
    if (degCw == 90) {
      final nw = h;
      final nh = w;
      final out = Uint8List(rgba.length);
      for (var y = 0; y < h; y++) {
        for (var x = 0; x < w; x++) {
          final src = (y * w + x) * 4;
          final nx = h - 1 - y;
          final ny = x;
          final dst = (ny * nw + nx) * 4;
          out[dst] = rgba[src];
          out[dst + 1] = rgba[src + 1];
          out[dst + 2] = rgba[src + 2];
          out[dst + 3] = rgba[src + 3];
        }
      }
      return (width: nw, height: nh, rgba: out);
    }
    if (degCw == 180) {
      final out = Uint8List(rgba.length);
      for (var y = 0; y < h; y++) {
        for (var x = 0; x < w; x++) {
          final src = (y * w + x) * 4;
          final nx = w - 1 - x;
          final ny = h - 1 - y;
          final dst = (ny * w + nx) * 4;
          out[dst] = rgba[src];
          out[dst + 1] = rgba[src + 1];
          out[dst + 2] = rgba[src + 2];
          out[dst + 3] = rgba[src + 3];
        }
      }
      return (width: w, height: h, rgba: out);
    }
    if (degCw == 270) {
      final nw = h;
      final nh = w;
      final out = Uint8List(rgba.length);
      for (var y = 0; y < h; y++) {
        for (var x = 0; x < w; x++) {
          final src = (y * w + x) * 4;
          final nx = y;
          final ny = w - 1 - x;
          final dst = (ny * nw + nx) * 4;
          out[dst] = rgba[src];
          out[dst + 1] = rgba[src + 1];
          out[dst + 2] = rgba[src + 2];
          out[dst + 3] = rgba[src + 3];
        }
      }
      return (width: nw, height: nh, rgba: out);
    }
    return (width: w, height: h, rgba: Uint8List.fromList(rgba));
  }

  static Uint8List _flipRgba(
    int w,
    int h,
    Uint8List rgba, {
    required bool flipH,
    required bool flipV,
  }) {
    final out = Uint8List(rgba.length);
    for (var y = 0; y < h; y++) {
      final dy = flipV ? h - 1 - y : y;
      for (var x = 0; x < w; x++) {
        final dx = flipH ? w - 1 - x : x;
        final src = (y * w + x) * 4;
        final dst = (dy * w + dx) * 4;
        out[dst] = rgba[src];
        out[dst + 1] = rgba[src + 1];
        out[dst + 2] = rgba[src + 2];
        out[dst + 3] = rgba[src + 3];
      }
    }
    return out;
  }

  static ({int width, int height, Uint8List rgba}) _rotateArbitrary(
    int w,
    int h,
    Uint8List rgba,
    double degCw, {
    required int bgR,
    required int bgG,
    required int bgB,
  }) {
    final norm = ((degCw % 360.0) + 360.0) % 360.0;
    if (norm < 1e-6 || (360.0 - norm) < 1e-6) {
      return (width: w, height: h, rgba: Uint8List.fromList(rgba));
    }
    if ((norm - 90.0).abs() < 1e-6) {
      return _rotateCardinal(w, h, rgba, 90);
    }
    if ((norm - 180.0).abs() < 1e-6) {
      return _rotateCardinal(w, h, rgba, 180);
    }
    if ((norm - 270.0).abs() < 1e-6) {
      return _rotateCardinal(w, h, rgba, 270);
    }

    final rad = degCw * math.pi / 180.0;
    final cosA = math.cos(rad);
    final sinA = math.sin(rad);
    final outW = math.max(1, (w * cosA.abs() + h * sinA.abs()).ceil());
    final outH = math.max(1, (w * sinA.abs() + h * cosA.abs()).ceil());

    final cxIn = (w - 1) * 0.5;
    final cyIn = (h - 1) * 0.5;
    final cxOut = (outW - 1) * 0.5;
    final cyOut = (outH - 1) * 0.5;

    final out = Uint8List(outW * outH * 4);
    for (var oy = 0; oy < outH; oy++) {
      final dy = oy - cyOut;
      for (var ox = 0; ox < outW; ox++) {
        final dx = ox - cxOut;
        final sx = dx * cosA + dy * sinA + cxIn;
        final sy = -dx * sinA + dy * cosA + cyIn;
        final dst = (oy * outW + ox) * 4;
        if (sx < 0 || sy < 0 || sx > w - 1 || sy > h - 1) {
          out[dst] = bgR;
          out[dst + 1] = bgG;
          out[dst + 2] = bgB;
          out[dst + 3] = 255;
        } else {
          _writeBilinearSample(w, h, rgba, sx, sy, out, dst);
        }
      }
    }
    return (width: outW, height: outH, rgba: out);
  }

  static Uint8List _extractSubrect(
    int srcW,
    Uint8List rgba,
    int cx,
    int cy,
    int cw,
    int ch,
  ) {
    final out = Uint8List(cw * ch * 4);
    final rowBytes = cw * 4;
    for (var y = 0; y < ch; y++) {
      final srcOff = ((cy + y) * srcW + cx) * 4;
      final dstOff = y * rowBytes;
      out.setRange(dstOff, dstOff + rowBytes, rgba, srcOff);
    }
    return out;
  }

  static Uint8List _resizeBilinear(
    int srcW,
    int srcH,
    Uint8List rgba,
    int dstW,
    int dstH,
  ) {
    if (srcW == dstW && srcH == dstH) {
      return Uint8List.fromList(rgba);
    }
    final out = Uint8List(dstW * dstH * 4);
    for (var dy = 0; dy < dstH; dy++) {
      final sy = dstH == 1
          ? (srcH - 1) * 0.5
          : ((dy + 0.5) * srcH / dstH - 0.5).clamp(0.0, (srcH - 1).toDouble());
      for (var dx = 0; dx < dstW; dx++) {
        final sx = dstW == 1
            ? (srcW - 1) * 0.5
            : ((dx + 0.5) * srcW / dstW - 0.5).clamp(
                0.0,
                (srcW - 1).toDouble(),
              );
        _writeBilinearSample(srcW, srcH, rgba, sx, sy, out, (dy * dstW + dx) * 4);
      }
    }
    return out;
  }

  static void _writeBilinearSample(
    int w,
    int h,
    Uint8List rgba,
    double sx,
    double sy,
    Uint8List out,
    int dst,
  ) {
    final x0 = sx.floor();
    final y0 = sy.floor();
    final x1 = math.min(x0 + 1, w - 1);
    final y1 = math.min(y0 + 1, h - 1);
    final fx = sx - x0;
    final fy = sy - y0;

    final i00 = (y0 * w + x0) * 4;
    final i10 = (y0 * w + x1) * 4;
    final i01 = (y1 * w + x0) * 4;
    final i11 = (y1 * w + x1) * 4;

    for (var c = 0; c < 4; c++) {
      final top = rgba[i00 + c] * (1.0 - fx) + rgba[i10 + c] * fx;
      final bot = rgba[i01 + c] * (1.0 - fx) + rgba[i11 + c] * fx;
      out[dst + c] = (top * (1.0 - fy) + bot * fy).round().clamp(0, 255);
    }
  }
}
