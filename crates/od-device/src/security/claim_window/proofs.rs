//! OD-29 A14. Each operation runs under the board's blocking mutex.
//! An arbitrary serial order includes both BLE-first and IP-first admission.
use super::*;

// Inductive hypothesis, including expired windows with persistence in flight.
// No clock wrap within a boot. Generation zero and token zero are sentinels.
fn arbitrary_window() -> ClaimWindow {
    let generation: u32 = kani::any();
    let deadline: u32 = kani::any();
    let reserved_token: u32 = kani::any();
    let next_token: u32 = kani::any();
    kani::assume(deadline == 0 || generation != 0);
    kani::assume(reserved_token == 0 || deadline != 0);
    ClaimWindow {
        generation: Cell::new(generation),
        deadline_secs: Cell::new(deadline),
        reserved_token: Cell::new(reserved_token),
        next_token: Cell::new(next_token),
    }
}

fn invariant(w: &ClaimWindow) {
    let owner = w.reserved_token.get();
    assert!(w.deadline_secs.get() == 0 || w.generation.get() != 0);
    assert!(owner == 0 || (w.generation.get() != 0 && w.deadline_secs.get() != 0));
}

#[kani::proof]
fn proof_od29_a14_closed_base_and_open_step() {
    let now: u32 = kani::any();
    let initial = ClaimWindow::new();
    invariant(&initial);
    assert!(!initial.is_active(now));
    assert!(initial.try_reserve(now, kani::any()).is_none());

    let w = arbitrary_window();
    let previous = w.generation.get();
    let duration: u16 = kani::any();
    let id = w.open(now, duration);
    invariant(&w);
    assert!(w.reserved_token.get() == 0);
    let end = (u64::from(now) + u64::from(duration)).min(u64::from(u32::MAX));
    if duration == 0 {
        assert!(id == 0 && !w.is_active(now));
    } else {
        assert!(id != 0 && id != previous && id == w.generation.get());
        assert!(u64::from(w.remaining_seconds(now)) == end - u64::from(now));
        assert!(!w.is_active(end as u32));
    }
    kani::cover!(
        previous == u32::MAX && duration > 0,
        "generation wraps past sentinel"
    );
    kani::cover!(duration == 0, "explicit close");
}

#[kani::proof]
fn proof_od29_a14_admission_step() {
    let w = arbitrary_window();
    let deadline = w.deadline_secs.get();
    let generation = w.generation.get();
    let owner = w.reserved_token.get();
    let now: u32 = kani::any();
    let request: u32 = kani::any();
    let tok = w.try_reserve(now, request);
    let accepted = tok.is_some();
    assert!(accepted == (now < deadline && request == generation && owner == 0));
    assert!(w.deadline_secs.get() == deadline && w.generation.get() == generation);
    if let Some(t) = tok {
        assert!(t != 0);
        assert!(w.reserved_token.get() == t);
        assert!(
            w.try_reserve(now, generation).is_none(),
            "competing transport must wait"
        );
        assert!(w.reserved_token.get() == t);
    } else {
        assert!(w.reserved_token.get() == owner);
    }
    invariant(&w);
    kani::cover!(accepted, "first reservation");
    kani::cover!(
        now == deadline && request == generation && deadline != 0,
        "exact expiry"
    );
    kani::cover!(
        owner != 0 && now < deadline && request == generation,
        "busy"
    );
}

#[kani::proof]
fn proof_od29_a14_completion_step() {
    let w = arbitrary_window();
    let deadline = w.deadline_secs.get();
    let generation = w.generation.get();
    let owner = w.reserved_token.get();
    let token: u32 = kani::any();
    let success: bool = kani::any();
    let matches = token != 0 && token == owner;
    if success {
        w.consume_reservation(token);
    } else {
        w.release_reservation(token);
    }
    invariant(&w);
    assert!(w.generation.get() == generation);
    assert!(w.reserved_token.get() == if matches { 0 } else { owner });
    assert!(
        w.deadline_secs.get() == if matches && success { 0 } else { deadline },
        "only successful completion of a held reservation may close a window"
    );
    kani::cover!(matches && success, "consume");
    kani::cover!(matches && !success, "failed write releases");
    kani::cover!(owner != 0 && token != owner, "stale completion");
}

#[kani::proof]
fn proof_od29_a14_reopen_while_suspended() {
    let w = arbitrary_window();
    let now: u32 = kani::any();
    kani::assume(now < u32::MAX);
    let first = w.open(now, 120);
    let tok1 = w.try_reserve(now, first).unwrap();
    let second = w.open(now, 120);
    let tok2 = w.try_reserve(now, second).unwrap();
    if kani::any() {
        w.consume_reservation(tok1);
    } else {
        w.release_reservation(tok1);
    }
    assert!(w.active_generation(now) == Some(second));
    assert!(w.try_reserve(now, second).is_none());
    w.release_reservation(tok2);
    let tok3 = w.try_reserve(now, second).unwrap();
    w.consume_reservation(tok3);
    assert!(!w.is_active(now));
}

#[kani::proof]
fn proof_od29_a14_release_then_late_success() {
    let w = ClaimWindow::new();
    let id = w.open(100, 120);
    let tok = w.try_reserve(101, id).unwrap();
    w.release_reservation(tok);
    w.consume_reservation(tok);
    assert!(
        w.remaining_seconds(102) == 118,
        "released authorization must survive a stale completion"
    );
}

/// A retry in the same physical window must own a distinct attempt. A stale
/// release must not make the in-flight retry available to a third writer.
#[kani::proof]
fn proof_od29_a14_same_window_retry_owns_reservation() {
    let w = ClaimWindow::new();
    let generation = w.open(100, 120);
    let tok1 = w.try_reserve(101, generation).unwrap();
    w.release_reservation(tok1);
    let tok2 = w.try_reserve(102, generation).unwrap();
    assert!(tok1 != tok2);
    w.release_reservation(tok1); // duplicate release from the first attempt
    assert!(
        w.try_reserve(103, generation).is_none(),
        "retry still owns the reservation"
    );
}
