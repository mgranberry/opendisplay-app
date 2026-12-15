use super::*;

#[kani::proof]
fn sequence_resolution_matches_signed_delta() {
    let base: u32 = kani::any();
    let sequence: u8 = kani::any();
    let delta = sequence.wrapping_sub(base as u8);
    let expected = i64::from(base)
        + if delta <= 128 {
            i64::from(delta)
        } else {
            i64::from(delta) - 256
        };
    match resolve_highest(sequence, base) {
        LogicalIndex::BeforeZero => assert!(expected < 0),
        LogicalIndex::InRange(index) => assert_eq!(i64::from(index), expected),
        LogicalIndex::AfterMax(distance) => {
            assert!(expected > i64::from(u32::MAX));
            assert_eq!(i64::from(distance), expected - i64::from(u32::MAX));
        }
    }
    kani::cover!(base == 255 && sequence == 0);
    kani::cover!(base == 511 && sequence == 0);
}

#[kani::proof]
fn retry_nibble_preserves_neighbor() {
    let slot: u8 = kani::any();
    let value: u8 = kani::any();
    kani::assume(slot < 32 && value < 16);
    let mut window = SackWindow::new(32, 0).unwrap();
    window.retry_ack_counters[usize::from(slot / 2)] = kani::any();
    let index = FrameIndex(u32::from(slot));
    let neighbor = FrameIndex(u32::from(slot ^ 1));
    let before = window.retry_state(neighbor);
    window.set_retry_state(index, value);
    assert_eq!(window.retry_state(index), value);
    assert_eq!(window.retry_state(neighbor), before);
}

#[kani::proof]
fn distinct_active_indices_have_distinct_slots() {
    let first: u32 = kani::any();
    let distance: u8 = kani::any();
    kani::assume((1..32).contains(&distance));
    kani::assume(first <= u32::MAX - u32::from(distance));
    let window = SackWindow::new(32, 0).unwrap();
    assert_ne!(
        window.slot(FrameIndex(first)),
        window.slot(FrameIndex(first + u32::from(distance)))
    );
}

#[kani::proof]
fn reservation_preserves_window_bounds() {
    let base: u32 = kani::any();
    let limit: u8 = kani::any();
    let count: u8 = kani::any();
    kani::assume((1..=32).contains(&limit));
    kani::assume(count <= limit);
    kani::assume(base <= u32::MAX - u32::from(count));
    let mut window = SackWindow::new(limit, 0).unwrap();
    window.window_base = base;
    window.next_to_send = base + u32::from(count);
    let result = window.reserve_next();
    assert!(window.window_base <= window.next_to_send);
    assert!(window.next_to_send - window.window_base <= u32::from(limit));
    if count == limit {
        assert_eq!(result, Ok(None));
    } else if base + u32::from(count) == u32::MAX {
        assert_eq!(result, Err(SackError::IndexExhausted));
    } else {
        assert_eq!(result.unwrap().unwrap().logical(), base + u32::from(count));
    }
    kani::cover!(base == 255 && count == 1 && limit == 32);
}

#[kani::proof]
#[kani::unwind(35)]
fn single_ack_mask_bit_maps_to_expected_index() {
    let base: u32 = kani::any();
    let sequence: u8 = kani::any();
    let bit: u8 = kani::any();
    kani::assume(bit < 32);
    let delta = sequence.wrapping_sub(base as u8);
    let highest = i64::from(base)
        + if delta <= 128 {
            i64::from(delta)
        } else {
            i64::from(delta) - 256
        };
    let mut indices = acked_indexes(sequence, 1u32 << bit, base);
    if (0..=i64::from(u32::MAX)).contains(&highest) {
        assert_eq!(indices.next().unwrap().logical(), highest as u32);
    }
    let masked = highest - i64::from(bit) - 1;
    if (0..=i64::from(u32::MAX)).contains(&masked) {
        assert_eq!(indices.next().unwrap().logical(), masked as u32);
    }
    assert!(indices.next().is_none());
    kani::cover!(base == 256 && sequence == 0 && bit == 0);
    kani::cover!(base == 512 && sequence == 0 && bit == 31);
}

