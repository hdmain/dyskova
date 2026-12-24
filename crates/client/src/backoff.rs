//! Longer and longer pauses while the storage of the server does not work.

use parking_lot::Mutex;
use std::time::{Duration, Instant};

const FIRST: Duration = Duration::from_secs(2);
/// The server pauses its provider for longer, but asking the server costs nearly nothing.
const LONGEST: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct Backoff(Mutex<Option<State>>);

struct State {
    count: u32,
    failed: Instant,
    until: Instant,
    reason: String,
}

impl Backoff {
    /// Time until the next attempt, or `None` when there is no need to wait.
    pub fn wait(&self) -> Option<Duration> {
        let until = self.0.lock().as_ref()?.until;
        until.checked_duration_since(Instant::now()).filter(|w| !w.is_zero())
    }

    /// The last reason, until something works again.
    pub fn problem(&self) -> Option<String> {
        self.0.lock().as_ref().map(|s| s.reason.clone())
    }

    /// The last reason if it is not older than `age`.
    pub fn recent(&self, age: Duration) -> Option<String> {
        self.0.lock().as_ref().filter(|s| s.failed.elapsed() < age).map(|s| s.reason.clone())
    }

    pub fn failed(&self, reason: String) {
        let mut state = self.0.lock();
        let now = Instant::now();
        let count = match &mut *state {
            // Requests that fail together count once.
            Some(s) if s.until > now => {
                (s.reason, s.failed) = (reason, now);
                return;
            }
            Some(s) => s.count + 1,
            None => {
                tracing::warn!("the server cannot use its storage: {reason}");
                0
            }
        };
        let until = now + (FIRST * 2u32.pow(count.min(8))).min(LONGEST);
        *state = Some(State { count, failed: now, until, reason });
    }

    pub fn works(&self) {
        if self.0.lock().take().is_some() {
            tracing::info!("the storage of the server works again");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_grow_and_end_with_a_success() {
        let b = Backoff::default();
        assert!(b.wait().is_none() && b.problem().is_none());
        b.failed("a".into());
        b.failed("b".into());
        assert_eq!(b.problem().unwrap(), "b");
        assert!(b.wait().unwrap() <= FIRST, "failures at the same time count once");
        for _ in 0..9 {
            b.0.lock().as_mut().unwrap().until = Instant::now();
            assert!(b.wait().is_none());
            b.failed("c".into());
        }
        let wait = b.wait().unwrap();
        assert!(wait <= LONGEST && wait > LONGEST / 2);
        b.works();
        assert!(b.wait().is_none() && b.problem().is_none());
    }
}
