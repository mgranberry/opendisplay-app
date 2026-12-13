use od_proto::sack::{
    acked_indexes, recommended_retry_budget, FrameIndex, SackError, SackWindow, MAX_SACK_WINDOW,
};

fn logical_indexes(highest_seen: u8, ack_mask: u32, window_base: u32) -> Vec<u32> {
    let mut indexes = acked_indexes(highest_seen, ack_mask, window_base)
        .map(FrameIndex::logical)
        .collect::<Vec<_>>();
    indexes.sort_unstable();
    indexes
}

fn reference_indexes(highest_seen: u8, ack_mask: u32, window_base: u32) -> Vec<u32> {
    let raw_delta = i16::from(highest_seen) - i16::from(window_base as u8);
    let signed_delta = if raw_delta < -127 {
        raw_delta + 256
    } else if raw_delta > 128 {
        raw_delta - 256
    } else {
        raw_delta
    };
    let base_epoch = window_base >> 8;
    let sequence_sum = ((window_base & 0xff) as i16) + signed_delta;
    let highest = if sequence_sum < 0 {
        if base_epoch == 0 {
            ReferenceHighest {
                epoch: 0,
                sequence: 0,
                before_zero: true,
            }
        } else {
            ReferenceHighest {
                epoch: base_epoch - 1,
                sequence: (sequence_sum + 256) as u8,
                before_zero: false,
            }
        }
    } else if sequence_sum >= 256 {
        ReferenceHighest {
            epoch: base_epoch + 1,
            sequence: (sequence_sum - 256) as u8,
            before_zero: false,
        }
    } else {
        ReferenceHighest {
            epoch: base_epoch,
            sequence: sequence_sum as u8,
            before_zero: false,
        }
    };
    let mut expected = Vec::new();
    if let Some(index) = highest.logical() {
        expected.push(index);
    }
    for bit in 0..32 {
        if ack_mask & (1u32 << bit) == 0 {
            continue;
        }
        let index = highest.older_by(bit + 1);
        if let Some(index) = index {
            expected.push(index);
        }
    }
    expected.sort_unstable();
    expected
}

#[derive(Clone, Copy)]
struct ReferenceHighest {
    epoch: u32,
    sequence: u8,
    before_zero: bool,
}

impl ReferenceHighest {
    fn logical(self) -> Option<u32> {
        if self.before_zero || self.epoch > (u32::MAX >> 8) {
            return None;
        }
        Some((self.epoch << 8) | u32::from(self.sequence))
    }

    fn older_by(self, distance: u32) -> Option<u32> {
        if self.before_zero {
            return None;
        }
        let sequence = u32::from(self.sequence);
        if sequence >= distance {
            let epoch = self.epoch;
            if epoch <= (u32::MAX >> 8) {
                return Some((epoch << 8) | (sequence - distance));
            }
            return None;
        }
        let previous_epoch = self.epoch.checked_sub(1)?;
        if previous_epoch > (u32::MAX >> 8) {
            return None;
        }
        let previous_sequence = sequence + 256 - distance;
        Some((previous_epoch << 8) | previous_sequence)
    }
}

fn reserve(window: &mut SackWindow, count: usize) -> Vec<FrameIndex> {
    (0..count)
        .map(|_| window.reserve_next().unwrap().unwrap())
        .collect()
}

#[test]
fn acked_indexes_matches_reference_across_modulo_boundaries() {
    let base_indexes = [
        0,
        1,
        127,
        128,
        240,
        250,
        255,
        256,
        500,
        512,
        u32::MAX - 300,
        u32::MAX,
    ];
    let masks = [0, 1, 0x8000_0000, 0x7fff_ffff, u32::MAX, 0x8040_0201];

    for base in base_indexes {
        for highest_seen in 0..=u8::MAX {
            for mask in masks {
                assert_eq!(
                    logical_indexes(highest_seen, mask, base),
                    reference_indexes(highest_seen, mask, base),
                    "highest={highest_seen}, mask={mask:#010x}, base={base}"
                );
            }
        }
    }
}

