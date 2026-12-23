//! Per-bearer rate limiting.
//!
//! Keys are the first 16 hex characters of `sha256(bearer)`. The raw Hevy API
//! key is never stored in a limiter map or emitted to logs. Reads and writes
//! have independent quotas configured through environment variables.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use governor::clock::DefaultClock;
use governor::state::{InMemoryState, NotKeyed};
use governor::{Quota, RateLimiter};

type Bucket = RateLimiter<NotKeyed, InMemoryState, DefaultClock>;

/// Each bucket with the time its key was last seen.
type BucketMap = Mutex<HashMap<String, (Arc<Bucket>, Instant)>>;

/// Keys come from bearers nobody has validated, so each map drops its least
/// recently seen key when full.
const LIMITER_KEY_CAP: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy)]
pub struct RateLimited;

#[derive(Debug)]
pub struct Limiter {
    reads_per_min: NonZeroU32,
    writes_per_min: NonZeroU32,
    bearer_read: BucketMap,
    bearer_write: BucketMap,
}

impl Limiter {
    /// Return `None` for zero quotas; callers must configure positive limits.
    #[must_use]
    pub fn new(reads_per_min: u32, writes_per_min: u32) -> Option<Self> {
        Some(Self {
            reads_per_min: NonZeroU32::new(reads_per_min)?,
            writes_per_min: NonZeroU32::new(writes_per_min)?,
            bearer_read: Mutex::default(),
            bearer_write: Mutex::default(),
        })
    }

    pub fn check(&self, bearer_hash: &str, category: Category) -> Result<(), RateLimited> {
        let (map, quota) = match category {
            Category::Read => (&self.bearer_read, self.reads_per_min),
            Category::Write => (&self.bearer_write, self.writes_per_min),
        };
        get_or_insert(map, bearer_hash, quota)
            .check()
            .map_err(|_| RateLimited)
    }
}

fn get_or_insert(map: &BucketMap, key: &str, quota: NonZeroU32) -> Arc<Bucket> {
    let mut guard = map.lock().unwrap_or_else(PoisonError::into_inner);
    let now = Instant::now();
    if let Some((bucket, last_seen)) = guard.get_mut(key) {
        *last_seen = now;
        return Arc::clone(bucket);
    }
    if guard.len() >= LIMITER_KEY_CAP
        && let Some(oldest) = guard
            .iter()
            .min_by_key(|(_, (_, last_seen))| *last_seen)
            .map(|(key, _)| key.clone())
    {
        guard.remove(&oldest);
    }
    let bucket = Arc::new(RateLimiter::direct(Quota::per_minute(quota)));
    guard.insert(key.to_owned(), (Arc::clone(&bucket), now));
    drop(guard);
    bucket
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn zero_quota_rejected() {
        assert!(Limiter::new(0, 1).is_none());
        assert!(Limiter::new(1, 0).is_none());
    }

    #[test]
    fn reads_and_writes_have_independent_buckets() {
        let limiter = Limiter::new(2, 2).unwrap();
        limiter.check("hash", Category::Read).unwrap();
        limiter.check("hash", Category::Read).unwrap();
        assert!(limiter.check("hash", Category::Read).is_err());
        limiter.check("hash", Category::Write).unwrap();
        limiter.check("hash", Category::Write).unwrap();
        assert!(limiter.check("hash", Category::Write).is_err());
    }

    #[test]
    fn distinct_bearers_do_not_share_a_bucket() {
        let limiter = Limiter::new(1, 1).unwrap();
        limiter.check("hash-1", Category::Read).unwrap();
        assert!(limiter.check("hash-1", Category::Read).is_err());
        limiter.check("hash-2", Category::Read).unwrap();
    }

    #[test]
    fn a_full_map_drops_the_least_recently_seen_key() {
        let limiter = Limiter::new(2, 1).unwrap();
        limiter.check("user", Category::Read).unwrap();
        for key in 1..LIMITER_KEY_CAP {
            limiter.check(&key.to_string(), Category::Read).unwrap();
        }
        limiter.check("user", Category::Read).unwrap();
        limiter.check("new", Category::Read).unwrap();
        assert!(limiter.check("user", Category::Read).is_err());
        let keys = limiter.bearer_read.lock().unwrap();
        assert_eq!(keys.len(), LIMITER_KEY_CAP);
        assert!(!keys.contains_key("1"));
        drop(keys);
    }
}