#[kani::proof]
fn retry_budget_charge_is_bounded() {
    let budget: u32 = kani::any();
    let spent: u32 = kani::any();
    let cost: u8 = kani::any();
    kani::assume(spent <= budget && cost <= 32);
    let mut window = SackWindow::new(32, budget).unwrap();
    window.retries_scheduled = spent;
    let result = window.charge_retry_budget(usize::from(cost));
    let expected = u64::from(spent) + u64::from(cost);
    if expected <= u64::from(budget) {
        assert_eq!(result, Ok(()));
        assert_eq!(u64::from(window.retries_scheduled), expected);
    } else {
        assert_eq!(result, Err(SackError::RetryBudgetExceeded));
        assert_eq!(window.retries_scheduled, spent);
    }
    kani::cover!(spent == budget && cost == 1);
}

#[kani::proof]
fn timeout_retransmits_oldest_or_reports_budget_exhaustion() {
    let base: u32 = kani::any();
    let count: u8 = kani::any();
    let budget: u32 = kani::any();
    let spent: u32 = kani::any();
    kani::assume(count <= 32 && spent <= budget);
    kani::assume(base <= u32::MAX - u32::from(count));
    let mut window = SackWindow::new(32, budget).unwrap();
    window.window_base = base;
    window.next_to_send = base + u32::from(count);
    window.retries_scheduled = spent;
    let result = window.timeout_retransmit();
    if count == 0 {
        assert!(result.unwrap().is_empty());
    } else if spent == budget {
        assert_eq!(result, Err(SackError::RetryBudgetExceeded));
    } else {
        let plan = result.unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan.iter().next().unwrap().logical(), base);
        assert_eq!(window.retries_scheduled, spent + 1);
    }
    assert_eq!(window.window_base, base);
    kani::cover!(base == 256 && count == 32 && spent < budget);
}

#[kani::proof]
#[kani::unwind(2)]
fn timeout_retransmit_window_covers_all_unacked_in_one_pto() {
    let base: u32 = kani::any();
    let count: u8 = kani::any();
    let budget: u32 = kani::any();
    let spent: u32 = kani::any();
    let bitmap: u32 = kani::any();
    let witness: u8 = kani::any();
    kani::assume(count >= 1 && count <= 32 && spent <= budget);
    kani::assume(base <= u32::MAX - u32::from(count));
    kani::assume(witness < count);
    // Window base itself is never acked in a valid SackWindow (prefix is retired).
    let base_slot = (base % MAX_SACK_WINDOW as u32) as u32;
    let acked = bitmap & !(1u32 << base_slot);
    let mut window = SackWindow::new(32, budget).unwrap();
    window.window_base = base;
    window.next_to_send = base + u32::from(count);
    window.retries_scheduled = spent;
    window.acked[0] = acked;

    let witness_slot = ((base + u32::from(witness)) % MAX_SACK_WINDOW as u32) as u32;
    let witness_was_acked = (acked & (1u32 << witness_slot)) != 0;

    let result = window.timeout_retransmit_window();
    if spent == budget {
        assert_eq!(result, Err(SackError::RetryBudgetExceeded));
    } else {
        let plan = result.unwrap();
        assert_eq!(window.retries_scheduled, spent + 1);
        let in_plan = (plan.selected[0] & (1u32 << u32::from(witness))) != 0;
        assert_eq!(in_plan, !witness_was_acked);
        // Contiguous burst loss (acked == 0) recovers all `count` frames in 1 PTO.
        if acked == 0 {
            assert_eq!(plan.len(), usize::from(count));
        }
    }
    assert_eq!(window.window_base, base);
    kani::cover!(count == 16 && acked == 0 && spent < budget);
    kani::cover!(count == 16 && witness_was_acked && spent < budget);
}

