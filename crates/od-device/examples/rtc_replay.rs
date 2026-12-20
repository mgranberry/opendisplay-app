//! Replay integer calibration pairs exported by tools/x4-sleep/replay.py.
use od_device::rtc_margin::{Confidence, Coverage, Estimator, Policy, DEFAULT_OBSERVE_MAX_GAP_MS};
use std::io::{self, BufRead};

fn main() {
    let mut args = std::env::args().skip(1);
    let coverage = match args.next().as_deref() {
        Some("99") => Coverage::P99,
        Some("99.9") => Coverage::P999,
        _ => panic!("expected coverage 99 or 99.9"),
    };
    let confidence = match args.next().as_deref() {
        Some("95") => Confidence::C95,
        Some("99") => Confidence::C99,
        _ => panic!("expected confidence 95 or 99"),
    };
    let max_gap_ms = args
        .next()
        .map(|s| s.parse::<u32>().expect("expected integer max_gap_ms"))
        .unwrap_or(DEFAULT_OBSERVE_MAX_GAP_MS);
    let mut estimator = Estimator::new(Policy {
        coverage,
        confidence,
    });
    eprintln!(
        "Estimator bytes {} max_gap_ms={max_gap_ms}",
        std::mem::size_of_val(&estimator)
    );
    println!("boot_id,seq,prior_ppm,next_ppm,fast_prior_ppm,fast_next_ppm,samples,signed_sum_ppm,sum_squares_ppm2");
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        if line == "reset" {
            estimator.reset();
            continue;
        }
        let mut fields = line.split_whitespace().map(|s| s.parse::<u32>().unwrap());
        let [boot, seq, end, old, new] = std::array::from_fn(|_| fields.next().unwrap());
        assert!(fields.next().is_none());
        let prior = estimator.estimate();
        let result = estimator.observe_at(end, old, new, max_gap_ms);
        println!(
            "{boot},{seq},{},{},{},{},{},{},{}",
            prior.margin_ppm.unwrap_or(70_000),
            result.margin_ppm.unwrap_or(70_000),
            prior.fast_ppm.unwrap_or(70_000),
            result.fast_ppm.unwrap_or(70_000),
            result.samples,
            result.signed_sum_ppm,
            result.sum_squares_ppm2
        );
    }
}
