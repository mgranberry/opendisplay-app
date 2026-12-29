use super::*;
use od_proto::generated::wire_constants as wire;

struct CountingSink {
    begins: usize,
    refreshes: usize,
    bytes_written: usize,
    modes: [Option<RefreshMode>; 8],
}

impl CountingSink {
    const fn new() -> Self {
        Self {
            begins: 0,
            refreshes: 0,
            bytes_written: 0,
            modes: [None; 8],
        }
    }
}

impl DisplaySink for CountingSink {
    type Error = ();

    async fn begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        _partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        self.begins += 1;
        Ok(())
    }

    async fn write_chunk(&mut self, _offset: usize, packed: &[u8]) -> Result<(), Self::Error> {
        self.bytes_written += packed.len();
        Ok(())
    }

    async fn refresh(&mut self, mode: RefreshMode) -> Result<(), Self::Error> {
        if self.refreshes < self.modes.len() {
            self.modes[self.refreshes] = Some(mode);
        }
        self.refreshes += 1;
        Ok(())
    }

    async fn abort(&mut self) {}
}

#[test]
fn ring_stepper_matches_exact_isqrt_across_scanline() {
    for &cy in &[0i32, 17, 137, 240] {
        let mut stepper = RingStepper::new(313, cy);
        for x in 0..800i32 {
            let (dx, r) = stepper.step();
            assert_eq!(dx, x - 313);
            let expected = isqrt_u32(((x - 313) * (x - 313) + cy * cy) as u32);
            assert_eq!(r, expected, "mismatch at x={x}, dy={cy}");
        }
    }
}

#[test]
fn demoscene_pixels_render_and_animate_between_phases() {
    let info = BootScreenInfo {
        name: "OD-nRF52",
        mac: [0xDF, 0xB0, 0x9C, 0xDF, 0x9D, 0x48],
        board: "en04",
        target: "nRF52840",
        fw_version: "3.0",
        battery_mv: 4100,
        temperature_half_c: 53,
        usb_powered: true,
        charging: false,
        animate_frames: 2,
        boot_key: Some([
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
            0xEE, 0xFF,
        ]),
        tag_type: 0,
        manufacturer_id: 0,
    };
    let lines = FormattedLines::from_info(&info, 800, 480);
    let mut r0 = [Color::White; 800];
    let mut r1 = [Color::White; 800];
    let mut r2 = [Color::White; 800];
    let mut black_p0 = 0usize;
    let mut diff_p0_p1 = 0usize;
    let mut diff_p1_p2 = 0usize;
    for y in (0..480u16).step_by(4) {
        render_semantic_row(&mut r0, y, 800, 480, &lines, 0, false, PaletteTier::Mono);
        render_semantic_row(&mut r1, y, 800, 480, &lines, 1, false, PaletteTier::Mono);
        render_semantic_row(&mut r2, y, 800, 480, &lines, 2, true, PaletteTier::Mono);
        for x in (0..800usize).step_by(4) {
            let p0 = r0[x] != Color::White;
            let p1 = r1[x] != Color::White;
            let p2 = r2[x] != Color::White;
            if p0 {
                black_p0 += 1;
            }
            if p0 != p1 {
                diff_p0_p1 += 1;
            }
            if p1 != p2 {
                diff_p1_p2 += 1;
            }
        }
    }
    assert!(black_p0 > 1000, "boot screen should draw substantial ink");
    assert!(
        diff_p0_p1 > 200,
        "moiré and rolling sphere should animate between frame 0 and 1"
    );
    assert!(
        diff_p1_p2 > 200,
        "card reveal and phase 2 should differ cleanly from phase 1"
    );
}

fn block_on_ready<F: core::future::Future>(fut: F) -> F::Output {
    use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    const VTABLE: RawWakerVTable =
        RawWakerVTable::new(|p| RawWaker::new(p, &VTABLE), |_| {}, |_| {}, |_| {});
    let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = core::pin::pin!(fut);
    for _ in 0..10_000 {
        if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
    }
    panic!("CountingSink future did not complete within 10,000 polls");
}