#[kani::proof]
#[kani::unwind(2)]
fn advancement_retires_only_acknowledged_prefix() {
    let base: u32 = kani::any();
    let count: u8 = kani::any();
    let bitmap: u32 = kani::any();
    let witness: u8 = kani::any();
    kani::assume(count <= 32 && witness < count);
    kani::assume(base <= u32::MAX - u32::from(count));
    let mut window = SackWindow::new(32, 0).unwrap();
    window.window_base = base;
    window.next_to_send = base + u32::from(count);
    window.acked[0] = bitmap;
    let index = FrameIndex(base + u32::from(witness));
    let was_acked = window.is_acked(index);
    window.advance_acked_prefix();
    assert!(window.window_base >= base && window.window_base <= base + u32::from(count));
    if index.logical() < window.window_base {
        assert!(was_acked);
    } else {
        assert_eq!(window.is_acked(index), was_acked);
    }
    if window.window_base < window.next_to_send {
        assert!(!window.is_acked(FrameIndex(window.window_base)));
    }
    kani::cover!(base == 255 && count == 2 && window.window_base == 257);
    kani::cover!(count > 0 && window.window_base == base);
    kani::cover!(count == 32 && window.window_base == base + 32);
    kani::cover!(base == 31 && count == 2 && window.window_base == 33);
    kani::cover!(base == u32::MAX - 1 && count == 1 && window.window_base == u32::MAX);
}

#[kani::proof]
#[kani::unwind(2)]
fn proof_advancement_empty_span_is_noop() {
    let base: u32 = kani::any();
    let bitmap: u32 = kani::any();
    let counters: [u8; 16] = kani::any();
    let mut window = SackWindow::new(32, 0).unwrap();
    window.window_base = base;
    window.next_to_send = base;
    window.acked[0] = bitmap;
    window.retry_ack_counters = counters;

    window.advance_acked_prefix();

    assert_eq!(window.window_base, base);
    assert_eq!(window.acked[0], bitmap);
    assert_eq!(
        u128::from_le_bytes(window.retry_ack_counters),
        u128::from_le_bytes(counters)
    );
    kani::cover!(bitmap == u32::MAX);
}

#[kani::proof]
#[kani::unwind(2)]
fn proof_record_sack_slot_probe_matches_signed_oracle() {
    let base: u32 = kani::any();
    let count: u8 = kani::any();
    let highest_offset: u8 = kani::any();
    let prior: u32 = kani::any();
    let counters: [u8; 16] = kani::any();
    let mask: u32 = kani::any();
    let witness: u8 = kani::any();
    kani::assume((1..=32).contains(&count) && highest_offset < count && witness < 32);
    kani::assume(base <= u32::MAX - u32::from(count));

    let mut window = SackWindow::new(32, 0).unwrap();
    window.window_base = base;
    window.next_to_send = base + u32::from(count);
    window.acked[0] = prior;
    window.retry_ack_counters = counters;

    let highest_seq = (base as u8).wrapping_add(highest_offset);
    let result = window.record_sack(highest_seq, mask);
    assert!(result.accepted);

    let slot = ((base.wrapping_add(u32::from(witness))) & 31) as usize;
    let was_acked = (prior & (1u32 << slot)) != 0;
    let now_acked = (window.acked[0] & (1u32 << slot)) != 0;

    // Independent widened signed oracle for whether `witness` offset is acknowledged by SACK.
    let highest_i64 = i64::from(base) + i64::from(highest_offset);
    let target_i64 = i64::from(base) + i64::from(witness);
    let active = i64::from(witness) < i64::from(count);
    let acked_by_sack = active
        && (target_i64 == highest_i64
            || (target_i64 < highest_i64 && {
                let bit = (highest_i64 - 1 - target_i64) as u32;
                bit < 32 && ((mask & (1u32 << bit)) != 0)
            }));

    assert_eq!(now_acked, was_acked || acked_by_sack);

    let nibble_shift = (slot % 2) * 4;
    let old_nibble = (counters[slot / 2] >> nibble_shift) & 0xF;
    let new_nibble = (window.retry_ack_counters[slot / 2] >> nibble_shift) & 0xF;
    if acked_by_sack {
        assert_eq!(new_nibble, super::RETRY_STATE_NEVER_SENT);
    } else {
        assert_eq!(new_nibble, old_nibble);
    }

    kani::cover!(acked_by_sack && !was_acked);
    kani::cover!(!acked_by_sack && witness >= count);
    kani::cover!(base == 255 && witness == 0 && acked_by_sack);
}

