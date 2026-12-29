use super::*;
use od_proto::config::encode_config;
use od_proto::generated::tlv_schema::SystemConfig;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaultAction {
    Erase(u32),
    WriteAt(u32),
}

struct MockFlash {
    data: [u8; (STORE_SECTORS as usize) * SECTOR_SIZE],
    fail_on: Option<FaultAction>,
    write_ops: usize,
    /// Programs of each 32-bit word since its sector was last erased.
    word_writes: [u8; (STORE_SECTORS as usize) * SECTOR_SIZE / 4],
    /// Most programs any word has received between erases.
    max_word_writes: u8,
}

impl MockFlash {
    fn new() -> Self {
        Self {
            data: [0xFF; (STORE_SECTORS as usize) * SECTOR_SIZE],
            fail_on: None,
            write_ops: 0,
            word_writes: [0; (STORE_SECTORS as usize) * SECTOR_SIZE / 4],
            max_word_writes: 0,
        }
    }
}

impl NorFlashRegion for MockFlash {
    type Error = &'static str;

    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        let start = offset as usize;
        let end = start + buf.len();
        buf.copy_from_slice(&self.data[start..end]);
        Ok(())
    }

    fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error> {
        if self.fail_on == Some(FaultAction::WriteAt(offset)) {
            return Err("injected power loss during write");
        }
        self.write_ops += 1;
        let start = offset as usize;
        for word in (start / 4)..=((start + data.len() - 1) / 4) {
            self.word_writes[word] += 1;
            self.max_word_writes = self.max_word_writes.max(self.word_writes[word]);
        }
        for (dst, &src) in self.data[start..start + data.len()].iter_mut().zip(data) {
            *dst &= src;
        }
        Ok(())
    }

    fn erase_sector(&mut self, sector_index: u32) -> Result<(), Self::Error> {
        if self.fail_on == Some(FaultAction::Erase(sector_index)) {
            return Err("injected power loss during erase");
        }
        let start = (sector_index as usize) * SECTOR_SIZE;
        self.data[start..start + SECTOR_SIZE].fill(0xFF);
        self.word_writes[start / 4..(start + SECTOR_SIZE) / 4].fill(0);
        Ok(())
    }
}

#[test]
fn nor_program_batches_aligned_payload_and_preserves_adjacent_bytes() {
    for start in 0..4 {
        for len in [0, 1, 2, 3, 4, 5, 7, 8, 47, 48, 63, 64, 65, 4000, 4080] {
            let input = [0x5a; 4080];
            let mut flash = [0xf3u8; 4096];
            let mut scratch = [0; 4];
            let mut pos = 0;
            let mut calls = 0;
            while let Some(chunk) =
                WordProgram::first((start + pos) as u32, &input[pos..len], &mut scratch)
            {
                assert_eq!(chunk.address % 4, 0);
                assert_eq!(chunk.bytes.len() % 4, 0);
                for (dest, src) in flash[chunk.address as usize..].iter_mut().zip(chunk.bytes) {
                    *dest &= *src;
                }
                pos += chunk.consumed;
                calls += 1;
                assert!(calls <= 3);
            }
            assert_eq!(pos, len);
            if start == 0 && matches!(len, 4000 | 4080) {
                assert_eq!(calls, 1);
            }
            assert!(flash[..start].iter().all(|&b| b == 0xf3));
            assert!(flash[start..start + len].iter().all(|&b| b == 0x52));
            assert!(flash[start + len..].iter().all(|&b| b == 0xf3));
        }
    }
}

fn make_config(ic_type: u16, extra_bytes: usize) -> ([u8; 512], usize) {
    let mut pkts = [0u8; 400];
    let mut sys = SystemConfig::zeroed();
    sys.set_ic_type(ic_type);
    pkts[0] = 0;
    pkts[1] = SystemConfig::<()>::ID;
    pkts[2..2 + SystemConfig::<()>::HEAD_LEN].copy_from_slice(sys.as_bytes());
    let mut pos = 2 + SystemConfig::<()>::HEAD_LEN;
    if extra_bytes > 0 {
        pkts[pos] = 1;
        pkts[pos + 1] = wire::OD_PKT_DATA_EXTENDED as u8;
        pos += 2 + extra_bytes;
    }
    let mut out = [0u8; 512];
    let len = encode_config(&pkts[..pos], &mut out).unwrap();
    (out, len)
}

#[test]
fn fault_injection_across_commit_stages_preserves_previous_config() {
    let (def_cfg, def_len) = make_config(3, 0);
    let (cfg1, len1) = make_config(4, 0);
    let (cfg2, len2) = make_config(5, 0);

    let mut flash = MockFlash::new();
    let mut store = PersistentConfigStore::new();
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

    let boot0 = store
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(boot0.recovery, BootRecovery::DefaultInitial);
    assert_eq!(&buf[..boot0.len], &def_cfg[..def_len]);
    store.mark_boot_healthy(&mut flash).unwrap();

    assert_eq!(store.commit(&mut flash, &cfg1[..len1]), Ok(1));

    // Inject fault during erase of Slot B, payload write of Slot B, and header write of Slot B.
    for action in [
        FaultAction::Erase(1),
        FaultAction::WriteAt(SECTOR_SIZE as u32 + SLOT_HEADER_LEN as u32),
        FaultAction::WriteAt(SECTOR_SIZE as u32),
    ] {
        flash.fail_on = Some(action);
        assert!(store.commit(&mut flash, &cfg2[..len2]).is_err());
        flash.fail_on = None;

        let mut rebooted = PersistentConfigStore::new();
        let outcome = rebooted
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(outcome.recovery, BootRecovery::None);
        assert_eq!(outcome.generation, 1);
        assert_eq!(&buf[..outcome.len], &cfg1[..len1]);
        rebooted.mark_boot_healthy(&mut flash).unwrap();
        store = rebooted;
    }

    // Complete commit of cfg2 succeeds and becomes active.
    assert_eq!(store.commit(&mut flash, &cfg2[..len2]), Ok(2));
    let mut rebooted = PersistentConfigStore::new();
    let outcome = rebooted
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(outcome.generation, 2);
    assert_eq!(&buf[..outcome.len], &cfg2[..len2]);
}