#[test]
fn render_boot_screen_with_scratch_matches_streaming_bytes_and_modes() {
    let info = BootScreenInfo {
        name: "OD-nRF52",
        mac: [0xDF, 0xB0, 0x9C, 0xDF, 0x9D, 0x48],
        board: "en04",
        target: "nRF52840",
        fw_version: "3.0",
        battery_mv: 4100,
        temperature_half_c: 53,
        usb_powered: true,
        charging: false,
        animate_frames: 2,
        boot_key: Some([
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
            0xEE, 0xFF,
        ]),
        tag_type: 0,
        manufacturer_id: 0,
    };
    let display = DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };
    let mut scratch = [0u8; 96_000];
    let mut sink = CountingSink::new();
    block_on_ready(render_boot_screen_with_scratch(
        &mut sink,
        display,
        &info,
        &mut scratch,
    ))
    .unwrap();
    assert_eq!(sink.begins, 3);
    assert_eq!(sink.refreshes, 3);
    assert_eq!(sink.modes[0], Some(RefreshMode::Full));
    assert_eq!(sink.modes[1], Some(RefreshMode::Partial));
    assert_eq!(sink.modes[2], Some(RefreshMode::Partial));
    assert_eq!(sink.bytes_written, 48_000 + 2 * 96_000);
}

#[test]
fn render_boot_screen_emits_full_then_two_partial_planes() {
    let info = BootScreenInfo {
        name: "OD-nRF52",
        mac: [0xDF, 0xB0, 0x9C, 0xDF, 0x9D, 0x48],
        board: "en04",
        target: "nRF52840",
        fw_version: "3.0",
        battery_mv: 4100,
        temperature_half_c: 53,
        usb_powered: true,
        charging: false,
        animate_frames: 2,
        boot_key: Some([
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
            0xEE, 0xFF,
        ]),
        tag_type: 0,
        manufacturer_id: 0,
    };
    let display = DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };
    let mut sink = CountingSink::new();
    block_on_ready(render_boot_screen(&mut sink, display, &info)).unwrap();
    // 1 full (48,000 B) + 2 partial x 2 planes (2 * 96,000 B) = 240,000 B
    assert_eq!(sink.begins, 3);
    assert_eq!(sink.refreshes, 3);
    assert_eq!(sink.modes[0], Some(RefreshMode::Full));
    assert_eq!(sink.modes[1], Some(RefreshMode::Partial));
    assert_eq!(sink.modes[2], Some(RefreshMode::Partial));
    assert_eq!(sink.bytes_written, 48_000 + 2 * 96_000);
}

#[test]
fn render_boot_screen_emits_two_distinct_gray4_planes() {
    let pixels = [Color::White, Color::Gray, Color::Yellow, Color::Black];
    let mut p0 = [0u8; 1];
    let mut p1 = [0u8; 1];
    pack_semantic_row(ColorScheme::Gray4Bpp2, 0, 0, &pixels, &mut p0);
    pack_semantic_row(ColorScheme::Gray4Bpp2, 1, 0, &pixels, &mut p1);
    // Canonical Gray4Bpp2 (GRAY4_DEFAULT_CODE_MAP = [3, 1, 2, 0]):
    // White=idx 3 -> code 0b00 (p0=0, p1=0), Gray=idx 1 -> code 0b01 (p0=1, p1=0),
    // Yellow=idx 2 -> code 0b10 (p0=0, p1=1), Black=idx 0 -> code 0b11 (p0=1, p1=1).
    assert_eq!(p0[0] & 0xF0, 0b0101_0000);
    assert_eq!(p1[0] & 0xF0, 0b0011_0000);

    let info = BootScreenInfo {
        name: "OD-G4",
        mac: [0x11, 0x22, 0x33, 0x44, 0x55, 0x66],
        board: "en04",
        target: "nRF52840",
        fw_version: "3.0",
        battery_mv: 4150,
        temperature_half_c: 48,
        usb_powered: false,
        charging: false,
        animate_frames: 2,
        boot_key: None,
        tag_type: 0,
        manufacturer_id: 0,
    };
    let display = DisplayConfiguration {
        width: 128,
        height: 64,
        color_scheme: wire::ColorScheme::Gray4 as u8,
        supports_partial: true,
    };
    let mut sink = CountingSink::new();
    block_on_ready(render_boot_screen(&mut sink, display, &info)).unwrap();
    let plane_len = (128 / 8) * 64;
    assert_eq!(sink.begins, 1);
    assert_eq!(sink.refreshes, 1);
    assert_eq!(sink.modes[0], Some(RefreshMode::Full));
    assert_eq!(sink.bytes_written, plane_len * 2);
}

