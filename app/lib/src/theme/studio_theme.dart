// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

/// Warm paper-inspired Material 3 palette from the OpenDisplay Studio visual reference.
abstract final class StudioColors {
  static const Color canvas = Color(0xFFFAF7F2);
  static const Color surfaceCard = Color(0xFFFFFFFF);
  static const Color hairline = Color(0xFFE6DFD5);
  static const Color terracotta = Color(0xFF9E5834);
  static const Color terracottaBright = Color(0xFFC46A3B);
  static const Color terracottaSoft = Color(0xFFF3E5DC);
  static const Color pillSurface = Color(0xFFF3ECE2);
  static const Color charcoal = Color(0xFF1F1D1A);
  static const Color primaryInk = Color(0xFF171615);
  static const Color secondaryInk = Color(0xFF4A453F);
  static const Color mutedInk = Color(0xFF6B655D);
  static const Color bezelSurface = Color(0xFF171615);
  static const Color onBezelInk = Color(0xFFF8F6F1);
  static const Color onBezelMuted = Color(0xFFC8C2B8);
  static const Color subduedSurface = Color(0xFFF5F1EB);
  static const Color subduedBorder = Color(0xFFE0D8CC);
  static const Color statusActiveBg = Color(0xFFE4EFE6);
  static const Color statusActiveInk = Color(0xFF234D2C);
  static const Color epaperSubstrate = Color(0xFFE8E6DF);
  static const Color paperMat = Color(0xFFF4F1EA);
  static const Color paperMatBorder = Color(0xFFDDD6C9);
  static const Color epaperInnerBorder = Color(0xFFCFC8B9);
  static const Color dialFace = Color(0xFFEEECE6);
  static const Color sageSuccess = Color(0xFF3E6B48);
  static const Color amberWarning = Color(0xFFB26A00);
  static const Color crimsonAccent = Color(0xFFC43D33);
}

abstract final class StudioRadii {
  static const double card = 14.0;
  static const double sheet = 16.0;
  static const double control = 10.0;
  static const double pill = 999.0;
}

abstract final class StudioPageWidths {
  static const double emptyState = 540.0;
  static const double singleColumn = 640.0;
  static const double automate = 720.0;
}

abstract final class StudioBreakpoints {
  static const double desktop = 768.0;
}