#[test]
fn invalid_config_rejected_and_boot_loop_recovers_previous_then_defaults() {
    let (def_cfg, def_len) = make_config(3, 0);
    let (cfg1, len1) = make_config(4, 0);
    let (cfg2, len2) = make_config(5, 0);

    let mut flash = MockFlash::new();
    let mut store = PersistentConfigStore::new();
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];
    store
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    store.mark_boot_healthy(&mut flash).unwrap();

    // Corrupt config cannot replace persisted state.
    let mut bad = cfg1;
    bad[len1 - 1] ^= 0xff;
    assert_eq!(
        store.commit(&mut flash, &bad[..len1]),
        Err(StorageError::InvalidConfig)
    );

    assert_eq!(store.commit(&mut flash, &cfg1[..len1]), Ok(1));
    assert_eq!(
        store.commit(&mut flash, &cfg2[..len2]),
        Err(StorageError::Busy)
    );

    // Reboot into cfg1 and confirm healthy before committing cfg2.
    let mut store = PersistentConfigStore::new();
    let o1 = store
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(o1.generation, 1);
    store.mark_boot_healthy(&mut flash).unwrap();
    assert_eq!(store.commit(&mut flash, &cfg2[..len2]), Ok(2));

    // Simulate 3 consecutive crashes without mark_boot_healthy().
    for crash in 0..3 {
        let mut s = PersistentConfigStore::new();
        let outcome = s
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(outcome.unconfirmed_boots, crash);
        assert_eq!(outcome.recovery, BootRecovery::None);
        assert_eq!(&buf[..outcome.len], &cfg2[..len2]);
    }

    // 4th boot sees 3 unconfirmed boots and rolls back to cfg1.
    let mut recovered = PersistentConfigStore::new();
    let outcome = recovered
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(outcome.recovery, BootRecovery::RolledBackToPrevious);
    assert_eq!(
        recovered.last_recovery(),
        BootRecovery::RolledBackToPrevious
    );
    assert_eq!(recovered.failed_sectors(), FailedSectors::SLOT_B);
    assert_eq!(&buf[..outcome.len], &cfg1[..len1]);
    recovered.mark_boot_healthy(&mut flash).unwrap();
    assert_eq!(recovered.failed_sectors(), FailedSectors::NONE);

    // Next boot after healthy mark MUST stay on recovered cfg1 (crashing cfg2 was erased!).
    let mut clean = PersistentConfigStore::new();
    let outcome = clean
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(outcome.recovery, BootRecovery::None);
    assert_eq!(outcome.unconfirmed_boots, 0);
    assert_eq!(outcome.generation, 1);
    assert_eq!(&buf[..outcome.len], &cfg1[..len1]);
    clean.mark_boot_healthy(&mut flash).unwrap();

    // Now simulate 3 consecutive crashes on lone slot cfg1 -> FellBackToDefaults must erase
    // Slot A on healthy mark so the following boot stays on defaults without looping.
    for _ in 0..3 {
        let mut s = PersistentConfigStore::new();
        let outcome = s
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(outcome.recovery, BootRecovery::None);
        assert_eq!(&buf[..outcome.len], &cfg1[..len1]);
    }
    let mut fallback = PersistentConfigStore::new();
    let outcome = fallback
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(outcome.recovery, BootRecovery::FellBackToDefaults);
    assert_eq!(fallback.failed_sectors(), FailedSectors::SLOT_A);
    assert_eq!(&buf[..outcome.len], &def_cfg[..def_len]);
    fallback.mark_boot_healthy(&mut flash).unwrap();
    assert_eq!(fallback.failed_sectors(), FailedSectors::NONE);

    let mut after_defaults = PersistentConfigStore::new();
    let outcome = after_defaults
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(outcome.recovery, BootRecovery::DefaultInitial);
    assert_eq!(outcome.unconfirmed_boots, 0);
    assert_eq!(&buf[..outcome.len], &def_cfg[..def_len]);
}

#[test]
fn boot_log_rolls_over_cleanly_and_config_write_reassembles() {
    let (def_cfg, def_len) = make_config(3, 0);
    let mut flash = MockFlash::new();
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];
    for _ in 0..(BOOT_LOG_ENTRIES + 5) {
        let mut s = PersistentConfigStore::new();
        let outcome = s
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(outcome.recovery, BootRecovery::DefaultInitial);
        s.mark_boot_healthy(&mut flash).unwrap();
    }

    // Multi-chunk ConfigWriter -> ConfigWriteReassembler round-trip.
    let (big_cfg, big_len) = make_config(3, 288);
    assert!(big_len > ConfigWriter::CHUNK_SIZE);
    let mut writer = ConfigWriter::new(&big_cfg[..big_len]).unwrap();
    let mut reassembler = ConfigWriteReassembler::new();
    let mut scratch = [0u8; MAX_PERSISTED_CONFIG_LEN];
    let mut step_count = 0usize;
    let mut fbuf = [0u8; 256];
    while let Some(frame) = writer.next_frame(&mut fbuf).unwrap() {
        step_count += 1;
        let opcode = frame.opcode as u8;
        match reassembler.push(frame.bytes, &mut scratch) {
            ConfigWriteStep::PendingAck => {
                let ack = [wire::RESP_ACK as u8, opcode];
                writer.accept_response(&ack).unwrap();
            }
            ConfigWriteStep::Complete(assembled) => {
                assert_eq!(assembled, &big_cfg[..big_len]);
                let ack = [wire::RESP_ACK as u8, opcode];
                writer.accept_response(&ack).unwrap();
            }
            ConfigWriteStep::Nack(code) => panic!("unexpected NACK: {code}"),
        }
    }
    assert!(step_count >= 2);

    // Undersized scratch buffer must be rejected cleanly without corrupting state.
    let mut short_writer = ConfigWriter::new(&big_cfg[..big_len]).unwrap();
    let first_frame = short_writer.next_frame(&mut fbuf).unwrap().unwrap();
    let mut tiny_scratch = [0u8; 16];
    assert_eq!(
        reassembler.push(first_frame.bytes, &mut tiny_scratch),
        ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8)
    );
}

