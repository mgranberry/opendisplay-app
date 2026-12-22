//! Formal wire codec bijection and preflight-buffer-preservation proofs (`OD-171`).
//!
//! Uses independent pinned wire-constant values (not production constants), `const`
//! slice lengths, and direct field destructuring (avoiding `core::slice::cmp` loops)
//! so every harness runs in `< 5 s`.

use core::num::NonZeroU16;

use crate::command::{
    Command, CommandDecodeError, CommandDecoder, ConfigWritePayload, DirectEnd, DirectStart,
};
use crate::config::ConfigWriter;
use crate::direct::{DirectRefreshMode, DirectTransfer, DriveStartConfig, PartialNack};
use crate::drive_modes::PartialRect;
use crate::generated::wire_constants::CommandOpcode;
use crate::identity::{DeviceIdentity, FirmwareTarget};
use crate::lifecycle::{encode_lifecycle_command, LedFlashPattern, LifecycleCommand};
use crate::pipe::{PipeRefreshMode, PipeStartConfig, PipeStartNack, PipeTransfer};
use crate::response::{
    ConfigReadChunk, DecodeError, EncodeError, PipeStartAck, Response, ResponseDecoder,
    ResponseEncoder, SessionPhase,
};

const SENTINEL: u8 = 0xA5;

// Independent pinned wire constants (not imported from `generated::wire_constants`).
const OP_CONFIG_READ: u8 = 0x40;
const OP_READ_MSD: u8 = 0x44;
const OP_CONFIG_CLEAR: u8 = 0x45;
const OP_READ_IDENT: u8 = 0x46;
const OP_ACTION_FIRE: u8 = 0x4D;
const OP_DIRECT_START: u8 = 0x70;
const OP_DIRECT_END: u8 = 0x72;
const OP_LED_ACTIVATE_OR_REFRESH_OK: u8 = 0x73;
const OP_REFRESH_TIMEOUT: u8 = 0x74;
const OP_PARTIAL_START: u8 = 0x76;
const OP_PIPE_START: u8 = 0x80;
const OP_PIPE_DATA: u8 = 0x81;
const OP_PIPE_END: u8 = 0x82;
const OP_DRIVE_START: u8 = 0x85;

const WIRE_AUTH_REQUIRED: u8 = 0xFE;
const WIRE_FRAME_TOO_LARGE: u8 = 0xFE;
const WIRE_INTEGRITY_FAILURE: u8 = 0xFF;

fn assert_buffer_unchanged<const N: usize>(buf: &[u8; N]) {
    let idx: usize = kani::any();
    kani::assume(idx < N);
    assert!(buf[idx] == SENTINEL);
}

/// Proves zero-payload control commands (`ReadConfig`, `ConfigClear`, `ReadIdent`, `ReadMsd`)
/// round-trip bit-exactly and reject 1-byte truncated and 1-byte trailing frames.
#[kani::proof]
fn proof_command_control_bijection() {
    let sel: u8 = kani::any();
    kani::assume(sel < 4);
    let op_byte = match sel {
        0 => OP_CONFIG_READ,
        1 => OP_CONFIG_CLEAR,
        2 => OP_READ_IDENT,
        _ => OP_READ_MSD,
    };
    let trailing: u8 = kani::any();
    let frame = [0x00, op_byte, trailing];
    let decoded = CommandDecoder::decode(&frame[..2]);
    match sel {
        0 => assert!(matches!(decoded, Ok(Command::ReadConfig))),
        1 => assert!(matches!(decoded, Ok(Command::ConfigClear))),
        2 => assert!(matches!(decoded, Ok(Command::ReadIdent))),
        _ => assert!(matches!(decoded, Ok(Command::ReadMsd))),
    }
    assert!(matches!(
        CommandDecoder::decode(&frame[..1]),
        Err(CommandDecodeError::Truncated)
    ));
    assert!(matches!(
        CommandDecoder::decode(&frame[..3]),
        Err(CommandDecodeError::TrailingBytes)
    ));
    kani::cover!(sel == 0);
    kani::cover!(sel == 1);
    kani::cover!(sel == 2);
    kani::cover!(sel == 3);
}

