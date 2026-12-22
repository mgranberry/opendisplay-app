//! Native SQLite implementation of [`DeviceVault`] (`OD-33`).

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use od_proto::drive_modes::PartialState;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::coordinator::identity::HardwareKey;
use crate::coordinator::ports::{RecoveryObligation, RecoveryRecord, Storage, StorageKey};
use crate::coordinator::types::{CachedTagSnapshot, DeviceId, JobId, RouteId, RouteKind};

use super::protector::{
    load_or_create_local_master_key, KeyProtector, PlaintextKeyProtector, BLOB_FORMAT_PLAINTEXT,
};
use super::{
    AuthProtocol, CachedDeviceConfig, ClaimState, DeviceAlias, DeviceRecord, DeviceVaultSummary,
    KeyKind, KeyMaterial, KeySlot, KeySlotSummary, VaultError,
};

/// Latest SQLite schema version understood by this binary.
pub const CURRENT_SCHEMA_VERSION: u32 = 1;

const MIGRATION_V1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS devices (
    hardware_key     TEXT PRIMARY KEY,
    display_name     TEXT,
    firmware_version TEXT,
    claim_state      TEXT NOT NULL DEFAULT 'unclaimed',
    auth_protocol    TEXT NOT NULL DEFAULT 'none',
    session_ttl_ms   INTEGER,
    updated_at_ms    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS device_aliases (
    route_key    TEXT PRIMARY KEY,
    hardware_key TEXT NOT NULL REFERENCES devices(hardware_key) ON DELETE CASCADE,
    route_kind   TEXT NOT NULL,
    last_seen_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_device_aliases_hw ON device_aliases(hardware_key);

CREATE TABLE IF NOT EXISTS device_keys (
    hardware_key  TEXT NOT NULL REFERENCES devices(hardware_key) ON DELETE CASCADE,
    slot          INTEGER NOT NULL,
    key_kind      TEXT NOT NULL,
    key_blob      BLOB NOT NULL,
    generation    INTEGER NOT NULL DEFAULT 1,
    created_at_ms INTEGER NOT NULL,
    rotated_at_ms INTEGER,
    PRIMARY KEY (hardware_key, slot)
);

CREATE TABLE IF NOT EXISTS device_config_cache (
    hardware_key             TEXT PRIMARY KEY REFERENCES devices(hardware_key) ON DELETE CASCADE,
    snapshot_json            TEXT NOT NULL,
    raw_config_blob          BLOB,
    config_revision          INTEGER NOT NULL DEFAULT 0,
    validated_at_ms          INTEGER NOT NULL,
    needs_reboot_after_write INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS coordinator_partial_state (
    storage_key   TEXT PRIMARY KEY,
    etag          INTEGER NOT NULL,
    valid         INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS coordinator_recovery_records (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    storage_key    TEXT NOT NULL,
    job_id         INTEGER NOT NULL,
    step_index     INTEGER NOT NULL,
    obligation     TEXT NOT NULL,
    reason         TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_recovery_storage_key ON coordinator_recovery_records(storage_key);
"#;

/// Single-writer SQLite device and key vault.
pub struct DeviceVault {
    conn: Connection,
    protector: Arc<dyn KeyProtector>,
}

impl fmt::Debug for DeviceVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceVault")
            .field("schema_version", &self.schema_version().ok())
            .finish_non_exhaustive()
    }
}

impl DeviceVault {
    /// Opens (or creates) a SQLite vault at `path` protected by
    /// [`super::AeadKeyProtector`] backed by a `0600` (Unix) 32-byte
    /// device-local master key file `<path>.key`.
    ///
    /// Any legacy plaintext rows (`0x00` blob format) already present in
    /// `device_keys` are transparently migrated in-place to AEAD and the
    /// database is checkpointed/vacuumed so no plaintext key bytes remain on
    /// disk.
    pub fn open_protected(path: impl AsRef<Path>) -> Result<Self, VaultError> {
        let path = path.as_ref();
        let protector = load_or_create_local_master_key(path)?;
        let mut vault = Self::open_with_protector(path, Arc::new(protector))?;
        let _ = vault.migrate_plaintext_keys()?;
        Ok(vault)
    }

    /// Re-encrypts any legacy plaintext rows in `device_keys` using the active
    /// [`KeyProtector`], preserving key bytes, generation, and timestamps
    /// verbatim. When one or more rows are migrated, checkpoints WAL and runs
    /// `VACUUM` so raw SQLite pages no longer retain plaintext key material.
    pub fn migrate_plaintext_keys(&mut self) -> Result<usize, VaultError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let legacy_rows: Vec<(String, i64, String, Vec<u8>)> = {
            let mut stmt = tx
                .prepare("SELECT hardware_key, slot, key_kind, key_blob FROM device_keys")
                .map_err(sql_err)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                    ))
                })
                .map_err(sql_err)?;
            let mut out = Vec::new();
            for row in rows {
                let item = row.map_err(sql_err)?;
                if item.3.first() == Some(&BLOB_FORMAT_PLAINTEXT) {
                    out.push(item);
                }
            }
            out
        };

        let mut migrated = 0usize;
        for (hw, slot_i, kind_str, blob) in legacy_rows {
            let slot_u8 = u8::try_from(slot_i)
                .map_err(|_| VaultError::Sql(format!("invalid slot {slot_i}")))?;
            let slot = KeySlot(slot_u8);
            let kind = KeyKind::parse(&kind_str)
                .ok_or_else(|| VaultError::Sql(format!("unknown key_kind '{kind_str}'")))?;
            let plaintext = PlaintextKeyProtector.unwrap(&hw, slot, kind, &blob)?;
            let wrapped = self.protector.wrap(&hw, slot, kind, &plaintext)?;
            drop(plaintext);
            tx.execute(
                "UPDATE device_keys SET key_blob = ?1 WHERE hardware_key = ?2 AND slot = ?3",
                params![wrapped, hw, slot_i],
            )
            .map_err(sql_err)?;
            migrated += 1;
        }
        tx.commit().map_err(sql_err)?;

        if migrated > 0 {
            let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            self.conn.execute_batch("VACUUM;").map_err(sql_err)?;
            let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        Ok(migrated)
    }

    /// Opens (or creates) a SQLite vault at `path` using [`PlaintextKeyProtector`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self, VaultError> {
        Self::open_with_protector(path, Arc::new(PlaintextKeyProtector))
    }

    /// Opens (or creates) a SQLite vault at `path` with the given [`KeyProtector`].
    pub fn open_with_protector(
        path: impl AsRef<Path>,
        protector: Arc<dyn KeyProtector>,
    ) -> Result<Self, VaultError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| VaultError::Io(format!("create vault dir: {e}")))?;
        }
        let conn = Connection::open(path).map_err(|e| VaultError::Sql(e.to_string()))?;
        Self::init_connection(conn, protector)
    }

    /// Opens an isolated in-memory SQLite vault (ideal for unit tests).
    pub fn open_in_memory() -> Result<Self, VaultError> {
        Self::open_in_memory_with_protector(Arc::new(PlaintextKeyProtector))
    }

    /// Opens an isolated in-memory SQLite vault with a custom [`KeyProtector`].
    pub fn open_in_memory_with_protector(
        protector: Arc<dyn KeyProtector>,
    ) -> Result<Self, VaultError> {
        let conn = Connection::open_in_memory().map_err(|e| VaultError::Sql(e.to_string()))?;
        Self::init_connection(conn, protector)
    }

    fn init_connection(
        conn: Connection,
        protector: Arc<dyn KeyProtector>,
    ) -> Result<Self, VaultError> {
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(|e| VaultError::Sql(format!("enable foreign_keys: {e}")))?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(|e| VaultError::Sql(format!("set synchronous: {e}")))?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|e| VaultError::Sql(format!("set busy_timeout: {e}")))?;

        let mut vault = Self { conn, protector };
        vault.apply_migrations()?;
        Ok(vault)
    }

    /// Returns the current SQLite `PRAGMA user_version`.
    pub fn schema_version(&self) -> Result<u32, VaultError> {
        self.conn
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .map_err(|e| VaultError::Sql(e.to_string()))
    }

    fn apply_migrations(&mut self) -> Result<(), VaultError> {
        let current = self.schema_version()?;
        if current > CURRENT_SCHEMA_VERSION {
            return Err(VaultError::SchemaVersionUnsupported {
                found: current,
                max_supported: CURRENT_SCHEMA_VERSION,
            });
        }
        if current < 1 {
            self.run_migration_step(0, 1, MIGRATION_V1_SQL)?;
        }
        Ok(())
    }

    /// Runs a single schema migration step inside an atomic `IMMEDIATE`
    /// transaction. If any statement fails, SQLite rolls back all changes and
    /// preserves the prior schema version and records.
    pub fn run_migration_step(
        &mut self,
        from: u32,
        to: u32,
        sql_batch: &str,
    ) -> Result<(), VaultError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| VaultError::MigrationFailed {
                from,
                to,
                reason: e.to_string(),
            })?;
        tx.execute_batch(sql_batch)
            .map_err(|e| VaultError::MigrationFailed {
                from,
                to,
                reason: e.to_string(),
            })?;
        tx.pragma_update(None, "user_version", to)
            .map_err(|e| VaultError::MigrationFailed {
                from,
                to,
                reason: e.to_string(),
            })?;
        tx.commit().map_err(|e| VaultError::MigrationFailed {
            from,
            to,
            reason: e.to_string(),
        })?;
        Ok(())
    }

    // ── Devices & Aliases ────────────────────────────────────────────────

    pub fn upsert_device(&mut self, record: &DeviceRecord) -> Result<(), VaultError> {
        validate_non_empty("hardware_key", &record.hardware_key)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        tx.execute(
            "INSERT INTO devices (
                hardware_key, display_name, firmware_version, claim_state,
                auth_protocol, session_ttl_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(hardware_key) DO UPDATE SET
                display_name     = COALESCE(excluded.display_name, devices.display_name),
                firmware_version = COALESCE(excluded.firmware_version, devices.firmware_version),
                claim_state      = excluded.claim_state,
                auth_protocol    = excluded.auth_protocol,
                session_ttl_ms   = excluded.session_ttl_ms,
                updated_at_ms    = excluded.updated_at_ms",
            params![
                record.hardware_key,
                record.display_name,
                record.firmware_version,
                record.claim_state.as_str(),
                record.auth_protocol.as_str(),
                record.session_ttl_ms.map(u64_to_i64),
                u64_to_i64(record.updated_at_ms),
            ],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)
    }

    pub fn get_device(&self, hardware_key: &str) -> Result<Option<DeviceRecord>, VaultError> {
        self.conn
            .query_row(
                "SELECT hardware_key, display_name, firmware_version, claim_state,
                        auth_protocol, session_ttl_ms, updated_at_ms
                 FROM devices WHERE hardware_key = ?1",
                params![hardware_key],
                row_to_device_record,
            )
            .optional()
            .map_err(sql_err)
    }

    pub fn list_devices(&self) -> Result<Vec<DeviceRecord>, VaultError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT hardware_key, display_name, firmware_version, claim_state,
                        auth_protocol, session_ttl_ms, updated_at_ms
                 FROM devices ORDER BY hardware_key ASC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], row_to_device_record)
            .map_err(sql_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_err)?;
        Ok(rows)
    }

    pub fn upsert_alias(&mut self, alias: &DeviceAlias) -> Result<(), VaultError> {
        validate_non_empty("route_key", &alias.route_key)?;
        validate_non_empty("hardware_key", &alias.hardware_key)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        ensure_device_row(&tx, &alias.hardware_key, alias.last_seen_ms)?;
        tx.execute(
            "INSERT INTO device_aliases (route_key, hardware_key, route_kind, last_seen_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(route_key) DO UPDATE SET
                hardware_key = excluded.hardware_key,
                route_kind   = excluded.route_kind,
                last_seen_ms = excluded.last_seen_ms",
            params![
                alias.route_key,
                alias.hardware_key,
                alias.route_kind,
                u64_to_i64(alias.last_seen_ms),
            ],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)
    }

    /// Resolves either an alias `route_key` or a direct `hardware_key` to its
    /// canonical `hardware_key`.
    pub fn resolve_hardware_key(&self, route_or_hw: &str) -> Result<Option<String>, VaultError> {
        if let Some(hw) = self
            .conn
            .query_row(
                "SELECT hardware_key FROM device_aliases WHERE route_key = ?1",
                params![route_or_hw],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(sql_err)?
        {
            return Ok(Some(hw));
        }
        self.conn
            .query_row(
                "SELECT hardware_key FROM devices WHERE hardware_key = ?1",
                params![route_or_hw],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(sql_err)
    }

    pub fn aliases_for_device(&self, hardware_key: &str) -> Result<Vec<DeviceAlias>, VaultError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT route_key, hardware_key, route_kind, last_seen_ms
                 FROM device_aliases WHERE hardware_key = ?1 ORDER BY route_key ASC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![hardware_key], |row| {
                Ok(DeviceAlias {
                    route_key: row.get(0)?,
                    hardware_key: row.get(1)?,
                    route_kind: row.get(2)?,
                    last_seen_ms: i64_to_u64(row.get(3)?),
                })
            })
            .map_err(sql_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_err)?;
        Ok(rows)
    }

    // ── Key Material & Claiming ──────────────────────────────────────────

    /// Inserts or rotates a key in `slot` for `hardware_key`, returning the new
    /// monotonic key generation (`1` on first insert, incremented on replacement).
    pub fn put_key(
        &mut self,
        hardware_key: &str,
        slot: KeySlot,
        kind: KeyKind,
        key: &KeyMaterial,
        now_ms: u64,
    ) -> Result<u64, VaultError> {
        validate_non_empty("hardware_key", hardware_key)?;
        let wrapped = self.protector.wrap(hardware_key, slot, kind, key)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        ensure_device_row(&tx, hardware_key, now_ms)?;
        let gen = put_key_in_tx(&tx, hardware_key, slot, kind, &wrapped, now_ms)?;
        tx.commit().map_err(sql_err)?;
        Ok(gen)
    }

    /// Reads and unwraps key material for `(hardware_key, slot)`.
    pub fn get_key(
        &self,
        hardware_key: &str,
        slot: KeySlot,
    ) -> Result<Option<(KeyKind, KeyMaterial, u64)>, VaultError> {
        let row: Option<(String, Vec<u8>, i64)> = self
            .conn
            .query_row(
                "SELECT key_kind, key_blob, generation
                 FROM device_keys WHERE hardware_key = ?1 AND slot = ?2",
                params![hardware_key, i64::from(slot.as_u8())],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(sql_err)?;
        let Some((kind_str, blob, gen)) = row else {
            return Ok(None);
        };
        let kind = KeyKind::parse(&kind_str)
            .ok_or_else(|| VaultError::Sql(format!("unknown key_kind '{kind_str}'")))?;
        let key = self.protector.unwrap(hardware_key, slot, kind, &blob)?;
        Ok(Some((kind, key, i64_to_u64(gen))))
    }

    /// Lists redacted key-slot metadata (no key bytes).
    pub fn list_key_slots(&self, hardware_key: &str) -> Result<Vec<KeySlotSummary>, VaultError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT slot, key_kind, generation, created_at_ms, rotated_at_ms
                 FROM device_keys WHERE hardware_key = ?1 ORDER BY slot ASC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![hardware_key], |row| {
                let slot_i: i64 = row.get(0)?;
                let kind_str: String = row.get(1)?;
                let gen: i64 = row.get(2)?;
                let created: i64 = row.get(3)?;
                let rotated: Option<i64> = row.get(4)?;
                Ok((slot_i, kind_str, gen, created, rotated))
            })
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for item in rows {
            let (slot_i, kind_str, gen, created, rotated) = item.map_err(sql_err)?;
            let slot_u8 = u8::try_from(slot_i)
                .map_err(|_| VaultError::Sql(format!("invalid slot {slot_i}")))?;
            let kind = KeyKind::parse(&kind_str)
                .ok_or_else(|| VaultError::Sql(format!("unknown key_kind '{kind_str}'")))?;
            out.push(KeySlotSummary {
                slot: KeySlot(slot_u8),
                kind,
                generation: i64_to_u64(gen),
                created_at_ms: i64_to_u64(created),
                rotated_at_ms: rotated.map(i64_to_u64),
            });
        }
        Ok(out)
    }

    pub fn delete_key(&mut self, hardware_key: &str, slot: KeySlot) -> Result<bool, VaultError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let changed = tx
            .execute(
                "DELETE FROM device_keys WHERE hardware_key = ?1 AND slot = ?2",
                params![hardware_key, i64::from(slot.as_u8())],
            )
            .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(changed > 0)
    }

    /// Atomically records a device claim: marks `ClaimState::Claimed`, sets
    /// `auth_protocol` and `session_ttl_ms`, and stores the key in `slot`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_claim(
        &mut self,
        hardware_key: &str,
        protocol: AuthProtocol,
        slot: KeySlot,
        kind: KeyKind,
        key: &KeyMaterial,
        session_ttl_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<u64, VaultError> {
        validate_non_empty("hardware_key", hardware_key)?;
        let wrapped = self.protector.wrap(hardware_key, slot, kind, key)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        tx.execute(
            "INSERT INTO devices (
                hardware_key, claim_state, auth_protocol, session_ttl_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(hardware_key) DO UPDATE SET
                claim_state    = excluded.claim_state,
                auth_protocol  = excluded.auth_protocol,
                session_ttl_ms = excluded.session_ttl_ms,
                updated_at_ms  = excluded.updated_at_ms",
            params![
                hardware_key,
                ClaimState::Claimed.as_str(),
                protocol.as_str(),
                session_ttl_ms.map(u64_to_i64),
                u64_to_i64(now_ms),
            ],
        )
        .map_err(sql_err)?;
        let gen = put_key_in_tx(&tx, hardware_key, slot, kind, &wrapped, now_ms)?;
        tx.commit().map_err(sql_err)?;
        Ok(gen)
    }

    /// Atomically replaces a key in `slot`, bumps generation, and marks any
    /// cached config as requiring a reboot so subsequent hosts observe the
    /// credential/config change.
    pub fn replace_key_and_require_reboot(
        &mut self,
        hardware_key: &str,
        slot: KeySlot,
        kind: KeyKind,
        new_key: &KeyMaterial,
        now_ms: u64,
    ) -> Result<u64, VaultError> {
        validate_non_empty("hardware_key", hardware_key)?;
        let wrapped = self.protector.wrap(hardware_key, slot, kind, new_key)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        ensure_device_row(&tx, hardware_key, now_ms)?;
        let gen = put_key_in_tx(&tx, hardware_key, slot, kind, &wrapped, now_ms)?;
        tx.execute(
            "UPDATE device_config_cache
             SET needs_reboot_after_write = 1,
                 config_revision = config_revision + 1
             WHERE hardware_key = ?1",
            params![hardware_key],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(gen)
    }

    // ── Validated Capability / Config Cache ──────────────────────────────

    pub fn save_config_cache(&mut self, cfg: &CachedDeviceConfig) -> Result<(), VaultError> {
        validate_non_empty("hardware_key", &cfg.hardware_key)?;
        let snapshot_json = serde_json::to_string(&cfg.snapshot)
            .map_err(|e| VaultError::InvalidInput(format!("serialize snapshot: {e}")))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        ensure_device_row(&tx, &cfg.hardware_key, cfg.validated_at_ms)?;
        tx.execute(
            "INSERT INTO device_config_cache (
                hardware_key, snapshot_json, raw_config_blob,
                config_revision, validated_at_ms, needs_reboot_after_write
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(hardware_key) DO UPDATE SET
                snapshot_json            = excluded.snapshot_json,
                raw_config_blob          = excluded.raw_config_blob,
                config_revision          = excluded.config_revision,
                validated_at_ms          = excluded.validated_at_ms,
                needs_reboot_after_write = excluded.needs_reboot_after_write",
            params![
                cfg.hardware_key,
                snapshot_json,
                cfg.raw_config,
                u64_to_i64(cfg.config_revision),
                u64_to_i64(cfg.validated_at_ms),
                i64::from(u8::from(cfg.needs_reboot_after_write)),
            ],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)
    }

    pub fn load_config_cache(
        &self,
        hardware_key: &str,
    ) -> Result<Option<CachedDeviceConfig>, VaultError> {
        struct ConfigCacheRow {
            json: String,
            raw_config: Option<Vec<u8>>,
            rev: i64,
            validated_at: i64,
            needs_reboot: i64,
        }
        let row = self
            .conn
            .query_row(
                "SELECT snapshot_json, raw_config_blob, config_revision,
                        validated_at_ms, needs_reboot_after_write
                 FROM device_config_cache WHERE hardware_key = ?1",
                params![hardware_key],
                |r| {
                    Ok(ConfigCacheRow {
                        json: r.get(0)?,
                        raw_config: r.get(1)?,
                        rev: r.get(2)?,
                        validated_at: r.get(3)?,
                        needs_reboot: r.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(sql_err)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let snapshot: CachedTagSnapshot = serde_json::from_str(&row.json)
            .map_err(|e| VaultError::Sql(format!("corrupt cached snapshot JSON: {e}")))?;
        Ok(Some(CachedDeviceConfig {
            hardware_key: hardware_key.to_owned(),
            snapshot,
            raw_config: row.raw_config,
            config_revision: i64_to_u64(row.rev),
            validated_at_ms: i64_to_u64(row.validated_at),
            needs_reboot_after_write: row.needs_reboot != 0,
        }))
    }

    /// Loads all validated config caches stored in the vault.
    pub fn list_config_caches(&self) -> Result<Vec<CachedDeviceConfig>, VaultError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT hardware_key, snapshot_json, raw_config_blob,
                        config_revision, validated_at_ms, needs_reboot_after_write
                 FROM device_config_cache ORDER BY hardware_key ASC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<Vec<u8>>>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for item in rows {
            let (hw, json, raw_config, rev, validated_at, needs_reboot) = item.map_err(sql_err)?;
            let snapshot: CachedTagSnapshot = serde_json::from_str(&json)
                .map_err(|e| VaultError::Sql(format!("corrupt cached snapshot JSON: {e}")))?;
            out.push(CachedDeviceConfig {
                hardware_key: hw,
                snapshot,
                raw_config,
                config_revision: i64_to_u64(rev),
                validated_at_ms: i64_to_u64(validated_at),
                needs_reboot_after_write: needs_reboot != 0,
            });
        }
        Ok(out)
    }

    /// Invalidates the cached config for `hardware_key` (e.g., on reboot
    /// observed via MSD flag, reconnect after planned reboot, or `START`
    /// `SizeMismatch` / `CompressionUnsupported` NACK).
    pub fn invalidate_config_cache(&mut self, hardware_key: &str) -> Result<bool, VaultError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let changed = tx
            .execute(
                "DELETE FROM device_config_cache WHERE hardware_key = ?1",
                params![hardware_key],
            )
            .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(changed > 0)
    }

    /// Marks that a config write occurred for `hardware_key`, invalidating the
    /// cached config so subsequent sessions must re-read after reboot.
    pub fn mark_config_write_requires_reboot(
        &mut self,
        hardware_key: &str,
    ) -> Result<(), VaultError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let updated = tx
            .execute(
                "UPDATE device_config_cache
                 SET needs_reboot_after_write = 1,
                     config_revision = config_revision + 1
                 WHERE hardware_key = ?1",
                params![hardware_key],
            )
            .map_err(sql_err)?;
        if updated == 0 {
            tx.execute(
                "DELETE FROM device_config_cache WHERE hardware_key = ?1",
                params![hardware_key],
            )
            .map_err(sql_err)?;
        }
        tx.commit().map_err(sql_err)
    }

    // ── Redacted Diagnostics & Safe OTA Backup ───────────────────────────

    /// Builds a redacted, UI/Flutter-safe summary for `hardware_key` with zero
    /// raw key material.
    pub fn device_summary(
        &self,
        hardware_key: &str,
    ) -> Result<Option<DeviceVaultSummary>, VaultError> {
        let Some(device) = self.get_device(hardware_key)? else {
            return Ok(None);
        };
        let aliases = self.aliases_for_device(hardware_key)?;
        let key_slots = self.list_key_slots(hardware_key)?;
        let cached = self.load_config_cache(hardware_key)?;
        Ok(Some(DeviceVaultSummary {
            device,
            aliases,
            key_slots,
            has_cached_config: cached.is_some(),
            config_revision: cached.as_ref().map(|c| c.config_revision),
            needs_reboot_after_write: cached.as_ref().is_some_and(|c| c.needs_reboot_after_write),
        }))
    }

    /// Exports all device/alias/key-slot/cache metadata as redacted JSON (zero
    /// key material).
    pub fn export_redacted_metadata_json(&self) -> Result<String, VaultError> {
        let devices = self.list_devices()?;
        let mut summaries = Vec::with_capacity(devices.len());
        for dev in devices {
            if let Some(summary) = self.device_summary(&dev.hardware_key)? {
                summaries.push(summary);
            }
        }
        serde_json::to_string_pretty(&summaries)
            .map_err(|e| VaultError::Io(format!("serialize redacted metadata: {e}")))
    }

    /// Creates an atomic, consistent online SQLite backup at `dest` (safe for
    /// pre-OTA backup without closing active handles). Writes into a sibling
    /// `.tmp` file, calls `sync_all`, and atomically renames into `dest`.
    pub fn backup_to_path(&self, dest: impl AsRef<Path>) -> Result<(), VaultError> {
        let dest = dest.as_ref();
        if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| VaultError::Io(format!("create backup dir: {e}")))?;
        }
        let tmp = dest.with_extension("sqlite3.tmp");
        let _ = std::fs::remove_file(&tmp);
        {
            let mut dst_conn = Connection::open(&tmp).map_err(sql_err)?;
            let backup = rusqlite::backup::Backup::new(&self.conn, &mut dst_conn)
                .map_err(|e| VaultError::Sql(format!("init backup: {e}")))?;
            backup
                .run_to_completion(64, Duration::from_millis(5), None)
                .map_err(|e| VaultError::Sql(format!("run backup: {e}")))?;
        }
        if let Ok(file) = std::fs::File::open(&tmp) {
            let _ = file.sync_all();
        }
        std::fs::rename(&tmp, dest).map_err(|e| VaultError::Io(format!("rename backup: {e}")))
    }

    // ── Coordinator Storage Port Helpers ─────────────────────────────────

    pub fn save_partial_state_raw(
        &mut self,
        key: &StorageKey,
        state: PartialState,
    ) -> Result<(), VaultError> {
        let encoded = encode_storage_key(key);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let etag = state.displayed_etag().unwrap_or(0);
        let valid = state.displayed_etag().is_some();
        tx.execute(
            "INSERT INTO coordinator_partial_state (storage_key, etag, valid, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(storage_key) DO UPDATE SET
                etag          = excluded.etag,
                valid         = excluded.valid,
                updated_at_ms = excluded.updated_at_ms",
            params![encoded, i64::from(etag), i64::from(u8::from(valid)), 0_i64],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)
    }

    pub fn load_partial_state_raw(
        &self,
        key: &StorageKey,
    ) -> Result<Option<PartialState>, VaultError> {
        let encoded = encode_storage_key(key);
        let row: Option<(i64, i64)> = self
            .conn
            .query_row(
                "SELECT etag, valid FROM coordinator_partial_state WHERE storage_key = ?1",
                params![encoded],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql_err)?;
        Ok(row.map(|(etag, valid)| {
            let mut st = PartialState::new();
            if valid != 0 {
                st.record_full_refresh(Some(etag as u32));
            }
            st
        }))
    }

    pub fn save_recovery_record_raw(&mut self, record: &RecoveryRecord) -> Result<(), VaultError> {
        let encoded = encode_storage_key(&record.key);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        tx.execute(
            "INSERT INTO coordinator_recovery_records (
                storage_key, job_id, step_index, obligation, reason, recorded_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                encoded,
                u64_to_i64(record.job_id.0),
                record.step_index as i64,
                encode_obligation(record.obligation),
                record.reason,
                u64_to_i64(record.recorded_at_ms),
            ],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)
    }

    pub fn load_recovery_records_raw(
        &self,
        key: &StorageKey,
    ) -> Result<Vec<RecoveryRecord>, VaultError> {
        let encoded = encode_storage_key(key);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT job_id, step_index, obligation, reason, recorded_at_ms
                 FROM coordinator_recovery_records WHERE storage_key = ?1 ORDER BY id ASC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![encoded], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for item in rows {
            let (job_id, step_index, ob_str, reason, recorded_at) = item.map_err(sql_err)?;
            let Some(obligation) = decode_obligation(&ob_str) else {
                continue;
            };
            out.push(RecoveryRecord {
                job_id: JobId(i64_to_u64(job_id)),
                key: key.clone(),
                step_index: usize::try_from(step_index).unwrap_or(0),
                obligation,
                reason,
                recorded_at_ms: i64_to_u64(recorded_at),
            });
        }
        Ok(out)
    }

    pub fn clear_recovery_records_raw(&mut self, key: &StorageKey) -> Result<(), VaultError> {
        let encoded = encode_storage_key(key);
        self.conn
            .execute(
                "DELETE FROM coordinator_recovery_records WHERE storage_key = ?1",
                params![encoded],
            )
            .map_err(sql_err)?;
        Ok(())
    }

    pub fn clear_recovery_obligation_raw(
        &mut self,
        key: &StorageKey,
        obligation: RecoveryObligation,
    ) -> Result<(), VaultError> {
        let encoded = encode_storage_key(key);
        self.conn
            .execute(
                "DELETE FROM coordinator_recovery_records
                 WHERE storage_key = ?1 AND obligation = ?2",
                params![encoded, encode_obligation(obligation)],
            )
            .map_err(sql_err)?;
        Ok(())
    }
}

