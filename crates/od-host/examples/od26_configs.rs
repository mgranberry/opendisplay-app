//! Regenerates OD-26's minimal, synthetic display configs.
use od_proto::config::FlexBuilder;
use od_proto::generated::tlv_schema::{DisplayConfig, DisplayMode};

fn main() {
    for (name, width, height, scheme, split) in [
        ("mono_odd", 9, 3, 0, 0),
        ("bwr_odd", 9, 3, 1, 0),
        ("spectra_odd_width", 9, 3, 4, 0),
        ("spectra_split", 16, 3, 4, 1),
    ] {
        let mut display = DisplayConfig::zeroed();
        display.set_pixel_width(width);
        display.set_pixel_height(height);
        display.set_color_scheme(scheme);
        display.set_frame_split(split);
        // DisplayMode fields are instance, mode, name[12], scheme, passes.
        // Offsets are pinned by the upstream DisplayMode schema.
        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[1] = 1;
        mode_bytes[14] = 0xff;
        mode_bytes[15] = 1;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();
        let mut output = [0; 256];
        let mut builder = FlexBuilder::new(&mut output).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        let config = builder.finish().unwrap();
        std::fs::write(format!("crates/od-host/fixtures/od26/{name}.bin"), config).unwrap();
    }
}
