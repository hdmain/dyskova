//! Slows down password guessing.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(300);
/// Failures allowed within the window: per address, per address and user, and
/// per user from anywhere. The last one is high, so that a stranger cannot
/// easily lock somebody out.
const PER_ADDRESS: usize = 20;
const PER_PAIR: usize = 5;
const PER_USER: usize = 60;

#[derive(Default)]
pub struct LoginLimiter {
    failures: Mutex<HashMap<String, Vec<Instant>>>,
}

fn keys(ip: IpAddr, user: &str) -> [(String, usize); 3] {
    // A single IPv6 customer usually has a whole /64 network.
    let net = match ip.to_canonical() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("{:x?}", &v6.segments()[..4]),
    };
    let user = user.to_lowercase();
    [
        (format!("a {net}"), PER_ADDRESS),
        (format!("p {net} {user}"), PER_PAIR),
        (format!("u {user}"), PER_USER),
    ]
}

impl LoginLimiter {
    /// Seconds to wait before another attempt is allowed.
    pub fn blocked(&self, ip: IpAddr, user: &str) -> Option<u64> {
        let mut map = self.failures.lock();
        let now = Instant::now();
        let mut wait = None;
        for (key, max) in keys(ip, user) {
            let Some(list) = map.get_mut(&key) else { continue };
            list.retain(|t| now.duration_since(*t) < WINDOW);
            if list.len() >= max {
                let left = WINDOW.saturating_sub(now.duration_since(list[list.len() - max]));
                wait = wait.max(Some(left.as_secs() + 1));
            }
        }
        wait
    }

    pub fn failed(&self, ip: IpAddr, user: &str) {
        let mut map = self.failures.lock();
        let now = Instant::now();
        if map.len() > 10_000 {
            map.retain(|_, l| l.last().is_some_and(|t| now.duration_since(*t) < WINDOW));
        }
        for (key, max) in keys(ip, user) {
            let list = map.entry(key).or_default();
            list.push(now);
            if list.len() > max {
                list.remove(0);
            }
        }
    }

    /// Forgets the failures of this person, but not those of the address.
    pub fn succeeded(&self, ip: IpAddr, user: &str) {
        let [_, (pair, _), _] = keys(ip, user);
        self.failures.lock().remove(&pair);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_failures_block_only_the_guesser() {
        let limit = LoginLimiter::default();
        let (bad, good): (IpAddr, IpAddr) =
            ("203.0.113.5".parse().unwrap(), "192.0.2.1".parse().unwrap());
        for _ in 0..PER_PAIR {
            assert!(limit.blocked(bad, "ann").is_none());
            limit.failed(bad, "ann");
        }
        assert!(limit.blocked(bad, "ANN").is_some_and(|s| s > 200 && s <= 301));
        assert!(limit.blocked(good, "ann").is_none());
        assert!(limit.blocked(bad, "bob").is_none());
        for i in 0..PER_ADDRESS {
            limit.failed(bad, &format!("user{i}"));
        }
        assert!(limit.blocked(bad, "someone else").is_some(), "trying many names");

        limit.failed(good, "bob");
        limit.succeeded(good, "bob");
        assert!(limit.blocked(good, "bob").is_none());
        let (a, b) = ("2001:db8::1".parse().unwrap(), "2001:db8::2".parse().unwrap());
        for _ in 0..PER_PAIR {
            limit.failed(a, "eve");
        }
        assert!(limit.blocked(b, "eve").is_some(), "same IPv6 network");
    }
}
