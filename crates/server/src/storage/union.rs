//! Presents several storages as one.

use super::outage::Paused;
use super::{SharedStore, Space, Store, total_space};
use anyhow::{Result, bail};
use async_trait::async_trait;
use bytes::Bytes;
use futures::future::{join_all, try_join_all};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::time::{Duration, Instant};

/// How long measured free space is used.
const SPACE_VALID: Duration = Duration::from_secs(10);

/// Where new objects go.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    /// The storage with the most free space. One that cannot tell its free
    /// space counts as unlimited.
    #[default]
    Mfs,
    /// The first storage in the list that has room.
    Ff,
    /// All storages, as a mirror. An upload is confirmed once every copy exists.
    All,
}

pub struct UnionStore {
    members: Vec<SharedStore>,
    policy: Policy,
    space: Mutex<Option<(Instant, Vec<Option<Space>>)>>,
}

impl UnionStore {
    pub fn new(members: Vec<SharedStore>, policy: Policy) -> Self {
        Self { members, policy, space: Mutex::new(None) }
    }

    async fn spaces(&self) -> Vec<Option<Space>> {
        if let Some((at, spaces)) = &*self.space.lock()
            && at.elapsed() < SPACE_VALID
        {
            return spaces.clone();
        }
        // A storage that does not answer is tried like one without a limit;
        // the upload then moves on to the next.
        let spaces: Vec<_> = join_all(self.members.iter().map(|m| m.space()))
            .await
            .into_iter()
            .map(|s| s.ok().flatten())
            .collect();
        *self.space.lock() = Some((Instant::now(), spaces.clone()));
        spaces
    }

    /// Members in the order in which they are tried for a new object.
    async fn order(&self, size: u64) -> Vec<usize> {
        let spaces = self.spaces().await;
        let free = |i: &usize| spaces[*i].map_or(u64::MAX, |s| s.free);
        let mut order: Vec<usize> = (0..self.members.len()).collect();
        match self.policy {
            Policy::Mfs => order.sort_by_key(|i| Reverse(free(i))),
            // Full ones are still tried at the end, the measurement may be old.
            Policy::Ff => order.sort_by_key(|i| free(i) < size.saturating_mul(2)),
            Policy::All => {}
        }
        order
    }
}

#[async_trait]
impl Store for UnionStore {
    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        if self.policy == Policy::All {
            try_join_all(self.members.iter().map(|m| m.put(key, data.clone()))).await?;
            return Ok(());
        }
        let mut errors = Vec::new();
        for i in self.order(data.len() as u64).await {
            if !self.members[i].accepts(key) {
                errors.extend(self.members[i].outage(key).map(|p| p.to_string()));
                continue;
            }
            match self.members[i].put(key, data.clone()).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    tracing::warn!("a storage of a union refused an object: {e:#}");
                    *self.space.lock() = None;
                    errors.push(format!("{e:#}"));
                }
            }
        }
        bail!("no storage of the union accepted the object: {}", errors.join("; "))
    }

    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        let mut problem = None;
        for m in &self.members {
            match m.get(key).await {
                Ok(Some(data)) => return Ok(Some(data)),
                Ok(None) => {}
                Err(e) => problem = Some(e),
            }
        }
        // "Not found" is only certain when everybody answered.
        problem.map_or(Ok(None), Err)
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let results = join_all(self.members.iter().map(|m| m.delete(key))).await;
        results.into_iter().collect()
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let lists = try_join_all(self.members.iter().map(|m| m.list(prefix))).await?;
        let mut out: Vec<String> = lists.into_iter().flatten().collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    async fn space(&self) -> Result<Option<Space>> {
        let spaces = try_join_all(self.members.iter().map(|m| m.space())).await?;
        if self.policy != Policy::All {
            return Ok(total_space(spaces));
        }
        // A mirror is full when its smallest member is.
        Ok(spaces.into_iter().flatten().min_by_key(|s| s.free))
    }

    /// Blocked only when a new object cannot be stored.
    fn outage(&self, key: &str) -> Option<Paused> {
        let outages: Vec<_> = self.members.iter().map(|m| m.outage(key)).collect();
        let blocked = |o: &Option<Paused>| o.as_ref().is_some_and(|p| p.blocked);
        let stuck = match self.policy {
            Policy::All => outages.iter().any(blocked),
            _ => outages.iter().all(blocked),
        };
        let found = outages.into_iter().flatten();
        if stuck {
            return found.filter(|p| p.blocked).min_by_key(|p| p.wait);
        }
        found.last().map(|mut p| {
            p.blocked = false;
            p
        })
    }

    fn accepts(&self, key: &str) -> bool {
        match self.policy {
            Policy::All => self.members.iter().all(|m| m.accepts(key)),
            _ => self.members.iter().any(|m| m.accepts(key)),
        }
    }

    fn try_now(&self) {
        self.members.iter().for_each(|m| m.try_now());
    }
}