ThemeData buildStudioTheme() {
  final scheme =
      ColorScheme.fromSeed(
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
        borderRadius: BorderRadius.circular(StudioRadii.card),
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
        shape: RoundedRectangleBorder(
          borderRadius: BorderRadius.circular(StudioRadii.control),
        ),
      ),
    ),
    outlinedButtonTheme: OutlinedButtonThemeData(
      style: OutlinedButton.styleFrom(
        foregroundColor: StudioColors.charcoal,
        backgroundColor: StudioColors.surfaceCard,
        side: const BorderSide(color: StudioColors.hairline),
        shape: RoundedRectangleBorder(
          borderRadius: BorderRadius.circular(StudioRadii.control),
        ),
      ),
    ),
    chipTheme: ChipThemeData(
      backgroundColor: StudioColors.canvas,
      selectedColor: StudioColors.terracottaSoft,
      side: const BorderSide(color: StudioColors.hairline),
      labelStyle: const TextStyle(fontSize: 12, color: StudioColors.charcoal),
      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
    ),
    segmentedButtonTheme: SegmentedButtonThemeData(
      style: ButtonStyle(
        backgroundColor: WidgetStateProperty.resolveWith((states) {
          if (states.contains(WidgetState.selected)) {
            return StudioColors.terracottaSoft;
          }
          return StudioColors.surfaceCard;
        }),
        foregroundColor: WidgetStateProperty.resolveWith((states) {
          if (states.contains(WidgetState.selected)) {
            return StudioColors.charcoal;
          }
          return StudioColors.mutedInk;
        }),
        side: WidgetStateProperty.resolveWith((states) {
          if (states.contains(WidgetState.selected)) {
            return const BorderSide(color: StudioColors.terracotta);
          }
          return const BorderSide(color: StudioColors.hairline);
        }),
        shape: WidgetStateProperty.all(
          RoundedRectangleBorder(
            borderRadius: BorderRadius.circular(StudioRadii.control),
          ),
        ),
        textStyle: WidgetStateProperty.all(
          const TextStyle(fontSize: 12, fontWeight: FontWeight.w500),
        ),
      ),
    ),
    navigationBarTheme: NavigationBarThemeData(
      backgroundColor: StudioColors.surfaceCard,
      surfaceTintColor: Colors.transparent,
      indicatorColor: StudioColors.terracottaSoft,
      labelTextStyle: WidgetStateProperty.resolveWith((states) {
        final selected = states.contains(WidgetState.selected);
        return TextStyle(
          fontSize: 11.5,
          fontWeight: selected ? FontWeight.w600 : FontWeight.w500,
          color: selected ? StudioColors.terracotta : StudioColors.mutedInk,
        );
      }),
      iconTheme: WidgetStateProperty.resolveWith((states) {
        final selected = states.contains(WidgetState.selected);
        return IconThemeData(
          size: 22,
          color: selected ? StudioColors.terracotta : StudioColors.mutedInk,
        );
      }),
    ),
    navigationRailTheme: NavigationRailThemeData(
      backgroundColor: StudioColors.canvas,
      indicatorColor: StudioColors.terracottaSoft,
      selectedIconTheme: const IconThemeData(color: StudioColors.terracotta),
      unselectedIconTheme: const IconThemeData(color: StudioColors.mutedInk),
      selectedLabelTextStyle: const TextStyle(
        fontSize: 13,
        fontWeight: FontWeight.w600,
        color: StudioColors.charcoal,
      ),
      unselectedLabelTextStyle: const TextStyle(
        fontSize: 13,
        fontWeight: FontWeight.w500,
        color: StudioColors.mutedInk,
      ),
    ),
    sliderTheme: SliderThemeData(
      activeTrackColor: StudioColors.terracotta,
      inactiveTrackColor: StudioColors.hairline,
      thumbColor: StudioColors.terracotta,
      overlayColor: StudioColors.terracotta.withValues(alpha: 0.14),
      trackHeight: 4,
    ),
    switchTheme: SwitchThemeData(
      thumbColor: WidgetStateProperty.resolveWith((states) {
        if (states.contains(WidgetState.selected)) return Colors.white;
        return StudioColors.mutedInk;
      }),
      trackColor: WidgetStateProperty.resolveWith((states) {
        if (states.contains(WidgetState.selected)) {
          return StudioColors.terracotta;
        }
        return StudioColors.pillSurface;
      }),
      trackOutlineColor: WidgetStateProperty.resolveWith((states) {
        if (states.contains(WidgetState.selected)) {
          return StudioColors.terracotta;
        }
        return StudioColors.hairline;
      }),
    ),
    inputDecorationTheme: InputDecorationTheme(
      filled: true,
      fillColor: StudioColors.surfaceCard,
      isDense: true,
      contentPadding: const EdgeInsets.symmetric(horizontal: 12, vertical: 10),
      hintStyle: const TextStyle(fontSize: 13, color: StudioColors.mutedInk),
      border: OutlineInputBorder(
        borderRadius: BorderRadius.circular(StudioRadii.control),
        borderSide: const BorderSide(color: StudioColors.hairline),
      ),
      enabledBorder: OutlineInputBorder(
        borderRadius: BorderRadius.circular(StudioRadii.control),
        borderSide: const BorderSide(color: StudioColors.hairline),
      ),
      focusedBorder: OutlineInputBorder(
        borderRadius: BorderRadius.circular(StudioRadii.control),
        borderSide: const BorderSide(
          color: StudioColors.terracotta,
          width: 1.4,
        ),
      ),
    ),
    appBarTheme: const AppBarTheme(
      backgroundColor: StudioColors.canvas,
      foregroundColor: StudioColors.charcoal,
      elevation: 0,
      scrolledUnderElevation: 0,
      surfaceTintColor: Colors.transparent,
    ),
    bottomSheetTheme: const BottomSheetThemeData(
      backgroundColor: StudioColors.surfaceCard,
      surfaceTintColor: Colors.transparent,
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.vertical(
          top: Radius.circular(StudioRadii.sheet),
        ),
      ),
    ),
  );
}