#[kani::proof]
fn ack_bit_changes_only_the_selected_slot() {
    let index: u32 = kani::any();
    let other: u32 = kani::any();
    let bitmap: u32 = kani::any();
    let mut window = SackWindow::new(32, 0).unwrap();
    kani::assume(window.slot(FrameIndex(index)) != window.slot(FrameIndex(other)));
    window.acked[0] = bitmap;
    let prior = window.is_acked(FrameIndex(other));
    window.set_acked(FrameIndex(index));
    assert!(window.is_acked(FrameIndex(index)));
    assert_eq!(window.is_acked(FrameIndex(other)), prior);
    window.clear_acked(FrameIndex(index));
    assert!(!window.is_acked(FrameIndex(index)));
    assert_eq!(window.is_acked(FrameIndex(other)), prior);
}

#[kani::proof]
fn hole_retry_spacing_matches_reference() {
    let index: u32 = kani::any();
    let mut window = SackWindow::new(32, 0).unwrap();
    let frame = FrameIndex(index);
    assert!(window.should_retransmit_hole(frame));
    assert!(!window.should_retransmit_hole(frame));
    assert!(window.should_retransmit_hole(frame));
    assert!(!window.should_retransmit_hole(frame));
}

#[kani::proof]
fn record_ack_only_marks_active_frame() {
    let base: u32 = kani::any();
    let count: u8 = kani::any();
    let target: u32 = kani::any();
    let witness: u8 = kani::any();
    kani::assume(count <= 32 && witness < 32);
    kani::assume(base <= u32::MAX - 32);
    let mut window = SackWindow::new(32, 0).unwrap();
    window.window_base = base;
    window.next_to_send = base + u32::from(count);
    window.acked[0] = kani::any();
    let observed = FrameIndex(base + u32::from(witness));
    let old = window.is_acked(observed);
    let old_target = window.is_acked(FrameIndex(target));
    let active = target >= base && target < base + u32::from(count);
    let changed = window.record_ack(FrameIndex(target));
    assert_eq!(changed, active && !old_target);
    if active && observed.logical() == target {
        assert!(window.is_acked(observed));
    } else {
        assert_eq!(window.is_acked(observed), old);
    }
    kani::cover!(base == 255 && count == 2 && target == 256 && changed);
}

#[kani::proof]
fn classify_sack_uses_sent_window() {
    let base: u32 = kani::any();
    let count: u8 = kani::any();
    let delta: u8 = kani::any();
    kani::assume(count <= 32 && delta <= 128);
    kani::assume(base <= u32::MAX - 128);
    let mut window = SackWindow::new(32, 0).unwrap();
    window.window_base = base;
    window.next_to_send = base + u32::from(count);
    let classification = window.classify_sack((base as u8).wrapping_add(delta));
    if delta < count {
        assert_eq!(classification, SackClassification::Active);
    } else {
        assert_eq!(classification, SackClassification::Future);
    }
    kani::cover!(base == 255 && count == 32 && delta == 32);
}

#[kani::proof]
#[kani::unwind(6)]
fn small_window_retransmit_plans_match_holes() {
    let base: u32 = kani::any();
    let count: u8 = kani::any();
    let bitmap: u32 = kani::any();
    let selective: bool = kani::any();
    kani::assume(count <= 4 && base <= u32::MAX - 4);
    let mut window = SackWindow::new(4, 32).unwrap();
    window.window_base = base;
    window.next_to_send = base + u32::from(count);
    window.acked[0] = bitmap;
    let mut highest = None;
    for offset in 0..count {
        if window.is_acked(FrameIndex(base + u32::from(offset))) {
            highest = Some(offset);
        }
    }
    let plan = window.plan_retransmit(true, selective);
    let mut holes = false;
    for offset in 0..count {
        if highest.is_some_and(|top| offset < top)
            && !window.is_acked(FrameIndex(base + u32::from(offset)))
        {
            holes = true;
        }
    }
    let mut seen = 0;
    let mut previous = None;
    for frame in plan.iter() {
        assert!(frame.logical() >= base && frame.logical() < base + u32::from(count));
        if let Some(prior) = previous {
            assert!(frame.logical() > prior);
        }
        previous = Some(frame.logical());
        if selective {
            assert!(!window.is_acked(frame));
        }
        seen += 1;
    }
    assert_eq!(seen, plan.len());
    assert_eq!(plan.is_empty(), !holes);
    let offset: u8 = kani::any();
    kani::assume(offset < count);
    let expected_hole = highest.is_some_and(|top| offset < top)
        && !window.is_acked(FrameIndex(base + u32::from(offset)));
    let expected = if selective { expected_hole } else { holes };
    let selected = if plan.selective {
        plan.selected[0] & (1 << offset) != 0
    } else {
        base + u32::from(offset) < plan.end_exclusive
    };
    assert_eq!(selected, expected);
    if holes && !selective {
        assert_eq!(plan.len(), usize::from(count));
    }
    kani::cover!(base == 255 && count == 4 && holes && selective);
}

