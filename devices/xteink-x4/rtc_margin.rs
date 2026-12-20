//! One immutable snapshot per controller sleep. All timestamps are monotonic microseconds.
#[derive(Clone, Copy)]
pub(super) struct Margin {
    ppm: u32,
    expires: u64,
}

const MIN_LONG_SLEEP_US: u32 = 500_000;

impl Margin {
    pub(super) fn new(ppm: u32, expires: u64) -> Option<Self> {
        (1..=70_000).contains(&ppm).then_some(Self { ppm, expires })
    }

    pub(super) fn allowance(self, now: u64, sleep: u32) -> Option<u32> {
        if sleep < MIN_LONG_SLEEP_US || now.checked_add(u64::from(sleep))? >= self.expires {
            return None;
        }
        Some((u64::from(sleep) * u64::from(self.ppm)).div_ceil(1_000_000) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::Margin;

    #[test]
    fn rejects_invalid_or_stale_settings() {
        for ppm in [0, 70_001, u32::MAX] {
            assert!(Margin::new(ppm, u64::MAX).is_none());
        }
        let m = Margin::new(10_000, 2_000_001).unwrap();
        assert_eq!(m.allowance(0, 499_999), None);
        assert_eq!(m.allowance(0, 500_000), Some(5_000));
        assert_eq!(m.allowance(0, 2_000_000), Some(20_000));
        assert_eq!(m.allowance(1, 2_000_000), None);
        assert_eq!(m.allowance(u64::MAX, 2_000_000), None);
    }

    #[test]
    fn rounds_up_without_overflow() {
        let m = Margin::new(10_000, u64::MAX).unwrap();
        assert_eq!(m.allowance(0, 1_000_001), Some(10_001));
        let max = Margin::new(70_000, u64::MAX).unwrap();
        assert_eq!(max.allowance(0, u32::MAX), Some(300_647_711));
    }
}