#[test]
fn acked_indexes_exhausts_each_mask_bit_at_wrap_boundaries() {
    let base_indexes = [0, 127, 128, 240, 255, 256, 500, u32::MAX - 100, u32::MAX];
    for base in base_indexes {
        for highest_seen in 0..=u8::MAX {
            for bit in 0..32 {
                let mask = 1u32 << bit;
                assert_eq!(
                    logical_indexes(highest_seen, mask, base),
                    reference_indexes(highest_seen, mask, base),
                    "highest={highest_seen}, bit={bit}, base={base}"
                );
            }
        }
    }
}

#[test]
fn acked_indexes_covers_240_through_270_across_wrap() {
    let indexes = logical_indexes(14, (1 << 30) - 1, 240);
    assert_eq!(indexes, (240..=270).collect::<Vec<_>>());
}

#[test]
fn acked_indexes_covers_500_through_530_across_two_wraps() {
    let indexes = logical_indexes(18, (1 << 30) - 1, 500);
    assert_eq!(indexes, (500..=530).collect::<Vec<_>>());
}

#[test]
fn acked_indexes_omits_negative_logical_frames() {
    assert!(logical_indexes(255, u32::MAX, 0).is_empty());
    assert_eq!(logical_indexes(1, 0b1, 1), vec![0, 1]);
}

#[test]
fn sender_window_enforces_each_negotiated_limit_and_hard_cap() {
    for window_limit in 1..=MAX_SACK_WINDOW as u8 {
        let mut window = SackWindow::new(window_limit, 1_000).unwrap();
        let frames = reserve(&mut window, usize::from(window_limit));
        assert_eq!(frames.len(), usize::from(window_limit));
        assert_eq!(window.in_flight(), window_limit);
        assert_eq!(window.reserve_next().unwrap(), None);
        let future = window.apply_sack(window_limit, 0, true).unwrap();
        assert_eq!(future.newly_acked, 0);
        assert_eq!(future.window_base.logical(), 0);
        for (logical, frame) in frames.iter().enumerate() {
            assert_eq!(frame.logical(), logical as u32);
            assert_eq!(frame.sequence(), logical as u8);
        }
    }

    assert!(matches!(SackWindow::new(0, 1), Err(SackError::ZeroWindow)));
    assert!(matches!(
        SackWindow::new(33, 1),
        Err(SackError::WindowTooLarge)
    ));
}

#[test]
fn sender_window_advances_across_multiple_sequence_wraps() {
    let mut window = SackWindow::new(32, 1_000).unwrap();
    for _ in 0..24 {
        let frames = reserve(&mut window, 32);
        let highest = frames.last().unwrap().sequence();
        let update = window.apply_sack(highest, 0x7fff_ffff, true).unwrap();
        assert_eq!(update.newly_acked, 32);
        assert_eq!(update.base_advanced, 32);
        assert_eq!(
            update.window_base.logical(),
            window.next_to_send().logical()
        );
        assert!(update.retransmit.is_empty());
    }
    assert_eq!(window.window_base().logical(), 768);
    assert_eq!(window.window_base().sequence(), 0);
}

#[test]
fn sender_window_tracks_a_hole_across_sequence_wrap() {
    let mut window = SackWindow::new(32, 1_000).unwrap();
    while window.window_base().logical() < 254 {
        let remaining = 254 - window.window_base().logical();
        let count = remaining.min(32) as usize;
        let expected_base = window.window_base().logical() + count as u32;
        let frames = reserve(&mut window, count);
        let highest = frames.last().unwrap().sequence();
        let mask = (1u32 << (count - 1)) - 1;
        let update = window.apply_sack(highest, mask, true).unwrap();
        assert_eq!(update.window_base.logical(), expected_base);
    }

    let frames = reserve(&mut window, 4);
    assert_eq!(
        frames.iter().map(|f| f.logical()).collect::<Vec<_>>(),
        [254, 255, 256, 257]
    );
    let gap = window.apply_sack(1, 0b101, true).unwrap();
    assert_eq!(
        gap.retransmit
            .iter()
            .map(FrameIndex::logical)
            .collect::<Vec<_>>(),
        [255]
    );

    let repaired = window.apply_sack(255, 0, true).unwrap();
    assert_eq!(repaired.base_advanced, 3);
    assert_eq!(repaired.window_base.logical(), 258);
}