/// Thread-safe handle to a [`DeviceVault`] that also implements
/// [`crate::coordinator::ports::Storage`].
#[derive(Clone)]
pub struct SharedDeviceVault {
    inner: Arc<Mutex<DeviceVault>>,
}

impl fmt::Debug for SharedDeviceVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SharedDeviceVault(..)")
    }
}

impl SharedDeviceVault {
    pub fn new(vault: DeviceVault) -> Self {
        Self {
            inner: Arc::new(Mutex::new(vault)),
        }
    }

    /// Opens (or creates) an AEAD-protected SQLite vault at `path` backed by a
    /// `0600` (Unix) 32-byte device-local master key file `<path>.key`,
    /// transparently migrating any legacy plaintext key rows to AEAD.
    pub fn open_protected(path: impl AsRef<Path>) -> Result<Self, VaultError> {
        Ok(Self::new(DeviceVault::open_protected(path)?))
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self, VaultError> {
        Ok(Self::new(DeviceVault::open(path)?))
    }

    pub fn open_with_protector(
        path: impl AsRef<Path>,
        protector: Arc<dyn KeyProtector>,
    ) -> Result<Self, VaultError> {
        Ok(Self::new(DeviceVault::open_with_protector(
            path, protector,
        )?))
    }

    pub fn open_in_memory() -> Result<Self, VaultError> {
        Ok(Self::new(DeviceVault::open_in_memory()?))
    }

    pub fn with_vault<R>(&self, f: impl FnOnce(&mut DeviceVault) -> R) -> R {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }
}

impl Storage for SharedDeviceVault {
    fn save_partial_state(&mut self, key: &StorageKey, state: PartialState) {
        let _ = self.with_vault(|v| v.save_partial_state_raw(key, state));
    }

