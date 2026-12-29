//! Pinned struct-size ceilings for core `od-proto` state machines (`P0`).
//!
//! Guards against accidental enum variant skew, unboxed scratch buffers, or
//! alignment padding regressions in `#![no_std]` embedded protocol types.

use core::mem::size_of;

use od_proto::command::Command;
use od_proto::direct_receiver::DirectReceiver;
use od_proto::inflate::BoundedZlibInflater;
use od_proto::pipe_receiver::PipeReceiver;

#[test]
fn core_proto_struct_size_ceilings() {
    assert!(
        size_of::<Command<'_>>() <= 48,
        "Command<'_> grew to {} B (ceiling 48 B)",
        size_of::<Command<'_>>()
    );
    assert!(
        size_of::<DirectReceiver>() <= 128,
        "DirectReceiver grew to {} B (ceiling 128 B)",
        size_of::<DirectReceiver>()
    );
    assert!(
        size_of::<PipeReceiver>() <= 256,
        "PipeReceiver grew to {} B (ceiling 256 B)",
        size_of::<PipeReceiver>()
    );
    assert!(
        size_of::<BoundedZlibInflater>() <= 2048,
        "BoundedZlibInflater grew to {} B (ceiling 2048 B)",
        size_of::<BoundedZlibInflater>()
    );
}