#[test]
fn stale_and_future_ack_indexes_do_not_retire_active_frames() {
    let mut window = SackWindow::new(8, 100).unwrap();
    reserve(&mut window, 4);

    // A future highest value is ignored when its mask also reports no sent frame.
    let future = window.apply_sack(40, 0, true).unwrap();
    assert_eq!(future.newly_acked, 0);
    assert_eq!(future.window_base.logical(), 0);

    // Retire the first four frames, then present a stale ACK for frame 3.
    let first = window.apply_sack(3, 0b111, true).unwrap();
    assert_eq!(first.window_base.logical(), 4);
    reserve(&mut window, 4);
    let stale = window.apply_sack(3, u32::MAX, true).unwrap();
    assert_eq!(stale.newly_acked, 0);
    assert_eq!(stale.window_base.logical(), 4);
    assert_eq!(window.in_flight(), 4);
}

#[test]
fn future_highest_cannot_ack_active_mask_bits() {
    let mut window = SackWindow::new(32, 1_000).unwrap();
    for _ in 0..12 {
        let frames = reserve(&mut window, 32);
        let highest = frames.last().unwrap().sequence();
        window.apply_sack(highest, 0x7fff_ffff, true).unwrap();
    }
    assert_eq!(window.window_base().logical(), 384);
    reserve(&mut window, 32);

    // Highest 416 is unsent; bit 0 would otherwise report active frame 415.
    let future = window.apply_sack(160, 1, true).unwrap();
    assert_eq!(future.newly_acked, 0);
    assert_eq!(future.window_base.logical(), 384);
    assert_eq!(window.in_flight(), 32);
}

#[test]
fn rejected_future_sacks_do_not_age_holes_or_spend_retry_budget() {
    let mut window = SackWindow::new(4, 1).unwrap();
    reserve(&mut window, 4);
    assert_eq!(window.apply_sack(2, 1, true).unwrap().retransmit.len(), 1);

    for _ in 0..3 {
        let ignored = window.apply_sack(40, 0, true).unwrap();
        assert!(ignored.retransmit.is_empty());
        let before_zero = window.apply_sack(254, 0, true).unwrap();
        assert_eq!(before_zero.newly_acked, 0);
        assert!(before_zero.retransmit.is_empty());
    }
    assert_eq!(window.retries_remaining(), 0);
}

#[test]
fn selective_gap_retransmits_once_then_waits_two_acks_between_retries() {
    let mut window = SackWindow::new(4, 8).unwrap();
    reserve(&mut window, 4);

    // highest=2 implicitly ACKs 2; bit 0 ACKs 1, leaving frame 0 as a hole.
    let first = window.apply_sack(2, 1, true).unwrap();
    assert_eq!(first.newly_acked, 2);
    assert_eq!(
        first
            .retransmit
            .iter()
            .map(FrameIndex::logical)
            .collect::<Vec<_>>(),
        [0]
    );

    let duplicate_one = window.apply_sack(2, 1, true).unwrap();
    assert!(duplicate_one.retransmit.is_empty());
    let duplicate_two = window.apply_sack(2, 1, true).unwrap();
    assert_eq!(
        duplicate_two
            .retransmit
            .iter()
            .map(FrameIndex::logical)
            .collect::<Vec<_>>(),
        [0]
    );

    // A reordered ACK for the missing base closes the hole and advances through 2.
    let reordered = window.apply_sack(0, 0, true).unwrap();
    assert_eq!(reordered.base_advanced, 3);
    assert_eq!(reordered.window_base.logical(), 3);
    let stale = window.apply_sack(2, 0, true).unwrap();
    assert_eq!(stale.window_base.logical(), 3);
}