#[test]
fn boot_log_preserves_crash_streak_across_sector_rollover() {
    let (def_cfg, def_len) = make_config(3, 0);
    let (cfg1, len1) = make_config(4, 0);
    let mut flash = MockFlash::new();
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

    let mut store = PersistentConfigStore::new();
    store
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    store.mark_boot_healthy(&mut flash).unwrap();
    store.commit(&mut flash, &cfg1[..len1]).unwrap();

    // Advance BootLog to BOOT_LOG_ENTRIES - 2 healthy entries, then 2 crashes.
    for _ in 0..(BOOT_LOG_ENTRIES - 3) {
        let mut s = PersistentConfigStore::new();
        s.boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        s.mark_boot_healthy(&mut flash).unwrap();
    }
    // Crash 1 and Crash 2 take the last two entry words of the sector.
    for crash in 0..2 {
        let mut s = PersistentConfigStore::new();
        let o = s
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(o.unconfirmed_boots, crash);
        assert_eq!(o.recovery, BootRecovery::None);
    }
    // Crash 3 triggers sector rollover and must still carry streak=2 -> Crash 4 recovers.
    let mut s3 = PersistentConfigStore::new();
    let o3 = s3
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(o3.unconfirmed_boots, 2);
    assert_eq!(o3.recovery, BootRecovery::None);

    let mut s4 = PersistentConfigStore::new();
    let o4 = s4
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(o4.unconfirmed_boots, 3);
    assert_eq!(o4.recovery, BootRecovery::FellBackToDefaults);
}

/// Each 32-bit word of the store is programmed at most twice between erases (the nRF52840
/// `nWRITE` limit): boot entries (unconfirmed, then healthy), config headers, and payloads.
#[test]
fn flash_words_are_never_programmed_more_than_twice_between_erases() {
    let (def_cfg, def_len) = make_config(3, 0);
    let (cfg1, len1) = make_config(4, 0);
    let (cfg2, len2) = make_config(5, 288);
    let mut flash = MockFlash::new();
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];
    for boot in 0..(3 * BOOT_LOG_ENTRIES) {
        let mut s = PersistentConfigStore::new();
        s.boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        s.mark_boot_healthy(&mut flash).unwrap();
        if boot % 700 == 0 && s.can_commit() {
            let next = if boot % 1400 == 0 {
                &cfg1[..len1]
            } else {
                &cfg2[..len2]
            };
            s.commit(&mut flash, next).unwrap();
        }
    }
    assert!(
        flash.max_word_writes <= 2,
        "a flash word was programmed {} times between erases",
        flash.max_word_writes
    );
}

/// A boot-log sector written by the older byte-packed layout is reformatted, not misread as
/// a crash streak (which would fall back to default config).
#[test]
fn legacy_byte_packed_boot_log_is_reformatted_without_false_boot_loop() {
    let (def_cfg, def_len) = make_config(3, 0);
    let mut flash = MockFlash::new();
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];
    let log = SECTOR_BOOT_LOG as usize * SECTOR_SIZE;
    // Old layout: a crash streak of unconfirmed bytes right at the end of the entries.
    flash.data[log..log + 6].copy_from_slice(&[0x00, 0x00, 0xFE, 0xFE, 0xFE, 0xFE]);
    let mut store = PersistentConfigStore::new();
    let outcome = store
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(outcome.unconfirmed_boots, 0);
    assert_eq!(outcome.recovery, BootRecovery::DefaultInitial);
    assert_eq!(&flash.data[log..log + 4], &BOOT_LOG_MAGIC);
}

struct AsyncMemFlash {
    inner: MockFlash,
    fail_write_after: Option<usize>,
    writes: usize,
    fail_next_erase: bool,
}

impl AsyncMemFlash {
    fn new() -> Self {
        Self {
            inner: MockFlash::new(),
            fail_write_after: None,
            writes: 0,
            fail_next_erase: false,
        }
    }
}

impl AsyncNorFlashRegion for AsyncMemFlash {
    type Error = &'static str;

    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        self.inner.read(offset, buf)
    }

    async fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error> {
        if let Some(limit) = self.fail_write_after {
            if self.writes >= limit {
                return Err("injected write failure");
            }
        }
        self.writes += 1;
        self.inner.write(offset, data)
    }

    async fn erase_sector(&mut self, sector_index: u32) -> Result<(), Self::Error> {
        if self.fail_next_erase {
            self.fail_next_erase = false;
            return Err("injected erase failure");
        }
        self.inner.erase_sector(sector_index)
    }
}

fn block_on_ready<F: core::future::Future>(fut: F) -> F::Output {
    use core::pin::Pin;
    use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    const VTABLE: RawWakerVTable =
        RawWakerVTable::new(|p| RawWaker::new(p, &VTABLE), |_| {}, |_| {}, |_| {});
    let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = core::pin::pin!(fut);
    match Pin::as_mut(&mut fut).poll(&mut cx) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("AsyncMemFlash future unexpectedly returned Pending"),
    }
}

