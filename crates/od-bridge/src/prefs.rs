//! Persistent Studio app preferences backed by SQLite `app_prefs` key-value table
//! (with in-memory fallback when the vault directory is not yet initialized).

use std::sync::{Mutex, OnceLock};

/// Persistent OpenDisplay Studio user preferences.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StudioAppPrefs {
    /// `"system"`, `"f"`, or `"c"`.
    pub temperature_unit: String,
    /// `"system"`, `"12h"`, or `"24h"`.
    pub clock_format: String,
    /// Default dither algorithm / method id (e.g. `"atkinson"`, `"burkes"`).
    pub default_dither_method: String,
    /// Default DBS refinement passes (`0..=20`).
    pub default_dbs_passes: u8,
    /// Default Studio tone preset id (`"auto"`, `"balanced"`, `"vivid"`, `"portrait"`, `"crisp_bw"`).
    pub default_tone_preset: String,
    /// Default framing fit mode (`"cover"`, `"contain"`, `"stretch"`).
    pub default_fit_mode: String,
    /// Whether telemetry history charts are shown on device cards/detail.
    pub show_telemetry_charts: bool,
}

impl Default for StudioAppPrefs {
    fn default() -> Self {
        Self {
            temperature_unit: "system".to_owned(),
            clock_format: "system".to_owned(),
            default_dither_method: "atkinson".to_owned(),
            default_dbs_passes: 2,
            default_tone_preset: "auto".to_owned(),
            default_fit_mode: "cover".to_owned(),
            show_telemetry_charts: true,
        }
    }
}

fn prefs_cache() -> &'static Mutex<Option<StudioAppPrefs>> {
    static CACHE: OnceLock<Mutex<Option<StudioAppPrefs>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn reset_prefs_cache() {
    *prefs_cache().lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn validate_and_normalize(mut prefs: StudioAppPrefs) -> Result<StudioAppPrefs, String> {
    prefs.temperature_unit = prefs.temperature_unit.trim().to_ascii_lowercase();
    if !matches!(prefs.temperature_unit.as_str(), "system" | "f" | "c") {
        return Err(format!(
            "invalid temperature_unit '{}' (expected 'system', 'f', or 'c')",
            prefs.temperature_unit
        ));
    }
    prefs.clock_format = prefs.clock_format.trim().to_ascii_lowercase();
    if !matches!(prefs.clock_format.as_str(), "system" | "12h" | "24h") {
        return Err(format!(
            "invalid clock_format '{}' (expected 'system', '12h', or '24h')",
            prefs.clock_format
        ));
    }
    prefs.default_dither_method = prefs.default_dither_method.trim().to_ascii_lowercase();
    if prefs.default_dither_method.is_empty() {
        prefs.default_dither_method = "atkinson".to_owned();
    }
    if prefs.default_dbs_passes > 20 {
        return Err(format!(
            "invalid default_dbs_passes {} (expected 0..=20)",
            prefs.default_dbs_passes
        ));
    }
    prefs.default_tone_preset = prefs.default_tone_preset.trim().to_ascii_lowercase();
    if prefs.default_tone_preset.is_empty() {
        prefs.default_tone_preset = "auto".to_owned();
    } else if prefs
        .default_tone_preset
        .parse::<od_photo::StudioTonePreset>()
        .is_err()
    {
        return Err(format!(
            "invalid default_tone_preset '{}'",
            prefs.default_tone_preset
        ));
    }
    prefs.default_fit_mode = prefs.default_fit_mode.trim().to_ascii_lowercase();
    if !matches!(
        prefs.default_fit_mode.as_str(),
        "cover" | "contain" | "stretch"
    ) {
        return Err(format!(
            "invalid default_fit_mode '{}' (expected 'cover', 'contain', or 'stretch')",
            prefs.default_fit_mode
        ));
    }
    Ok(prefs)
}

/// Loads persisted Studio preferences from SQLite `app_prefs` (or defaults).
pub fn get_app_prefs() -> Result<StudioAppPrefs, String> {
    if let Some(cached) = prefs_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return Ok(cached);
    }

    #[cfg_attr(target_arch = "wasm32", allow(unused_mut))]
    let mut prefs = StudioAppPrefs::default();

    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = crate::studio_db::with_studio_db(|conn, _dir| {
            let mut stmt = conn
                .prepare("SELECT key, value FROM app_prefs")
                .map_err(|e| format!("failed to query app_prefs: {e}"))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| format!("failed to read app_prefs: {e}"))?;
            for row in rows {
                let (k, v) = row.map_err(|e| format!("failed to decode app_prefs row: {e}"))?;
                match k.as_str() {
                    "temperature_unit" if matches!(v.as_str(), "system" | "f" | "c") => {
                        prefs.temperature_unit = v;
                    }
                    "clock_format" if matches!(v.as_str(), "system" | "12h" | "24h") => {
                        prefs.clock_format = v;
                    }
                    "default_dither_method" if !v.is_empty() => {
                        prefs.default_dither_method = v;
                    }
                    "default_dbs_passes" => {
                        if let Ok(n) = v.parse::<u8>() {
                            if n <= 20 {
                                prefs.default_dbs_passes = n;
                            }
                        }
                    }
                    "default_tone_preset" if v.parse::<od_photo::StudioTonePreset>().is_ok() => {
                        prefs.default_tone_preset = v;
                    }
                    "default_fit_mode" if matches!(v.as_str(), "cover" | "contain" | "stretch") => {
                        prefs.default_fit_mode = v;
                    }
                    "show_telemetry_charts" => {
                        if let Ok(b) = v.parse::<bool>() {
                            prefs.show_telemetry_charts = b;
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        })?;
    }

    *prefs_cache().lock().unwrap_or_else(|e| e.into_inner()) = Some(prefs.clone());
    Ok(prefs)
}

/// Validates and persists Studio preferences to SQLite `app_prefs`.
pub fn set_app_prefs(prefs: StudioAppPrefs) -> Result<StudioAppPrefs, String> {
    let normalized = validate_and_normalize(prefs)?;

    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = crate::studio_db::with_studio_db(|conn, _dir| {
            let pairs = [
                ("temperature_unit", normalized.temperature_unit.clone()),
                ("clock_format", normalized.clock_format.clone()),
                (
                    "default_dither_method",
                    normalized.default_dither_method.clone(),
                ),
                (
                    "default_dbs_passes",
                    normalized.default_dbs_passes.to_string(),
                ),
                (
                    "default_tone_preset",
                    normalized.default_tone_preset.clone(),
                ),
                ("default_fit_mode", normalized.default_fit_mode.clone()),
                (
                    "show_telemetry_charts",
                    normalized.show_telemetry_charts.to_string(),
                ),
            ];
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| format!("failed to begin app_prefs tx: {e}"))?;
            for (k, v) in pairs {
                tx.execute(
                    "INSERT INTO app_prefs (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    rusqlite::params![k, v],
                )
                .map_err(|e| format!("failed to upsert app_prefs '{k}': {e}"))?;
            }
            tx.commit()
                .map_err(|e| format!("failed to commit app_prefs tx: {e}"))?;
            Ok(())
        })?;
    }

    *prefs_cache().lock().unwrap_or_else(|e| e.into_inner()) = Some(normalized.clone());
    Ok(normalized)
}
