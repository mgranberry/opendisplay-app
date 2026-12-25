//! Hot persistent last-sent preview cache backed by SQLite (`last_sent_previews`),
//! `<vault_dir>/previews/<hash>.bin` raw RGBA files, and an in-memory LRU warmed
//! alongside [`crate::api::register_preview_source_rgba`].

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use crate::cache::PhysicalTargetId;

const MAX_HOT_PREVIEWS: usize = 16;

/// Request to persist the latest sent preview RGBA and metadata for a device.
#[derive(Clone, Debug)]
pub struct SaveLastSentPreviewRequest {
    pub device_key: String,
    pub width: u16,
    pub height: u16,
    pub palette_id: String,
    pub sent_at_ms: u64,
    pub fingerprint_hex: String,
    pub preview_rgba: Vec<u8>,
}

/// Lightweight metadata for one persisted last-sent preview (safe for fleet lists).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LastSentPreviewMeta {
    pub device_key: String,
    pub width: u16,
    pub height: u16,
    pub palette_id: String,
    pub sent_at_ms: u64,
    pub fingerprint_hex: String,
    pub source_handle: Option<u64>,
}

/// Full last-sent preview payload with warm RGBA bytes and optional Rust source handle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LastSentPreviewRecord {
    pub device_key: String,
    pub width: u16,
    pub height: u16,
    pub palette_id: String,
    pub sent_at_ms: u64,
    pub fingerprint_hex: String,
    pub preview_rgba: Vec<u8>,
    pub source_handle: Option<u64>,
}

impl LastSentPreviewRecord {
    fn from_parts(meta: LastSentPreviewMeta, preview_rgba: Vec<u8>) -> Self {
        Self {
            device_key: meta.device_key,
            width: meta.width,
            height: meta.height,
            palette_id: meta.palette_id,
            sent_at_ms: meta.sent_at_ms,
            fingerprint_hex: meta.fingerprint_hex,
            preview_rgba,
            source_handle: meta.source_handle,
        }
    }
}

#[derive(Clone)]
struct HotPreviewEntry {
    meta: LastSentPreviewMeta,
    rgba: Arc<Vec<u8>>,
}

#[derive(Default)]
struct HotPreviewLru {
    entries: VecDeque<HotPreviewEntry>,
}

