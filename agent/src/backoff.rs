use rand::Rng;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Backoff {
    base: Duration,
    max: Duration,
    attempt: u32,
}

impl Backoff {
    pub fn new(base_ms: u64, max_ms: u64) -> Self {
        let base = Duration::from_millis(base_ms.max(1));
        let max = Duration::from_millis(max_ms.max(base_ms.max(1)));
        Self {
            base,
            max,
            attempt: 0,
        }
    }

    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    /// Deterministic exponential delay for a given attempt, capped at `max`.
    pub fn delay_for_attempt(&self, attempt: u32) -> Duration {
        let shift = attempt.min(30);
        let base_ms = self.base.as_millis() as u64;
        let max_ms = self.max.as_millis() as u64;
        let grown = base_ms.saturating_mul(1u64 << shift);
        Duration::from_millis(grown.min(max_ms).max(1))
    }

    /// Next delay with equal-ish jitter in `[cap/2, cap]`, then advance attempt.
    pub fn next_delay(&mut self) -> Duration {
        let cap = self.delay_for_attempt(self.attempt);
        self.attempt = self.attempt.saturating_add(1);
        jitter(cap)
    }
}

pub fn jitter(cap: Duration) -> Duration {
    let ms = cap.as_millis() as u64;
    if ms <= 1 {
        return Duration::from_millis(ms);
    }
    let low = ms / 2;
    let high = ms;
    let picked = rand::thread_rng().gen_range(low..=high);
    Duration::from_millis(picked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exponential_sequence_is_capped() {
        let backoff = Backoff::new(500, 30_000);
        let delays: Vec<u64> = (0..10)
            .map(|attempt| backoff.delay_for_attempt(attempt).as_millis() as u64)
            .collect();
        assert_eq!(
            delays,
            vec![500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000, 30_000, 30_000]
        );
    }

    #[test]
    fn next_delay_applies_jitter_and_bounds() {
        let mut backoff = Backoff::new(1_000, 8_000);
        let first = backoff.next_delay();
        assert_eq!(backoff.attempt(), 1);
        assert!(first >= Duration::from_millis(500), "first: {first:?}");
        assert!(first <= Duration::from_millis(1_000), "first: {first:?}");

        for _ in 0..20 {
            backoff.next_delay();
        }
        let capped = backoff.next_delay();
        assert!(capped >= Duration::from_millis(4_000), "capped: {capped:?}");
        assert!(capped <= Duration::from_millis(8_000), "capped: {capped:?}");
    }

    #[test]
    fn reset_returns_to_base() {
        let mut backoff = Backoff::new(250, 4_000);
        backoff.next_delay();
        backoff.next_delay();
        assert_eq!(backoff.attempt(), 2);
        backoff.reset();
        assert_eq!(backoff.attempt(), 0);
        assert_eq!(backoff.delay_for_attempt(0), Duration::from_millis(250));
        let next = backoff.next_delay();
        assert!(next >= Duration::from_millis(125) && next <= Duration::from_millis(250));
    }
}