#[kani::proof]
fn stale_sack_classification_cannot_select_active_frames() {
    let base: u32 = kani::any();
    let distance: u8 = kani::any();
    let count: u8 = kani::any();
    kani::assume((1..=127).contains(&distance) && count <= 32);
    kani::assume(base >= u32::from(distance) && base <= u32::MAX - 32);
    let mut window = SackWindow::new(32, 0).unwrap();
    window.window_base = base;
    window.next_to_send = base + u32::from(count);
    let sequence = (base as u8).wrapping_sub(distance);
    assert_eq!(window.classify_sack(sequence), SackClassification::Stale);
    kani::cover!(base == 512 && distance == 1);
}

#[kani::proof]
#[kani::unwind(2)]
fn nonactive_sack_does_not_update_acknowledgements() {
    let base: u32 = kani::any();
    let count: u8 = kani::any();
    let sequence: u8 = kani::any();
    let mask: u32 = kani::any();
    kani::assume(count <= 32);
    kani::assume(base <= u32::MAX - u32::from(count));
    let delta = sequence.wrapping_sub(base as u8);
    let highest = i64::from(base)
        + if delta <= 128 {
            i64::from(delta)
        } else {
            i64::from(delta) - 256
        };
    let stale = highest >= 0 && highest < i64::from(base);
    let future = highest < 0 || highest >= i64::from(base + u32::from(count));
    kani::assume(stale || future);
    let mut window = SackWindow::new(32, 100).unwrap();
    window.window_base = base;
    window.next_to_send = base + u32::from(count);
    window.acked[0] = kani::any();
    let old_acked = window.acked[0];
    let retry_byte: u8 = kani::any();
    kani::assume(retry_byte < 16);
    window.retry_ack_counters[usize::from(retry_byte)] = kani::any();
    let old_retry = window.retry_ack_counters[usize::from(retry_byte)];
    let result = window.record_sack(sequence, mask);
    assert_eq!(result.newly_acked, 0);
    assert_eq!(result.accepted, stale);
    assert_eq!(window.acked[0], old_acked);
    assert_eq!(
        window.retry_ack_counters[usize::from(retry_byte)],
        old_retry
    );
    kani::cover!(stale && base == 512 && sequence == 255);
    kani::cover!(future && base == 255 && count == 32 && sequence == 31);
    kani::cover!(base == 0 && sequence == 255);
    kani::cover!(base == u32::MAX && sequence == 0);
    kani::cover!(delta == 128);
    kani::cover!(count == 0 && sequence == base as u8);
}

#[kani::proof]
#[kani::unwind(2)]
fn active_sack_with_empty_mask_marks_only_highest() {
    let base: u32 = kani::any();
    let count: u8 = kani::any();
    let highest: u8 = kani::any();
    let observed: u8 = kani::any();
    kani::assume((1..=32).contains(&count) && highest < count && observed < count);
    kani::assume(base <= u32::MAX - 32);
    let mut window = SackWindow::new(32, 0).unwrap();
    window.window_base = base;
    window.next_to_send = base + u32::from(count);
    let frame = FrameIndex(base + u32::from(observed));
    let result = window.record_sack((base as u8).wrapping_add(highest), 0);
    assert!(result.accepted);
    assert_eq!(result.newly_acked, 1);
    assert_eq!(window.is_acked(frame), observed == highest);
    kani::cover!(base == 255 && count == 32 && highest == 31 && observed == 31);
}

#[kani::proof]
#[kani::unwind(4)]
fn two_frame_sack_retransmits_the_missing_first_frame() {
    let base: u32 = kani::any();
    let selective: bool = kani::any();
    kani::assume(base <= u32::MAX - 2);
    let mut window = SackWindow::new(2, 2).unwrap();
    window.window_base = base;
    window.next_to_send = base + 2;
    let result = window
        .apply_sack((base as u8).wrapping_add(1), 0, selective)
        .unwrap();
    assert_eq!(result.newly_acked, 1);
    assert_eq!(result.base_advanced, 0);
    assert_eq!(result.retransmit.len(), if selective { 1 } else { 2 });
    assert_eq!(result.retransmit.iter().next().unwrap().logical(), base);
    assert_eq!(window.retries_scheduled, 1);
    kani::cover!(base == 255 && selective);
    kani::cover!(base == 511 && !selective);
}