#[test]
fn reordered_sacks_contribute_to_accumulated_hole_retry_spacing() {
    let mut window = SackWindow::new(5, 20).unwrap();
    reserve(&mut window, 5);

    let first = window.apply_sack(4, 0, true).unwrap();
    assert_eq!(first.retransmit.len(), 4);
    let reordered = window.apply_sack(1, 0, true).unwrap();
    assert!(reordered.retransmit.is_empty());
    let later = window.apply_sack(4, 0, true).unwrap();
    assert_eq!(
        later
            .retransmit
            .iter()
            .map(FrameIndex::logical)
            .collect::<Vec<_>>(),
        [0, 2, 3]
    );
}

#[test]
fn stale_reordered_sack_ages_a_proven_hole_without_acknowledging_frames() {
    let mut window = SackWindow::new(4, 8).unwrap();
    reserve(&mut window, 4);

    let first = window.apply_sack(0, 0, true).unwrap();
    assert_eq!(first.window_base.logical(), 1);
    let detected = window.apply_sack(3, 1, true).unwrap();
    assert_eq!(detected.retransmit.len(), 1);

    let stale = window.apply_sack(0, 0, true).unwrap();
    assert_eq!(stale.newly_acked, 0);
    assert!(stale.retransmit.is_empty());
    assert_eq!(stale.window_base.logical(), 1);

    let repeated = window.apply_sack(3, 1, true).unwrap();
    assert_eq!(
        repeated
            .retransmit
            .iter()
            .map(FrameIndex::logical)
            .collect::<Vec<_>>(),
        [1]
    );
}

