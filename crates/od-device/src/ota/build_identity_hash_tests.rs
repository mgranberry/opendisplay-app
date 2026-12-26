use super::*;
use od_crypto_rust::sha256::Sha256;

#[test]
fn od138_build_identity_hash_is_deterministic_and_unique() {
    let mut h = Sha256::new();
    let h1 = build_identity_hash_with_header_using(
        &mut h,
        Some(OtaTarget::Nrf52840),
        b"od-device-nrf52:0.1.0:abc123",
        &[],
    );
    let h2 = build_identity_hash_with_header_using(
        &mut h,
        Some(OtaTarget::Nrf52840),
        b"od-device-nrf52:0.1.0:abc123",
        &[],
    );
    let h3 = build_identity_hash_with_header_using(
        &mut h,
        Some(OtaTarget::Nrf52840),
        b"od-device-nrf52:0.1.0:def456",
        &[],
    );
    let h4 = build_identity_hash_with_header_using(
        &mut h,
        Some(OtaTarget::Esp32C3),
        b"od-device-nrf52:0.1.0:abc123",
        &[],
    );
    let h5 = build_identity_hash_with_header_using(
        &mut h,
        Some(OtaTarget::Esp32C3),
        b"od-device-xteink-x4:0.1.0:abc123",
        b"\xE9\x04\x02\x20",
    );
    let h6 = build_identity_hash_with_header_using(
        &mut h,
        Some(OtaTarget::Esp32C3),
        b"od-device-xteink-x4:0.1.0:abc123",
        b"\xE9\x04\x02\x21",
    );

    assert_eq!(h1, h2);
    assert_ne!(h1, h3);
    assert_ne!(h1, h4);
    assert_ne!(h5, h6);
}

#[test]
fn local_ota_slot_guard_enforces_exclusivity_rollover_and_stale_release_rejection() {
    let guard = LocalOtaSlotGuard::with_generation(u32::MAX);
    assert!(guard.try_acquire_lease(0).is_none());

    let lease1 = guard
        .try_acquire_lease(1)
        .expect("initial acquire wraps generation cleanly to 0");
    assert_eq!(lease1.generation(), 0);
    assert!(guard.is_owned_by(1, 0));
    assert!(guard.try_acquire_lease(2).is_none());
    assert!(!guard.release(2, 0));
    assert!(!guard.release(1, u32::MAX));
    drop(lease1);

    assert!(!guard.is_owned_by(1, 0));
    assert!(!guard.release(1, 0));
    let lease2 = guard
        .try_acquire_lease(2)
        .expect("rival acquires after drop");
    assert_eq!(lease2.generation(), 1);
    assert_eq!(
        lease2.match_erase_response(
            OtaEraseResponse {
                generation: 0,
                offset: 4096,
                result: Ok(()),
            },
            4096
        ),
        None
    );
    lease2.release();
    assert!(!guard.is_owned_by(2, 1));

    #[cfg(all(target_has_atomic = "32", not(loom)))]
    {
        let atomic_guard = OtaSlotGuard::with_generation(u32::MAX);
        let a1 = atomic_guard
            .try_acquire_lease(1)
            .expect("atomic guard wraps generation cleanly to 0");
        assert_eq!(a1.generation(), 0);
        assert!(atomic_guard.is_owned_by(1, 0));
        drop(a1);
        assert!(!atomic_guard.is_owned_by(1, 0));
    }
}