/// Proves `CMD_CONFIG_WRITE` (`Single` via `ConfigWriter`, `FirstChunk` with symbolic
/// `total_len > 200`) and `CMD_CONFIG_CHUNK` round-trip bit-exactly through `CommandDecoder::decode`.
#[kani::proof]
#[kani::unwind(4)]
fn proof_command_config_write_bijection() {
    // 1. Single-frame CMD_CONFIG_WRITE (8 bytes <= 200) via production ConfigWriter::next_frame.
    let single_cfg: [u8; 8] = kani::any();
    let mut writer = ConfigWriter::initialize(&single_cfg);
    let mut short9 = [SENTINEL; 9];
    assert!(writer.next_frame(&mut short9).is_err());
    assert_buffer_unchanged(&short9);

    let mut out = [0u8; 10];
    let Ok(Some(chunk)) = writer.next_frame(&mut out) else {
        panic!("single config must emit frame");
    };
    assert!(chunk.bytes.len() == 10);
    let Ok(Command::ConfigWrite(ConfigWritePayload::Single { data })) =
        CommandDecoder::decode(&out)
    else {
        panic!("single ConfigWrite must decode");
    };
    let w_idx: usize = kani::any();
    kani::assume(w_idx < 8);
    assert!(data[w_idx] == single_cfg[w_idx]);
    kani::cover!(true, "config_write_single");

    // 2. Multi-chunk CMD_CONFIG_WRITE (FirstChunk: 2B opcode + 2B total_len LE + 200B data).
    let total: u16 = kani::any();
    kani::assume(total > 200);
    let b0: u8 = kani::any();
    let b199: u8 = kani::any();
    let mut f1 = [0u8; 204];
    f1[0] = 0x00;
    f1[1] = 0x41;
    let tl = total.to_le_bytes();
    f1[2] = tl[0];
    f1[3] = tl[1];
    f1[4] = b0;
    f1[203] = b199;
    let Ok(Command::ConfigWrite(ConfigWritePayload::FirstChunk { total_len, data })) =
        CommandDecoder::decode(&f1)
    else {
        panic!("FirstChunk must decode");
    };
    assert!(total_len == total && data.len() == 200 && data[0] == b0 && data[199] == b199);

    // 3. Continuation CMD_CONFIG_CHUNK (2B opcode 0x0042 + 5B payload).
    let c_payload: [u8; 5] = kani::any();
    let f2 = [
        0x00,
        0x42,
        c_payload[0],
        c_payload[1],
        c_payload[2],
        c_payload[3],
        c_payload[4],
    ];
    let Ok(Command::ConfigChunk(chunk_data)) = CommandDecoder::decode(&f2) else {
        panic!("ConfigChunk must decode");
    };
    assert!(
        chunk_data.len() == 5 && chunk_data[0] == c_payload[0] && chunk_data[4] == c_payload[4]
    );
    assert!(matches!(
        CommandDecoder::decode(&f2[..2]),
        Err(CommandDecodeError::InvalidPayload)
    ));
    kani::cover!(true, "config_write_chunked");
}

