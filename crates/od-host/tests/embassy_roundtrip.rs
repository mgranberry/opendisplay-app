#[path = "../../od-device/src/demo_roundtrip.rs"]
mod display;

#[test]
fn embedded_direct_round_trip_reconstructs_the_raster() {
    let result = display::run();
    assert!(result.matches);
    assert_eq!(result.first, [0x55, 0, 0xff, 0x80, 0x55, 0]);
    assert_eq!(result.second, result.first);
    assert_eq!(result.rendered.len(), 27);
}
