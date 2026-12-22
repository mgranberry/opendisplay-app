#![cfg(feature = "bonding")]

use core::future::Future;
use core::num::NonZeroU128;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use std::cell::RefCell;
use std::rc::Rc;

use embassy_futures::block_on;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use od_device::control::NoopBoardCrypto;
use od_device::storage::{
    AsyncNorFlashRegion, PersistentConfigStore, MAX_PERSISTED_CONFIG_LEN, SECTOR_SIZE,
    STORE_SECTORS,
};
use od_device_ble::bond::{load_bond_record, save_bond_record, BOND_RECORD_LEN};
use od_device_ble::{
    persist_pairing_bond, restore_persisted_bond, AddrKind, Address, AsyncBondSector, BdAddr,
    BleHostResources, BleRuntimeHooks, BondInformation, ConfigCommitError, ConfigPersistence,
    Identity, IdentityResolvingKey, LongTermKey, NoopConfigPersistence, SecurityLevel,
    SharedConfigPersistence,
};
use od_proto::config::FlexBuilder;
use od_proto::generated::tlv_schema::{DisplayConfig, SystemConfig};

const CONFIG_REGION_LEN: usize = SECTOR_SIZE * STORE_SECTORS as usize;
const BOND_OFFSET: usize = CONFIG_REGION_LEN;
const SENTINEL_OFFSET: usize = BOND_OFFSET + SECTOR_SIZE;
const SENTINEL_LEN: usize = SECTOR_SIZE * 2;
const TOTAL_FLASH_LEN: usize = SENTINEL_OFFSET + SENTINEL_LEN;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaultMode {
    None,
    FailRead,
    FailErase,
    FailWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SimFlashError {
    OutOfBounds,
    Unaligned,
    NotErased,
    Injected,
}

struct SimFlash {
    bytes: Vec<u8>,
    fault: FaultMode,
    bond_erases: usize,
    bond_writes: usize,
}

impl SimFlash {
    fn new() -> Self {
        let mut bytes = vec![0xFF; TOTAL_FLASH_LEN];
        // Fill trailing sentinel area (representing OTA / Thread / bootloader regions)
        // with deterministic non-0xFF pattern so any stray erase/write is caught.
        for (i, b) in bytes[SENTINEL_OFFSET..].iter_mut().enumerate() {
            *b = ((i * 37 + 0x5A) & 0xFF) as u8;
        }
        Self {
            bytes,
            fault: FaultMode::None,
            bond_erases: 0,
            bond_writes: 0,
        }
    }

    fn sentinel_snapshot(&self) -> Vec<u8> {
        self.bytes[SENTINEL_OFFSET..].to_vec()
    }

    fn read_abs(&self, addr: usize, buf: &mut [u8]) -> Result<(), SimFlashError> {
        if self.fault == FaultMode::FailRead {
            return Err(SimFlashError::Injected);
        }
        let end = addr
            .checked_add(buf.len())
            .ok_or(SimFlashError::OutOfBounds)?;
        if end > self.bytes.len() {
            return Err(SimFlashError::OutOfBounds);
        }
        buf.copy_from_slice(&self.bytes[addr..end]);
        Ok(())
    }

    fn erase_abs(&mut self, addr: usize, len: usize) -> Result<(), SimFlashError> {
        if self.fault == FaultMode::FailErase {
            return Err(SimFlashError::Injected);
        }
        if !addr.is_multiple_of(SECTOR_SIZE) || !len.is_multiple_of(SECTOR_SIZE) {
            return Err(SimFlashError::Unaligned);
        }
        let end = addr.checked_add(len).ok_or(SimFlashError::OutOfBounds)?;
        if end > self.bytes.len() {
            return Err(SimFlashError::OutOfBounds);
        }
        self.bytes[addr..end].fill(0xFF);
        Ok(())
    }

    fn write_abs(&mut self, addr: usize, data: &[u8]) -> Result<(), SimFlashError> {
        if self.fault == FaultMode::FailWrite {
            return Err(SimFlashError::Injected);
        }
        let end = addr
            .checked_add(data.len())
            .ok_or(SimFlashError::OutOfBounds)?;
        if end > self.bytes.len() {
            return Err(SimFlashError::OutOfBounds);
        }
        // Enforce NOR flash 1->0 bit programming rule.
        for (dst, &src) in self.bytes[addr..end].iter_mut().zip(data.iter()) {
            if (*dst & src) != src {
                return Err(SimFlashError::NotErased);
            }
            *dst &= src;
        }
        Ok(())
    }
}

/// Mirrors `od_nrf::storage::NrfFlashRegion`: shares one async `Mutex<NoopRawMutex, SimFlash>`
/// between `PersistentConfigStore` (sectors 0..3) and the 4 KiB bond sector (sector 3).
struct SharedSimFlashRegion<'d> {
    flash: &'d Mutex<NoopRawMutex, SimFlash>,
}