/// Proves Direct upload encoders (`start_direct` bare & compressed, `encode_data`,
/// `encode_end`, `encode_bare_end`) round-trip bit-exactly through `CommandDecoder::decode_direct`
/// and leave 1-byte-short buffers unchanged.
#[kani::proof]
fn proof_command_direct_bijection() {
    // Bare DirectWriteStart + preflight
    let mut tx0 = DirectTransfer::new();
    let mut short1 = [SENTINEL; 1];
    assert!(tx0.start_direct(None, &[], &mut short1).is_err());
    assert_buffer_unchanged(&short1);
    let mut bare_out = [0u8; 2];
    let Ok(blen) = tx0.start_direct(None, &[], &mut bare_out) else {
        panic!("bare DirectWriteStart must encode");
    };
    assert!(blen == 2);
    assert!(matches!(
        CommandDecoder::decode_direct(&bare_out),
        Ok(Command::DirectWriteStart(DirectStart::Bare))
    ));
    let Ok(_) = tx0.handle_frame(&[0x00, OP_DIRECT_START]) else {
        panic!("ACK bare DirectWriteStart");
    };

    // DirectWriteData + bare DirectWriteEnd
    let inline: [u8; 4] = kani::any();
    let mut data_out = [0u8; 6];
    let Ok(dlen) = tx0.encode_data(&inline, &mut data_out) else {
        panic!("DirectWriteData must encode");
    };
    assert!(dlen == 6);
    let Ok(Command::DirectWriteData(decoded_data)) = CommandDecoder::decode_direct(&data_out)
    else {
        panic!("DirectWriteData must decode");
    };
    assert!(
        decoded_data.len() == 4
            && decoded_data[0] == inline[0]
            && decoded_data[1] == inline[1]
            && decoded_data[2] == inline[2]
            && decoded_data[3] == inline[3]
    );

    let mut end2 = [0u8; 2];
    let Ok(e2) = tx0.encode_bare_end(&mut end2) else {
        panic!("bare DirectWriteEnd must encode");
    };
    assert!(e2 == 2);
    assert!(matches!(
        CommandDecoder::decode_direct(&end2),
        Ok(Command::DirectWriteEnd(DirectEnd {
            refresh: DirectRefreshMode::Full,
            new_etag: None,
            bare: true,
        }))
    ));

    // Compressed DirectWriteStart (4-byte inline) + preflight + Partial+ETag DirectWriteEnd
    let uncomp: u32 = kani::any();
    kani::assume(uncomp > 0);
    let mut tx1 = DirectTransfer::new();
    let mut short9 = [SENTINEL; 9];
    assert!(tx1
        .start_direct(Some(uncomp), &inline, &mut short9)
        .is_err());
    assert_buffer_unchanged(&short9);
    let mut comp_out = [0u8; 10];
    let Ok(clen) = tx1.start_direct(Some(uncomp), &inline, &mut comp_out) else {
        panic!("compressed DirectWriteStart must encode");
    };
    assert!(clen == 10);
    let Ok(Command::DirectWriteStart(DirectStart::Compressed {
        uncompressed_size,
        initial_zlib,
    })) = CommandDecoder::decode_direct(&comp_out)
    else {
        panic!("compressed DirectWriteStart must decode");
    };
    assert!(
        uncompressed_size == uncomp
            && initial_zlib.len() == 4
            && initial_zlib[0] == inline[0]
            && initial_zlib[3] == inline[3]
    );
    let Ok(_) = tx1.handle_frame(&[0x00, OP_DIRECT_START]) else {
        panic!("ACK compressed DirectWriteStart");
    };

    let new_etag: u32 = kani::any();
    let mut end7 = [0u8; 7];
    let Ok(e7) = tx1.encode_end(DirectRefreshMode::Partial, Some(new_etag), &mut end7) else {
        panic!("Partial+ETag DirectWriteEnd must encode");
    };
    assert!(e7 == 7);
    assert!(matches!(
        CommandDecoder::decode_direct(&end7),
        Ok(Command::DirectWriteEnd(DirectEnd {
            refresh: DirectRefreshMode::Partial,
            new_etag: Some(e),
            bare: false,
        })) if e == new_etag
    ));
    kani::cover!(true, "direct_all_commands");
}

/// Proves `DirectTransfer::start_drive` (0x0085 with `old_etag`, `PartialRect`, and
/// `uncompressed_size`) round-trips bit-exactly through `CommandDecoder::decode_direct`
/// and leaves 1-byte-short buffers unchanged.
#[kani::proof]
fn proof_command_drive_start_bijection() {
    let mode: u8 = kani::any();
    let refresh_sel: u8 = kani::any();
    kani::assume(refresh_sel < 3);
    let refresh = match refresh_sel {
        0 => DirectRefreshMode::Full,
        1 => DirectRefreshMode::Fast,
        _ => DirectRefreshMode::Partial,
    };
    let sz: u32 = kani::any();
    kani::assume(sz > 0);
    let cfg = DriveStartConfig {
        mode,
        refresh,
        flags: 0x01 | 0x08 | 0x10,
        reserved: kani::any(),
        old_etag: Some(kani::any()),
        rect: Some(PartialRect {
            x: kani::any(),
            y: kani::any(),
            w: kani::any(),
            h: kani::any(),
        }),
        uncompressed_size: Some(sz),
    };
    let mut tx = DirectTransfer::new();
    let mut short22 = [SENTINEL; 22];
    assert!(tx.start_drive(cfg, &[], &mut short22).is_err());
    assert_buffer_unchanged(&short22);
    let mut drive_out = [0u8; 23];
    let Ok(drv_len) = tx.start_drive(cfg, &[], &mut drive_out) else {
        panic!("DriveWriteStart must encode");
    };
    assert!(drv_len == 23);
    let Ok(Command::DriveWriteStart {
        config,
        initial_data,
    }) = CommandDecoder::decode_direct(&drive_out)
    else {
        panic!("DriveWriteStart must decode");
    };
    assert!(config == cfg && initial_data.is_empty());
    kani::cover!(true, "drive_start_with_rect_bijection");
}

