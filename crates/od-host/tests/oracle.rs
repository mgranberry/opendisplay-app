use core::num::NonZeroU16;
use od_host::oracle::{run_stdio_oracle, OracleCase};
use od_proto::config::config_crc;
use od_proto::direct::{DirectRefreshMode, DirectTransfer, PartialStartConfig};
use od_proto::generated::wire_constants as wire;
use od_proto::lifecycle::LedFlashPattern;
use od_proto::lifecycle::{encode_lifecycle_command, LifecycleCommand};
use od_proto::pipe::{PipePartial, PipeRefreshMode, PipeStartConfig, PipeTransfer};

#[test]
fn python_stdio_differential_oracle_matches_byte_for_byte() {
    let mut out = [0u8; 64];

    let reboot_len = encode_lifecycle_command(LifecycleCommand::Reboot, &mut out).unwrap();
    let reboot_bytes = out[..reboot_len].to_vec();

    let sleep_len = encode_lifecycle_command(
        LifecycleCommand::DeepSleep {
            wake_seconds: Some(NonZeroU16::new(0x0102).unwrap()),
        },
        &mut out,
    )
    .unwrap();
    let sleep_bytes = out[..sleep_len].to_vec();

    let mut direct = DirectTransfer::new();
    let direct_len = direct.start_direct(None, &[], &mut out).unwrap();
    let direct_bytes = out[..direct_len].to_vec();

    let mut pipe = PipeTransfer::new();
    let pipe_len = pipe
        .start(
            PipeStartConfig {
                flags: wire::PIPE_FLAG_COMPRESSED as u8,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 64,
                total_size: 16,
                partial: None,
            },
            &mut out,
        )
        .unwrap();
    let pipe_bytes = out[..pipe_len].to_vec();

    let crc_input = [0x2a, 0x00, 0x01, 0xaa, 0xbb];
    let crc_bytes = config_crc(&crc_input).unwrap().to_le_bytes();

    // Additional thorough cases: compressed direct, 1bpp partial, partial Pipe, END+ETag, LED, buzzer.
    let mut direct_c = DirectTransfer::new();
    let dc_len = direct_c
        .start_direct(Some(1024), &[0x78, 0x01], &mut out)
        .unwrap();
    let dc_bytes = out[..dc_len].to_vec();
    let dc_arg = [0x00, 0x04, 0x00, 0x00, 0x78, 0x01];

    let mut direct_p = DirectTransfer::new();
    let dp_len = direct_p
        .start_partial(
            PartialStartConfig {
                flags: 0x01,
                old_etag: 0x0102_0304,
                new_etag: 0x0506_0708,
                x: 16,
                y: 32,
                w: 24,
                h: 40,
                is_1bpp: true,
            },
            &[0xaa, 0xbb],
            &mut out,
        )
        .unwrap();
    let dp_bytes = out[..dp_len].to_vec();
    let dp_arg = [
        0x01, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x00, 0x10, 0x00, 0x20, 0x00, 0x18,
        0x00, 0x28, 0xaa, 0xbb,
    ];

    let mut pipe_p = PipeTransfer::new();
    let pp_len = pipe_p
        .start(
            PipeStartConfig {
                flags: (wire::PIPE_FLAG_COMPRESSED | wire::PIPE_FLAG_PARTIAL) as u8,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 64,
                total_size: 192,
                partial: Some(PipePartial {
                    old_etag: 0x1234_5678,
                    x: 8,
                    y: 16,
                    w: 32,
                    h: 24,
                }),
            },
            &mut out,
        )
        .unwrap();
    let pp_bytes = out[..pp_len].to_vec();
    let pp_arg = [
        (wire::PIPE_FLAG_COMPRESSED | wire::PIPE_FLAG_PARTIAL) as u8,
        4,
        1,
        64,
        0,
        192,
        0,
        0,
        0,
        0x78,
        0x56,
        0x34,
        0x12,
        8,
        0,
        16,
        0,
        32,
        0,
        24,
        0,
    ];

    let mut pipe_end = PipeTransfer::new();
    pipe_end
        .start(
            PipeStartConfig {
                flags: wire::PIPE_FLAG_COMPRESSED as u8,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 64,
                total_size: 4,
                partial: None,
            },
            &mut out,
        )
        .unwrap();
    pipe_end
        .handle_frame(&[0x00, 0x80, 1, 4, 1, 64, 0, 1])
        .unwrap();
    let pe_len = pipe_end
        .encode_end(PipeRefreshMode::Partial, Some(0xdead_beef), &mut out)
        .unwrap();
    let pe_bytes = out[..pe_len].to_vec();
    let pe_arg = [2, 0xde, 0xad, 0xbe, 0xef];

    let mut direct_end = DirectTransfer::new();
    direct_end.start_direct(None, &[], &mut out).unwrap();
    direct_end.handle_frame(&[0x00, 0x70]).unwrap();
    let de_len = direct_end
        .encode_end(DirectRefreshMode::Full, Some(0x1122_3344), &mut out)
        .unwrap();
    let de_bytes = out[..de_len].to_vec();
    let de_arg = [0, 0x11, 0x22, 0x33, 0x44];

    let led_len = encode_lifecycle_command(
        LifecycleCommand::LedActivate {
            instance: 0,
            pattern: LedFlashPattern {
                mode_brightness: 0x21,
                color1: 0xa2,
                loop1_delay_count: 0x34,
                inter_loop_delay1: 0x05,
                color2: 0xb6,
                loop2_delay_count: 0x78,
                inter_loop_delay2: 0x09,
                color3: 0xca,
                loop3_delay_count: 0xbc,
                inter_loop_delay3: 0x0d,
                group_repeats: 0xee,
            },
        },
        &mut out,
    )
    .unwrap();
    let led_bytes = out[..led_len].to_vec();
    let led_arg = [
        0x00, 0x21, 0xa2, 0x34, 0x05, 0xb6, 0x78, 0x09, 0xca, 0xbc, 0x0d, 0xee, 0x00,
    ];

    let buz_len = encode_lifecycle_command(
        LifecycleCommand::Buzzer {
            instance: 0,
            outer_repeats: 3,
            patterns: &[1, 120, 4],
        },
        &mut out,
    )
    .unwrap();
    let buz_bytes = out[..buz_len].to_vec();
    let buz_arg = [0x00, 0x03, 0x01, 0x01, 0x78, 0x04];

    let pipe_arg = [wire::PIPE_FLAG_COMPRESSED as u8, 4, 1, 64, 0, 16, 0, 0, 0];
    let wake_arg = 0x0102u16.to_be_bytes();

    let cases = [
        OracleCase {
            op: "lifecycle_reboot",
            arg_bytes: &[],
            rust_bytes: &reboot_bytes,
        },
        OracleCase {
            op: "lifecycle_deep_sleep_wake",
            arg_bytes: &wake_arg,
            rust_bytes: &sleep_bytes,
        },
        OracleCase {
            op: "direct_start_uncompressed",
            arg_bytes: &[],
            rust_bytes: &direct_bytes,
        },
        OracleCase {
            op: "pipe_start_full",
            arg_bytes: &pipe_arg,
            rust_bytes: &pipe_bytes,
        },
        OracleCase {
            op: "config_crc",
            arg_bytes: &crc_input,
            rust_bytes: &crc_bytes,
        },
        OracleCase {
            op: "direct_start_compressed",
            arg_bytes: &dc_arg,
            rust_bytes: &dc_bytes,
        },
        OracleCase {
            op: "partial_start_1bpp",
            arg_bytes: &dp_arg,
            rust_bytes: &dp_bytes,
        },
        OracleCase {
            op: "pipe_start_partial",
            arg_bytes: &pp_arg,
            rust_bytes: &pp_bytes,
        },
        OracleCase {
            op: "pipe_end_etag",
            arg_bytes: &pe_arg,
            rust_bytes: &pe_bytes,
        },
        OracleCase {
            op: "direct_end_etag",
            arg_bytes: &de_arg,
            rust_bytes: &de_bytes,
        },
        OracleCase {
            op: "lifecycle_led_activate",
            arg_bytes: &led_arg,
            rust_bytes: &led_bytes,
        },
        OracleCase {
            op: "lifecycle_buzzer",
            arg_bytes: &buz_arg,
            rust_bytes: &buz_bytes,
        },
    ];

    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tools/od-oracle/oracle.py"
    );
    let comparisons = run_stdio_oracle("python3", script, &cases).unwrap();
    assert_eq!(comparisons.len(), cases.len());
    for c in comparisons {
        assert!(
            c.matched,
            "mismatch for {}: rust={} python={}",
            c.op, c.rust_hex, c.python_hex
        );
    }
}