    fn load_partial_state(&self, key: &StorageKey) -> Option<PartialState> {
        self.with_vault(|v| v.load_partial_state_raw(key).ok().flatten())
    }

    fn save_recovery_record(&mut self, record: RecoveryRecord) {
        let _ = self.with_vault(|v| v.save_recovery_record_raw(&record));
    }

    fn load_recovery_records(&self, key: &StorageKey) -> Vec<RecoveryRecord> {
        self.with_vault(|v| v.load_recovery_records_raw(key).unwrap_or_default())
    }

    fn clear_recovery_records(&mut self, key: &StorageKey) {
        let _ = self.with_vault(|v| v.clear_recovery_records_raw(key));
    }

    fn clear_recovery_obligation(&mut self, key: &StorageKey, obligation: RecoveryObligation) {
        let _ = self.with_vault(|v| v.clear_recovery_obligation_raw(key, obligation));
    }

    fn save_verified_alias(&mut self, key: &StorageKey, route_id: RouteId, kind: RouteKind) {
        let hw = encode_storage_key(key);
        let (route_key, route_kind) = match kind {
            RouteKind::Ble {
                peripheral_id,
                address,
            } => {
                let id = address
                    .map(|mac| {
                        format!(
                            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
                        )
                    })
                    .unwrap_or(peripheral_id);
                (format!("ble:{id}"), "ble".to_owned())
            }
            RouteKind::Lan { host, port } => (format!("lan:{host}:{port}"), "lan".to_owned()),
            RouteKind::WebBridge { endpoint } => {
                (format!("web:{endpoint}"), "web_bridge".to_owned())
            }
        };
        let _ = self.with_vault(|v| {
            v.upsert_alias(&DeviceAlias {
                route_key: format!("{route_key}#{}", route_id.0),
                hardware_key: hw,
                route_kind,
                last_seen_ms: 0,
            })
        });
    }
}

// ── Internal helpers ─────────────────────────────────────────────────────────

fn sql_err(err: rusqlite::Error) -> VaultError {
    VaultError::Sql(err.to_string())
}

fn validate_non_empty(field: &str, value: &str) -> Result<(), VaultError> {
    if value.trim().is_empty() {
        return Err(VaultError::InvalidInput(format!(
            "{field} must not be empty"
        )));
    }
    Ok(())
}

fn u64_to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn i64_to_u64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

fn ensure_device_row(
    tx: &rusqlite::Transaction<'_>,
    hardware_key: &str,
    now_ms: u64,
) -> Result<(), VaultError> {
    tx.execute(
        "INSERT OR IGNORE INTO devices (
            hardware_key, claim_state, auth_protocol, updated_at_ms
         ) VALUES (?1, 'unclaimed', 'none', ?2)",
        params![hardware_key, u64_to_i64(now_ms)],
    )
    .map_err(sql_err)?;
    Ok(())
}