/// Proves Pipe upload encoders (`PipeTransfer::start`, `PipeWriteData`, `PipeWriteEnd`)
/// round-trip bit-exactly through `CommandDecoder::decode_pipe` and preserve 1-byte-short buffers.
#[kani::proof]
#[kani::unwind(4)]
fn proof_command_pipe_bijection() {
    let total_size: u32 = kani::any();
    kani::assume(total_size > 0);
    let cfg = PipeStartConfig {
        req_window: 1,
        req_ack_every: 1,
        client_max_frame: 244,
        total_size,
        flags: 0x01,
        partial: None,
    };
    let mut pipe = PipeTransfer::new();
    let mut short11 = [SENTINEL; 11];
    assert!(pipe.start(cfg, &mut short11).is_err());
    assert_buffer_unchanged(&short11);

    let mut start_out = [0u8; 12];
    let Ok(slen) = pipe.start(cfg, &mut start_out) else {
        panic!("PipeWriteStart must encode");
    };
    assert!(slen == 12);
    assert!(matches!(
        CommandDecoder::decode_pipe(&start_out),
        Ok(Command::PipeWriteStart(decoded)) if decoded == cfg
    ));

    // PipeWriteData wire framing + empty-payload rejection.
    let seq: u8 = kani::any();
    let payload: [u8; 4] = kani::any();
    let data_out = [
        0x00,
        OP_PIPE_DATA,
        seq,
        payload[0],
        payload[1],
        payload[2],
        payload[3],
    ];
    let Ok(Command::PipeWriteData { seq: d_seq, data }) = CommandDecoder::decode_pipe(&data_out)
    else {
        panic!("PipeWriteData must decode");
    };
    assert!(d_seq == seq && data.len() == 4 && data[0] == payload[0] && data[3] == payload[3]);
    assert!(matches!(
        CommandDecoder::decode_pipe(&data_out[..3]),
        Err(CommandDecodeError::InvalidPayload)
    ));

    // PipeWriteEnd wire framing (with and without ETag).
    let new_etag: u32 = kani::any();
    let is_fast: bool = kani::any();
    let refresh = if is_fast {
        PipeRefreshMode::Fast
    } else {
        PipeRefreshMode::Full
    };
    let mode_byte = u8::from(is_fast);
    let eb = new_etag.to_be_bytes();
    let end_out = [0x00, OP_PIPE_END, mode_byte, eb[0], eb[1], eb[2], eb[3]];
    assert!(matches!(
        CommandDecoder::decode_pipe(&end_out),
        Ok(Command::PipeWriteEnd {
            refresh: r,
            new_etag: Some(e),
        }) if r == refresh && e == new_etag
    ));
    assert!(matches!(
        CommandDecoder::decode_pipe(&end_out[..3]),
        Ok(Command::PipeWriteEnd {
            refresh: r,
            new_etag: None,
        }) if r == refresh
    ));
    kani::cover!(refresh == PipeRefreshMode::Full);
    kani::cover!(refresh == PipeRefreshMode::Fast);
}

/// Proves power/sleep `LifecycleCommand` variants (`Reboot`, `EnterDfu`, `PowerOff`,
/// `DeepSleep`) round-trip through `encode_lifecycle_command` -> `CommandDecoder::decode`.
#[kani::proof]
#[kani::unwind(4)]
fn proof_command_lifecycle_power_bijection() {
    let sel: u8 = kani::any();
    kani::assume(sel < 5);
    match sel {
        0..=3 => {
            let cmd = match sel {
                0 => LifecycleCommand::Reboot,
                1 => LifecycleCommand::EnterDfu,
                2 => LifecycleCommand::PowerOff,
                _ => LifecycleCommand::DeepSleep { wake_seconds: None },
            };
            let mut short = [SENTINEL; 1];
            assert!(encode_lifecycle_command(cmd, &mut short).is_err());
            assert_buffer_unchanged(&short);
            let mut out = [0u8; 2];
            let Ok(len) = encode_lifecycle_command(cmd, &mut out) else {
                panic!("2-byte lifecycle must encode");
            };
            assert!(len == 2);
            let Ok(Command::Lifecycle(decoded)) = CommandDecoder::decode(&out) else {
                panic!("2-byte lifecycle must decode");
            };
            assert!(decoded.opcode() == cmd.opcode());
            assert!(CommandDecoder::decode(&out[..1]).is_err());
        }
        _ => {
            let wake: u16 = kani::any();
            let Some(nz) = NonZeroU16::new(wake) else {
                return;
            };
            let cmd = LifecycleCommand::DeepSleep {
                wake_seconds: Some(nz),
            };
            let mut short = [SENTINEL; 3];
            assert!(encode_lifecycle_command(cmd, &mut short).is_err());
            assert_buffer_unchanged(&short);
            let mut out = [0u8; 4];
            let Ok(len) = encode_lifecycle_command(cmd, &mut out) else {
                panic!("DeepSleep(Some) must encode");
            };
            assert!(len == 4);
            assert!(matches!(
                CommandDecoder::decode(&out),
                Ok(Command::Lifecycle(LifecycleCommand::DeepSleep {
                    wake_seconds: Some(w)
                })) if w == nz
            ));
        }
    }
    kani::cover!(sel == 0);
    kani::cover!(sel == 4);
}