#[kani::proof]
#[kani::unwind(12)]
fn multi_bit_sack_marks_exact_set_and_counts_newly_acked() {
    let base = if kani::any() { 255u32 } else { 511u32 };
    let count: u8 = kani::any();
    let initial_acked: u8 = kani::any();
    let highest_offset: u8 = kani::any();
    let mask: u8 = kani::any();
    kani::assume(count == 8 && highest_offset < count);
    kani::assume(base <= u32::MAX - 8);
    // Keep base >= 8 or rely on checked underflow in acked_indexes.
    let active_mask: u8 = if count == 8 {
        u8::MAX
    } else {
        (1u8 << count) - 1
    };
    let initial_active = initial_acked & active_mask;

    let mut window = SackWindow::new(8, 32).unwrap();
    window.window_base = base;
    window.next_to_send = base + u32::from(count);
    window.acked[0] = u32::from(initial_active).rotate_left(base % 32);

    // Independent bitset of active offsets acknowledged by (highest_offset, mask).
    let mut acked_by_sack: u8 = 1u8 << highest_offset;
    let mut bit: u8 = 0;
    while bit < 8 {
        if (mask & (1u8 << bit)) != 0 && highest_offset > bit {
            let offset = highest_offset - 1 - bit;
            acked_by_sack |= 1u8 << offset;
        }
        bit += 1;
    }
    let expected_new = acked_by_sack & !initial_active;
    let expected_final = initial_active | acked_by_sack;

    let sequence = (base as u8).wrapping_add(highest_offset);
    let result = window.record_sack(sequence, u32::from(mask));
    assert!(result.accepted);
    assert_eq!(result.newly_acked, expected_new.count_ones() as u8);

    let observed: u8 = kani::any();
    kani::assume(observed < count);
    assert_eq!(
        window.is_acked(FrameIndex(base + u32::from(observed))),
        (expected_final & (1u8 << observed)) != 0
    );

    kani::cover!(base == 255 && count == 8 && result.newly_acked >= 3);
    kani::cover!(base == 511 && count == 8 && initial_active != 0 && result.newly_acked >= 2);
}

#[kani::proof]
#[kani::unwind(2)]
fn ack_iterator_step_selects_and_removes_lowest_mask_bit() {
    let highest: u32 = kani::any();
    let mask: u32 = kani::any();
    let bit: u8 = kani::any();
    kani::assume(highest >= 32 && bit < 32);
    let selected = 1u32 << bit;
    kani::assume(mask & selected != 0 && mask & (selected - 1) == 0);
    let mut iter = AckedIndexes {
        highest_logical: LogicalIndex::InRange(highest),
        highest_yielded: true,
        ack_mask: mask,
    };
    assert_eq!(iter.next().unwrap().logical(), highest - u32::from(bit) - 1);
    assert_eq!(iter.ack_mask, mask & !selected);
    kani::cover!(bit == 31 && mask == 0x8000_0000);
    kani::cover!(bit == 0 && mask == u32::MAX);
}

#[kani::proof]
#[kani::unwind(35)]
fn full_window_gap_recovery_across_rollover() {
    let second_wrap: bool = kani::any();
    let selective: bool = kani::any();
    let base = if second_wrap { 511 } else { 255 };
    let mut window = SackWindow::new(32, 32).unwrap();
    window.window_base = base;
    window.next_to_send = base + 32;
    let update = window.apply_sack((base + 31) as u8, 0, selective).unwrap();
    assert_eq!(update.newly_acked, 1);
    assert_eq!(update.base_advanced, 0);
    assert_eq!(update.retransmit.len(), if selective { 31 } else { 32 });
    assert_eq!(window.retries_scheduled(), if selective { 31 } else { 1 });
    assert_eq!(update.retransmit.start, base);
    assert_eq!(
        update.retransmit.end_exclusive,
        base + if selective { 31 } else { 32 }
    );
    assert_eq!(update.retransmit.selective, selective);
    if selective {
        assert_eq!(update.retransmit.selected[0], 0x7fff_ffff);
    }
    kani::cover!(second_wrap && selective);
    kani::cover!(!second_wrap && !selective);
}