#[test]
fn async_store_commits_handles_write_failure_and_power_loss_mid_commit() {
    let mut flash = AsyncMemFlash::new();
    let (def_cfg, def_len) = make_config(1, 0);
    let (cfg_v1, v1_len) = make_config(2, 0);
    let (cfg_v2, v2_len) = make_config(3, 0);
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

    // Boot 1: initial default load + async commit v1 + mark healthy.
    let mut store = PersistentConfigStore::new();
    let o1 = block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
        .unwrap();
    assert_eq!(o1.recovery, BootRecovery::DefaultInitial);
    let g1 = block_on_ready(store.commit_async(&mut flash, &cfg_v1[..v1_len])).unwrap();
    assert_eq!(g1, 1);
    // Same-boot second commit before rebooting into v1 is rejected without touching flash.
    assert_eq!(
        block_on_ready(store.commit_async(&mut flash, &cfg_v2[..v2_len])),
        Err(StorageError::Busy)
    );
    // Reboot into v1 and mark it healthy so committing v2 is allowed.
    let mut store = PersistentConfigStore::new();
    let o_v1 = block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
        .unwrap();
    assert_eq!(o_v1.generation, 1);
    block_on_ready(store.mark_boot_healthy_async(&mut flash)).unwrap();

    // Failed erase leaves active slot/generation untouched.
    flash.fail_next_erase = true;
    assert!(matches!(
        block_on_ready(store.commit_async(&mut flash, &cfg_v2[..v2_len])),
        Err(StorageError::Flash(_))
    ));

    // Simulate power interruption after payload write (before header write):
    // fail on the 2nd write of commit_async (write 0 = payload, write 1 = header).
    flash.writes = 0;
    flash.fail_write_after = Some(1);
    assert!(matches!(
        block_on_ready(store.commit_async(&mut flash, &cfg_v2[..v2_len])),
        Err(StorageError::Flash(_))
    ));
    flash.fail_write_after = None;

    // Reboot after interrupted commit must still load intact v1 cleanly.
    let mut rebooted = PersistentConfigStore::new();
    let o2 =
        block_on_ready(rebooted.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
    assert_eq!(o2.recovery, BootRecovery::None);
    assert_eq!(o2.generation, 1);
    assert_eq!(&buf[..o2.len], &cfg_v1[..v1_len]);
}

#[test]
fn transient_write_error_after_reclaim_erase_retries_and_keeps_recovered_config() {
    let mut flash = AsyncMemFlash::new();
    let (def_cfg, def_len) = make_config(1, 0);
    let (cfg_v1, v1_len) = make_config(2, 0);
    let (cfg_v2, v2_len) = make_config(3, 0);
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

    // Commit v1 (Slot A, gen=1) and v2 (Slot B, gen=2).
    let mut store = PersistentConfigStore::new();
    block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    block_on_ready(store.commit_async(&mut flash, &cfg_v1[..v1_len])).unwrap();
    let mut store = PersistentConfigStore::new();
    block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    block_on_ready(store.mark_boot_healthy_async(&mut flash)).unwrap();
    block_on_ready(store.commit_async(&mut flash, &cfg_v2[..v2_len])).unwrap();

    // Three unconfirmed boots on crashing v2.
    for _ in 0..BOOT_LOOP_THRESHOLD {
        let mut s = PersistentConfigStore::new();
        let o = block_on_ready(s.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        assert_eq!(o.generation, 2);
    }

    // Boot 4 recovers to v1 and schedules Slot B for reclaim. Inject transient write error
    // right after erasing Slot B (before writing BOOT_ENTRY_HEALTHY).
    let mut s4 = PersistentConfigStore::new();
    let o4 =
        block_on_ready(s4.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    assert_eq!(o4.recovery, BootRecovery::RolledBackToPrevious);
    assert_eq!(s4.failed_sectors(), FailedSectors::SLOT_B);
    assert!(!s4.is_boot_healthy());

    flash.writes = 0;
    flash.fail_write_after = Some(0); // erase succeeds, BOOT_ENTRY_HEALTHY write fails
    assert!(matches!(
        block_on_ready(s4.mark_boot_healthy_async(&mut flash)),
        Err(StorageError::Flash(_))
    ));
    assert_eq!(s4.failed_sectors(), FailedSectors::NONE);
    assert!(!s4.is_boot_healthy());
    flash.fail_write_after = None;

    // Slot B is already erased; same-boot retry marks healthy without re-erasing.
    assert_eq!(
        &flash.inner.data
            [SECTOR_SLOT_B as usize * SECTOR_SIZE..SECTOR_SLOT_B as usize * SECTOR_SIZE + 4],
        &[0xFF; 4]
    );
    block_on_ready(s4.mark_boot_healthy_async(&mut flash)).unwrap();
    assert!(s4.is_boot_healthy());

    let mut s5 = PersistentConfigStore::new();
    let o5 =
        block_on_ready(s5.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    assert_eq!(o5.recovery, BootRecovery::None);
    assert_eq!(o5.generation, 1);
    assert_eq!(&buf[..o5.len], &cfg_v1[..v1_len]);
}

#[test]
fn power_loss_reboot_between_reclaim_erase_and_healthy_mark_never_resurrects_bad_slot() {
    let mut flash = AsyncMemFlash::new();
    let (def_cfg, def_len) = make_config(1, 0);
    let (cfg_v1, v1_len) = make_config(2, 0);
    let (cfg_v2, v2_len) = make_config(3, 0);
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

    let mut store = PersistentConfigStore::new();
    block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    block_on_ready(store.commit_async(&mut flash, &cfg_v1[..v1_len])).unwrap();
    let mut store = PersistentConfigStore::new();
    block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    block_on_ready(store.mark_boot_healthy_async(&mut flash)).unwrap();
    block_on_ready(store.commit_async(&mut flash, &cfg_v2[..v2_len])).unwrap();

    for _ in 0..BOOT_LOOP_THRESHOLD {
        let mut s = PersistentConfigStore::new();
        block_on_ready(s.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    }

    // Boot 4 erases crashing Slot B, then loses power before writing BOOT_ENTRY_HEALTHY.
    let mut s4 = PersistentConfigStore::new();
    block_on_ready(s4.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    flash.writes = 0;
    flash.fail_write_after = Some(0);
    assert!(block_on_ready(s4.mark_boot_healthy_async(&mut flash)).is_err());
    flash.fail_write_after = None;

    // Actual reboot (Boot 5): Slot B is already gone and streak == 4 >= 3, so Boot 5
    // falls back safely to defaults (never resurrecting crashing v2) and stabilizes.
    let mut s5 = PersistentConfigStore::new();
    let o5 =
        block_on_ready(s5.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    assert_eq!(o5.recovery, BootRecovery::FellBackToDefaults);
    assert_eq!(o5.generation, 0);
    assert_eq!(&buf[..o5.len], &def_cfg[..def_len]);
    block_on_ready(s5.mark_boot_healthy_async(&mut flash)).unwrap();

    // Boot 6 stays cleanly on defaults with zero crash streak.
    let mut s6 = PersistentConfigStore::new();
    let o6 =
        block_on_ready(s6.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    assert_eq!(o6.recovery, BootRecovery::DefaultInitial);
    assert_eq!(o6.unconfirmed_boots, 0);
    assert_eq!(&buf[..o6.len], &def_cfg[..def_len]);
}

#[test]
fn commit_over_failed_slot_clears_failed_sectors_so_healthy_mark_keeps_new_config() {
    let mut flash = AsyncMemFlash::new();
    let (def_cfg, def_len) = make_config(1, 0);
    let (cfg_v1, v1_len) = make_config(2, 0);
    let (cfg_v2, v2_len) = make_config(3, 0);
    let (cfg_v3, v3_len) = make_config(4, 0);
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

    let mut store = PersistentConfigStore::new();
    block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    block_on_ready(store.commit_async(&mut flash, &cfg_v1[..v1_len])).unwrap();
    let mut store = PersistentConfigStore::new();
    block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    block_on_ready(store.mark_boot_healthy_async(&mut flash)).unwrap();
    block_on_ready(store.commit_async(&mut flash, &cfg_v2[..v2_len])).unwrap();

    for _ in 0..BOOT_LOOP_THRESHOLD {
        let mut s = PersistentConfigStore::new();
        block_on_ready(s.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    }

    // Boot 4 rolls back to v1 (Slot A), marking Slot B as failed.
    let mut s4 = PersistentConfigStore::new();
    let o4 =
        block_on_ready(s4.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    assert_eq!(o4.recovery, BootRecovery::RolledBackToPrevious);
    assert_eq!(s4.failed_sectors(), FailedSectors::SLOT_B);

    // Before mark_boot_healthy runs, Slot A is not yet confirmed healthy so commit is Busy.
    assert_eq!(
        block_on_ready(s4.commit_async(&mut flash, &cfg_v3[..v3_len])),
        Err(StorageError::Busy)
    );
    assert_eq!(s4.failed_sectors(), FailedSectors::SLOT_B);

    // Healthy mark reclaims crashing Slot B and confirms v1 in Slot A.
    block_on_ready(s4.mark_boot_healthy_async(&mut flash)).unwrap();
    assert!(s4.is_boot_healthy());
    assert_eq!(s4.failed_sectors(), FailedSectors::NONE);

    // Now a new config v3 commits cleanly into inactive Slot B while keeping v1 in Slot A.
    let gen3 = block_on_ready(s4.commit_async(&mut flash, &cfg_v3[..v3_len])).unwrap();
    assert_eq!(gen3, 2);
    assert_eq!(s4.failed_sectors(), FailedSectors::NONE);

    let mut s5 = PersistentConfigStore::new();
    let o5 =
        block_on_ready(s5.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    assert_eq!(o5.recovery, BootRecovery::None);
    assert_eq!(o5.generation, 2);
    assert_eq!(&buf[..o5.len], &cfg_v3[..v3_len]);
}

#[test]
fn fell_back_to_defaults_reclaims_lone_crashing_slot_b() {
    let mut flash = MockFlash::new();
    let (def_cfg, def_len) = make_config(1, 0);
    let (cfg_v1, v1_len) = make_config(2, 0);
    let (cfg_v2, v2_len) = make_config(3, 0);
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

    // Put v1 in Slot A, v2 in Slot B, then erase Slot A so Slot B is the lone slot.
    let mut store = PersistentConfigStore::new();
    store
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    store.commit(&mut flash, &cfg_v1[..v1_len]).unwrap();
    let mut store = PersistentConfigStore::new();
    store
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    store.mark_boot_healthy(&mut flash).unwrap();
    store.commit(&mut flash, &cfg_v2[..v2_len]).unwrap();
    flash.erase_sector(SECTOR_SLOT_A).unwrap();

    for _ in 0..BOOT_LOOP_THRESHOLD {
        let mut s = PersistentConfigStore::new();
        let o = s
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(o.generation, 2);
    }

    // Boot 4 falls back to defaults and marks lone Slot B as failed_sector.
    let mut s4 = PersistentConfigStore::new();
    let o4 = s4
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(o4.recovery, BootRecovery::FellBackToDefaults);
    assert_eq!(s4.failed_sectors(), FailedSectors::SLOT_B);
    assert_eq!(&buf[..o4.len], &def_cfg[..def_len]);

    // Healthy milestone erases Slot B and clears boot log.
    s4.mark_boot_healthy(&mut flash).unwrap();
    assert!(s4.is_boot_healthy());

    // Boot 5 stays cleanly on defaults without loading crashing Slot B.
    let mut s5 = PersistentConfigStore::new();
    let o5 = s5
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(o5.recovery, BootRecovery::DefaultInitial);
    assert_eq!(o5.generation, 0);
    assert_eq!(&buf[..o5.len], &def_cfg[..def_len]);
}

#[test]
fn both_slots_crashing_falls_back_to_defaults_and_reclaims_both_slots() {
    let mut flash = MockFlash::new();
    let (def_cfg, def_len) = make_config(1, 0);
    let (cfg_v1, v1_len) = make_config(2, 0);
    let (cfg_v2, v2_len) = make_config(3, 0);
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

    // Commit v1 (Slot A, gen=1) and v2 (Slot B, gen=2).
    let mut store = PersistentConfigStore::new();
    store
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    store.commit(&mut flash, &cfg_v1[..v1_len]).unwrap();
    let mut store = PersistentConfigStore::new();
    store
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    store.mark_boot_healthy(&mut flash).unwrap();
    store.commit(&mut flash, &cfg_v2[..v2_len]).unwrap();

    // Boots 1..=3: crashing v2 (Slot B).
    for _ in 0..BOOT_LOOP_THRESHOLD {
        let mut s = PersistentConfigStore::new();
        let o = s
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(o.recovery, BootRecovery::None);
        assert_eq!(o.generation, 2);
    }

    // Boots 4..=6: rolled back to v1 (Slot A), which ALSO crashes before mark_boot_healthy.
    for _ in 0..BOOT_LOOP_THRESHOLD {
        let mut s = PersistentConfigStore::new();
        let o = s
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(o.recovery, BootRecovery::RolledBackToPrevious);
        assert_eq!(o.generation, 1);
        assert_eq!(s.failed_sectors(), FailedSectors::SLOT_B);
    }

    // Boot 7 (streak == 6): falls back past both slots to defaults and schedules BOTH for reclaim.
    let mut s7 = PersistentConfigStore::new();
    let o7 = s7
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(o7.recovery, BootRecovery::FellBackToDefaults);
    assert_eq!(o7.generation, 0);
    assert_eq!(s7.failed_sectors(), FailedSectors::BOTH);
    assert_eq!(&buf[..o7.len], &def_cfg[..def_len]);

    // Healthy milestone erases BOTH Slot A and Slot B and clears the boot log.
    s7.mark_boot_healthy(&mut flash).unwrap();
    assert!(s7.is_boot_healthy());

    // Boot 8 stays cleanly on defaults with zero crash streak.
    let mut s8 = PersistentConfigStore::new();
    let o8 = s8
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(o8.recovery, BootRecovery::DefaultInitial);
    assert_eq!(o8.unconfirmed_boots, 0);
    assert_eq!(o8.generation, 0);
    assert_eq!(&buf[..o8.len], &def_cfg[..def_len]);
}

#[test]
fn unconfirmed_second_generation_protects_rollback_slot_async_and_sync() {
    let (def_cfg, def_len) = make_config(1, 0);
    let (cfg_a, a_len) = make_config(2, 0);
    let (cfg_b, b_len) = make_config(3, 0);
    let (cfg_c, c_len) = make_config(4, 0);
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

    // --- Async path (matches docs/OD-97-rollback-probe.rs.txt) ---
    let mut flash = AsyncMemFlash::new();
    // 1. Default -> commit A -> reboot into A -> mark A healthy.
    let mut s = PersistentConfigStore::new();
    block_on_ready(s.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    assert_eq!(
        block_on_ready(s.commit_async(&mut flash, &cfg_a[..a_len])),
        Ok(1)
    );
    // Same-boot second commit before rebooting into A is refused.
    assert_eq!(
        block_on_ready(s.commit_async(&mut flash, &cfg_b[..b_len])),
        Err(StorageError::Busy)
    );

    let mut s = PersistentConfigStore::new();
    let a =
        block_on_ready(s.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    assert_eq!(a.generation, 1);
    block_on_ready(s.mark_boot_healthy_async(&mut flash)).unwrap();
    // 2. Commit B into Slot B -> reboot into B -> leave B unconfirmed.
    assert_eq!(
        block_on_ready(s.commit_async(&mut flash, &cfg_b[..b_len])),
        Ok(2)
    );
    let slot_a_snapshot = flash.inner.data[..SECTOR_SIZE].to_vec();

    let mut s = PersistentConfigStore::new();
    let b =
        block_on_ready(s.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
    assert_eq!(b.generation, 2);
    assert!(!s.is_boot_healthy());
    assert!(!s.can_commit());

    // 3. Attempt C with injected write failure: MUST return Busy BEFORE erasing Slot A.
    flash.fail_write_after = Some(flash.writes);
    assert_eq!(
        block_on_ready(s.commit_async(&mut flash, &cfg_c[..c_len])),
        Err(StorageError::Busy)
    );
    flash.fail_write_after = None;
    assert_eq!(&flash.inner.data[..SECTOR_SIZE], &slot_a_snapshot[..]);

    // 4. After B is confirmed healthy, committing C succeeds (and payload/header write
    // failures leave B valid and intact on reboot).
    block_on_ready(s.mark_boot_healthy_async(&mut flash)).unwrap();
    assert!(s.can_commit());
    flash.writes = 0;
    flash.fail_write_after = Some(1);
    assert!(matches!(
        block_on_ready(s.commit_async(&mut flash, &cfg_c[..c_len])),
        Err(StorageError::Flash(_))
    ));
    flash.fail_write_after = None;
    let mut s_retry = PersistentConfigStore::new();
    let o_b =
        block_on_ready(s_retry.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
    assert_eq!(o_b.generation, 2);
    assert_eq!(&buf[..o_b.len], &cfg_b[..b_len]);
    block_on_ready(s_retry.mark_boot_healthy_async(&mut flash)).unwrap();
    assert_eq!(
        block_on_ready(s_retry.commit_async(&mut flash, &cfg_c[..c_len])),
        Ok(3)
    );

    // --- Sync path ---
    let mut sync_flash = MockFlash::new();
    let mut ss = PersistentConfigStore::new();
    ss.boot_and_load(&mut sync_flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(ss.commit(&mut sync_flash, &cfg_a[..a_len]), Ok(1));
    assert_eq!(
        ss.commit(&mut sync_flash, &cfg_b[..b_len]),
        Err(StorageError::Busy)
    );

    let mut ss = PersistentConfigStore::new();
    assert_eq!(
        ss.boot_and_load(&mut sync_flash, &def_cfg[..def_len], &mut buf)
            .unwrap()
            .generation,
        1
    );
    ss.mark_boot_healthy(&mut sync_flash).unwrap();
    assert_eq!(ss.commit(&mut sync_flash, &cfg_b[..b_len]), Ok(2));
    let sync_slot_a = sync_flash.data[..SECTOR_SIZE].to_vec();

    let mut ss = PersistentConfigStore::new();
    assert_eq!(
        ss.boot_and_load(&mut sync_flash, &def_cfg[..def_len], &mut buf)
            .unwrap()
            .generation,
        2
    );
    assert!(!ss.is_boot_healthy());
    assert_eq!(
        ss.commit(&mut sync_flash, &cfg_c[..c_len]),
        Err(StorageError::Busy)
    );
    assert_eq!(&sync_flash.data[..SECTOR_SIZE], &sync_slot_a[..]);
    ss.mark_boot_healthy(&mut sync_flash).unwrap();
    assert_eq!(ss.commit(&mut sync_flash, &cfg_c[..c_len]), Ok(3));
}

#[test]
fn generation_u32_max_fails_closed_and_equal_generations_fall_back_to_defaults() {
    let mut flash = MockFlash::new();
    let (def_cfg, def_len) = make_config(1, 0);
    let (cfg_next, next_len) = make_config(2, 0);

    // Seed Slot A at u32::MAX directly.
    let payload_crc = config_crc(&def_cfg[..def_len]).unwrap();
    let header = encode_slot_header(u32::MAX, def_len as u16, payload_crc);
    flash
        .write(SLOT_HEADER_LEN as u32, &def_cfg[..def_len])
        .unwrap();
    flash.write(0, &header).unwrap();

    let mut store = PersistentConfigStore::new();
    let mut buf = [0u8; 256];
    let outcome = store
        .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
        .unwrap();
    assert_eq!(outcome.generation, u32::MAX);
    assert_eq!(outcome.recovery, BootRecovery::None);
    store.mark_boot_healthy(&mut flash).unwrap();

    // Committing past u32::MAX must fail closed with GenerationExhausted without touching flash.
    let flash_before = flash.data;
    assert_eq!(
        store.commit(&mut flash, &cfg_next[..next_len]),
        Err(StorageError::GenerationExhausted)
    );
    assert_eq!(flash.data, flash_before);

    // Equal non-zero generations in Slot A and Slot B must deterministically fall back to
    // defaults and mark both sectors failed.
    let equal_choice = choose_boot_slot(
        Some(SlotMeta {
            generation: 42,
            payload_len: def_len as u16,
            payload_crc,
        }),
        Some(SlotMeta {
            generation: 42,
            payload_len: def_len as u16,
            payload_crc,
        }),
        0,
    );
    assert_eq!(equal_choice.chosen_slot, None);
    assert_eq!(equal_choice.chosen_meta, None);
    assert_eq!(equal_choice.recovery, BootRecovery::FellBackToDefaults);
    assert_eq!(equal_choice.failed_sectors, FailedSectors::BOTH);
}

#[test]
#[should_panic(expected = "ConfigWriteTx dropped without calling commit() or abort()")]
fn config_write_tx_drop_bomb_panics_when_unretired() {
    let _tx = ConfigWriteTx::begin(SectorIdx::SECTOR_A, SlotGeneration::new(1).unwrap());
}

#[test]
fn commit_async_cancellation_mid_await_does_not_panic() {
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};

    struct PendingFlash;
    impl AsyncNorFlashRegion for PendingFlash {
        type Error = ();
        fn read(&mut self, _offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
            buf.fill(0xFF);
            Ok(())
        }
        async fn erase_sector(&mut self, _sector_index: u32) -> Result<(), Self::Error> {
            core::future::pending().await
        }
        async fn write(&mut self, _offset: u32, _data: &[u8]) -> Result<(), Self::Error> {
            core::future::pending().await
        }
    }

    let mut default_blob = [0u8; 64];
    let default_len = encode_config(&[], &mut default_blob).unwrap();
    let default_slice = &default_blob[..default_len];

    let mut store = PersistentConfigStore::new();
    let mut mem = MockFlash::new();
    let mut cfg = [0u8; 64];
    let _ = store
        .boot_and_load(&mut mem, default_slice, &mut cfg)
        .unwrap();
    store.mark_boot_healthy(&mut mem).unwrap();

    let mut pending = PendingFlash;
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut fut = pin!(store.commit_async(&mut pending, default_slice));
    assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
    // Dropping `fut` mid-await cleanly aborts `ConfigWriteTx` without panicking.
}

#[test]
fn clear_erases_both_slots_and_reboots_into_defaults() {
    let mut default_buf = [0u8; 64];
    let default_len = encode_config(&[], &mut default_buf).unwrap();
    let default_cfg = &default_buf[..default_len];

    let mut custom_buf = [0u8; 128];
    let mut sys = od_proto::generated::tlv_schema::SystemConfig::zeroed();
    sys.set_ic_type(1);
    let mut builder = od_proto::config::FlexBuilder::new(&mut custom_buf).unwrap();
    builder.push(&sys).unwrap();
    let custom_cfg = builder.finish().unwrap();

    let mut flash = MockFlash::new();
    let mut out = [0u8; 128];

    // Boot, commit custom config to Slot A, mark healthy.
    let mut store = PersistentConfigStore::new();
    store
        .boot_and_load(&mut flash, default_cfg, &mut out)
        .unwrap();
    store.commit(&mut flash, custom_cfg).unwrap();
    store.mark_boot_healthy(&mut flash).unwrap();

    // Reboot: loads custom config from Slot A; before healthy mark, clear() must fail Busy.
    let mut store2 = PersistentConfigStore::new();
    let loaded = store2
        .boot_and_load(&mut flash, default_cfg, &mut out)
        .unwrap();
    assert_eq!(&out[..loaded.len], custom_cfg);
    assert!(matches!(store2.clear(&mut flash), Err(StorageError::Busy)));

    // After healthy mark, clear() succeeds once and rejects a second clear in the same boot.
    store2.mark_boot_healthy(&mut flash).unwrap();
    store2.clear(&mut flash).unwrap();
    assert!(store2.committed_this_boot());
    assert!(matches!(store2.clear(&mut flash), Err(StorageError::Busy)));

    // Reboot after clear: falls back cleanly to default_cfg with generation 0.
    let mut store3 = PersistentConfigStore::new();
    let after_clear = store3
        .boot_and_load(&mut flash, default_cfg, &mut out)
        .unwrap();
    assert_eq!(after_clear.generation, 0);
    assert_eq!(after_clear.recovery, BootRecovery::DefaultInitial);
    assert_eq!(&out[..after_clear.len], default_cfg);
}

#[test]
fn clear_invalidates_inactive_slot_first_in_both_orientations_and_never_resurrects_stale_config() {
    let (def_cfg, def_len) = make_config(1, 0);
    let (v1_cfg, v1_len) = make_config(10, 0);
    let (v2_cfg, v2_len) = make_config(20, 0);
    let (v3_cfg, v3_len) = make_config(30, 0);

    // Build two orientations:
    // - `slot_b_active = false`: Slot A active (gen 3, v3), Slot B obsolete (gen 2, v2)
    // - `slot_b_active = true`:  Slot B active (gen 2, v2), Slot A obsolete (gen 1, v1)
    for slot_b_active in [false, true] {
        for fail_step in [1usize, 2usize] {
            let mut flash = MockFlash::new();
            let mut out = [0u8; 256];

            // Commit gen 1 (Slot A).
            let mut s = PersistentConfigStore::new();
            s.boot_and_load(&mut flash, &def_cfg[..def_len], &mut out)
                .unwrap();
            s.commit(&mut flash, &v1_cfg[..v1_len]).unwrap();
            s.mark_boot_healthy(&mut flash).unwrap();

            // Reboot into gen 1 (Slot A), commit gen 2 (Slot B).
            let mut s = PersistentConfigStore::new();
            s.boot_and_load(&mut flash, &def_cfg[..def_len], &mut out)
                .unwrap();
            s.mark_boot_healthy(&mut flash).unwrap();
            s.commit(&mut flash, &v2_cfg[..v2_len]).unwrap();

            let (expected_active_slot, expected_inactive_slot, expected_gen, expected_blob) =
                if slot_b_active {
                    (SECTOR_SLOT_B, SECTOR_SLOT_A, 2u32, &v2_cfg[..v2_len])
                } else {
                    // Reboot into gen 2 (Slot B), commit gen 3 (Slot A).
                    let mut s = PersistentConfigStore::new();
                    s.boot_and_load(&mut flash, &def_cfg[..def_len], &mut out)
                        .unwrap();
                    s.mark_boot_healthy(&mut flash).unwrap();
                    s.commit(&mut flash, &v3_cfg[..v3_len]).unwrap();
                    (SECTOR_SLOT_A, SECTOR_SLOT_B, 3u32, &v3_cfg[..v3_len])
                };

            // Boot into active slot and confirm healthy.
            let mut live = PersistentConfigStore::new();
            let loaded = live
                .boot_and_load(&mut flash, &def_cfg[..def_len], &mut out)
                .unwrap();
            assert_eq!(loaded.generation, expected_gen);
            assert_eq!(live.active_slot(), Some(expected_active_slot));
            assert_eq!(
                live.clear_sector_order(),
                [expected_inactive_slot, expected_active_slot]
            );
            live.mark_boot_healthy(&mut flash).unwrap();

            // Inject erase failure on step 1 (inactive slot) or step 2 (active slot).
            flash.fail_on = Some(FaultAction::Erase(if fail_step == 1 {
                expected_inactive_slot
            } else {
                expected_active_slot
            }));
            assert!(matches!(
                live.clear(&mut flash),
                Err(StorageError::Flash(_))
            ));
            flash.fail_on = None;

            // Next boot MUST load the active generation (never resurrect the obsolete slot!).
            let mut reboot = PersistentConfigStore::new();
            let after = reboot
                .boot_and_load(&mut flash, &def_cfg[..def_len], &mut out)
                .unwrap();
            assert_eq!(after.generation, expected_gen);
            assert_eq!(after.recovery, BootRecovery::None);
            assert_eq!(&out[..after.len], expected_blob);
        }
    }
}