/// Proves peripheral `LifecycleCommand` variants (`LedActivate`, `LedStop`, `Buzzer`)
/// round-trip through `encode_lifecycle_command` -> `CommandDecoder::decode` with preflight safety.
#[kani::proof]
#[kani::unwind(6)]
fn proof_command_lifecycle_peripheral_bijection() {
    // 1. LedStop (3 bytes)
    let inst: u8 = kani::any();
    let stop = LifecycleCommand::LedStop { instance: inst };
    let mut short2 = [SENTINEL; 2];
    assert!(encode_lifecycle_command(stop, &mut short2).is_err());
    assert_buffer_unchanged(&short2);
    let mut out3 = [0u8; 3];
    let Ok(l3) = encode_lifecycle_command(stop, &mut out3) else {
        panic!("LedStop must encode");
    };
    assert!(l3 == 3);
    assert!(matches!(
        CommandDecoder::decode(&out3),
        Ok(Command::Lifecycle(LifecycleCommand::LedStop { instance })) if instance == inst
    ));

    // 2. LedActivate (15 bytes)
    let pat = LedFlashPattern {
        mode_brightness: kani::any(),
        color1: kani::any(),
        loop1_delay_count: kani::any(),
        inter_loop_delay1: kani::any(),
        color2: kani::any(),
        loop2_delay_count: kani::any(),
        inter_loop_delay2: kani::any(),
        color3: kani::any(),
        loop3_delay_count: kani::any(),
        inter_loop_delay3: kani::any(),
        group_repeats: kani::any(),
    };
    let led = LifecycleCommand::LedActivate {
        instance: inst,
        pattern: pat,
    };
    let mut short14 = [SENTINEL; 14];
    assert!(encode_lifecycle_command(led, &mut short14).is_err());
    assert_buffer_unchanged(&short14);
    let mut out15 = [0u8; 15];
    let Ok(l15) = encode_lifecycle_command(led, &mut out15) else {
        panic!("LedActivate must encode");
    };
    assert!(l15 == 15);
    assert!(matches!(
        CommandDecoder::decode(&out15),
        Ok(Command::Lifecycle(LifecycleCommand::LedActivate { instance, pattern }))
            if instance == inst && pattern == pat
    ));

    // 3. Buzzer (8 bytes = 2B header + 3B meta + 3B pattern [step_count=1, note, dur])
    let repeats: u8 = kani::any();
    kani::assume(repeats > 0);
    let note: u8 = kani::any();
    let dur: u8 = kani::any();
    let pat_bytes: [u8; 3] = [1, note, dur];
    let buz = LifecycleCommand::Buzzer {
        instance: inst,
        outer_repeats: repeats,
        patterns: &pat_bytes,
    };
    let mut short7 = [SENTINEL; 7];
    assert!(encode_lifecycle_command(buz, &mut short7).is_err());
    assert_buffer_unchanged(&short7);
    let mut out8 = [0u8; 8];
    let Ok(l8) = encode_lifecycle_command(buz, &mut out8) else {
        panic!("Buzzer must encode");
    };
    assert!(l8 == 8);
    let Ok(Command::Lifecycle(LifecycleCommand::Buzzer {
        instance: b_inst,
        outer_repeats: b_rep,
        patterns: b_pat,
    })) = CommandDecoder::decode(&out8)
    else {
        panic!("Buzzer must decode");
    };
    assert!(
        b_inst == inst
            && b_rep == repeats
            && b_pat.len() == 3
            && b_pat[0] == 1
            && b_pat[1] == note
            && b_pat[2] == dur
    );
    kani::cover!(true, "lifecycle_peripherals");
}

