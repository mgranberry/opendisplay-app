//! OD-29 A14 / OD-194. Each operation runs under the board's blocking mutex.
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
    let req_raw: u32 = kani::any();
    kani::assume(req_raw != 0);
    let Some(req_gen) = ClaimGeneration::new(req_raw) else {
        panic!("non-zero req_raw must construct ClaimGeneration");
    };

    let initial = ClaimWindow::new();
    invariant(&initial);
    assert!(!initial.is_active(now));
    assert!(initial.try_reserve(now, req_gen).is_none());

    let w = arbitrary_window();
    let previous = w.generation.get();
    let duration: u16 = kani::any();
    let id = w.open(now, duration);
    invariant(&w);
    assert!(w.reserved_token.get() == 0);
    let end = (u64::from(now) + u64::from(duration)).min(u64::from(u32::MAX));
    if duration == 0 {
        assert!(id.is_none() && !w.is_active(now));
    } else {
        let Some(g) = id else {
            panic!("non-zero duration must return ClaimGeneration");
        };
        assert!(g.get() != 0 && g.get() != previous && g.get() == w.generation.get());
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
    let request_raw: u32 = kani::any();
    kani::assume(request_raw != 0);
    let Some(request) = ClaimGeneration::new(request_raw) else {
        panic!("non-zero request_raw must construct ClaimGeneration");
    };

    let tok = w.try_reserve(now, request);
    let accepted = tok.is_some();
    assert!(accepted == (now < deadline && request_raw == generation && owner == 0));
    assert!(w.deadline_secs.get() == deadline && w.generation.get() == generation);
    if let Some(t) = tok {
        let t_raw = t.get();
        assert!(t_raw != 0);
        assert!(w.reserved_token.get() == t_raw);
        let Some(active_gen) = ClaimGeneration::new(generation) else {
            panic!("active generation must be non-zero");
        };
        assert!(
            w.try_reserve(now, active_gen).is_none(),
            "competing transport must wait"
        );
        assert!(w.reserved_token.get() == t_raw);
        drop(t);
    } else {
        assert!(w.reserved_token.get() == owner);
    }
    invariant(&w);
    kani::cover!(accepted, "first reservation");
    kani::cover!(
        now == deadline && request_raw == generation && deadline != 0,
        "exact expiry"
    );
    kani::cover!(
        owner != 0 && now < deadline && request_raw == generation,
        "busy"
    );
}

#[kani::proof]
fn proof_od29_a14_completion_step() {
    let w = arbitrary_window();
    let deadline = w.deadline_secs.get();
    let generation = w.generation.get();
    let owner = w.reserved_token.get();
    let token_raw: u32 = kani::any();
    kani::assume(token_raw != 0);
    let Some(token_nz) = NonZeroU32::new(token_raw) else {
        panic!("non-zero token_raw must construct NonZeroU32");
    };
    let token = ClaimToken(token_nz);
    let success: bool = kani::any();
    let matches = token_raw == owner;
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
    kani::cover!(owner != 0 && token_raw != owner, "stale completion");
}

#[kani::proof]
fn proof_od29_a14_reopen_while_suspended() {
    let w = arbitrary_window();
    let now: u32 = kani::any();
    kani::assume(now < u32::MAX);
    let Some(first) = w.open(now, 120) else {
        panic!("open must return first generation");
    };
    let Some(tok1) = w.try_reserve(now, first) else {
        panic!("try_reserve must succeed for first generation");
    };
    let Some(second) = w.open(now, 120) else {
        panic!("open must return second generation");
    };
    let Some(tok2) = w.try_reserve(now, second) else {
        panic!("try_reserve must succeed for second generation");
    };
    if kani::any() {
        w.consume_reservation(tok1);
    } else {
        w.release_reservation(tok1);
    }
    assert!(w.active_generation(now) == Some(second));
    assert!(w.try_reserve(now, second).is_none());
    w.release_reservation(tok2);
    let Some(tok3) = w.try_reserve(now, second) else {
        panic!("try_reserve must succeed after release");
    };
    w.consume_reservation(tok3);
    assert!(!w.is_active(now));
}

#[kani::proof]
fn proof_od29_a14_release_then_late_success() {
    let w = ClaimWindow::new();
    let Some(id) = w.open(100, 120) else {
        panic!("open must return generation");
    };
    let Some(tok) = w.try_reserve(101, id) else {
        panic!("try_reserve must succeed");
    };
    let raw = tok.0;
    w.release_reservation(tok);
    w.consume_reservation(ClaimToken(raw));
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
    let Some(generation) = w.open(100, 120) else {
        panic!("open must return generation");
    };
    let Some(tok1) = w.try_reserve(101, generation) else {
        panic!("first try_reserve must succeed");
    };
    let tok1_raw = tok1.0;
    w.release_reservation(tok1);
    let Some(tok2) = w.try_reserve(102, generation) else {
        panic!("retry try_reserve must succeed");
    };
    assert!(tok1_raw != tok2.0);
    w.release_reservation(ClaimToken(tok1_raw)); // duplicate release from the first attempt
    assert!(
        w.try_reserve(103, generation).is_none(),
        "retry still owns the reservation"
    );
    w.consume_reservation(tok2);
}
