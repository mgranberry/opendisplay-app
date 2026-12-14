// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

/// Warm paper-inspired Material 3 palette from the OpenDisplay Studio visual reference.
abstract final class StudioColors {
  static const Color canvas = Color(0xFFFAF7F2);
  static const Color surfaceCard = Color(0xFFFFFFFF);
  static const Color hairline = Color(0xFFE6DFD5);
  static const Color terracotta = Color(0xFF9E5834);
  static const Color terracottaSoft = Color(0xFFF3E5DC);
  static const Color charcoal = Color(0xFF1F1D1A);
  static const Color mutedInk = Color(0xFF6B655D);
  static const Color epaperSubstrate = Color(0xFFE8E6DF);
  static const Color sageSuccess = Color(0xFF3E6B48);
}

ThemeData buildStudioTheme() {
  final scheme = ColorScheme.fromSeed(
    seedColor: StudioColors.terracotta,
    brightness: Brightness.light,
    surface: StudioColors.surfaceCard,
  ).copyWith(
    primary: StudioColors.terracotta,
    onPrimary: Colors.white,
    secondary: StudioColors.terracottaSoft,
    onSecondary: StudioColors.charcoal,
    surface: StudioColors.surfaceCard,
    onSurface: StudioColors.charcoal,
    outlineVariant: StudioColors.hairline,
  );

  return ThemeData(
    useMaterial3: true,
    colorScheme: scheme,
    scaffoldBackgroundColor: StudioColors.canvas,
    cardTheme: CardThemeData(
      color: StudioColors.surfaceCard,
      elevation: 0,
      margin: EdgeInsets.zero,
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(14),
        side: const BorderSide(color: StudioColors.hairline),
      ),
    ),
    dividerTheme: const DividerThemeData(
      color: StudioColors.hairline,
      thickness: 1,
      space: 1,
    ),
    filledButtonTheme: FilledButtonThemeData(
      style: FilledButton.styleFrom(
        backgroundColor: StudioColors.terracotta,
        foregroundColor: Colors.white,
        shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(10)),
      ),
    ),
    outlinedButtonTheme: OutlinedButtonThemeData(
      style: OutlinedButton.styleFrom(
        foregroundColor: StudioColors.charcoal,
        side: const BorderSide(color: StudioColors.hairline),
        shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(10)),
      ),
    ),
    chipTheme: ChipThemeData(
      backgroundColor: StudioColors.canvas,
      selectedColor: StudioColors.terracottaSoft,
      side: const BorderSide(color: StudioColors.hairline),
      labelStyle: const TextStyle(fontSize: 12, color: StudioColors.charcoal),
      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
    ),
    appBarTheme: const AppBarTheme(
      backgroundColor: StudioColors.canvas,
      foregroundColor: StudioColors.charcoal,
      elevation: 0,
      scrolledUnderElevation: 0,
      surfaceTintColor: Colors.transparent,
    ),
  );
}
