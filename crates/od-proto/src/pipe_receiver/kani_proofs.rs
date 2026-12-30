use super::{
    PipeReceivePhase, PipeReceiver, PipeReceiverConfig, PipeRefreshMode, PipeSessionKind,
    PipeStartConfig,
};
use crate::direct::DisplayedBaselineState;
use crate::direct_receiver::NoInflater;
use crate::drive_modes::PartialRect;
use crate::generated::wire_constants as wire;
use crate::sack::MAX_SACK_WINDOW;

impl PipeReceiver {
    pub(crate) const fn kani_at_receiving_rollover(
        base: u32,
        expected_bytes: u32,
        window: u8,
        ack_every: u8,
        payload_cap: u16,
        initial_etag: u32,
    ) -> Self {
        let max_frame = payload_cap + wire::PIPE_FRAME_OVERHEAD as u16;
        Self {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: expected_bytes,
            max_window: window,
            max_ack_every: ack_every,
            max_frame,
            supports_selective_repeat: true,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
            phase: PipeReceivePhase::Receiving,
            effective_window: window,
            effective_ack_every: ack_every,
            payload_cap,
            selective_repeat: true,
            compressed: false,
            session_kind: PipeSessionKind::Standard,
            active_partial_rect: Some(PartialRect {
                x: 0,
                y: 0,
                w: 8,
                h: 1,
            }),
            frames_since_ack: 0,
            logical_base: base,
            buffered_mask: 0,
            slot_lens: [0; MAX_SACK_WINDOW],
            expected_bytes,
            written_bytes: base,
            pending_etag: None,
            baseline: DisplayedBaselineState::from_option(Some(initial_etag)),
        }
    }

    /// Marks relative slot `delta = 1` (`logical_base + 1`) as buffered in the SR ring
    /// (matching the exact post-state of `proof_coupled_pipe_w2_rollover_ooo_buffer_and_sack`).
    pub(crate) fn kani_set_ooo_slot1_buffered(&mut self, slot_idx: usize, byte_len: u16) {
        self.buffered_mask = 1u32;
        self.slot_lens[slot_idx] = byte_len;
    }

    pub(crate) const fn kani_at_drive_pipelined_receiving(
        logical_base: u32,
        written_bytes: u32,
        expected_bytes: u32,
        window: u8,
        ack_every: u8,
        payload_cap: u16,
    ) -> Self {
        let max_frame = payload_cap + wire::PIPE_FRAME_OVERHEAD as u16;
        Self {
            panel_width: 16,
            panel_height: 16,
            expected_frame_bytes: expected_bytes,
            max_window: window,
            max_ack_every: ack_every,
            max_frame,
            supports_selective_repeat: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            phase: PipeReceivePhase::Receiving,
            effective_window: window,
            effective_ack_every: ack_every,
            payload_cap,
            selective_repeat: true,
            compressed: false,
            session_kind: PipeSessionKind::DrivePipelined,
            active_partial_rect: None,
            frames_since_ack: 0,
            logical_base,
            buffered_mask: 0,
            slot_lens: [0; MAX_SACK_WINDOW],
            expected_bytes,
            written_bytes,
            pending_etag: None,
            baseline: DisplayedBaselineState::Updating,
        }
    }
}