#[test]
fn render_boot_screen_emits_full_4bpp_spectra6_frame() {
    let info = BootScreenInfo {
        name: "OD-S6",
        mac: [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF],
        board: "spectra6",
        target: "nRF52840",
        fw_version: "3.0",
        battery_mv: 4150,
        temperature_half_c: 48,
        usb_powered: false,
        charging: false,
        animate_frames: 2,
        boot_key: None,
        tag_type: 0,
        manufacturer_id: 0,
    };
    let display = DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Bwgbry as u8,
        supports_partial: false,
    };
    let mut sink = CountingSink::new();
    block_on_ready(render_boot_screen(&mut sink, display, &info)).unwrap();
    // 800x480 @ 4bpp = 192,000 B in a single Full refresh.
    assert_eq!(sink.begins, 1);
    assert_eq!(sink.refreshes, 1);
    assert_eq!(sink.modes[0], Some(RefreshMode::Full));
    assert_eq!(sink.bytes_written, 192_000);
}

#[test]
fn boot_qr_url_and_setup_url_match_security_v2_vectors() {
    let mut buf = [0u8; 96];
    // SECURITY_V2.md §7.8.1 normative vectors U1–U4.
    assert_eq!(
        format_setup_qr_url(
            1,
            [0, 0, 0, 0x1A, 0x2B, 0x3C],
            3,
            "3.0.0",
            16,
            10,
            2,
            &mut buf
        ),
        "https://opendisplay.org/l/?f=1&k=1&i=1A2B3C&t=3&v=3.0.0&b=16&d=10&p=2"
    );
    assert_eq!(
        format_setup_qr_url(
            2,
            [0, 0, 0, 0x00, 0xAB, 0xCD],
            1,
            "3.0.0",
            0,
            0,
            0,
            &mut buf
        ),
        "https://opendisplay.org/l/?f=1&k=2&i=00ABCD&t=1&v=3.0.0"
    );
    assert_eq!(
        format_setup_qr_url(
            2,
            [0, 0, 0, 0xFF, 0xFF, 0xFF],
            99,
            "255.255.255",
            9999,
            9999,
            9999,
            &mut buf
        ),
        "https://opendisplay.org/l/?f=1&k=2&i=FFFFFF&t=99&v=255.255.255&b=9999&d=9999&p=9999"
    );
    assert_eq!(
        format_setup_qr_url(
            1,
            [0, 0, 0, 0x00, 0x00, 0x01],
            5,
            "3.1.12",
            10000,
            0,
            7,
            &mut buf
        ),
        "https://opendisplay.org/l/?f=1&k=1&i=000001&t=5&v=3.1.12&p=7"
    );

    // Normal 23-byte `/l/` base64url payload is always 27 + 31 = 58 bytes and encodes into a QR matrix.
    let key = [
        0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x10, 0x32, 0x54, 0x76, 0x98, 0xBA, 0xDC,
        0xFE,
    ];
    let url = format_boot_qr_url(
        [0x16, 0x63, 0x93, 0xF6, 0x8F, 0xA5],
        0,
        0,
        Some(key),
        &mut buf,
    );
    assert_eq!(url.len(), 27 + 31);
    assert!(url.starts_with("https://opendisplay.org/l/?"));
    assert!(!url.contains('='));
    let qr = BootQrMatrix::encode(url).expect("QR v1..v6 must encode 58-byte /l/ URL");
    assert!(qr.size >= 29 && qr.size <= 41);

    let mut hex = [0u8; 32];
    assert_eq!(
        format_boot_key_hex(&key, &mut hex),
        "0123456789ABCDEF1032547698BADCFE"
    );
}

