//! Pauses a provider that does not answer.
//!
//! Many requests that all try again would load a server that has problems, and can prolong
//! a ban. So the whole provider pauses after a failure, longer each time. Then a single
//! request tries whether it works again, while the others still fail at once.

use parking_lot::Mutex;
use std::fmt;
use std::time::Duration;
use tokio::time::Instant;

const FIRST_PAUSE: Duration = Duration::from_secs(5);
const LONGEST_PAUSE: Duration = Duration::from_secs(300);

pub struct Outage {
    /// For example "the FTP server".
    what: &'static str,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// Grows with every change, so late results of older requests do not count.
    round: u64,
    failure: Option<Failure>,
}

struct Failure {
    count: u32,
    until: Instant,
    trying: bool,
    problem: &'static str,
    reason: String,
}

/// Why a provider is not used at the moment.
#[derive(Clone, Debug)]
pub struct Paused {
    what: &'static str,
    problem: &'static str,
    reason: String,
    pub wait: Duration,
    /// False when the next request may try again.
    pub blocked: bool,
}

impl Paused {
    /// Without details such as the address of the provider, for users of a disk.
    pub fn short(&self) -> String {
        let secs = self.wait.as_secs_f64().ceil() as u64;
        let next = match secs {
            _ if !self.blocked => "the next request tries again".to_owned(),
            0 => "trying again now".to_owned(),
            1..=90 => format!("next attempt in {secs} s"),
            _ => format!("next attempt in {} min", secs.div_ceil(60)),
        };
        format!("{} {}, {next}", self.what, self.problem)
    }
}

impl fmt::Display for Paused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.short(), self.reason)
    }
}

impl std::error::Error for Paused {}

fn pause(count: u32) -> Duration {
    let full = FIRST_PAUSE * 2u32.pow(count.saturating_sub(1).min(10));
    // Several servers should not come back at the same moment.
    let part = f64::from(dyskova_common::random_bytes::<1>()[0]) / 255.0;
    full.min(LONGEST_PAUSE).mul_f64(0.8 + 0.2 * part)
}

impl Outage {
    pub fn new(what: &'static str) -> Self {
        Self { what, inner: Mutex::default() }
    }

    fn describe(&self, f: &Failure) -> Paused {
        let wait = f.until.saturating_duration_since(Instant::now());
        let blocked = f.trying || !wait.is_zero();
        let wait = if f.trying { Duration::ZERO } else { wait };
        Paused { what: self.what, problem: f.problem, reason: f.reason.clone(), wait, blocked }
    }

    /// The last failure, until a request works again.
    pub fn now(&self) -> Option<Paused> {
        self.inner.lock().failure.as_ref().map(|f| self.describe(f))
    }

    /// Ends the pause, for somebody who wants to know now. The next one stays as long.
    pub fn try_now(&self) {
        if let Some(f) = &mut self.inner.lock().failure {
            f.until = Instant::now();
        }
    }

    /// Permission for one request.
    pub fn enter(&self) -> Result<Pass<'_>, Paused> {
        let mut inner = self.inner.lock();
        let round = inner.round;
        let probe = match &mut inner.failure {
            None => false,
            Some(f) => {
                let paused = self.describe(f);
                if paused.blocked {
                    return Err(paused);
                }
                f.trying = true;
                true
            }
        };
        Ok(Pass { outage: self, round, probe })
    }
}

#[must_use]
/// A request that may run. Its result decides whether the provider pauses.
pub struct Pass<'a> {
    outage: &'a Outage,
    round: u64,
    /// The only request that runs at the moment. It should not repeat anything itself.
    pub probe: bool,
}

impl Pass<'_> {
    /// Set when another request found out that the provider does not work.
    pub fn stopped(&self) -> Option<Paused> {
        let inner = self.outage.inner.lock();
        (inner.round != self.round)
            .then(|| inner.failure.as_ref().map(|f| self.outage.describe(f)))
            .flatten()
    }

    pub fn works(self) {
        let mut inner = self.outage.inner.lock();
        if self.probe && inner.round == self.round {
            inner.round += 1;
            inner.failure = None;
            drop(inner);
            tracing::info!("{} works again", self.outage.what);
        }
    }

    pub fn failed(self, problem: &'static str, reason: String) -> Paused {
        let mut inner = self.outage.inner.lock();
        if inner.round != self.round {
            // Many requests can fail together, that counts once.
            return match &inner.failure {
                Some(f) => self.outage.describe(f),
                None => Paused {
                    what: self.outage.what,
                    problem,
                    reason,
                    wait: Duration::ZERO,
                    blocked: false,
                },
            };
        }
        let count = inner.failure.as_ref().map_or(1, |f| f.count + 1);
        let until = Instant::now() + pause(count);
        let failure = Failure { count, until, trying: false, problem, reason };
        let paused = self.outage.describe(&failure);
        inner.round += 1;
        inner.failure = Some(failure);
        drop(inner);
        tracing::warn!("{paused}");
        paused
    }
}

impl Drop for Pass<'_> {
    /// A cancelled request says nothing, so another one may try.
    fn drop(&mut self) {
        let mut inner = self.outage.inner.lock();
        if self.probe
            && inner.round == self.round
            && let Some(f) = &mut inner.failure
        {
            f.trying = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn attempts_become_rarer_and_one_request_tries_first() {
        let outage = Outage::new("the FTP server");
        let (a, b) = (outage.enter().unwrap(), outage.enter().unwrap());
        let late = outage.enter().unwrap();
        let first = a.failed("is not answering", "timed out".into()).wait;
        assert!((4..=5).contains(&first.as_secs()), "{first:?}");
        assert!(b.stopped().is_some());
        let same = b.failed("is not answering", "timed out".into());
        assert_eq!(same.wait, first, "failures at the same time count once");
        late.works();
        assert!(outage.enter().is_err(), "an old success does not end the pause");
        assert!(outage.now().unwrap().to_string().ends_with("s (timed out)"));

        let mut waits = vec![first];
        for _ in 0..8 {
            tokio::time::advance(waits.last().unwrap().to_owned()).await;
            assert!(!outage.now().unwrap().blocked);
            let probe = outage.enter().unwrap();
            assert!(probe.probe);
            assert!(outage.enter().err().unwrap().short().ends_with("trying again now"));
            waits.push(probe.failed("is not answering", String::new()).wait);
        }
        assert!(waits[1] > waits[0] && waits[3] > waits[2] && waits[5] > waits[4]);
        assert!(waits.iter().all(|w| *w <= LONGEST_PAUSE) && waits[8].as_secs() >= 240);
        assert!(outage.now().unwrap().short().ends_with("min"));

        outage.try_now();
        drop(outage.enter().unwrap());
        outage.enter().unwrap().works();
        assert!(outage.now().is_none());
        assert!(!outage.enter().unwrap().probe);
    }
}