#[kani::proof]
#[kani::unwind(2)]
fn proof_pipe_receiver_sack_in_order_soundness() {
    let logical_base: u32 = kani::any();
    let effective_window: u8 = kani::any();
    kani::assume((1..=32u8).contains(&effective_window));
    kani::assume(logical_base > 0);

    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 64,
        panel_height: 64,
        expected_frame_bytes: 1024,
        max_window: 32,
        max_ack_every: 1,
        max_frame: 244,
        supports_selective_repeat: true,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    rx.phase = PipeReceivePhase::Receiving;
    rx.effective_window = effective_window;
    rx.logical_base = logical_base;
    rx.buffered_mask = 0;

    let mut wire_out = [0u8; 7];
    let wire_len = rx.encode_sack(&mut wire_out).unwrap();
    assert_eq!(wire_len, 7);
    assert_eq!(wire_out[0], 0x00);
    assert_eq!(wire_out[1], wire::CMD_PIPE_WRITE_DATA as u8);
    let wire_highest = wire_out[2];
    let wire_mask = u32::from_le_bytes([wire_out[3], wire_out[4], wire_out[5], wire_out[6]]);
    assert_eq!(rx.build_sack(), (wire_highest, wire_mask));

    // Independent oracle for highest received logical index (no buffered OOO frames).
    let expected_highest_i64 = i64::from(logical_base) - 1;
    assert_eq!(wire_highest, expected_highest_i64 as u8);

    let d_below: u32 = kani::any();
    kani::assume(d_below <= 32);
    let acked = d_below == 0 || ((wire_mask & (1u32 << (d_below - 1))) != 0);
    let target_i64 = expected_highest_i64 - i64::from(d_below);
    let actually_received = target_i64 >= 0 && target_i64 < i64::from(logical_base);
    assert_eq!(acked, actually_received);

    kani::cover!((logical_base as u8) == 0);
    kani::cover!((logical_base as u8) == 255);
    kani::cover!(d_below > 0 && acked);
    kani::cover!(d_below > 0 && !acked);
}

#[kani::proof]
#[kani::unwind(2)]
fn proof_pipe_receiver_sack_sr_hole_soundness() {
    let logical_base: u32 = kani::any();
    let effective_window: u8 = kani::any();
    let buffered_mask: u32 = kani::any();
    let max_delta: u32 = kani::any();
    kani::assume((2..=32u8).contains(&effective_window));
    let allowed_mask = (1u32 << (effective_window - 1)) - 1;
    kani::assume((buffered_mask & !allowed_mask) == 0);
    kani::assume(buffered_mask != 0);
    kani::assume(max_delta >= 1 && max_delta < u32::from(effective_window));
    kani::assume((buffered_mask & (1u32 << (max_delta - 1))) != 0);
    kani::assume((buffered_mask >> max_delta) == 0);

    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 64,
        panel_height: 64,
        expected_frame_bytes: 1024,
        max_window: 32,
        max_ack_every: 1,
        max_frame: 244,
        supports_selective_repeat: true,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    rx.phase = PipeReceivePhase::Receiving;
    rx.effective_window = effective_window;
    rx.logical_base = logical_base;
    rx.buffered_mask = buffered_mask;

    let mut wire_out = [0u8; 7];
    let wire_len = rx.encode_sack(&mut wire_out).unwrap();
    assert_eq!(wire_len, 7);
    assert_eq!(wire_out[0], 0x00);
    assert_eq!(wire_out[1], wire::CMD_PIPE_WRITE_DATA as u8);
    let wire_highest = wire_out[2];
    let wire_mask = u32::from_le_bytes([wire_out[3], wire_out[4], wire_out[5], wire_out[6]]);
    assert_eq!(rx.build_sack(), (wire_highest, wire_mask));

    // Independent oracle for highest received logical index (no higher received slot omitted).
    let expected_highest_i64 = i64::from(logical_base) + i64::from(max_delta);
    assert_eq!(wire_highest, expected_highest_i64 as u8);

    let d_below: u32 = kani::any();
    kani::assume(d_below <= 32);
    let acked = d_below == 0 || ((wire_mask & (1u32 << (d_below - 1))) != 0);
    let target_i64 = expected_highest_i64 - i64::from(d_below);
    let actually_received = if target_i64 < 0 {
        false
    } else if target_i64 < i64::from(logical_base) {
        true
    } else if target_i64 == i64::from(logical_base) {
        false
    } else {
        let delta = (target_i64 - i64::from(logical_base)) as u32;
        delta < u32::from(effective_window) && ((buffered_mask & (1u32 << (delta - 1))) != 0)
    };
    assert_eq!(acked, actually_received);

    kani::cover!((logical_base as u8) == 255);
    kani::cover!(logical_base == 0);
    kani::cover!(target_i64 == i64::from(logical_base) && !acked);
    kani::cover!(target_i64 > i64::from(logical_base) && acked);
}