impl<'d> SharedSimFlashRegion<'d> {
    fn new(flash: &'d Mutex<NoopRawMutex, SimFlash>) -> Self {
        Self { flash }
    }
}

impl AsyncBondSector for SharedSimFlashRegion<'_> {
    type Error = SimFlashError;

    async fn read_bond(&mut self, buf: &mut [u8]) -> Result<(), Self::Error> {
        if buf.len() > SECTOR_SIZE {
            return Err(SimFlashError::OutOfBounds);
        }
        let flash = self.flash.lock().await;
        flash.read_abs(BOND_OFFSET, buf)
    }

    async fn write_bond(
        &mut self,
        data: &[u8],
        allow_write: impl Fn() -> bool,
    ) -> Result<(), ConfigCommitError> {
        if data.len() > SECTOR_SIZE || !data.len().is_multiple_of(4) {
            return Err(ConfigCommitError::Failed);
        }
        let mut flash = self.flash.lock().await;
        if !allow_write() {
            return Err(ConfigCommitError::Busy);
        }
        flash
            .erase_abs(BOND_OFFSET, SECTOR_SIZE)
            .map_err(|_| ConfigCommitError::Failed)?;
        flash.bond_erases += 1;
        flash
            .write_abs(BOND_OFFSET, data)
            .map_err(|_| ConfigCommitError::Failed)?;
        flash.bond_writes += 1;
        Ok(())
    }
}

impl AsyncNorFlashRegion for SharedSimFlashRegion<'_> {
    type Error = SimFlashError;

    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        let flash = self.flash.try_lock().map_err(|_| SimFlashError::Injected)?;
        let end = (offset as usize)
            .checked_add(buf.len())
            .ok_or(SimFlashError::OutOfBounds)?;
        if end > CONFIG_REGION_LEN {
            return Err(SimFlashError::OutOfBounds);
        }
        flash.read_abs(offset as usize, buf)
    }

    async fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error> {
        let end = (offset as usize)
            .checked_add(data.len())
            .ok_or(SimFlashError::OutOfBounds)?;
        if end > CONFIG_REGION_LEN {
            return Err(SimFlashError::OutOfBounds);
        }
        let mut flash = self.flash.lock().await;
        flash.write_abs(offset as usize, data)
    }

    async fn erase_sector(&mut self, sector_index: u32) -> Result<(), Self::Error> {
        if sector_index >= STORE_SECTORS {
            return Err(SimFlashError::OutOfBounds);
        }
        let mut flash = self.flash.lock().await;
        flash.erase_abs(sector_index as usize * SECTOR_SIZE, SECTOR_SIZE)
    }
}

#[derive(Clone)]
struct TestHooks {
    config: Vec<u8>,
    allow_write: Rc<RefCell<bool>>,
    status_logs: Rc<RefCell<Vec<String>>>,
    crypto: NoopBoardCrypto,
}