#[kani::proof]
#[kani::unwind(2)]
fn full_window_recovery_iterator_yields_each_selected_frame() {
    let selective: bool = kani::any();
    let base: u32 = kani::any();
    let offset: u8 = kani::any();
    kani::assume(base <= u32::MAX - 32);
    kani::assume(offset < if selective { 31 } else { 32 });
    let plan = RetransmitPlan {
        start: base,
        end_exclusive: base + if selective { 31 } else { 32 },
        selected: [if selective { 0x7fff_ffff } else { 0 }],
        selective,
    };
    let mut iter = RetransmitIter {
        plan,
        next_offset: u32::from(offset),
    };
    assert_eq!(iter.next().unwrap().logical(), base + u32::from(offset));
    assert_eq!(iter.next_offset, u32::from(offset) + 1);
    kani::cover!(selective && offset == 30);
    kani::cover!(!selective && offset == 31);
}

macro_rules! full_window_ack_group_proof {
    ($name:ident, $shift:literal) => {
        #[kani::proof]
        #[kani::unwind(12)]
        fn $name() {
            let second_wrap: bool = kani::any();
            let base: u32 = if second_wrap { 511 } else { 255 };
            let group: u8 = kani::any();
            let prior: u32 = kani::any();
            let mask = u32::from(group) << $shift;
            // With highest at offset 31, wire bit 0 is offset 30 and bit 31 is outside the window.
            let selected = 0x8000_0000 | (mask.reverse_bits() >> 1);
            let mut window = SackWindow::new(32, 0).unwrap();
            window.window_base = base;
            window.next_to_send = base + 32;
            window.acked[0] = prior.rotate_left(base % 32);
            let update = window.record_sack((base + 31) as u8, mask);
            assert!(update.accepted);
            assert_eq!(
                u32::from(update.newly_acked),
                (selected & !prior).count_ones()
            );
            let witness: u8 = kani::any();
            kani::assume(witness < 32);
            assert_eq!(
                window.is_acked(FrameIndex(base + u32::from(witness))),
                (prior | selected) & (1u32 << witness) != 0
            );
            kani::cover!(second_wrap && group == 0xff && prior == 0);
            kani::cover!(!second_wrap && group == 0 && prior == u32::MAX);
        }
    };
}
full_window_ack_group_proof!(proof_full_window_ack_mask_bits_0_7, 0);
full_window_ack_group_proof!(proof_full_window_ack_mask_bits_8_15, 8);
full_window_ack_group_proof!(proof_full_window_ack_mask_bits_16_23, 16);
full_window_ack_group_proof!(proof_full_window_ack_mask_bits_24_31, 24);

#[kani::proof]
fn ack_group_counts_compose_without_duplicates() {
    let prior: u32 = kani::any();
    let first: u32 = kani::any();
    let second: u32 = kani::any();
    let first_new = first & !prior;
    let second_new = second & !(prior | first);
    assert_eq!(first_new & second_new, 0);
    assert_eq!(first_new | second_new, (first | second) & !prior);
    assert_eq!(
        first_new.count_ones() + second_new.count_ones(),
        ((first | second) & !prior).count_ones()
    );
    kani::cover!(first == u32::MAX && second == u32::MAX && prior == 0);
}

#[kani::proof]
#[kani::unwind(2)]
fn proof_expand_bits_to_nibbles_matches_per_slot_nibbles() {
    let mask: u32 = kani::any();
    let slot: u32 = kani::any();
    kani::assume(slot < 32);
    let expanded = super::expand_bits_to_nibbles(mask);
    let nibble = ((expanded >> (slot * 4)) & 0xF) as u8;
    if (mask & (1u32 << slot)) != 0 {
        assert_eq!(nibble, 0xF);
    } else {
        assert_eq!(nibble, 0x0);
    }
    kani::cover!(slot == 0 && (mask & 1) != 0);
    kani::cover!(slot == 31 && (mask & (1u32 << 31)) == 0);
}
