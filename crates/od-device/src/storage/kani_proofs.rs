use super::*;

/// Prove that [`WordProgram::first`] always produces 4-byte-aligned addresses and lengths,
/// pads all non-target bytes with `0xFF` (erased NOR bits), preserves exact payload bytes,
/// and makes strict forward progress on any non-empty slice.
#[kani::proof]
#[kani::unwind(10)]
fn prove_word_program_alignment_padding_and_progress() {
    let address: u32 = kani::any();
    kani::assume(address <= u32::MAX - 16);
    let raw: [u8; 8] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let data = &raw[..len];
    let mut scratch = [0u8; 4];

    let res = WordProgram::first(address, data, &mut scratch);
    if len == 0 {
        assert!(res.is_none());
        return;
    }
    let prog = res.expect("non-empty write must yield a word program");
    assert_eq!(prog.address % 4, 0);
    assert!(prog.address <= address);
    assert_eq!(prog.bytes.len() % 4, 0);
    assert!(prog.bytes.len() >= 4);
    assert!(prog.consumed >= 1 && prog.consumed <= len);

    let lead = (address - prog.address) as usize;
    assert!(lead < 4);
    assert!(lead + prog.consumed <= prog.bytes.len());

    for i in 0..prog.bytes.len() {
        if i < lead || i >= lead + prog.consumed {
            assert_eq!(prog.bytes[i], 0xFF);
        } else {
            assert_eq!(prog.bytes[i], data[i - lead]);
        }
    }
}

/// Prove that [`choose_boot_slot`] selects the highest-generation valid slot below
/// [`BOOT_LOOP_THRESHOLD`], rolls back to the older valid slot (or defaults) between
/// [`BOOT_LOOP_THRESHOLD`] and [`BOOT_LOOP_DEFAULTS_THRESHOLD`], and always falls back
/// to defaults (scheduling every present slot for reclaim) at or above
/// [`BOOT_LOOP_DEFAULTS_THRESHOLD`].
#[kani::proof]
fn prove_choose_boot_slot_recovery_and_rollback_invariants() {
    let a_valid: bool = kani::any();
    let b_valid: bool = kani::any();
    let gen_a: u32 = kani::any();
    let gen_b: u32 = kani::any();
    let len_a: u16 = kani::any();
    let len_b: u16 = kani::any();
    kani::assume(gen_a > 0 && gen_b > 0);
    kani::assume(len_a > 0 && usize::from(len_a) <= MAX_PERSISTED_CONFIG_LEN);
    kani::assume(len_b > 0 && usize::from(len_b) <= MAX_PERSISTED_CONFIG_LEN);

    let slot_a = a_valid.then_some(SlotMeta {
        generation: gen_a,
        payload_len: len_a,
        payload_crc: 0x1234,
    });
    let slot_b = b_valid.then_some(SlotMeta {
        generation: gen_b,
        payload_len: len_b,
        payload_crc: 0x5678,
    });
    let unconfirmed_boots: u16 = kani::any();

    let choice = choose_boot_slot(slot_a, slot_b, unconfirmed_boots);
    let (slot, meta, recovery, failed_sectors) = (
        choice.chosen_slot,
        choice.chosen_meta,
        choice.recovery,
        choice.failed_sectors,
    );

    if a_valid && b_valid && gen_a == gen_b {
        kani::cover!(true, "equal non-zero generations fail closed");
        assert_eq!(slot, None);
        assert_eq!(meta, None);
        assert_eq!(recovery, BootRecovery::FellBackToDefaults);
        assert_eq!(failed_sectors, FailedSectors::BOTH);
    } else if unconfirmed_boots >= BOOT_LOOP_DEFAULTS_THRESHOLD {
        assert_eq!(slot, None);
        assert_eq!(meta, None);
        assert_eq!(recovery, BootRecovery::FellBackToDefaults);
        assert_eq!(failed_sectors.contains(SECTOR_SLOT_A), a_valid);
        assert_eq!(failed_sectors.contains(SECTOR_SLOT_B), b_valid);
    } else if unconfirmed_boots >= BOOT_LOOP_THRESHOLD {
        if a_valid && b_valid {
            assert_eq!(recovery, BootRecovery::RolledBackToPrevious);
            let chosen = meta.expect("rollback with two valid slots must yield a slot");
            if gen_a > gen_b {
                assert_eq!(slot, Some(SECTOR_SLOT_B as u8));
                assert_eq!(chosen.generation, gen_b);
                assert_eq!(failed_sectors, FailedSectors::SLOT_A);
            } else {
                assert_eq!(slot, Some(SECTOR_SLOT_A as u8));
                assert_eq!(chosen.generation, gen_a);
                assert_eq!(failed_sectors, FailedSectors::SLOT_B);
            }
        } else {
            assert_eq!(slot, None);
            assert_eq!(meta, None);
            assert_eq!(recovery, BootRecovery::FellBackToDefaults);
            assert_eq!(failed_sectors.contains(SECTOR_SLOT_A), a_valid);
            assert_eq!(failed_sectors.contains(SECTOR_SLOT_B), b_valid);
        }
    } else {
        assert_eq!(failed_sectors, FailedSectors::NONE);
        match (a_valid, b_valid) {
            (true, true) => {
                assert_eq!(recovery, BootRecovery::None);
                let chosen = meta.unwrap();
                if gen_a > gen_b {
                    assert_eq!(slot, Some(SECTOR_SLOT_A as u8));
                    assert_eq!(chosen.generation, gen_a);
                } else {
                    assert_eq!(slot, Some(SECTOR_SLOT_B as u8));
                    assert_eq!(chosen.generation, gen_b);
                }
            }
            (true, false) => {
                assert_eq!(slot, Some(SECTOR_SLOT_A as u8));
                assert_eq!(meta.unwrap().generation, gen_a);
                assert_eq!(recovery, BootRecovery::None);
            }
            (false, true) => {
                assert_eq!(slot, Some(SECTOR_SLOT_B as u8));
                assert_eq!(meta.unwrap().generation, gen_b);
                assert_eq!(recovery, BootRecovery::None);
            }
            (false, false) => {
                assert_eq!(slot, None);
                assert_eq!(meta, None);
                assert_eq!(recovery, BootRecovery::DefaultInitial);
            }
        }
    }
}

