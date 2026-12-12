use od_host::oracle::{run_stdio_oracle, OracleCase};
use od_proto::config::config_crc;
use od_proto::direct::DirectTransfer;
use od_proto::generated::wire_constants as wire;
use od_proto::lifecycle::{encode_lifecycle_command, LifecycleCommand};
use od_proto::pipe::{PipeStartConfig, PipeTransfer};

#[test]
fn python_stdio_differential_oracle_matches_byte_for_byte() {
    let mut out = [0u8; 64];

    let reboot_len = encode_lifecycle_command(LifecycleCommand::Reboot, &mut out).unwrap();
    let reboot_bytes = out[..reboot_len].to_vec();

    let sleep_len = encode_lifecycle_command(
        LifecycleCommand::DeepSleep {
            wake_seconds: Some(0x0102_0304),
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

    let pipe_arg = [wire::PIPE_FLAG_COMPRESSED as u8, 4, 1, 64, 0, 16, 0, 0, 0];
    let wake_arg = 0x0102_0304u32.to_le_bytes();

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