fn put_key_in_tx(
    tx: &rusqlite::Transaction<'_>,
    hardware_key: &str,
    slot: KeySlot,
    kind: KeyKind,
    wrapped_blob: &[u8],
    now_ms: u64,
) -> Result<u64, VaultError> {
    let existing_gen: Option<i64> = tx
        .query_row(
            "SELECT generation FROM device_keys WHERE hardware_key = ?1 AND slot = ?2",
            params![hardware_key, i64::from(slot.as_u8())],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_err)?;
    let next_gen = existing_gen.map_or(1, |g| i64_to_u64(g).saturating_add(1));
    if existing_gen.is_some() {
        tx.execute(
            "UPDATE device_keys
             SET key_kind = ?3, key_blob = ?4, generation = ?5, rotated_at_ms = ?6
             WHERE hardware_key = ?1 AND slot = ?2",
            params![
                hardware_key,
                i64::from(slot.as_u8()),
                kind.as_str(),
                wrapped_blob,
                u64_to_i64(next_gen),
                u64_to_i64(now_ms),
            ],
        )
        .map_err(sql_err)?;
    } else {
        tx.execute(
            "INSERT INTO device_keys (
                hardware_key, slot, key_kind, key_blob, generation, created_at_ms, rotated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
            params![
                hardware_key,
                i64::from(slot.as_u8()),
                kind.as_str(),
                wrapped_blob,
                u64_to_i64(next_gen),
                u64_to_i64(now_ms),
            ],
        )
        .map_err(sql_err)?;
    }
    Ok(next_gen)
}