impl HotPreviewLru {
    fn get(&mut self, device_key: &str) -> Option<HotPreviewEntry> {
        let pos = self
            .entries
            .iter()
            .position(|e| e.meta.device_key == device_key)?;
        let entry = self.entries.remove(pos)?;
        self.entries.push_back(entry.clone());
        Some(entry)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn peek_handle(&self, device_key: &str) -> Option<u64> {
        self.entries
            .iter()
            .find(|e| e.meta.device_key == device_key)
            .and_then(|e| e.meta.source_handle)
    }

    fn insert(&mut self, entry: HotPreviewEntry) {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.meta.device_key == entry.meta.device_key)
        {
            self.entries.remove(pos);
        }
        while self.entries.len() >= MAX_HOT_PREVIEWS {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    fn list_metas(&self) -> Vec<LastSentPreviewMeta> {
        let mut out: Vec<LastSentPreviewMeta> =
            self.entries.iter().map(|e| e.meta.clone()).collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.sent_at_ms));
        out
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn clear(&mut self) {
        self.entries.clear();
    }
}

fn hot_preview_lru() -> &'static Mutex<HotPreviewLru> {
    static LRU: OnceLock<Mutex<HotPreviewLru>> = OnceLock::new();
    LRU.get_or_init(|| Mutex::new(HotPreviewLru::default()))
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn reset_preview_store_cache() {
    hot_preview_lru()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

fn canonical_device_key(raw: &str) -> Result<String, String> {
    let key = PhysicalTargetId::from_raw_key(raw).as_str().to_owned();
    if key.is_empty() {
        return Err("device_key must not be empty".to_owned());
    }
    Ok(key)
}

#[cfg(not(target_arch = "wasm32"))]
fn fnv1a_hex(device_key: &str, fingerprint_hex: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in device_key
        .as_bytes()
        .iter()
        .chain(b":")
        .chain(fingerprint_hex.as_bytes())
    {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}.bin")
}

/// Persists the latest sent preview RGBA + metadata to SQLite and `<vault_dir>/previews/<hash>.bin`
/// and warms the in-memory LRU + `PreviewSourceCache`.
pub fn save_last_sent_preview(
    req: SaveLastSentPreviewRequest,
) -> Result<LastSentPreviewMeta, String> {
    let device_key = canonical_device_key(&req.device_key)?;
    if req.width == 0 || req.height == 0 {
        return Err("preview width and height must be non-zero".to_owned());
    }
    let expected = usize::from(req.width)
        .checked_mul(usize::from(req.height))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "preview dimensions overflow RGBA size".to_owned())?;
    if req.preview_rgba.len() != expected {
        return Err(format!(
            "preview_rgba length {} does not match {}x{}x4 ({expected})",
            req.preview_rgba.len(),
            req.width,
            req.height
        ));
    }

    let source_handle =
        crate::api::register_preview_source_rgba(req.width, req.height, req.preview_rgba.clone())
            .ok();

    let meta = LastSentPreviewMeta {
        device_key: device_key.clone(),
        width: req.width,
        height: req.height,
        palette_id: req.palette_id.clone(),
        sent_at_ms: req.sent_at_ms,
        fingerprint_hex: req.fingerprint_hex.clone(),
        source_handle,
    };

    #[cfg(not(target_arch = "wasm32"))]
    {
        let file_name = fnv1a_hex(&device_key, &req.fingerprint_hex);
        let _ = crate::studio_db::with_studio_db(|conn, dir| {
            let previews_dir = dir.join("previews");
            std::fs::create_dir_all(&previews_dir)
                .map_err(|e| format!("failed to create previews dir: {e}"))?;
            let final_path = previews_dir.join(&file_name);
            let tmp_path = previews_dir.join(format!("{file_name}.tmp"));
            std::fs::write(&tmp_path, &req.preview_rgba)
                .map_err(|e| format!("failed to write preview blob: {e}"))?;
            std::fs::rename(&tmp_path, &final_path)
                .map_err(|e| format!("failed to commit preview blob: {e}"))?;

            let old_file: Option<String> = conn
                .query_row(
                    "SELECT file_name FROM last_sent_previews WHERE device_key = ?1",
                    rusqlite::params![&device_key],
                    |row| row.get(0),
                )
                .ok();

            conn.execute(
                "INSERT INTO last_sent_previews
                    (device_key, width, height, palette_id, sent_at_ms, fingerprint_hex, file_name)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(device_key) DO UPDATE SET
                    width = excluded.width,
                    height = excluded.height,
                    palette_id = excluded.palette_id,
                    sent_at_ms = excluded.sent_at_ms,
                    fingerprint_hex = excluded.fingerprint_hex,
                    file_name = excluded.file_name",
                rusqlite::params![
                    &device_key,
                    i64::from(req.width),
                    i64::from(req.height),
                    &req.palette_id,
                    req.sent_at_ms as i64,
                    &req.fingerprint_hex,
                    &file_name,
                ],
            )
            .map_err(|e| format!("failed to upsert last_sent_previews: {e}"))?;

            if let Some(prev) = old_file {
                if prev != file_name {
                    let _ = std::fs::remove_file(previews_dir.join(prev));
                }
            }
            Ok(())
        })?;
    }

    let mut lru = hot_preview_lru().lock().unwrap_or_else(|e| e.into_inner());
    lru.insert(HotPreviewEntry {
        meta: meta.clone(),
        rgba: Arc::new(req.preview_rgba),
    });
    Ok(meta)
}

/// Loads the latest sent preview for `device_key`, serving hot from the in-memory
/// LRU when warm or loading from SQLite + `<vault_dir>/previews/<hash>.bin` and
/// warming both the LRU and `PreviewSourceCache`.
pub fn load_last_sent_preview(device_key: String) -> Result<Option<LastSentPreviewRecord>, String> {
    let key = canonical_device_key(&device_key)?;
    if let Some(entry) = hot_preview_lru()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
    {
        return Ok(Some(LastSentPreviewRecord::from_parts(
            entry.meta,
            (*entry.rgba).clone(),
        )));
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let loaded = crate::studio_db::with_studio_db(|conn, dir| {
            let mut stmt = conn
                .prepare(
                    "SELECT width, height, palette_id, sent_at_ms, fingerprint_hex, file_name
                     FROM last_sent_previews WHERE device_key = ?1",
                )
                .map_err(|e| format!("failed to query last_sent_previews: {e}"))?;
            let row = stmt.query_row(rusqlite::params![&key], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            });
            match row {
                Ok((w, h, palette_id, sent_at_ms, fingerprint_hex, file_name)) => {
                    let blob_path = dir.join("previews").join(file_name);
                    let Ok(rgba) = std::fs::read(&blob_path) else {
                        return Ok(None);
                    };
                    let width = u16::try_from(w).unwrap_or(0);
                    let height = u16::try_from(h).unwrap_or(0);
                    let expected = usize::from(width) * usize::from(height) * 4;
                    if width == 0 || height == 0 || rgba.len() != expected {
                        return Ok(None);
                    }
                    let source_handle =
                        crate::api::register_preview_source_rgba(width, height, rgba.clone()).ok();
                    Ok(Some((
                        LastSentPreviewMeta {
                            device_key: key.clone(),
                            width,
                            height,
                            palette_id,
                            sent_at_ms: sent_at_ms.max(0) as u64,
                            fingerprint_hex,
                            source_handle,
                        },
                        rgba,
                    )))
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(format!("failed to read last_sent_previews row: {e}")),
            }
        })?;

        if let Some(Some((meta, rgba))) = loaded {
            let mut lru = hot_preview_lru().lock().unwrap_or_else(|e| e.into_inner());
            lru.insert(HotPreviewEntry {
                meta: meta.clone(),
                rgba: Arc::new(rgba.clone()),
            });
            return Ok(Some(LastSentPreviewRecord::from_parts(meta, rgba)));
        }
    }

    Ok(None)
}

/// Lists metadata for all persisted last-sent previews ordered by most recent `sent_at_ms`.
pub fn list_last_sent_previews() -> Result<Vec<LastSentPreviewMeta>, String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let db_rows = crate::studio_db::with_studio_db(|conn, _dir| {
            let mut stmt = conn
                .prepare(
                    "SELECT device_key, width, height, palette_id, sent_at_ms, fingerprint_hex
                     FROM last_sent_previews
                     ORDER BY sent_at_ms DESC",
                )
                .map_err(|e| format!("failed to list last_sent_previews: {e}"))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(LastSentPreviewMeta {
                        device_key: r.get(0)?,
                        width: u16::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                        height: u16::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                        palette_id: r.get(3)?,
                        sent_at_ms: r.get::<_, i64>(4)?.max(0) as u64,
                        fingerprint_hex: r.get(5)?,
                        source_handle: None,
                    })
                })
                .map_err(|e| format!("failed to iterate last_sent_previews: {e}"))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| format!("failed to decode preview row: {e}"))?);
            }
            Ok(out)
        })?;
        if let Some(mut rows) = db_rows {
            let lru = hot_preview_lru().lock().unwrap_or_else(|e| e.into_inner());
            for row in &mut rows {
                row.source_handle = lru.peek_handle(&row.device_key);
            }
            return Ok(rows);
        }
    }

    let lru = hot_preview_lru().lock().unwrap_or_else(|e| e.into_inner());
    Ok(lru.list_metas())
}