#[kani::proof]
#[kani::unwind(2)]
fn proof_pipe_receiver_sr_slot_injectivity_and_bounds() {
    let effective_window: u8 = kani::any();
    let r: u8 = kani::any();
    let d1: u8 = kani::any();
    let d2: u8 = kani::any();
    kani::assume((2..=32u8).contains(&effective_window));
    kani::assume(r < effective_window);
    kani::assume(d1 < d2 && d2 < effective_window);

    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 64,
        panel_height: 64,
        expected_frame_bytes: 1024,
        max_window: 32,
        max_ack_every: 1,
        max_frame: 12, // payload_cap = 9
        supports_selective_repeat: true,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    rx.selective_repeat = true;
    rx.effective_window = effective_window;
    rx.payload_cap = 9;

    // For any logical_base = q * w + r (r < w), (logical_base + d) % w == (r + d) % w.
    let s1 = usize::from((r + d1) % effective_window);
    let s2 = usize::from((r + d2) % effective_window);
    assert_ne!(s1, s2);
    assert!(s1 * 9 + 9 <= rx.required_reorder_len());
    assert!(s2 * 9 + 9 <= rx.required_reorder_len());

    // Direct u32 modulo check across the 255 -> 256 sequence rollover boundary.
    let w32 = u32::from(effective_window);
    let rs1 = ((255u32 + u32::from(d1)) % w32) as usize;
    let rs2 = ((255u32 + u32::from(d2)) % w32) as usize;
    assert_ne!(rs1, rs2);

    kani::cover!(effective_window == 2);
    kani::cover!(effective_window == 3 && r == 2);
    kani::cover!(effective_window == 7 && d1 == 0 && d2 == 6);
    kani::cover!(effective_window == 32 && d1 == 0 && d2 == 31);
}

#[kani::proof]
#[kani::unwind(2)]
fn proof_pipe_receiver_sr_window_one_single_slot() {
    let logical_base: u32 = kani::any();
    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 64,
        panel_height: 64,
        expected_frame_bytes: 1024,
        max_window: 1,
        max_ack_every: 1,
        max_frame: 12, // payload_cap = 9
        supports_selective_repeat: true,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    rx.selective_repeat = true;
    rx.effective_window = 1;
    rx.payload_cap = 9;

    let slot = (logical_base % 1) as usize;
    assert_eq!(slot, 0);
    assert!(slot * 9 + 9 <= rx.required_reorder_len());
    kani::cover!(logical_base == 0);
    kani::cover!((logical_base as u8) == 255);
}

#[kani::proof]
#[kani::unwind(4)]
fn proof_pipe_receiver_sr_ooo_buffer_and_dup_preservation() {
    let win_idx: usize = kani::any();
    kani::assume(win_idx < 5);
    let effective_window = [2u8, 3, 7, 16, 32][win_idx];
    let logical_base: u32 = kani::any();
    let delta: u8 = kani::any();
    let already_buffered: bool = kani::any();
    kani::assume(delta >= 1 && delta < effective_window);

    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 64,
        panel_height: 64,
        expected_frame_bytes: 1024,
        max_window: 32,
        max_ack_every: 1,
        max_frame: 6, // payload_cap = 3
        supports_selective_repeat: true,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    rx.phase = PipeReceivePhase::Receiving;
    rx.effective_window = effective_window;
    rx.effective_ack_every = 1;
    rx.payload_cap = 3;
    rx.selective_repeat = true;
    rx.expected_bytes = 1024;
    rx.logical_base = logical_base;

    let bit = 1u32 << (delta - 1);
    let slot =
        (logical_base.wrapping_add(u32::from(delta)) as usize) % usize::from(effective_window);
    let mut reorder = [0u8; 32 * 3];
    if already_buffered {
        rx.buffered_mask = bit;
        rx.slot_lens[slot] = 2;
        reorder[slot * 3] = 0x11;
        reorder[slot * 3 + 1] = 0x22;
    }

    let seq = (logical_base as u8).wrapping_add(delta);
    let frame = [0x00, wire::CMD_PIPE_WRITE_DATA as u8, seq, 0xAA, 0xBB, 0xCC];
    let mut inflater = NoInflater;
    let mut out = [0u8; 7];
    let mut sink_called = false;

    let res = rx
        .handle_frame(&frame, &mut inflater, &mut reorder, &mut out, |_, _| {
            sink_called = true;
            Ok::<(), ()>(())
        })
        .unwrap();
    assert!(!sink_called);
    assert_eq!(res.reply_len, 7);
    assert_eq!(rx.logical_base, logical_base);
    assert_ne!(rx.buffered_mask & bit, 0);
    if already_buffered {
        assert_eq!(rx.slot_lens[slot], 2);
        assert_eq!(reorder[slot * 3], 0x11);
        assert_eq!(reorder[slot * 3 + 1], 0x22);
    } else {
        assert_eq!(rx.slot_lens[slot], 3);
        assert_eq!(reorder[slot * 3], 0xAA);
        assert_eq!(reorder[slot * 3 + 1], 0xBB);
        assert_eq!(reorder[slot * 3 + 2], 0xCC);
    }
    kani::cover!(already_buffered);
    kani::cover!(!already_buffered && (logical_base as u8) == 255);
    kani::cover!(effective_window == 3);
}