fn row_to_device_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<DeviceRecord> {
    let claim_str: String = row.get(3)?;
    let proto_str: String = row.get(4)?;
    let ttl: Option<i64> = row.get(5)?;
    let updated: i64 = row.get(6)?;
    Ok(DeviceRecord {
        hardware_key: row.get(0)?,
        display_name: row.get(1)?,
        firmware_version: row.get(2)?,
        claim_state: ClaimState::parse(&claim_str).unwrap_or(ClaimState::Unclaimed),
        auth_protocol: AuthProtocol::parse(&proto_str).unwrap_or(AuthProtocol::None),
        session_ttl_ms: ttl.map(i64_to_u64),
        updated_at_ms: i64_to_u64(updated),
    })
}

fn encode_storage_key(key: &StorageKey) -> String {
    match key {
        StorageKey::Hardware(HardwareKey::MacAddress(mac)) => format!(
            "hw:mac:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        ),
        StorageKey::Hardware(HardwareKey::Serial(s)) => format!("hw:serial:{s}"),
        StorageKey::Hardware(HardwareKey::IdentFingerprint(fp)) => {
            let mut hex = String::with_capacity(fp.len() * 2);
            for b in fp {
                use std::fmt::Write as _;
                let _ = write!(&mut hex, "{b:02x}");
            }
            format!("hw:ident:{hex}")
        }
        StorageKey::Provisional(DeviceId(id)) => format!("provisional:{id}"),
    }
}

fn encode_obligation(ob: RecoveryObligation) -> &'static str {
    match ob {
        RecoveryObligation::ValidateConfiguration => "validate_configuration",
        RecoveryObligation::ConfirmDisplayBaseline => "confirm_display_baseline",
    }
}

fn decode_obligation(s: &str) -> Option<RecoveryObligation> {
    match s {
        "validate_configuration" => Some(RecoveryObligation::ValidateConfiguration),
        "confirm_display_baseline" => Some(RecoveryObligation::ConfirmDisplayBaseline),
        _ => None,
    }
}
