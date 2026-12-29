use super::*;

#[kani::proof]
fn proof_od162_record_dispatch_timings_accounting_and_no_overflow() {
    let mut timings = TransferTimings::default();
    timings.frames_rx = kani::any();
    timings.bytes_rx = kani::any();
    timings.ble_dispatch_us = kani::any();
    timings.spi_write_us = kani::any();
    timings.inflate_us = kani::any();
    timings.proto_us = kani::any();
    timings.sacks_tx = kani::any();
    timings.ooo_frames = kani::any();
    timings.dup_frames = kani::any();

    let prev_inflate = timings.inflate_us;
    let prev_proto = timings.proto_us;
    let prev_sacks = timings.sacks_tx;
    let prev_ooo = timings.ooo_frames;
    let prev_dup = timings.dup_frames;

    let pkt_len: u32 = kani::any();
    let dispatch_us: u32 = kani::any();
    let pkt_spi_us: u32 = kani::any();
    let is_data_frame: bool = kani::any();
    let was_compressed: bool = kani::any();
    let sack_emitted: bool = kani::any();
    let pipe_ooo: bool = kani::any();
    let pipe_dup: bool = kani::any();

    record_dispatch_timings(
        &mut timings,
        pkt_len,
        dispatch_us,
        pkt_spi_us,
        is_data_frame,
        was_compressed,
        sack_emitted,
        pipe_ooo,
        pipe_dup,
    );

    let non_spi = dispatch_us.saturating_sub(pkt_spi_us);
    if is_data_frame && was_compressed {
        assert!(timings.inflate_us == prev_inflate.saturating_add(non_spi));
        assert!(timings.proto_us == prev_proto);
    } else {
        assert!(timings.inflate_us == prev_inflate);
        assert!(timings.proto_us == prev_proto.saturating_add(non_spi));
    }
    assert!(timings.inflate_and_proto_us == timings.inflate_us.saturating_add(timings.proto_us));
    assert!(timings.sacks_tx == prev_sacks.saturating_add(u32::from(sack_emitted)));
    assert!(timings.ooo_frames == prev_ooo.saturating_add(u32::from(pipe_ooo)));
    assert!(timings.dup_frames == prev_dup.saturating_add(u32::from(pipe_dup)));
}
