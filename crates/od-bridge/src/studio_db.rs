//! Single-owner SQLite database (`studio_state.sqlite3`) alongside
//! `device_vault.sqlite3` backing persistent Studio telemetry history,
//! last-sent preview indexing, and app preferences.

#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Mutex, OnceLock};

#[cfg(not(target_arch = "wasm32"))]
use rusqlite::Connection;

#[cfg(not(target_arch = "wasm32"))]
struct StudioDbState {
    dir: PathBuf,
    conn: Connection,
}

#[cfg(not(target_arch = "wasm32"))]
fn studio_db_slot() -> &'static Mutex<Option<StudioDbState>> {
    static SLOT: OnceLock<Mutex<Option<StudioDbState>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

#[cfg(not(target_arch = "wasm32"))]
const SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS telemetry_samples (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        device_key TEXT NOT NULL,
        observed_at_ms INTEGER NOT NULL,
        battery_mv INTEGER,
        battery_pct INTEGER,
        temperature_c INTEGER,
        rssi INTEGER,
        route_kind TEXT NOT NULL,
        capacity_estimator_wire INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS idx_telemetry_device_time
        ON telemetry_samples(device_key, observed_at_ms DESC, id DESC);

    CREATE TABLE IF NOT EXISTS last_sent_previews (
        device_key TEXT PRIMARY KEY,
        width INTEGER NOT NULL,
        height INTEGER NOT NULL,
        palette_id TEXT NOT NULL,
        sent_at_ms INTEGER NOT NULL,
        fingerprint_hex TEXT NOT NULL,
        file_name TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS app_prefs (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );
";

/// Initializes (or switches) the Studio SQLite database in the same directory
/// as `store_path` (`<dir>/studio_state.sqlite3`) and reloads dependent caches.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn init_studio_db_from_store_path(store_path: &str) {
    let p = Path::new(store_path);
    let dir = p
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let _ = std::fs::create_dir_all(&dir);
    let db_path = dir.join("studio_state.sqlite3");

    let opened = Connection::open(&db_path).and_then(|conn| {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000i64)?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(conn)
    });

    if let Ok(conn) = opened {
        let mut slot = studio_db_slot().lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(StudioDbState { dir, conn });
        drop(slot);
        crate::fleet::telemetry::reload_telemetry_from_db();
        crate::preview_store::reset_preview_store_cache();
        crate::prefs::reset_prefs_cache();
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn init_studio_db_from_store_path(_store_path: &str) {}

/// Runs `f` with exclusive access to the active Studio SQLite connection and
/// its owning vault directory, returning `Ok(None)` if not yet initialized.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn with_studio_db<T>(
    f: impl FnOnce(&Connection, &Path) -> Result<T, String>,
) -> Result<Option<T>, String> {
    let slot = studio_db_slot().lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = slot.as_ref() else {
        return Ok(None);
    };
    f(&state.conn, &state.dir).map(Some)
}