fn check_sr_hole_fill_drain(k: u8, extra_after_hole: Option<bool>) -> bool {
    let extra_after_hole_val = extra_after_hole.unwrap_or_else(kani::any);
    let effective_window = if k == 2 && extra_after_hole_val {
        let win_idx: usize = kani::any();
        kani::assume(win_idx < 3);
        [5u8, 7, 8][win_idx]
    } else {
        let win_idx: usize = kani::any();
        kani::assume(win_idx < 4);
        [4u8, 5, 7, 8][win_idx]
    };
    let logical_base: u32 = kani::any();
    kani::assume(logical_base <= u32::MAX - u32::from(effective_window));
    if extra_after_hole_val {
        kani::assume(k + 2 < effective_window);
    }

    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 64,
        panel_height: 64,
        expected_frame_bytes: 1024,
        max_window: 8,
        max_ack_every: 1,
        max_frame: 5, // payload_cap = 2
        supports_selective_repeat: true,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    rx.phase = PipeReceivePhase::Receiving;
    rx.effective_window = effective_window;
    rx.effective_ack_every = 1;
    rx.payload_cap = 2;
    rx.selective_repeat = true;
    rx.expected_bytes = 1024;
    rx.logical_base = logical_base;

    let mut reorder = [0u8; 8 * 2];
    let w = usize::from(effective_window);
    let s1 = ((logical_base + 1) as usize) % w;
    rx.slot_lens[s1] = 2;
    reorder[s1 * 2] = 0x11;
    reorder[s1 * 2 + 1] = 0x12;
    let mut mask = 1u32; // bit 0 = logical_base + 1

    let s2 = ((logical_base + 2) as usize) % w;
    if k == 2 {
        rx.slot_lens[s2] = 2;
        reorder[s2 * 2] = 0x21;
        reorder[s2 * 2 + 1] = 0x22;
        mask |= 1u32 << 1;
    }
    // Second hole at logical_base + k + 1 (bit k is 0).
    if extra_after_hole_val {
        let s_extra = ((logical_base + u32::from(k) + 2) as usize) % w;
        rx.slot_lens[s_extra] = 2;
        reorder[s_extra * 2] = 0xEE;
        reorder[s_extra * 2 + 1] = 0xEF;
        mask |= 1u32 << (k + 1);
    }
    rx.buffered_mask = mask;

    let seq0 = logical_base as u8;
    let frame0 = [0x00, wire::CMD_PIPE_WRITE_DATA as u8, seq0, 0x01, 0x02];
    let mut inflater = NoInflater;
    let mut out = [0u8; 7];

    let mut call_count = 0usize;
    let mut emitted = [0u8; 6];
    rx.handle_frame(&frame0, &mut inflater, &mut reorder, &mut out, |off, d| {
        assert_eq!(off, (call_count * 2) as u32);
        assert_eq!(d.len(), 2);
        emitted[call_count * 2] = d[0];
        emitted[call_count * 2 + 1] = d[1];
        call_count += 1;
        Ok::<(), ()>(())
    })
    .unwrap();

    assert_eq!(call_count, 1 + usize::from(k));
    assert_eq!(emitted[0], 0x01);
    assert_eq!(emitted[1], 0x02);
    assert_eq!(emitted[2], 0x11);
    assert_eq!(emitted[3], 0x12);
    if k == 2 {
        assert_eq!(emitted[4], 0x21);
        assert_eq!(emitted[5], 0x22);
    }
    assert_eq!(rx.logical_base, logical_base + 1 + u32::from(k));
    assert_eq!(rx.buffered_mask, mask >> (k + 1));
    assert_eq!(rx.slot_lens[s1], 0);
    if k == 2 {
        assert_eq!(rx.slot_lens[s2], 0);
    }

    kani::cover!(effective_window == 5);
    kani::cover!((logical_base as u8) == 255);
    extra_after_hole_val
}