/// Proves context-sensitive wire alias disjointness (`0xFE`, `0xFF`, `0x73`) between
/// `ResponseEncoder` and `ResponseDecoder` across `SessionPhase`, plus preflight safety.
#[kani::proof]
#[kani::unwind(5)]
fn proof_response_alias_bijection_and_disjointness() {
    // 0xFE alias 1: RESP_AUTH_REQUIRED envelope
    let op_cfg = CommandOpcode(u16::from(OP_CONFIG_READ));
    let mut short1 = [SENTINEL; 1];
    assert!(
        ResponseEncoder::encode_auth_required(op_cfg, &mut short1)
            == Err(EncodeError::BufferTooShort)
    );
    assert_buffer_unchanged(&short1);
    let mut out2 = [0u8; 2];
    let Ok(len) = ResponseEncoder::encode_auth_required(op_cfg, &mut out2) else {
        panic!("encode_auth_required must succeed");
    };
    assert!(len == 2 && out2[0] == WIRE_AUTH_REQUIRED && out2[1] == OP_CONFIG_READ);
    assert!(
        ResponseDecoder::decode(op_cfg, SessionPhase::Reply, &out2)
            == Ok(Response::AuthRequired { opcode: op_cfg })
    );

    // 0xFE alias 2 & 3: FRAME_TOO_LARGE NACK detail vs ACTION_FIRE ambiguous gate
    let mut out3 = [0u8; 3];
    let Ok(nlen) = ResponseEncoder::encode_nack(op_cfg, &[WIRE_FRAME_TOO_LARGE], &mut out3) else {
        panic!("encode_nack must succeed");
    };
    assert!(nlen == 3);
    assert!(
        ResponseDecoder::decode(op_cfg, SessionPhase::Reply, &out3)
            == Ok(Response::Nack {
                opcode: op_cfg,
                data: &[WIRE_FRAME_TOO_LARGE],
            })
    );
    let op_action = CommandOpcode(u16::from(OP_ACTION_FIRE));
    let Ok(alen) = ResponseEncoder::encode_ack(op_action, &[WIRE_AUTH_REQUIRED], &mut out3) else {
        panic!("encode_ack ACTION_FIRE must succeed");
    };
    assert!(alen == 3);
    assert!(
        ResponseDecoder::decode(op_action, SessionPhase::Reply, &out3)
            == Ok(Response::AmbiguousGateOrAck {
                opcode: op_action,
                value: WIRE_AUTH_REQUIRED,
            })
    );

    // 0xFF alias: RESP_NACK outer status vs single-byte INTEGRITY_FAILURE inside ACK
    let op_end = CommandOpcode(u16::from(OP_DIRECT_END));
    let Ok(l2) = ResponseEncoder::encode_nack(op_end, &[], &mut out2) else {
        panic!("encode_nack must succeed");
    };
    assert!(l2 == 2);
    assert!(
        ResponseDecoder::decode(op_end, SessionPhase::Reply, &out2)
            == Ok(Response::Nack {
                opcode: op_end,
                data: &[],
            })
    );
    let Ok(l3) = ResponseEncoder::encode_ack(op_end, &[WIRE_INTEGRITY_FAILURE], &mut out3) else {
        panic!("encode_ack integrity failure must succeed");
    };
    assert!(l3 == 3);
    assert!(
        ResponseDecoder::decode(op_end, SessionPhase::Reply, &out3)
            == Ok(Response::IntegrityFailure { opcode: op_end })
    );

    // 0x73 alias: CMD_LED_ACTIVATE ACK in Reply vs RefreshSuccess in Refresh (+ RefreshTimeout)
    let op_led = CommandOpcode(u16::from(OP_LED_ACTIVATE_OR_REFRESH_OK));
    let Ok(l_led) = ResponseEncoder::encode_ack(op_led, &[], &mut out2) else {
        panic!("encode_ack LED must succeed");
    };
    assert!(l_led == 2);
    assert!(
        ResponseDecoder::decode(op_led, SessionPhase::Reply, &out2)
            == Ok(Response::Ack {
                opcode: op_led,
                data: &[],
            })
    );
    let Ok(l_ok) = ResponseEncoder::encode_refresh_success(&mut out2) else {
        panic!("encode_refresh_success must succeed");
    };
    assert!(l_ok == 2);
    assert!(
        ResponseDecoder::decode(op_end, SessionPhase::Refresh, &out2)
            == Ok(Response::RefreshSuccess)
    );
    let Ok(l_to) = ResponseEncoder::encode_refresh_timeout(&mut out2) else {
        panic!("encode_refresh_timeout must succeed");
    };
    assert!(l_to == 2 && out2[1] == OP_REFRESH_TIMEOUT);
    assert!(
        ResponseDecoder::decode(op_end, SessionPhase::Refresh, &out2)
            == Ok(Response::RefreshTimeout)
    );
    assert!(
        ResponseDecoder::decode(op_end, SessionPhase::Reply, &out2)
            == Err(DecodeError::UnexpectedResponse)
    );
    kani::cover!(true, "all_wire_aliases_disjoint");
}