impl TestHooks {
    fn new(config: Vec<u8>) -> Self {
        Self {
            config,
            allow_write: Rc::new(RefCell::new(true)),
            status_logs: Rc::new(RefCell::new(Vec::new())),
            crypto: NoopBoardCrypto,
        }
    }
}

impl BleRuntimeHooks for TestHooks {
    type Crypto = NoopBoardCrypto;

    fn board_crypto(&self) -> &Self::Crypto {
        &self.crypto
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        &mut self.crypto
    }

    fn current_config(&self) -> &[u8] {
        &self.config
    }

    fn reboot(&mut self) -> ! {
        unreachable!("test should not reboot")
    }

    fn allow_write(&self) -> bool {
        *self.allow_write.borrow()
    }

    fn reboot_flag(&self) -> bool {
        false
    }

    fn clear_reboot_flag(&mut self) {}

    fn on_ble_status(&mut self, msg: core::fmt::Arguments<'_>) {
        self.status_logs.borrow_mut().push(msg.to_string());
    }
}

/// Mirrors `devices/nrf52/src/app.rs::NrfConfigPersistence`.
struct InnerNrfStylePersistence<'d> {
    flash: Option<SharedSimFlashRegion<'d>>,
    store: PersistentConfigStore,
    hooks: TestHooks,
}

impl<'d> InnerNrfStylePersistence<'d> {
    async fn boot(
        mut flash: Option<SharedSimFlashRegion<'d>>,
        default_blob: &[u8],
        hooks: TestHooks,
    ) -> (Self, Vec<u8>) {
        let mut store = PersistentConfigStore::new();
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];
        let len = if let Some(region) = flash.as_mut() {
            store
                .boot_and_load_async(region, default_blob, &mut buf)
                .await
                .expect("config boot_and_load_async")
                .len
        } else {
            let n = default_blob.len().min(MAX_PERSISTED_CONFIG_LEN);
            buf[..n].copy_from_slice(&default_blob[..n]);
            n
        };
        let loaded = buf[..len].to_vec();
        let mut hooks = hooks;
        hooks.config = loaded.clone();
        (
            Self {
                flash,
                store,
                hooks,
            },
            loaded,
        )
    }
}

impl BleRuntimeHooks for InnerNrfStylePersistence<'_> {
    type Crypto = NoopBoardCrypto;

    fn board_crypto(&self) -> &Self::Crypto {
        self.hooks.board_crypto()
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        self.hooks.board_crypto_mut()
    }

    fn current_config(&self) -> &[u8] {
        self.hooks.current_config()
    }

    fn reboot(&mut self) -> ! {
        self.hooks.reboot()
    }

    fn allow_write(&self) -> bool {
        self.hooks.allow_write()
    }

    fn reboot_flag(&self) -> bool {
        self.hooks.reboot_flag()
    }

    fn clear_reboot_flag(&mut self) {
        self.hooks.clear_reboot_flag()
    }

    fn on_ble_status(&mut self, msg: core::fmt::Arguments<'_>) {
        self.hooks.on_ble_status(msg)
    }
}

impl ConfigPersistence for InnerNrfStylePersistence<'_> {
    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ConfigCommitError> {
        let Some(flash) = self.flash.as_mut() else {
            return Err(ConfigCommitError::Failed);
        };
        self.store
            .commit_async(flash, blob)
            .await
            .map(|_| ())
            .map_err(|_| ConfigCommitError::Failed)
    }

    async fn mark_healthy(&mut self) {}

    async fn load_bond(&mut self) -> Option<BondInformation> {
        let flash = self.flash.as_mut()?;
        load_bond_record(flash).await
    }

    async fn save_bond(&mut self, bond: &BondInformation) -> Result<(), ConfigCommitError> {
        let hooks = &self.hooks;
        let Some(flash) = self.flash.as_mut() else {
            return Err(ConfigCommitError::Failed);
        };
        save_bond_record(flash, bond, || hooks.allow_write()).await
    }
}