struct HashingSink {
    hash: u64,
    bytes: usize,
    begins: usize,
    refreshes: usize,
}

impl HashingSink {
    const fn new() -> Self {
        Self {
            hash: 0xcbf29ce484222325,
            bytes: 0,
            begins: 0,
            refreshes: 0,
        }
    }

    fn feed(&mut self, data: &[u8]) {
        for &b in data {
            self.hash ^= u64::from(b);
            self.hash = self.hash.wrapping_mul(0x100000001b3);
        }
    }
}

impl DisplaySink for HashingSink {
    type Error = ();

    async fn begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        self.begins += 1;
        self.feed(&[0xA1, u8::from(partial_rect.is_some())]);
        Ok(())
    }

    async fn write_chunk(&mut self, offset: usize, packed: &[u8]) -> Result<(), Self::Error> {
        self.bytes += packed.len();
        self.feed(&(offset as u32).to_le_bytes());
        self.feed(packed);
        Ok(())
    }

    async fn refresh(&mut self, mode: RefreshMode) -> Result<(), Self::Error> {
        self.refreshes += 1;
        self.feed(&[0xB2, mode as u8]);
        Ok(())
    }

    async fn abort(&mut self) {}
}

#[test]
fn golden_boot_screen_bytes_across_all_eight_schemes() {
    let info_static = BootScreenInfo {
        name: "OD-GOLD",
        mac: [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC],
        board: "en04",
        target: "nRF52840",
        fw_version: "3.0",
        battery_mv: 4120,
        temperature_half_c: 47,
        usb_powered: true,
        charging: false,
        animate_frames: 0,
        boot_key: Some([
            0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87, 0x98, 0xA9, 0xBA, 0xCB, 0xDC, 0xED,
            0xFE, 0x0F,
        ]),
        tag_type: 1,
        manufacturer_id: 2,
    };
    let cases: &[(wire::ColorScheme, u16, u16, usize, u64)] = &[
        (wire::ColorScheme::Mono, 128, 64, 1024, 0xdad268a8ae23ed59),
        (wire::ColorScheme::Mono, 133, 41, 697, 0x7f85a64e2dd8e882),
        (wire::ColorScheme::Bwr, 128, 64, 2048, 0xa64593cebdd7878d),
        (wire::ColorScheme::Bwr, 133, 41, 1394, 0xa71cfd5e90443658),
        (wire::ColorScheme::Bwy, 128, 64, 2048, 0x48a7841376e53d6b),
        (wire::ColorScheme::Bwy, 133, 41, 1394, 0x64cbb26f707bc077),
        (wire::ColorScheme::Bwry, 128, 64, 2048, 0x751c170d5d721757),
        (wire::ColorScheme::Bwry, 133, 41, 1394, 0x03cf2f9aff310a92),
        (wire::ColorScheme::Bwgbry, 128, 64, 4096, 0x9c5d9dcccebd5fc3),
        (wire::ColorScheme::Bwgbry, 133, 41, 2747, 0xdf99f4b9b9e611ab),
        (wire::ColorScheme::Gray4, 128, 64, 2048, 0x851def0d9d2b685e),
        (wire::ColorScheme::Gray4, 133, 41, 1394, 0xfed95fe9acc82587),
        (wire::ColorScheme::Gray16, 128, 64, 4096, 0xa9445e95e0a38834),
        (wire::ColorScheme::Gray16, 133, 41, 2747, 0x6838abcb40d4a442),
        (
            wire::ColorScheme::SevenColor,
            128,
            64,
            4096,
            0xb6e94529c3ec453f,
        ),
        (
            wire::ColorScheme::SevenColor,
            133,
            41,
            2747,
            0xdded5a4e71cc65e0,
        ),
    ];
    for &(scheme, w, h, expected_bytes, expected_hash) in cases {
        let display = DisplayConfiguration {
            width: w,
            height: h,
            color_scheme: scheme as u8,
            supports_partial: false,
        };
        let mut sink = HashingSink::new();
        block_on_ready(render_boot_screen(&mut sink, display, &info_static)).unwrap();
        assert_eq!(
            sink.bytes, expected_bytes,
            "byte count mismatch for {scheme:?} {w}x{h}"
        );
        assert_eq!(
            sink.hash, expected_hash,
            "golden byte hash mismatch for {scheme:?} {w}x{h}"
        );
    }
    let mut info_anim = info_static;
    info_anim.animate_frames = 2;
    let display = DisplayConfiguration {
        width: 128,
        height: 64,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };
    let mut sink = HashingSink::new();
    block_on_ready(render_boot_screen(&mut sink, display, &info_anim)).unwrap();
    assert_eq!(sink.bytes, 5120);
    assert_eq!(sink.hash, 0xd848d8665cbad46d);
}