/// Prove that boot-log sector rollover (`rollover_carried_streak`) is observationally
/// equivalent to an unbounded `u16` boot counter for every slot state and crash streak.
#[kani::proof]
fn prove_rollover_preserves_boot_slot_choice() {
    let a_valid: bool = kani::any();
    let b_valid: bool = kani::any();
    let gen_a: u32 = kani::any();
    let gen_b: u32 = kani::any();
    kani::assume(gen_a > 0 && gen_b > 0);
    let slot_a = a_valid.then_some(SlotMeta {
        generation: gen_a,
        payload_len: 16,
        payload_crc: 0x1111,
    });
    let slot_b = b_valid.then_some(SlotMeta {
        generation: gen_b,
        payload_len: 16,
        payload_crc: 0x2222,
    });
    let streak: u16 = kani::any();
    let carried = rollover_carried_streak(streak);
    assert!(carried <= BOOT_LOOP_DEFAULTS_THRESHOLD);
    assert_eq!(
        choose_boot_slot(slot_a, slot_b, carried),
        choose_boot_slot(slot_a, slot_b, streak)
    );
}

/// Closed-loop inductive proof that NO boot loop can occur for any initial slot state,
/// arbitrary crash streak, arbitrary crashing-slot subset, arbitrary completed boot-log
/// rollover timing, or mid-reclaim power loss—assuming firmware defaults are healthy and
/// power is not pulled mid-erase of the boot-log sector itself (once every 1023 boots):
///
/// 1. **Bounded termination:** From any `(slot_a, slot_b, streak)`, the device reaches a
///    healthy boot in at most `BOOT_LOOP_DEFAULTS_THRESHOLD + 1` (7) boots.
/// 2. **Post-recovery stability (no recurrence):** Once `mark_boot_healthy` erases
///    `choice.failed_sectors` and clears the boot log (`streak = 0`), the next reboot
///    deterministically selects the same non-crashing config with `failed_sectors = NONE`
///    (inductive fixed point: never re-enters a crash loop on any subsequent reboot).
/// 3. **Mid-reclaim power-loss safety:** If power fails after erasing any subset of
///    `failed_sectors` (before `BOOT_ENTRY_HEALTHY` is written), the resulting state also
///    terminates in at most `BOOT_LOOP_DEFAULTS_THRESHOLD + 1` boots and reaches the
///    non-crashing fixed point.
#[kani::proof]
#[kani::unwind(9)]
fn prove_boot_loop_terminates_and_never_recurs() {
    const MAX_BOOTS: usize = (BOOT_LOOP_DEFAULTS_THRESHOLD as usize) + 1;

    let a_valid: bool = kani::any();
    let b_valid: bool = kani::any();
    let gen_a: u32 = kani::any();
    let gen_b: u32 = kani::any();
    kani::assume(gen_a > 0 && gen_b > 0);
    let slot_a_crashes: bool = kani::any();
    let slot_b_crashes: bool = kani::any();

    let mut slot_a = a_valid.then_some(SlotMeta {
        generation: gen_a,
        payload_len: 32,
        payload_crc: 0xAAAA,
    });
    let mut slot_b = b_valid.then_some(SlotMeta {
        generation: gen_b,
        payload_len: 32,
        payload_crc: 0xBBBB,
    });
    let mut streak: u16 = kani::any();

    let crashes = |chosen_slot: Option<u8>| -> bool {
        match chosen_slot {
            Some(0) => slot_a_crashes,
            Some(1) => slot_b_crashes,
            _ => false, // firmware defaults are healthy
        }
    };

    // Run up to MAX_BOOTS with arbitrary boot-log rollover timing on each boot.
    let mut healthy_choice = None;
    for _ in 0..MAX_BOOTS {
        let observed_streak = if kani::any::<bool>() {
            rollover_carried_streak(streak)
        } else {
            streak
        };
        let choice = choose_boot_slot(slot_a, slot_b, observed_streak);
        // Boot attempt written as unconfirmed (0xFE) before running config.
        streak = observed_streak.saturating_add(1);

        if !crashes(choice.chosen_slot) {
            healthy_choice = Some(choice);
            break;
        }
    }

    // Theorem 1: bounded termination in <= 7 boots from EVERY reachable state.
    let choice = healthy_choice.expect("boot sequence must reach a healthy boot in <= 7 boots");

    // Branch symbolically between normal healthy completion and a mid-reclaim power loss
    // (some subset of failed_sectors erased before BOOT_ENTRY_HEALTHY is written).
    let mid_reclaim_power_loss: bool = kani::any();
    if mid_reclaim_power_loss {
        let erase_a_before_loss: bool = kani::any();
        let erase_b_before_loss: bool = kani::any();
        if choice.failed_sectors.contains(SECTOR_SLOT_A) && erase_a_before_loss {
            slot_a = None;
        }
        if choice.failed_sectors.contains(SECTOR_SLOT_B) && erase_b_before_loss {
            slot_b = None;
        }
        // Reboot after interrupted mark_boot_healthy must STILL terminate in <= MAX_BOOTS.
        let mut post_loss_healthy = None;
        for _ in 0..MAX_BOOTS {
            let observed_streak = if kani::any::<bool>() {
                rollover_carried_streak(streak)
            } else {
                streak
            };
            let c = choose_boot_slot(slot_a, slot_b, observed_streak);
            streak = observed_streak.saturating_add(1);
            if !crashes(c.chosen_slot) {
                post_loss_healthy = Some(c);
                break;
            }
        }
        let c = post_loss_healthy
            .expect("recovery after mid-reclaim power loss must still terminate in <= 7 boots");
        if c.failed_sectors.contains(SECTOR_SLOT_A) {
            slot_a = None;
        }
        if c.failed_sectors.contains(SECTOR_SLOT_B) {
            slot_b = None;
        }
        streak = 0;

        // Theorem 2 (after power-loss recovery): inductive fixed point on next reboot.
        let next = choose_boot_slot(slot_a, slot_b, streak);
        assert!(!crashes(next.chosen_slot));
        assert_eq!(next.chosen_slot, c.chosen_slot);
        assert_eq!(next.failed_sectors, FailedSectors::NONE);
    } else {
        // Normal mark_boot_healthy: erase failed_sectors, then clear boot log (streak = 0).
        if choice.failed_sectors.contains(SECTOR_SLOT_A) {
            slot_a = None;
        }
        if choice.failed_sectors.contains(SECTOR_SLOT_B) {
            slot_b = None;
        }
        streak = 0;

        // Theorem 2 (post-recovery stability): next reboot at streak = 0 deterministically
        // chooses the exact same non-crashing config with no failed sectors left behind.
        // Because flash slots and streak (= 0 after healthy) are unchanged, this is an
        // inductive fixed point for all subsequent reboots.
        let next = choose_boot_slot(slot_a, slot_b, streak);
        assert!(!crashes(next.chosen_slot));
        assert_eq!(next.chosen_slot, choice.chosen_slot);
        assert_eq!(next.failed_sectors, FailedSectors::NONE);
    }

    // Reachability checks ensuring all key recovery branches are actually covered.
    kani::cover!(a_valid && b_valid && slot_a_crashes && slot_b_crashes);
    kani::cover!(a_valid && b_valid && slot_b_crashes && !slot_a_crashes && gen_b > gen_a);
    kani::cover!(a_valid && !b_valid && slot_a_crashes);
    kani::cover!(!a_valid && b_valid && slot_b_crashes);
    kani::cover!(mid_reclaim_power_loss);
}

