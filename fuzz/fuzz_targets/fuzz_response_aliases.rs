#![no_main]

use libfuzzer_sys::fuzz_target;
use od_proto::command::CommandDecoder;
use od_proto::config::decode_config_clear_reply;
use od_proto::crypto::classify_sec2_d2h_frame;
use od_proto::generated::wire_constants::{self as wire, CommandOpcode};
use od_proto::lifecycle::{decode_lifecycle_command, decode_lifecycle_reply, LifecycleCommand};
use od_proto::response::{ResponseDecoder, SessionPhase};

const ALL_PHASES: [SessionPhase; 6] = [
    SessionPhase::Reply,
    SessionPhase::AuthChallenge,
    SessionPhase::AuthProof,
    SessionPhase::Refresh,
    SessionPhase::FinalDirectData,
    SessionPhase::PipeEnd,
];

const KEY_OPCODES: [u16; 16] = [
    wire::CMD_CONFIG_READ as u16,
    wire::CMD_CONFIG_WRITE as u16,
    wire::CMD_CONFIG_CLEAR as u16,
    wire::CMD_READ_IDENT as u16,
    wire::CMD_READ_MSD as u16,
    wire::CMD_AUTHENTICATE as u16,
    wire::CMD_DIRECT_WRITE_START as u16,
    wire::CMD_DIRECT_WRITE_DATA as u16,
    wire::CMD_DIRECT_WRITE_END as u16,
    wire::CMD_LED_ACTIVATE as u16,
    wire::CMD_PARTIAL_WRITE_START as u16,
    wire::CMD_DRIVE_WRITE_START as u16,
    wire::CMD_PIPE_WRITE_START as u16,
    wire::CMD_PIPE_WRITE_DATA as u16,
    wire::CMD_PIPE_WRITE_END as u16,
    wire::CMD_ACTION_FIRE as u16,
];

fuzz_target!(|data: &[u8]| {
    // 1. Decode as an untrusted H->D command frame.
    let _ = CommandDecoder::decode(data);
    let _ = CommandDecoder::decode_direct(data);
    let _ = CommandDecoder::decode_pipe(data);
    let _ = decode_lifecycle_command(data);

    // 2. Decode as an untrusted D->H notification across all phases and key opcodes
    //    (specifically exercising 0xFE, 0xFF, 0x73, 0x72, 0x81, 0x82, 0x50 aliases).
    let _ = classify_sec2_d2h_frame(data);
    let _ = decode_config_clear_reply(data);

    for &phase in &ALL_PHASES {
        for &opcode in &KEY_OPCODES {
            let _ = ResponseDecoder::decode(CommandOpcode(opcode), phase, data);
        }
    }

    if let Some((&first, rest)) = data.split_first() {
        let opcode = CommandOpcode(u16::from(first));
        let phase = ALL_PHASES[usize::from(first) % ALL_PHASES.len()];
        let _ = ResponseDecoder::decode(opcode, phase, rest);
        let _ = decode_lifecycle_reply(LifecycleCommand::Reboot, rest);
    }
});