#[kani::proof]
#[kani::unwind(6)]
fn proof_pipe_receiver_sr_hole_fill_drains_k1() {
    let tail = check_sr_hole_fill_drain(1, None);
    kani::cover!(tail);
    kani::cover!(!tail);
}

#[kani::proof]
#[kani::unwind(6)]
fn proof_pipe_receiver_sr_hole_fill_drains_k2_empty_tail() {
    let tail = check_sr_hole_fill_drain(2, Some(false));
    kani::cover!(!tail);
}

#[kani::proof]
#[kani::unwind(6)]
fn proof_pipe_receiver_sr_hole_fill_drains_k2_preserved_tail() {
    let tail = check_sr_hole_fill_drain(2, Some(true));
    kani::cover!(tail);
}

#[kani::proof]
#[kani::unwind(2)]
fn proof_pipe_receiver_stale_and_out_of_window_no_sink() {
    let effective_window: u8 = kani::any();
    let logical_base: u32 = kani::any();
    let seq: u8 = kani::any();
    kani::assume((1..=32u8).contains(&effective_window));
    let delta = seq.wrapping_sub(logical_base as u8);
    kani::assume(delta >= effective_window);
    kani::assume(logical_base > 0);

    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 64,
        panel_height: 64,
        expected_frame_bytes: 1024,
        max_window: 32,
        max_ack_every: 1,
        max_frame: 6,
        supports_selective_repeat: true,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    rx.phase = PipeReceivePhase::Receiving;
    rx.effective_window = effective_window;
    rx.effective_ack_every = 1;
    rx.payload_cap = 3;
    rx.selective_repeat = true;
    rx.expected_bytes = 1024;
    rx.logical_base = logical_base;
    rx.buffered_mask = 0;

    let frame = [0x00, wire::CMD_PIPE_WRITE_DATA as u8, seq, 0xAA];
    let mut inflater = NoInflater;
    let mut reorder = [0u8; 32 * 3];
    let mut out = [0u8; 7];
    let mut sink_called = false;
    let _ = rx
        .handle_frame(&frame, &mut inflater, &mut reorder, &mut out, |_, _| {
            sink_called = true;
            Ok::<(), ()>(())
        })
        .unwrap();
    assert!(!sink_called);
    assert_eq!(rx.logical_base, logical_base);
    assert_eq!(rx.written_bytes, 0);
    assert_eq!(rx.buffered_mask, 0);
    kani::cover!(delta == 255);
    kani::cover!(delta == effective_window);
}

#[kani::proof]
#[kani::unwind(6)]
fn proof_pipe_receiver_auto_commit_and_etag() {
    let refresh_ok: bool = kani::any();
    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 16,
        panel_height: 16,
        expected_frame_bytes: 4,
        max_window: 4,
        max_ack_every: 2,
        max_frame: 16,
        supports_selective_repeat: false,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: Some(0xDEAD_BEEF),
    })
    .unwrap();
    let mut inflater = NoInflater;
    let mut reorder = [];
    let mut out = [0u8; 8];

    let start = PipeStartConfig {
        flags: 0,
        req_window: 4,
        req_ack_every: 2,
        client_max_frame: 16,
        total_size: 4,
        partial: None,
    };
    let _ = rx.handle_start(start, &mut inflater, &mut out).unwrap();

    let data = [0x00, 0x81, 0x00, 1, 2, 3, 4];
    let auto = rx
        .handle_frame(&data, &mut inflater, &mut reorder, &mut out, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(auto.reply_len, 2);
    assert!(out[0] == 0x00 && out[1] == 0x82);
    assert_eq!(rx.phase(), PipeReceivePhase::Refreshing);

    let fin = rx.complete_refresh(refresh_ok, &mut out).unwrap();
    assert_eq!(fin.reply_len, 2);
    if refresh_ok {
        assert_eq!(rx.committed_etag(), None);
        assert_eq!(rx.phase(), PipeReceivePhase::Complete);
        kani::cover!(true);
    } else {
        // OD-203 R02: failed refresh invalidates prior baseline (`Updating -> Unknown`).
        assert_eq!(rx.committed_etag(), None);
        assert_eq!(rx.phase(), PipeReceivePhase::Failed);
        kani::cover!(true);
    }
    let _ = PipeRefreshMode::Full;
}