/// Prove that `scan_boot_log_slice` accurately computes `first_erased` and trailing
/// unconfirmed `streak`, and that appending `BOOT_ENTRY_UNCONFIRMED` increments `streak`
/// by 1 while overwriting it with `BOOT_ENTRY_HEALTHY` resets `streak` to 0.
#[kani::proof]
#[kani::unwind(10)]
fn prove_scan_boot_log_transitions_match_streak_model() {
    const WORDS: usize = 6;
    const LOG_LEN: usize = BOOT_LOG_FIRST_ENTRY + WORDS * BOOT_ENTRY_STRIDE;
    let mut log = [BOOT_ENTRY_ERASED; LOG_LEN];

    let formatted: bool = kani::any();
    if !formatted {
        let bad_magic: [u8; 4] = kani::any();
        kani::assume(bad_magic != BOOT_LOG_MAGIC);
        log[..4].copy_from_slice(&bad_magic);
        assert!(matches!(
            scan_boot_log_slice(&log),
            BootLogScan::Unformatted
        ));
        return;
    }

    log[..4].copy_from_slice(&BOOT_LOG_MAGIC);
    let used: usize = kani::any();
    kani::assume(used <= WORDS);
    let mut expected_streak = 0u16;
    for i in 0..used {
        let is_unconfirmed: bool = kani::any();
        let state = if is_unconfirmed {
            expected_streak += 1;
            BOOT_ENTRY_UNCONFIRMED
        } else {
            expected_streak = 0;
            BOOT_ENTRY_HEALTHY
        };
        let off = BOOT_LOG_FIRST_ENTRY + i * BOOT_ENTRY_STRIDE;
        log[off..off + BOOT_ENTRY_STRIDE].copy_from_slice(&boot_entry_word(state));
    }

    let BootLogScan::Entries {
        first_erased,
        streak,
    } = scan_boot_log_slice(&log)
    else {
        panic!("formatted boot log must scan as Entries");
    };
    assert_eq!(
        first_erased,
        BOOT_LOG_FIRST_ENTRY + used * BOOT_ENTRY_STRIDE
    );
    assert_eq!(streak, expected_streak);

    if used < WORDS {
        log[first_erased..first_erased + BOOT_ENTRY_STRIDE]
            .copy_from_slice(&boot_entry_word(BOOT_ENTRY_UNCONFIRMED));
        let BootLogScan::Entries {
            first_erased: next_erased,
            streak: next_streak,
        } = scan_boot_log_slice(&log)
        else {
            panic!("appended boot log must scan as Entries");
        };
        assert_eq!(next_erased, first_erased + BOOT_ENTRY_STRIDE);
        assert_eq!(next_streak, expected_streak + 1);

        log[first_erased..first_erased + BOOT_ENTRY_STRIDE]
            .copy_from_slice(&boot_entry_word(BOOT_ENTRY_HEALTHY));
        let BootLogScan::Entries {
            first_erased: healthy_erased,
            streak: healthy_streak,
        } = scan_boot_log_slice(&log)
        else {
            panic!("healthy boot log must scan as Entries");
        };
        assert_eq!(healthy_erased, next_erased);
        assert_eq!(healthy_streak, 0);
    }
    kani::cover!(used == 0);
    kani::cover!(used == WORDS);
    kani::cover!(expected_streak >= BOOT_LOOP_THRESHOLD);
}