fn make_config(width: u16) -> Vec<u8> {
    let mut out = [0u8; 128];
    let mut builder = FlexBuilder::new(&mut out).unwrap();
    builder.push(&SystemConfig::zeroed()).unwrap();
    let mut display = DisplayConfig::zeroed();
    display.set_pixel_width(width);
    display.set_pixel_height(480);
    builder.push(&display).unwrap();
    builder.finish().unwrap().to_vec()
}

fn make_bond(ltk: u128, addr_byte: u8, irk: Option<u128>, auth: bool) -> BondInformation {
    BondInformation::new(
        Identity {
            addr: Address::new(
                AddrKind::new(1),
                BdAddr::new([addr_byte, 0x22, 0x33, 0x44, 0x55, 0x66]),
            ),
            irk: irk.map(|v| IdentityResolvingKey(NonZeroU128::new(v).unwrap())),
        },
        LongTermKey(ltk),
        if auth {
            SecurityLevel::EncryptedAuthenticated
        } else {
            SecurityLevel::Encrypted
        },
        true,
    )
}

/// Minimal no-op HCI transport for constructing a real `trouble_host::Stack` in host tests.
struct DummyTransport;

#[derive(Debug)]
struct DummyTransportError;

impl core::fmt::Display for DummyTransportError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("dummy transport error")
    }
}

impl core::error::Error for DummyTransportError {}

impl embedded_io::Error for DummyTransportError {
    fn kind(&self) -> embedded_io::ErrorKind {
        embedded_io::ErrorKind::Other
    }
}

impl From<bt_hci::ReadHciError<core::convert::Infallible>> for DummyTransportError {
    fn from(_: bt_hci::ReadHciError<core::convert::Infallible>) -> Self {
        Self
    }
}

impl embedded_io::ErrorType for DummyTransport {
    type Error = DummyTransportError;
}

impl bt_hci::transport::Transport for DummyTransport {
    async fn read<'a, P: bt_hci::transport::PacketToHost<'a>>(
        &self,
        _rx: &'a mut [u8],
    ) -> Result<P, Self::Error> {
        core::future::pending().await
    }

