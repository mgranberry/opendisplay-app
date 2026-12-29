//! Pinned struct-size ceilings for core `od-device` state machines (`P0`).
//!
//! Guards against accidental struct bloat, alignment padding regressions, or
//! missed-NRVO-prone growth in embedded firmware owners.

use core::mem::size_of;

use od_device::display_types::{DeviceReply, DisplayConfiguration};
use od_device::security::connection::ConnectionSecurity;
use od_device::security::sec2_dispatch::Sec2SessionDispatcher;
#[cfg(feature = "sec2-ecdh")]
use od_device::security::sec2_live::LiveSec2Session;
use od_device::{DeviceCore, SharedDevice};

#[test]
fn core_device_struct_size_ceilings() {
    assert!(
        size_of::<DisplayConfiguration>() <= 16,
        "DisplayConfiguration grew to {} B (ceiling 16 B)",
        size_of::<DisplayConfiguration>()
    );
    #[cfg(target_pointer_width = "64")]
    assert!(
        size_of::<DeviceReply>() <= 56,
        "DeviceReply grew to {} B (ceiling 56 B)",
        size_of::<DeviceReply>()
    );
    #[cfg(target_pointer_width = "32")]
    assert!(
        size_of::<DeviceReply>() <= 44,
        "DeviceReply grew to {} B (ceiling 44 B)",
        size_of::<DeviceReply>()
    );
    #[cfg(not(feature = "sec2-ecdh"))]
    assert!(
        size_of::<ConnectionSecurity>() <= 256,
        "ConnectionSecurity grew to {} B (ceiling 256 B)",
        size_of::<ConnectionSecurity>()
    );
    #[cfg(feature = "sec2-ecdh")]
    assert!(
        size_of::<ConnectionSecurity>() <= 640,
        "ConnectionSecurity (sec2-ecdh) grew to {} B (ceiling 640 B)",
        size_of::<ConnectionSecurity>()
    );
    assert!(
        size_of::<Sec2SessionDispatcher>() <= 1024,
        "Sec2SessionDispatcher grew to {} B (ceiling 1024 B)",
        size_of::<Sec2SessionDispatcher>()
    );
    #[cfg(feature = "sec2-ecdh")]
    assert!(
        size_of::<LiveSec2Session>() <= 1152,
        "LiveSec2Session grew to {} B (ceiling 1152 B)",
        size_of::<LiveSec2Session>()
    );
    assert!(
        size_of::<DeviceCore<1024>>() <= 2560,
        "DeviceCore<1024> grew to {} B (ceiling 2560 B)",
        size_of::<DeviceCore<1024>>()
    );
    assert!(
        size_of::<SharedDevice<1024>>() <= 2624,
        "SharedDevice<1024> grew to {} B (ceiling 2624 B)",
        size_of::<SharedDevice<1024>>()
    );
}
