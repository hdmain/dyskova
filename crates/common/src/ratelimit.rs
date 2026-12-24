//! Bandwidth limiting shared by all transfers in one direction.

use parking_lot::Mutex;
use std::time::Duration;
use tokio::time::Instant;

/// A limiter that hands out time slots. A rate of 0 means unlimited.
pub struct Limiter {
    state: Mutex<State>,
}

struct State {
    rate: u64,
    next: Instant,
}

impl Limiter {
    pub fn new(bytes_per_second: u64) -> Self {
        Self { state: Mutex::new(State { rate: bytes_per_second, next: Instant::now() }) }
    }

    pub fn set_rate(&self, bytes_per_second: u64) {
        let mut s = self.state.lock();
        s.rate = bytes_per_second;
        s.next = Instant::now();
    }

    /// Waits until `n` bytes may be sent.
    pub async fn acquire(&self, n: usize) {
        let until = {
            let mut s = self.state.lock();
            if s.rate == 0 {
                return;
            }
            let start = s.next.max(Instant::now());
            s.next = start + Duration::from_secs_f64(n as f64 / s.rate as f64);
            start
        };
        tokio::time::sleep_until(until).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn limits_the_average_rate() {
        let l = Limiter::new(1000);
        let start = Instant::now();
        for _ in 0..11 {
            l.acquire(100).await;
        }
        let took = start.elapsed().as_millis();
        assert!((1000..1100).contains(&took), "{took}");
        l.set_rate(0);
        let start = Instant::now();
        l.acquire(1 << 30).await;
        assert_eq!(start.elapsed().as_millis(), 0);
    }
}
