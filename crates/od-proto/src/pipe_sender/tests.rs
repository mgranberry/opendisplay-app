use super::*;

#[test]
fn tx_id_exhaustion_fails_cleanly_without_aliasing_and_niche_packs_pending_slots() {
    assert_eq!(core::mem::size_of::<Option<TxId>>(), 4);
    assert_eq!(core::mem::size_of::<Option<PendingTx>>(), 8);
    assert!(core::mem::size_of::<PipeSender>() <= 800);
    // Pin and inspect exact memory layout figures for OD-113 acceptance record.
    let _sizes = (
        core::mem::size_of::<PipeTransfer>(),
        core::mem::size_of::<PendingTxTable>(),
        core::mem::size_of::<RetryQueue>(),
        core::mem::size_of::<PipeSender>(),
        core::mem::size_of::<SliceSourceState>(),
        core::mem::size_of::<SequentialReplayBuffer<(), 4, 241>>(),
    );
    assert!(_sizes.3 <= 800);

    let payload = [0xAAu8; 8];
    let mut src = SlicePayloadSource::new(&payload);
    let cfg = PipeStartConfig {
        flags: 0,
        req_window: 4,
        req_ack_every: 1,
        client_max_frame: 20,
        total_size: 8,
        partial: None,
    };
    let mut sender = PipeSender::new_pipe(cfg, PipeRefreshMode::Full, None, 4);
    sender.set_next_tx_id_for_test(u32::MAX - 1);

    let mut buf = [0xCCu8; 32];
    let PipeSendStep::TransmitStart { tx_id: stx, .. } =
        sender.poll_tx(&mut src, &mut buf).unwrap().step
    else {
        panic!("expected START at u32::MAX - 1");
    };
    assert_eq!(stx.raw(), u32::MAX - 1);
    assert!(sender.on_tx_completed(stx).matched);
    sender
        .on_frame(&[wire::RESP_ACK as u8, 0x80, 1, 4, 1, 20, 0, 1], &mut src)
        .unwrap();

    buf.fill(0xEE);
    assert_eq!(
        sender.poll_tx(&mut src, &mut buf),
        Err(PipeSenderError::TxIdExhausted),
        "TxId allocation must fail cleanly rather than saturating or aliasing"
    );
    assert_eq!(
        buf, [0xEEu8; 32],
        "preflight TxId rejection must leave output untouched"
    );
    assert_eq!(sender.in_flight_writes(), 0);
}
