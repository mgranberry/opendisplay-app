//! Read-mostly cross-session cache of probed tag metadata, palettes,
//! pre-dithered upload frames, and verified mono partial baselines shared
//! between BLE and LAN uploads (`OD-154` / `OD-162` item 12).
//!
//! Holds NO connections, NO sessions, NO sinks, and NO wakers.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use od_host::coordinator::types::{CachedTagSnapshot, DeviceId, DeviceSnapshot};
use od_host::update::IndexedFrame;
use od_imaging::ColorScheme;
use od_photo::DisplayPalette;

use crate::ble::{build_probed_tag_config, resolve_probed_scheme, ProbedDisplayConfig};

pub(crate) const MAX_PREPARED_FRAMES: usize = 8;

pub(crate) struct PreparedUploadFrame {
    pub(crate) device_key: String,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) scheme: ColorScheme,
    pub(crate) drive_mode: Option<u8>,
    pub(crate) config_generation: u64,
    pub(crate) palette_sha256: [u8; 32],
    pub(crate) gray4_code_map: Option<[u8; 4]>,
    pub(crate) frame: IndexedFrame,
}

impl PreparedUploadFrame {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn matches(
        &self,
        device_key: &str,
        width: u16,
        height: u16,
        scheme: ColorScheme,
        drive_mode: Option<u8>,
        config_generation: u64,
        palette_sha256: [u8; 32],
        gray4_code_map: Option<[u8; 4]>,
    ) -> bool {
        self.device_key == device_key
            && self.width == width
            && self.height == height
            && self.scheme == scheme
            && self.drive_mode == drive_mode
            && self.config_generation == config_generation
            && self.palette_sha256 == palette_sha256
            && self.gray4_code_map == gray4_code_map
    }
}

/// Pure read-mostly cross-session cache shared between BLE and LAN uploads.
#[derive(Default)]
pub(crate) struct DeviceCache {
    pub(crate) known_panels: HashMap<String, (u16, u16, ColorScheme)>,
    pub(crate) known_palettes: HashMap<(String, u8, Option<u8>), DisplayPalette>,
    pub(crate) known_configs: HashMap<String, ProbedDisplayConfig>,
    pub(crate) known_snapshots: HashMap<String, DeviceSnapshot>,
    pub(crate) known_baselines: HashMap<String, (u32, IndexedFrame)>,
    pub(crate) prepared_frames: HashMap<u64, PreparedUploadFrame>,
    pub(crate) device_generations: HashMap<String, u64>,
    pub(crate) cache_file_path: Option<PathBuf>,
}

impl DeviceCache {
    pub(crate) fn persist_snapshots_best_effort(&self) {
        let Some(path) = self.cache_file_path.as_ref() else {
            return;
        };
        let mut map = BTreeMap::new();
        for (key, snap) in &self.known_snapshots {
            if let Some(cached) = CachedTagSnapshot::from_device_snapshot(snap) {
                map.insert(key.clone(), cached);
            }
        }
        let Ok(bytes) = serde_json::to_vec(&map) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    pub(crate) fn load_snapshots_from_disk(&mut self) {
        let Some(path) = self.cache_file_path.as_ref() else {
            return;
        };
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let Ok(map) = serde_json::from_slice::<BTreeMap<String, CachedTagSnapshot>>(&bytes) else {
            return;
        };
        for (key, cached) in map {
            let snap = cached.into_device_snapshot(DeviceId(0));
            let Some((panel_w, panel_h)) = snap.panel else {
                continue;
            };
            let probed_scheme = resolve_probed_scheme(&snap, 0xFF);
            let probed_cfg =
                build_probed_tag_config(&key, true, panel_w, panel_h, probed_scheme, &snap);
            self.known_panels
                .entry(key.clone())
                .or_insert((panel_w, panel_h, probed_scheme));
            self.known_configs.entry(key.clone()).or_insert(probed_cfg);
            self.known_snapshots.entry(key).or_insert(snap);
        }
    }

    pub(crate) fn lookup_partial_baseline(
        &self,
        device_key: &str,
        frame: &IndexedFrame,
    ) -> Option<(u32, IndexedFrame)> {
        if frame.scheme != ColorScheme::Mono1Bpp {
            return None;
        }
        self.known_baselines
            .get(device_key)
            .filter(|(_, prev)| {
                prev.width == frame.width
                    && prev.height == frame.height
                    && prev.scheme == ColorScheme::Mono1Bpp
            })
            .cloned()
    }

    pub(crate) fn config_generation(&self, device_key: &str) -> u64 {
        self.device_generations
            .get(device_key)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn bump_config_generation(&mut self, device_key: &str) -> u64 {
        let entry = self
            .device_generations
            .entry(device_key.to_owned())
            .or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    pub(crate) fn invalidate_baseline(&mut self, device_key: &str) {
        self.known_baselines.remove(device_key);
    }

    /// Invalidates partial baseline, prepared upload frames, and cached display
    /// config/snapshot when a tag advertises `reboot_flag` (a reboot may reflect
    /// changed Flex display parameters such as gray4 <-> mono or a new gray4
    /// code map, `OD-154` / `B3`).
    pub(crate) fn invalidate_for_reboot(&mut self, device_key: &str) {
        self.bump_config_generation(device_key);
        self.prepared_frames
            .retain(|_, p| p.device_key != device_key);
        self.known_baselines.remove(device_key);
        let removed_snap = self.known_snapshots.remove(device_key).is_some();
        self.known_panels.remove(device_key);
        self.known_configs.remove(device_key);
        self.known_palettes.retain(|(k, _, _), _| k != device_key);
        if removed_snap {
            self.persist_snapshots_best_effort();
        }
    }

    pub(crate) fn record_upload_outcome(
        &mut self,
        device_key: &str,
        frame: &IndexedFrame,
        out: &od_host::update::UpdateOutcome,
    ) {
        if frame.scheme == ColorScheme::Mono1Bpp {
            if let Some(new_etag) = out.committed_etag {
                self.known_baselines
                    .insert(device_key.to_owned(), (new_etag, frame.clone()));
            } else if !out.unchanged {
                self.known_baselines.remove(device_key);
            }
        } else {
            self.known_baselines.remove(device_key);
        }
    }
}

pub(crate) fn device_cache() -> &'static Mutex<DeviceCache> {
    static CACHE: OnceLock<Mutex<DeviceCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(DeviceCache::default()))
}

/// Initializes persistent tag snapshot caching in the same directory as the
/// mirror state store (shared across foreground Flutter and Android headless
/// background engines, `OD-154`).
pub(crate) fn init_tag_cache_from_store_path(store_path: &str) {
    let p = std::path::Path::new(store_path);
    let cache_path = p
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join("tag_config_cache_v1.json"))
        .unwrap_or_else(|| PathBuf::from("tag_config_cache_v1.json"));
    let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.cache_file_path.as_ref() != Some(&cache_path) {
        cache.cache_file_path = Some(cache_path);
        cache.load_snapshots_from_disk();
    }
}

/// Discards any pre-dithered frame associated with `job_id` when the job is
/// released or cancelled before `run_upload` consumes it.
pub(crate) fn discard_prepared_upload_frame(job_id: u64) {
    device_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .prepared_frames
        .remove(&job_id);
}