#[test]
fn timed_boot_sink_records_temperature_and_stage_durations() {
    extern crate std;
    use core::sync::atomic::{AtomicU64, Ordering};

    static CLOCK_US: AtomicU64 = AtomicU64::new(1_000);
    fn fake_clock() -> u64 {
        CLOCK_US.load(Ordering::Relaxed)
    }

    struct ClockAdvancingSink {
        last_temp: i8,
        last_mode: Option<u8>,
        keep_awake: bool,
        aborted: bool,
    }

    impl DisplaySink for ClockAdvancingSink {
        type Error = ();

        fn set_temperature_c(&mut self, temp_c: i8) {
            self.last_temp = temp_c;
        }

        fn select_drive_mode(&mut self, mode: Option<u8>) {
            self.last_mode = mode;
        }

        fn set_keep_awake(&mut self, keep_awake: bool) {
            self.keep_awake = keep_awake;
        }

        async fn begin_frame(
            &mut self,
            _display: DisplayConfiguration,
            _partial_rect: Option<PartialRect>,
        ) -> Result<(), ()> {
            CLOCK_US.fetch_add(10_000, Ordering::Relaxed);
            Ok(())
        }

        async fn write_chunk(&mut self, _offset: usize, _packed: &[u8]) -> Result<(), ()> {
            CLOCK_US.fetch_add(2_000, Ordering::Relaxed);
            Ok(())
        }

        async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), ()> {
            CLOCK_US.fetch_add(50_000, Ordering::Relaxed);
            Ok(())
        }

        async fn abort(&mut self) {
            self.aborted = true;
        }
    }

    let mut inner = ClockAdvancingSink {
        last_temp: 0,
        last_mode: None,
        keep_awake: false,
        aborted: false,
    };
    let display = DisplayConfiguration {
        width: 64,
        height: 32,
        color_scheme: od_proto::generated::wire_constants::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let info = BootScreenInfo {
        name: "OD-TEST",
        mac: [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF],
        board: "test",
        target: "host",
        fw_version: "1.0",
        battery_mv: 4100,
        temperature_half_c: 44,
        usb_powered: true,
        charging: false,
        animate_frames: 0,
        boot_key: None,
        tag_type: 0,
        manufacturer_id: 0,
    };

    let report = block_on_ready(render_timed_boot_screen(
        &mut inner, display, &info, 22, fake_clock,
    ));
    assert!(report.ok);
    assert_eq!(inner.last_temp, 22);
    assert_eq!(report.timings.init_us, 10_000);
    assert!(report.timings.spi_us >= 2_000);
    assert_eq!(report.timings.refresh_us, 50_000);
    assert_eq!(
        report.total_us,
        report.timings.init_us + report.timings.spi_us + report.timings.refresh_us
    );
    assert_eq!(report.cpu_us, 0);
    let formatted = std::format!("{report}");
    assert!(formatted.contains("boot_screen ok=true"));
    assert!(formatted.contains("init=10ms refresh=50ms"));
}