#[kani::proof]
#[kani::unwind(2)]
fn proof_pipe_receiver_drive_pipelined_start_and_data() {
    let Ok(mut rx) = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 16,
        panel_height: 16,
        expected_frame_bytes: 4,
        max_window: 4,
        max_ack_every: 2,
        max_frame: 8,
        supports_selective_repeat: true,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: Some(0x1111_2222),
    }) else {
        panic!("valid config");
    };
    let mut inflater = NoInflater;
    let mut reorder = [0u8; 4 * 8];
    let mut out = [0u8; 12];

    let cfg = crate::direct::DriveStartConfig {
        mode: 2,
        refresh: crate::direct::DirectRefreshMode::Full,
        flags: wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    let Ok(started) = rx.begin_drive_pipelined(cfg, 1, 4, 21, &mut inflater, &mut out) else {
        panic!("begin_drive_pipelined failed");
    };
    assert!(started.reply_len == 5);
    assert!(out[0] == 0x00 && out[1] == 0x85 && out[2] == 2 && out[3] == 1 && out[4] == 21);
    assert!(rx.is_drive_pipelined());
    // OD-203 R02: admitted START transitions baseline into `Updating` (`committed_etag() == None`).
    assert!(rx.committed_etag().is_none());

    let data = [0x00, 0x81, 0x00, 1, 2, 3, 4];
    let Ok(_) = rx.handle_frame(&data, &mut inflater, &mut reorder, &mut out, |_, _| {
        Ok::<(), ()>(())
    }) else {
        panic!("data frame failed");
    };
    assert!(rx.phase() == PipeReceivePhase::Receiving);
    assert!(rx.written_bytes() == 4);
    assert!(rx.committed_etag().is_none());
    kani::cover!(true);
}

#[kani::proof]
#[kani::unwind(2)]
fn proof_pipe_receiver_drive_pipelined_lifecycle_and_etag() {
    let refresh_ok: bool = kani::any();
    let new_etag: u32 = kani::any();
    kani::assume(new_etag != 0);
    // Inductive post-state of `proof_pipe_receiver_drive_pipelined_start_and_data`.
    let mut rx = PipeReceiver::kani_at_drive_pipelined_receiving(1, 4, 4, 4, 2, 5);
    let mut inflater = NoInflater;
    let mut reorder = [0u8; 4 * 8];
    let mut out = [0u8; 12];

    let mut end_frame = [0x00, 0x72, 0x00, 0, 0, 0, 0];
    end_frame[3..7].copy_from_slice(&new_etag.to_be_bytes());
    let Ok(end_res) = rx.handle_frame(&end_frame, &mut inflater, &mut reorder, &mut out, |_, _| {
        Ok::<(), ()>(())
    }) else {
        panic!("end frame failed");
    };
    assert!(end_res.reply_len == 2);
    assert!(out[0] == 0x00 && out[1] == 0x72);
    assert!(rx.phase() == PipeReceivePhase::Refreshing);
    assert!(rx.committed_etag().is_none());

    let Ok(fin) = rx.complete_refresh(refresh_ok, &mut out) else {
        panic!("complete_refresh failed");
    };
    assert!(fin.reply_len == 2);
    if refresh_ok {
        assert!(rx.committed_etag() == Some(new_etag));
        assert!(rx.phase() == PipeReceivePhase::Complete);
        kani::cover!(true);
    } else {
        // OD-203 R02: failed refresh invalidates prior baseline (`Updating -> Unknown`).
        assert!(rx.committed_etag().is_none());
        assert!(rx.phase() == PipeReceivePhase::Failed);
        kani::cover!(true);
    }
}
