#![no_main]

use libfuzzer_sys::fuzz_target;
use od_proto::inflate::BoundedZlibInflater;
use od_proto::pipe::PipeTransfer;
use od_proto::pipe_receiver::{PipeReceiver, PipeReceiverConfig};
use od_proto::sack::{acked_indexes, SackWindow};

fuzz_target!(|data: &[u8]| {
    // 1. SACK bitmask & window math.
    if data.len() >= 8 {
        let highest = data[0];
        let mask = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
        let window_base = u32::from(data[5]) + 250;
        let mut count = 0usize;
        for idx in acked_indexes(highest, mask, window_base) {
            let _ = idx;
            count += 1;
            if count > 64 {
                break;
            }
        }
        let window_limit = (data[6] % 32).max(1);
        let retry_budget = u32::from(data[7]).max(1);
        if let Ok(mut win) = SackWindow::new(window_limit, retry_budget) {
            let _ = win.apply_sack(highest, mask, (data[7] & 1) != 0);
        }
    }

    // 2. PipeReceiver state machine fed length-delimited frames.
    let cfg = PipeReceiverConfig {
        panel_width: 64,
        panel_height: 64,
        expected_frame_bytes: 512,
        max_window: 8,
        max_ack_every: 4,
        max_frame: 244,
        supports_selective_repeat: true,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0x1122_3344),
    };
    if let Ok(mut rx) = PipeReceiver::new(cfg) {
        let mut inflater = BoundedZlibInflater::new();
        let mut reorder = [0u8; 8 * 244];
        let mut reply = [0u8; 64];
        let mut cursor = data;
        let mut steps = 0usize;
        while !cursor.is_empty() && steps < 64 {
            let len = usize::from(cursor[0]).min(cursor.len() - 1);
            let frame = &cursor[1..1 + len];
            cursor = &cursor[1 + len..];
            let _ =
                rx.handle_frame::<_, ()>(frame, &mut inflater, &mut reorder, &mut reply, |_, _| {
                    Ok(())
                });
            steps += 1;
        }
    }

    // 3. PipeTransfer host-side reply handling.
    let mut tx = PipeTransfer::new();
    let _ = tx.handle_frame(data);
});