#[test]
fn guarded_timed_boot_screen_skips_low_battery_and_resets_refresh_guard() {
    extern crate std;
    use crate::power::BoardTelemetry;
    use core::sync::atomic::{AtomicU64, Ordering};

    static CLOCK_US: AtomicU64 = AtomicU64::new(0);
    fn fake_clock() -> u64 {
        CLOCK_US.fetch_add(1_000, Ordering::Relaxed)
    }

    let display = DisplayConfiguration {
        width: 128,
        height: 64,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let info = BootScreenInfo {
        name: "OD-TEST",
        mac: [1, 2, 3, 4, 5, 6],
        board: "test",
        target: "Host",
        fw_version: "3.0",
        battery_mv: 3100,
        temperature_half_c: 46,
        usb_powered: false,
        charging: false,
        animate_frames: 0,
        boot_key: None,
        tag_type: 0,
        manufacturer_id: 0,
    };

    // 1. Low battery off USB skips without touching the sink or leaving refresh active.
    let telemetry = BoardTelemetry::new();
    telemetry.update_power_direct_mv(3100, false);
    let mut sink = CountingSink::new();
    let skipped = block_on_ready(run_guarded_timed_boot_screen(
        &mut sink, &telemetry, display, &info, fake_clock,
    ));
    assert_eq!(
        skipped,
        BootScreenOutcome::SkippedLowBattery {
            battery_mv: 3100,
            usb_powered: false,
        }
    );
    assert_eq!(sink.begins, 0);
    assert!(!telemetry.is_epd_refresh_active());
    assert!(
        std::format!("{skipped}").contains("boot_screen skipped: low battery (3100mV, usb=false)")
    );

    // 2. Healthy battery renders through TimedBootSink and clears refresh active on return.
    telemetry.update_power_direct_mv(4000, false);
    telemetry.update_temperature_half_c(46);
    let healthy_info = BootScreenInfo {
        battery_mv: 4000,
        ..info
    };
    let rendered = block_on_ready(run_guarded_timed_boot_screen(
        &mut sink,
        &telemetry,
        display,
        &healthy_info,
        fake_clock,
    ));
    match rendered {
        BootScreenOutcome::Rendered(report) => {
            assert!(report.ok);
            assert!(std::format!("{rendered}").contains("boot_screen ok=true"));
        }
        other => panic!("expected Rendered, got {other:?}"),
    }
    assert_eq!(sink.begins, 1);
    assert_eq!(sink.refreshes, 1);
    assert!(!telemetry.is_epd_refresh_active());

    // 3. Dropping the future mid-render unconditionally clears `epd_refresh_active`.
    struct PendingOnBeginSink;
    impl DisplaySink for PendingOnBeginSink {
        type Error = ();
        async fn begin_frame(
            &mut self,
            _display: DisplayConfiguration,
            _partial_rect: Option<crate::display_types::PartialRect>,
        ) -> Result<(), ()> {
            core::future::pending().await
        }
        async fn write_chunk(&mut self, _offset: usize, _data: &[u8]) -> Result<(), ()> {
            Ok(())
        }
        async fn refresh(&mut self, _mode: crate::display_types::RefreshMode) -> Result<(), ()> {
            Ok(())
        }
        async fn abort(&mut self) {}
    }

    const VTABLE: core::task::RawWakerVTable = core::task::RawWakerVTable::new(
        |_| core::task::RawWaker::new(core::ptr::null(), &VTABLE),
        |_| {},
        |_| {},
        |_| {},
    );
    let waker = unsafe {
        core::task::Waker::from_raw(core::task::RawWaker::new(core::ptr::null(), &VTABLE))
    };
    let mut cx = core::task::Context::from_waker(&waker);
    let mut pending_sink = PendingOnBeginSink;
    {
        let mut fut = core::pin::pin!(run_guarded_timed_boot_screen(
            &mut pending_sink,
            &telemetry,
            display,
            &healthy_info,
            fake_clock,
        ));
        assert!(core::future::Future::poll(fut.as_mut(), &mut cx).is_pending());
        assert!(telemetry.is_epd_refresh_active());
    }
    assert!(!telemetry.is_epd_refresh_active());
}