#[test]
fn nonselective_gap_rewinds_the_full_active_range() {
    let mut window = SackWindow::new(4, 8).unwrap();
    reserve(&mut window, 4);
    let update = window.apply_sack(2, 1, false).unwrap();
    assert_eq!(
        update
            .retransmit
            .iter()
            .map(FrameIndex::logical)
            .collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
}

#[test]
fn nonselective_rewind_charges_one_retry_event() {
    let mut window = SackWindow::new(4, 1).unwrap();
    reserve(&mut window, 4);

    let first = window.apply_sack(2, 1, false).unwrap();
    assert_eq!(first.retransmit.len(), 4);
    assert_eq!(window.retries_remaining(), 0);
    assert_eq!(
        window.apply_sack(2, 1, false),
        Err(SackError::RetryBudgetExceeded)
    );
}

#[test]
fn timeout_and_ack_retries_share_a_fixed_budget() {
    let mut window = SackWindow::new(4, 2).unwrap();
    reserve(&mut window, 4);
    assert_eq!(window.timeout_retransmit().unwrap().len(), 1);
    assert_eq!(window.retries_remaining(), 1);
    let update = window.apply_sack(2, 1, true).unwrap();
    assert_eq!(update.retransmit.len(), 1);
    assert_eq!(window.retries_remaining(), 0);
    assert!(window.apply_sack(2, 1, true).unwrap().retransmit.is_empty());
    assert_eq!(
        window.apply_sack(2, 1, true),
        Err(SackError::RetryBudgetExceeded)
    );
}

#[test]
fn retry_budget_matches_pinned_python_policy() {
    assert_eq!(recommended_retry_budget(4, 3), Some(9));
    assert_eq!(recommended_retry_budget(1_000, 32), Some(500));
    assert_eq!(
        recommended_retry_budget(u32::MAX, 32),
        Some(u32::MAX / 2 + 1)
    );
    assert_eq!(recommended_retry_budget(10, 0), None);
    assert_eq!(recommended_retry_budget(10, 33), None);
}

#[test]
fn all_window_sizes_and_ring_alignments_match_reference_recovery() {
    const MASKS: [u32; 5] = [0, u32::MAX, 0x5555_5555, 0xaaaa_aaaa, 0x8000_0001];
    for base in 0u32..32 {
        for count in 1u8..=32 {
            for mask in MASKS {
                for selective in [false, true] {
                    let mut window = SackWindow::new(32, 128).unwrap();
                    for index in 0..base {
                        assert_eq!(window.reserve_next().unwrap().unwrap().logical(), index);
                        window.apply_sack(index as u8, 0, true).unwrap();
                    }
                    for _ in 0..count {
                        window.reserve_next().unwrap().unwrap();
                    }
                    let highest = base + u32::from(count) - 1;
                    let acknowledged = |index: u32| {
                        index == highest || (mask & (1u32 << (highest - index - 1))) != 0
                    };
                    let expected_new = (base..=highest)
                        .filter(|&index| acknowledged(index))
                        .count();
                    let new_base = (base..=highest)
                        .find(|&index| !acknowledged(index))
                        .unwrap_or(highest + 1);
                    let holes: Vec<_> = (new_base..highest)
                        .filter(|&index| !acknowledged(index))
                        .collect();
                    let expected_resend: Vec<_> = if holes.is_empty() {
                        Vec::new()
                    } else if selective {
                        holes
                    } else {
                        (new_base..=highest).collect()
                    };
                    let update = window.apply_sack(highest as u8, mask, selective).unwrap();
                    assert_eq!(
                        usize::from(update.newly_acked),
                        expected_new,
                        "base={base} count={count} mask={mask:#x}"
                    );
                    assert_eq!(update.window_base.logical(), new_base);
                    assert_eq!(
                        update
                            .retransmit
                            .iter()
                            .map(|index| index.logical())
                            .collect::<Vec<_>>(),
                        expected_resend
                    );
                }
            }
        }
    }
}

struct ScalarSackRef {
    window_base: u32,
    next_to_send: u32,
    window_limit: u8,
    retry_budget: u32,
    retries_scheduled: u32,
    acked: u32,
    retry_states: [u8; 32],
}

impl ScalarSackRef {
    fn new(window_limit: u8, retry_budget: u32) -> Self {
        Self {
            window_base: 0,
            next_to_send: 0,
            window_limit,
            retry_budget,
            retries_scheduled: 0,
            acked: 0,
            retry_states: [0; 32],
        }
    }

    fn reserve(&mut self) -> Result<u32, SackError> {
        if self.next_to_send - self.window_base >= u32::from(self.window_limit) {
            return Err(SackError::WindowTooLarge);
        }
        if self.next_to_send == u32::MAX {
            return Err(SackError::IndexExhausted);
        }
        let idx = self.next_to_send;
        self.next_to_send += 1;
        let slot = (idx & 31) as usize;
        self.acked &= !(1u32 << slot);
        self.retry_states[slot] = 0;
        Ok(idx)
    }

    fn apply_sack(
        &mut self,
        highest_seen: u8,
        ack_mask: u32,
        selective: bool,
    ) -> Result<(u8, u8, u32, Vec<u32>, u32), SackError> {
        let base_seq = self.window_base as u8;
        let fwd = highest_seen.wrapping_sub(base_seq);
        let highest = if fwd > 128 {
            let back = u32::from(base_seq.wrapping_sub(highest_seen));
            self.window_base.checked_sub(back)
        } else {
            self.window_base.checked_add(u32::from(fwd))
        };
        let mut newly_acked = 0u8;
        let mut accepted = false;
        if let Some(h) = highest {
            if h < self.window_base {
                accepted = true;
            } else if h < self.next_to_send {
                accepted = true;
                for idx in od_proto::sack::acked_indexes(highest_seen, ack_mask, self.window_base) {
                    let l = idx.logical();
                    if l >= self.window_base && l < self.next_to_send {
                        let slot = (l & 31) as usize;
                        if (self.acked & (1u32 << slot)) == 0 {
                            newly_acked += 1;
                        }
                        self.acked |= 1u32 << slot;
                        self.retry_states[slot] = 0;
                    }
                }
            }
        }
        let old_base = self.window_base;
        while self.window_base < self.next_to_send {
            let slot = (self.window_base & 31) as usize;
            if (self.acked & (1u32 << slot)) == 0 {
                break;
            }
            self.acked &= !(1u32 << slot);
            self.retry_states[slot] = 0;
            self.window_base += 1;
        }
        let base_advanced = (self.window_base - old_base) as u8;
        let mut resend = Vec::new();
        if accepted && self.window_base < self.next_to_send {
            if selective {
                let mut highest_acked = None;
                for l in self.window_base..self.next_to_send {
                    if (self.acked & (1u32 << (l & 31))) != 0 {
                        highest_acked = Some(l);
                    }
                }
                if let Some(ha) = highest_acked {
                    for l in self.window_base..ha {
                        let slot = (l & 31) as usize;
                        if (self.acked & (1u32 << slot)) == 0 {
                            let should = match self.retry_states[slot] {
                                0 | 2 => {
                                    self.retry_states[slot] = 1;
                                    true
                                }
                                _ => {
                                    self.retry_states[slot] = 2;
                                    false
                                }
                            };
                            if should {
                                resend.push(l);
                            }
                        }
                    }
                }
            } else {
                resend.extend(self.window_base..self.next_to_send);
            }
            let cost = if selective {
                resend.len() as u32
            } else if resend.is_empty() {
                0
            } else {
                1
            };
            if self.retries_scheduled + cost > self.retry_budget {
                return Err(SackError::RetryBudgetExceeded);
            }
            self.retries_scheduled += cost;
        }
        Ok((
            newly_acked,
            base_advanced,
            self.window_base,
            resend,
            self.retries_scheduled,
        ))
    }
}

#[test]
fn differential_sack_sequences_match_scalar_reference() {
    for selective in [false, true] {
        for win in [1u8, 3, 4, 8, 16, 32] {
            let mut dut = SackWindow::new(win, 10_000).unwrap();
            let mut ref_win = ScalarSackRef::new(win, 10_000);

            // Step through 2 full rollovers + sparse holes + duplicates + wrap.
            for step in 0..70u32 {
                while dut.in_flight() < win {
                    let a = dut.reserve_next().unwrap().unwrap().logical();
                    let b = ref_win.reserve().unwrap();
                    assert_eq!(a, b);
                }
                let highest =
                    (dut.window_base().logical() as u8).wrapping_add(win.saturating_sub(1));
                let mask = if win == 1 {
                    0
                } else if step % 3 == 0 {
                    u32::MAX
                } else {
                    0x5555_5555u32.rotate_left(step)
                };

                let d_res = dut.apply_sack(highest, mask, selective).unwrap();
                let r_res = ref_win.apply_sack(highest, mask, selective).unwrap();
                assert_eq!(d_res.newly_acked, r_res.0);
                assert_eq!(d_res.base_advanced, r_res.1);
                assert_eq!(d_res.window_base.logical(), r_res.2);
                assert_eq!(
                    d_res
                        .retransmit
                        .iter()
                        .map(|i| i.logical())
                        .collect::<Vec<_>>(),
                    r_res.3
                );
                assert_eq!(dut.retries_scheduled(), r_res.4);
            }
        }
    }

    assert_eq!(
        SackWindow::new(4, 10)
            .unwrap()
            .reserve_next()
            .unwrap()
            .unwrap()
            .logical(),
        0
    );
}

#[test]
fn pinned_rollover_vector_255_to_258_and_bit_31_ignored() {
    for selective in [false, true] {
        for mask in [0x0000_0005u32, 0x8000_0005u32] {
            let mut window = SackWindow::new(8, 16).unwrap();
            for _ in 0..255 {
                let idx = window.reserve_next().unwrap().unwrap();
                let _ = window.apply_sack(idx.sequence(), 0, selective).unwrap();
            }
            assert_eq!(window.window_base().logical(), 255);
            for expected in 255..=258u32 {
                assert_eq!(window.reserve_next().unwrap().unwrap().logical(), expected);
            }
            let update = window.apply_sack(2, mask, selective).unwrap();
            assert_eq!(update.newly_acked, 3);
            assert_eq!(update.base_advanced, 1);
            assert_eq!(update.window_base.logical(), 256);
            let resend: Vec<u32> = update.retransmit.iter().map(|i| i.logical()).collect();
            if selective {
                assert_eq!(resend, vec![256]);
            } else {
                assert_eq!(resend, vec![256, 257, 258]);
            }
        }
    }
}
