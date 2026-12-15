#version 460 core

#include <flutter/runtime_effect.glsl>

uniform vec2 uSize;
uniform vec2 uPanelSize;
uniform float uPaperR;
uniform float uPaperG;
uniform float uPaperB;
uniform float uGrainStrength;
uniform float uGrainSeed;
uniform float uRefreshProgress;
uniform float uWaveformKind;

uniform sampler2D uTexture;

out vec4 fragColor;

// Deterministic 2D hash keyed on panel pixel coordinate + seed.
float hash21(vec2 p) {
  p = fract(p * vec2(123.34, 456.21));
  p += dot(p, p + 45.32);
  return fract(p.x * p.y);
}

void main() {
  vec2 fragCoord = FlutterFragCoord().xy;
  vec2 safeSize = max(uSize, vec2(1.0));
  vec2 uv = clamp(fragCoord / safeSize, vec2(0.0), vec2(1.0));

  // Snap to nearest panel texel center so dither dots stay razor-sharp.
  vec2 panelDims = max(uPanelSize, vec2(1.0));
  vec2 texelCoord = floor(uv * panelDims);
  vec2 snappedUv = (texelCoord + vec2(0.5)) / panelDims;

  vec3 texel = texture(uTexture, snappedUv).rgb;
  vec3 paperTint = vec3(uPaperR, uPaperG, uPaperB);

  // Reflective e-paper black-floor curve: ink never drops to OLED pure black.
  vec3 reflective = mix(vec3(0.055, 0.054, 0.052), vec3(1.0), texel) * paperTint;

  // Deterministic microcapsule grain + subtle 2% inner-recess edge vignette.
  float grain = (hash21(texelCoord + vec2(uGrainSeed * 17.0, uGrainSeed * 31.0)) - 0.5) * uGrainStrength;
  vec2 edgeDist = min(uv, vec2(1.0) - uv);
  float vignette = mix(0.98, 1.0, smoothstep(0.0, 0.035, min(edgeDist.x, edgeDist.y)));
  vec3 baseColor = clamp((reflective + vec3(grain)) * vignette, vec3(0.0), vec3(1.0));

  // Waveform-driven refresh animation (0 = idle, 1 = full mono, 2 = fast/partial, 3 = multi-color).
  float p = clamp(uRefreshProgress, 0.0, 1.0);
  if (uWaveformKind > 0.5 && p > 0.0 && p < 1.0) {
    if (uWaveformKind < 1.5) {
      // Full mono / gray4: 2-pulse invert/clear flash then settle.
      if (p < 0.25) {
        baseColor = mix(baseColor, paperTint * 0.14, sin(p / 0.25 * 3.14159));
      } else if (p < 0.55) {
        baseColor = mix(paperTint, baseColor, 0.15);
      } else if (p < 0.75) {
        baseColor = mix(baseColor, vec3(1.0) - baseColor, sin((p - 0.55) / 0.20 * 3.14159) * 0.55);
      } else {
        float t = smoothstep(0.75, 1.0, p);
        baseColor = mix(paperTint * 0.85, baseColor, t);
      }
    } else if (uWaveformKind < 2.5) {
      // Fast / partial: crisp ghost-decay settle without full screen flash.
      float pulse = sin(p * 3.14159) * 0.18;
      baseColor = mix(baseColor, paperTint, pulse);
    } else {
      // Multi-color (BWR / BWRY / Spectra 6): 3-phase pigment clear + settle.
      if (p < 0.30) {
        baseColor = mix(baseColor, paperTint * 0.22, smoothstep(0.0, 0.30, p));
      } else if (p < 0.65) {
        float wave = 0.5 + 0.5 * sin((p - 0.30) * 18.0 + uv.y * 6.0);
        vec3 flashTint = mix(paperTint, vec3(0.82, 0.78, 0.68), wave * 0.45);
        baseColor = mix(paperTint * 0.22, flashTint, smoothstep(0.30, 0.65, p));
      } else {
        float t = smoothstep(0.65, 1.0, p);
        baseColor = mix(paperTint * 0.90, baseColor, t);
      }
    }
  }

  fragColor = vec4(baseColor, 1.0);
}