/// Prove that [`encode_slot_header`] / [`decode_slot_header`] round-trips every valid
/// `(generation, payload_len, payload_crc)`, rejects ANY single-bit flip across all 16
/// header bytes, and rejects invalid metadata (`generation == 0`, `payload_len == 0`,
/// `payload_len > MAX_PERSISTED_CONFIG_LEN`) even with valid magic and CRC.
#[kani::proof]
fn prove_slot_header_encode_preserves_fields_and_detects_bitflip() {
    let generation: u32 = kani::any();
    let payload_len: u16 = kani::any();
    let payload_crc: u16 = kani::any();
    let header = encode_slot_header(generation, payload_len, payload_crc);
    let is_valid =
        generation > 0 && payload_len > 0 && usize::from(payload_len) <= MAX_PERSISTED_CONFIG_LEN;
    if !is_valid {
        assert!(decode_slot_header(&header).is_none());
        kani::cover!(generation == 0);
        kani::cover!(payload_len == 0);
        kani::cover!(usize::from(payload_len) > MAX_PERSISTED_CONFIG_LEN);
        return;
    }

    let decoded = decode_slot_header(&header).expect("valid encoded header must decode");
    assert_eq!(decoded.generation, generation);
    assert_eq!(decoded.payload_len, payload_len);
    assert_eq!(decoded.payload_crc, payload_crc);

    // Any single-bit flip anywhere in the 16-byte header must be rejected.
    let flip_byte: usize = kani::any();
    let flip_bit: u8 = kani::any();
    kani::assume(flip_byte < SLOT_HEADER_LEN && flip_bit < 8);
    let mut corrupted = header;
    corrupted[flip_byte] ^= 1u8 << flip_bit;
    assert!(decode_slot_header(&corrupted).is_none());
}