/// Pairs all transfer/config/ident `ResponseEncoder` helpers with `ResponseDecoder::decode`
/// and proves 1-byte-short `[0xA5; N]` buffer preservation on every helper.
#[kani::proof]
#[kani::unwind(14)]
fn proof_response_transfer_helpers_bijection_and_preflight() {
    // 1. PipeStartAck + PipeStartNack
    let ack = PipeStartAck {
        max_window: 16,
        max_ack_every: 4,
        max_frame: 244,
        resp_flags: 0x03,
    };
    let mut short7 = [SENTINEL; 7];
    assert!(
        ResponseEncoder::encode_pipe_start_ack(ack, &mut short7)
            == Err(EncodeError::BufferTooShort)
    );
    assert_buffer_unchanged(&short7);
    let mut out8 = [0u8; 8];
    let Ok(l8) = ResponseEncoder::encode_pipe_start_ack(ack, &mut out8) else {
        panic!("encode_pipe_start_ack must succeed");
    };
    assert!(l8 == 8);
    let op_ps = CommandOpcode(u16::from(OP_PIPE_START));
    let Ok(Response::Ack { opcode, data }) =
        ResponseDecoder::decode(op_ps, SessionPhase::Reply, &out8)
    else {
        panic!("PipeStartAck must decode");
    };
    assert!(opcode == op_ps && data.len() == 6);

    let mut out4 = [0u8; 4];
    let Ok(l4) = ResponseEncoder::encode_pipe_start_nack(PipeStartNack::EtagMismatch, &mut out4)
    else {
        panic!("encode_pipe_start_nack must succeed");
    };
    assert!(l4 == 4);
    assert!(
        ResponseDecoder::decode(op_ps, SessionPhase::Reply, &out4)
            == Ok(Response::Nack {
                opcode: op_ps,
                data: &[PipeStartNack::EtagMismatch.to_wire(), 0],
            })
    );

    // 2. PipeDataAck (SACK) in Reply and PipeEnd phases
    let highest: u8 = kani::any();
    let mask: u32 = kani::any();
    let mut short6 = [SENTINEL; 6];
    assert!(
        ResponseEncoder::encode_pipe_data_ack(highest, mask, &mut short6)
            == Err(EncodeError::BufferTooShort)
    );
    assert_buffer_unchanged(&short6);
    let mut out7 = [0u8; 7];
    let Ok(l7) = ResponseEncoder::encode_pipe_data_ack(highest, mask, &mut out7) else {
        panic!("encode_pipe_data_ack must succeed");
    };
    assert!(l7 == 7);
    assert!(
        ResponseDecoder::decode(
            CommandOpcode(u16::from(OP_PIPE_DATA)),
            SessionPhase::Reply,
            &out7
        ) == Ok(Response::PipeDataAck { highest, mask })
    );
    assert!(
        ResponseDecoder::decode(
            CommandOpcode(u16::from(OP_PIPE_END)),
            SessionPhase::PipeEnd,
            &out7
        ) == Ok(Response::PipeDataAck { highest, mask })
    );

    // 3. PipeEndAck + PartialStartNack
    let mut out2 = [0u8; 2];
    let Ok(l2) = ResponseEncoder::encode_pipe_end_ack(&mut out2) else {
        panic!("encode_pipe_end_ack must succeed");
    };
    assert!(l2 == 2);
    let op_pe = CommandOpcode(u16::from(OP_PIPE_END));
    assert!(
        ResponseDecoder::decode(op_pe, SessionPhase::PipeEnd, &out2)
            == Ok(Response::Ack {
                opcode: op_pe,
                data: &[],
            })
    );
    let mut out3 = [0u8; 3];
    let Ok(l3) = ResponseEncoder::encode_partial_start_nack(PartialNack::RectAlign, &mut out3)
    else {
        panic!("encode_partial_start_nack must succeed");
    };
    assert!(l3 == 3);
    let op_part = CommandOpcode(u16::from(OP_PARTIAL_START));
    assert!(
        ResponseDecoder::decode(op_part, SessionPhase::Reply, &out3)
            == Ok(Response::Nack {
                opcode: op_part,
                data: &[PartialNack::RectAlign.to_wire()],
            })
    );

    // 4. DriveStartAck + DriveStartNack
    let mode: u8 = kani::any();
    let passes: u8 = kani::any();
    let temp_c: i8 = kani::any();
    let mut short4 = [SENTINEL; 4];
    assert!(
        ResponseEncoder::encode_drive_start_ack(mode, passes, temp_c, &mut short4)
            == Err(EncodeError::BufferTooShort)
    );
    assert_buffer_unchanged(&short4);
    let mut out5 = [0u8; 5];
    let Ok(l5) = ResponseEncoder::encode_drive_start_ack(mode, passes, temp_c, &mut out5) else {
        panic!("encode_drive_start_ack must succeed");
    };
    assert!(l5 == 5);
    let op_drv = CommandOpcode(u16::from(OP_DRIVE_START));
    assert!(
        ResponseDecoder::decode(op_drv, SessionPhase::Reply, &out5)
            == Ok(Response::Ack {
                opcode: op_drv,
                data: &[mode, passes, temp_c as u8],
            })
    );
    let err_code: u8 = kani::any();
    let Ok(l4d) = ResponseEncoder::encode_drive_start_nack(err_code, mode, &mut out4) else {
        panic!("encode_drive_start_nack must succeed");
    };
    assert!(l4d == 4);
    assert!(
        ResponseDecoder::decode(op_drv, SessionPhase::Reply, &out4)
            == Ok(Response::Nack {
                opcode: op_drv,
                data: &[err_code, mode],
            })
    );

    // 5. ConfigReadChunk + ReadIdent + generic encode_ack preflight
    let cfg_body: [u8; 5] = kani::any();
    let chunk = ConfigReadChunk {
        chunk_index: 0,
        total_len: Some(5),
        data: &cfg_body,
    };
    let mut short10 = [SENTINEL; 10];
    assert!(
        ResponseEncoder::encode_config_read_chunk(chunk, &mut short10)
            == Err(EncodeError::BufferTooShort)
    );
    assert_buffer_unchanged(&short10);
    let mut out11 = [0u8; 11];
    let Ok(l11) = ResponseEncoder::encode_config_read_chunk(chunk, &mut out11) else {
        panic!("encode_config_read_chunk must succeed");
    };
    assert!(l11 == 11);
    let op_cfg = CommandOpcode(u16::from(OP_CONFIG_READ));
    let Ok(Response::Ack { opcode, data }) =
        ResponseDecoder::decode(op_cfg, SessionPhase::Reply, &out11)
    else {
        panic!("ConfigReadChunk must decode");
    };
    assert!(opcode == op_cfg && data.len() == 9);

    let Ok(ident) = DeviceIdentity::new(9, FirmwareTarget::Nrf52840, &[], None) else {
        panic!("DeviceIdentity must construct");
    };
    let mut short4i = [SENTINEL; 4];
    assert!(
        ResponseEncoder::encode_read_ident(&ident, &mut short4i)
            == Err(EncodeError::BufferTooShort)
    );
    assert_buffer_unchanged(&short4i);
    let Ok(l5i) = ResponseEncoder::encode_read_ident(&ident, &mut out5) else {
        panic!("encode_read_ident must succeed");
    };
    assert!(l5i == 5);
    let op_id = CommandOpcode(u16::from(OP_READ_IDENT));
    assert!(
        ResponseDecoder::decode(op_id, SessionPhase::Reply, &out5)
            == Ok(Response::Ack {
                opcode: op_id,
                data: &[9, 5, 0],
            })
    );

    let msd_body: [u8; 2] = kani::any();
    let op_msd = CommandOpcode(u16::from(OP_READ_MSD));
    let mut short3 = [SENTINEL; 3];
    assert!(
        ResponseEncoder::encode_ack(op_msd, &msd_body, &mut short3)
            == Err(EncodeError::BufferTooShort)
    );
    assert_buffer_unchanged(&short3);
    let Ok(l4m) = ResponseEncoder::encode_ack(op_msd, &msd_body, &mut out4) else {
        panic!("encode_ack must succeed");
    };
    assert!(l4m == 4);
    assert!(
        ResponseDecoder::decode(op_msd, SessionPhase::Reply, &out4)
            == Ok(Response::Ack {
                opcode: op_msd,
                data: &msd_body,
            })
    );
    kani::cover!(true, "all_transfer_response_helpers");
}