    async fn write<P: bt_hci::transport::PacketToController>(
        &self,
        _tx: &P,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
}

fn dummy_controller() -> od_device_ble::ExternalController<DummyTransport, 1> {
    od_device_ble::ExternalController::new(DummyTransport)
}

#[test]
fn shared_persistence_saves_reopens_replaces_and_preserves_other_regions() {
    let shared_flash = Mutex::<NoopRawMutex, _>::new(SimFlash::new());
    let sentinel_before = block_on(shared_flash.lock()).sentinel_snapshot();
    let default_cfg = make_config(800);
    let updated_cfg = make_config(600);

    let bond_a = make_bond(
        0xDEAD_BEEF_CAFE_BABE_0123_4567_89AB_CDEF,
        0xA1,
        Some(0x1122_3344_5566_7788_99AA_BBCC_DDEE_FF01),
        true,
    );
    let bond_b = make_bond(0x0102_0304_0506_0708_090A_0B0C_0D0E_0F10, 0xB2, None, false);

    // Boot 1: commit config, verify no bond yet, then save bond A via SharedConfigPersistence.
    {
        let hooks = TestHooks::new(default_cfg.clone());
        let (inner, loaded_cfg) = block_on(InnerNrfStylePersistence::boot(
            Some(SharedSimFlashRegion::new(&shared_flash)),
            &default_cfg,
            hooks.clone(),
        ));
        assert_eq!(loaded_cfg, default_cfg);

        let mutex = Mutex::<NoopRawMutex, _>::new(inner);
        let mut shared = SharedConfigPersistence::new(&mutex, hooks.clone());

        assert!(block_on(shared.load_bond()).is_none());
        block_on(shared.commit_config(&updated_cfg)).expect("commit_config");
        block_on(persist_pairing_bond(&mut shared, &bond_a)).expect("save bond A");
        assert!(hooks.status_logs.borrow().is_empty());
    }

    // Boot 2 (reboot): reopen fresh persistence owner over same flash, verify config + bond A + stack restore.
    {
        let hooks = TestHooks::new(default_cfg.clone());
        let (inner, loaded_cfg) = block_on(InnerNrfStylePersistence::boot(
            Some(SharedSimFlashRegion::new(&shared_flash)),
            &default_cfg,
            hooks.clone(),
        ));
        assert_eq!(loaded_cfg, updated_cfg);

        let mutex = Mutex::<NoopRawMutex, _>::new(inner);
        let mut shared = SharedConfigPersistence::new(&mutex, hooks.clone());

        let restored = block_on(shared.load_bond()).expect("bond A should survive reboot");
        assert_eq!(restored, bond_a);

        // Verify startup restore into a real TrouBLE Stack.
        let mut resources = BleHostResources::new();
        let stack = od_device_ble::init_ble_stack(dummy_controller(), &mut resources, None);
        assert!(block_on(restore_persisted_bond(&stack, &mut shared)));
        assert!(hooks.status_logs.borrow().is_empty());

        // Replace bond A with bond B.
        block_on(persist_pairing_bond(&mut shared, &bond_b)).expect("replace with bond B");
    }

    // Boot 3 (second reboot): verify bond B replaced bond A and config + sentinel regions remain intact.
    {
        let hooks = TestHooks::new(default_cfg.clone());
        let (inner, loaded_cfg) = block_on(InnerNrfStylePersistence::boot(
            Some(SharedSimFlashRegion::new(&shared_flash)),
            &default_cfg,
            hooks.clone(),
        ));
        assert_eq!(loaded_cfg, updated_cfg);

        let mutex = Mutex::<NoopRawMutex, _>::new(inner);
        let mut shared = SharedConfigPersistence::new(&mutex, hooks.clone());

        let restored = block_on(shared.load_bond()).expect("bond B should replace bond A");
        assert_eq!(restored, bond_b);

        let mut resources = BleHostResources::new();
        let stack = od_device_ble::init_ble_stack(dummy_controller(), &mut resources, None);
        assert!(block_on(restore_persisted_bond(&stack, &mut shared)));
        assert!(hooks.status_logs.borrow().is_empty());
    }

    let flash_guard = block_on(shared_flash.lock());
    assert_eq!(flash_guard.bond_erases, 2);
    assert_eq!(flash_guard.bond_writes, 2);
    assert_eq!(flash_guard.sentinel_snapshot(), sentinel_before);
}

#[test]
fn contended_persistence_and_flash_mutexes_yield_instead_of_dropping_bond() {
    let shared_flash = Mutex::<NoopRawMutex, _>::new(SimFlash::new());
    let default_cfg = make_config(800);
    let bond_a = make_bond(0xAAAA_BBBB_CCCC_DDDD_1111_2222_3333_4444, 0x11, None, true);
    let bond_b = make_bond(
        0x5555_6666_7777_8888_9999_AAAA_BBBB_CCCC,
        0x22,
        Some(77),
        true,
    );

    let hooks = TestHooks::new(default_cfg.clone());
    let (inner, _) = block_on(InnerNrfStylePersistence::boot(
        Some(SharedSimFlashRegion::new(&shared_flash)),
        &default_cfg,
        hooks.clone(),
    ));
    let mutex = Mutex::<NoopRawMutex, _>::new(inner);
    let mut shared = SharedConfigPersistence::new(&mutex, hooks);

    block_on(shared.save_bond(&bond_a)).expect("seed bond A");

    let mut cx = Context::from_waker(Waker::noop());

    // 1. Hold `persistence_mutex` (simulating concurrent Thread `commit_config`).
    {
        let contender = block_on(mutex.lock());
        let mut load_fut = pin!(shared.load_bond());
        assert_eq!(
            load_fut.as_mut().poll(&mut cx),
            Poll::Pending,
            "busy persistence_mutex must yield, never report absent bond"
        );
        drop(contender);
        assert_eq!(
            load_fut.as_mut().poll(&mut cx),
            Poll::Ready(Some(bond_a.clone()))
        );
    }

    // 2. Hold underlying `shared_flash` mutex (simulating concurrent OTA / config flash op).
    {
        let flash_contender = block_on(shared_flash.lock());
        let mut load_fut = pin!(shared.load_bond());
        assert_eq!(
            load_fut.as_mut().poll(&mut cx),
            Poll::Pending,
            "busy SharedFlash must yield, never report absent bond"
        );
        drop(flash_contender);
        assert_eq!(
            load_fut.as_mut().poll(&mut cx),
            Poll::Ready(Some(bond_a.clone()))
        );
    }

    // 3. Hold `persistence_mutex` while saving replacement bond B.
    {
        let contender = block_on(mutex.lock());
        let mut save_fut = pin!(shared.save_bond(&bond_b));
        assert_eq!(save_fut.as_mut().poll(&mut cx), Poll::Pending);
        drop(contender);
        assert_eq!(save_fut.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
    }

    assert_eq!(block_on(shared.load_bond()), Some(bond_b));
}

#[test]
fn power_drop_during_lock_wait_and_cancelled_save_preserve_bond_and_recover() {
    let shared_flash = Mutex::<NoopRawMutex, _>::new(SimFlash::new());
    let default_cfg = make_config(800);
    let bond_a = make_bond(
        0x1111_2222_3333_4444_5555_6666_7777_8888,
        0x31,
        Some(0xAAAA_BBBB_CCCC_DDDD_0001_0002_0003_0004),
        true,
    );
    let bond_b = make_bond(0x9999_8888_7777_6666_5555_4444_3333_2222, 0x42, None, true);

    let hooks = TestHooks::new(default_cfg.clone());
    let (inner, _) = block_on(InnerNrfStylePersistence::boot(
        Some(SharedSimFlashRegion::new(&shared_flash)),
        &default_cfg,
        hooks.clone(),
    ));
    let mutex = Mutex::<NoopRawMutex, _>::new(inner);
    let mut shared = SharedConfigPersistence::new(&mutex, hooks.clone());

    block_on(persist_pairing_bond(&mut shared, &bond_a)).expect("seed bond A");
    assert_eq!(block_on(shared_flash.lock()).bond_erases, 1);
    assert_eq!(block_on(shared_flash.lock()).bond_writes, 1);

    let mut cx = Context::from_waker(Waker::noop());

    // 1. Power drops while waiting on `persistence_mutex`: must return Busy and keep bond A.
    {
        let contender = block_on(mutex.lock());
        let mut save_fut = pin!(persist_pairing_bond(&mut shared, &bond_b));
        assert_eq!(save_fut.as_mut().poll(&mut cx), Poll::Pending);
        *hooks.allow_write.borrow_mut() = false;
        drop(contender);
        assert_eq!(
            save_fut.as_mut().poll(&mut cx),
            Poll::Ready(Err(ConfigCommitError::Busy))
        );
    }
    *hooks.allow_write.borrow_mut() = true;
    assert_eq!(block_on(shared_flash.lock()).bond_erases, 1);
    assert_eq!(block_on(shared_flash.lock()).bond_writes, 1);
    assert_eq!(block_on(shared.load_bond()), Some(bond_a.clone()));

    // 2. Power drops while waiting on lower `SharedFlash` lock: must recheck before erase,
    //    return Busy, and keep bond A intact.
    {
        let flash_contender = block_on(shared_flash.lock());
        let mut save_fut = pin!(persist_pairing_bond(&mut shared, &bond_b));
        assert_eq!(save_fut.as_mut().poll(&mut cx), Poll::Pending);
        *hooks.allow_write.borrow_mut() = false;
        drop(flash_contender);
        assert_eq!(
            save_fut.as_mut().poll(&mut cx),
            Poll::Ready(Err(ConfigCommitError::Busy))
        );
    }
    *hooks.allow_write.borrow_mut() = true;
    assert_eq!(block_on(shared_flash.lock()).bond_erases, 1);
    assert_eq!(block_on(shared_flash.lock()).bond_writes, 1);
    assert_eq!(block_on(shared.load_bond()), Some(bond_a.clone()));

    // 3. Cancel a save queued on `persistence_mutex`, then complete a subsequent save.
    {
        let contender = block_on(mutex.lock());
        let mut save_fut = Box::pin(persist_pairing_bond(&mut shared, &bond_b));
        assert_eq!(save_fut.as_mut().poll(&mut cx), Poll::Pending);
        drop(save_fut);
        drop(contender);
    }
    assert_eq!(block_on(shared_flash.lock()).bond_erases, 1);
    assert_eq!(block_on(shared_flash.lock()).bond_writes, 1);
    assert_eq!(block_on(shared.load_bond()), Some(bond_a.clone()));
    block_on(persist_pairing_bond(&mut shared, &bond_b)).expect("save after mutex cancel");
    assert_eq!(block_on(shared_flash.lock()).bond_erases, 2);
    assert_eq!(block_on(shared_flash.lock()).bond_writes, 2);
    assert_eq!(block_on(shared.load_bond()), Some(bond_b.clone()));

    // 4. Cancel a save queued on `SharedFlash`, then complete a subsequent save.
    {
        let flash_contender = block_on(shared_flash.lock());
        let mut save_fut = Box::pin(persist_pairing_bond(&mut shared, &bond_a));
        assert_eq!(save_fut.as_mut().poll(&mut cx), Poll::Pending);
        drop(save_fut);
        assert!(
            mutex.try_lock().is_ok(),
            "cancel must release persistence before flash becomes available"
        );
        drop(flash_contender);
    }
    assert_eq!(block_on(shared_flash.lock()).bond_erases, 2);
    assert_eq!(block_on(shared_flash.lock()).bond_writes, 2);
    assert_eq!(block_on(shared.load_bond()), Some(bond_b.clone()));
    block_on(persist_pairing_bond(&mut shared, &bond_a)).expect("save after flash cancel");
    assert_eq!(block_on(shared_flash.lock()).bond_erases, 3);
    assert_eq!(block_on(shared_flash.lock()).bond_writes, 3);
    assert_eq!(block_on(shared.load_bond()), Some(bond_a));
}

#[test]
fn storage_failures_disallowed_writes_and_corrupt_records_are_honest_and_leak_no_keys() {
    let shared_flash = Mutex::<NoopRawMutex, _>::new(SimFlash::new());
    let default_cfg = make_config(800);
    let bond_a = make_bond(
        0xCAFE_BABE_DEAD_BEEF_1234_5678_9ABC_DEF0,
        0xC3,
        Some(0xFEDC_BA98_7654_3210_0123_4567_89AB_CDEF),
        true,
    );
    let bond_b = make_bond(
        0x7777_8888_9999_AAAA_BBBB_CCCC_DDDD_EEEE,
        0xD4,
        Some(0x9988_7766_5544_3322_1100_FFEE_DDCC_BBAA),
        true,
    );

    let hooks = TestHooks::new(default_cfg.clone());
    let (inner, _) = block_on(InnerNrfStylePersistence::boot(
        Some(SharedSimFlashRegion::new(&shared_flash)),
        &default_cfg,
        hooks.clone(),
    ));
    let mutex = Mutex::<NoopRawMutex, _>::new(inner);
    let mut shared = SharedConfigPersistence::new(&mutex, hooks.clone());

    // Seed valid bond A.
    block_on(persist_pairing_bond(&mut shared, &bond_a)).expect("seed bond A");

    // 1. Disallowed write (`allow_write() == false`): skips flash write and reports Busy.
    *hooks.allow_write.borrow_mut() = false;
    assert_eq!(
        block_on(persist_pairing_bond(&mut shared, &bond_b)),
        Err(ConfigCommitError::Busy)
    );
    assert_eq!(block_on(shared_flash.lock()).bond_writes, 1);
    assert_eq!(block_on(shared.load_bond()), Some(bond_a.clone()));
    *hooks.allow_write.borrow_mut() = true;

    // 2. Erase failure: returns Failed, preserves bond A, logs error without key material.
    block_on(shared_flash.lock()).fault = FaultMode::FailErase;
    assert_eq!(
        block_on(persist_pairing_bond(&mut shared, &bond_b)),
        Err(ConfigCommitError::Failed)
    );
    block_on(shared_flash.lock()).fault = FaultMode::None;
    assert_eq!(block_on(shared.load_bond()), Some(bond_a.clone()));

    // 3. Write failure: returns Failed, logs error without key material.
    block_on(shared_flash.lock()).fault = FaultMode::FailWrite;
    assert_eq!(
        block_on(persist_pairing_bond(&mut shared, &bond_b)),
        Err(ConfigCommitError::Failed)
    );
    block_on(shared_flash.lock()).fault = FaultMode::None;
    // Erase succeeded before write failed, so sector is now blank -> load_bond safely returns None.
    assert!(block_on(shared.load_bond()).is_none());

    // 4. Read failure: load_bond returns None safely.
    block_on(shared.save_bond(&bond_a)).expect("re-seed bond A");
    block_on(shared_flash.lock()).fault = FaultMode::FailRead;
    assert!(block_on(shared.load_bond()).is_none());
    block_on(shared_flash.lock()).fault = FaultMode::None;
    assert_eq!(block_on(shared.load_bond()), Some(bond_a.clone()));

    // 5. Corrupt magic / CRC / zero IRK with flag=1: load_bond safely returns None.
    {
        let mut flash = block_on(shared_flash.lock());
        flash.bytes[BOND_OFFSET] ^= 0xFF;
    }
    assert!(block_on(shared.load_bond()).is_none());

    block_on(shared.save_bond(&bond_a)).expect("re-seed for CRC corruption");
    {
        let mut flash = block_on(shared_flash.lock());
        flash.bytes[BOND_OFFSET + BOND_RECORD_LEN - 1] ^= 0x01;
    }
    assert!(block_on(shared.load_bond()).is_none());

    // 6. Missing flash (`flash: None`) and `NoopConfigPersistence`: honest failures.
    let hooks_no_flash = TestHooks::new(default_cfg.clone());
    let (inner_no_flash, _) = block_on(InnerNrfStylePersistence::boot(
        None,
        &default_cfg,
        hooks_no_flash.clone(),
    ));
    let mutex_no_flash = Mutex::<NoopRawMutex, _>::new(inner_no_flash);
    let mut shared_no_flash = SharedConfigPersistence::new(&mutex_no_flash, hooks_no_flash);
    assert!(block_on(shared_no_flash.load_bond()).is_none());
    assert_eq!(
        block_on(shared_no_flash.save_bond(&bond_a)),
        Err(ConfigCommitError::Failed)
    );

    let mut noop = NoopConfigPersistence::new(&default_cfg);
    assert!(block_on(noop.load_bond()).is_none());
    assert_eq!(
        block_on(noop.save_bond(&bond_a)),
        Err(ConfigCommitError::Failed)
    );

    // 7. Verify status logs captured the failures and leaked zero key/address material.
    let logs = hooks.status_logs.borrow();
    assert_eq!(logs.len(), 3, "expected 3 failure logs, got {logs:?}");
    let forbidden = [
        "cafe", "babe", "dead", "beef", "7777", "8888", "9999", "fedc", "9988", "c3", "d4", "22",
        "33", "44", "55", "66",
    ];
    for entry in logs.iter() {
        let lower = entry.to_ascii_lowercase();
        for secret in forbidden {
            assert!(
                !lower.contains(secret),
                "status log leaked sensitive fragment '{secret}': {entry}"
            );
        }
    }
}
