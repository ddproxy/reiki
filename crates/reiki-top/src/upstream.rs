//! Bounded in-memory history of upstream key state and rate limits, sampled from polled health.
//! Nothing here is persisted: a restart starts with an empty window.

use std::collections::{HashMap, VecDeque};

use crate::Upstream;
use crate::matrix::MAX_COLUMNS;

/// Samples retained per peer and upstream.
pub const CAPACITY: usize = 60;
/// Bound on tracked series: 64 peers plus the fleet row, each with the widest matrix.
pub const MAX_SERIES: usize = 65 * MAX_COLUMNS;

/// One upstream's key state and rate limit at a sample time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// Healthy keys out of all keys, as a level in 0..=8.
    pub keys: u8,
    /// Attempts that were rate-limited or began a cooldown in the last hour.
    pub limited: u32,
}

impl Sample {
    /// Makes a key-state level from counts in a health document.
    pub fn from_counts(healthy: u32, total: u32, limited: u32) -> Self {
        let keys = if total == 0 {
            0
        } else {
            (u64::from(healthy) * 8 / u64::from(total)).min(8) as u8
        };
        Self { keys, limited }
    }

    /// Reads one item of a published upstream. Usage fields are absent when the peer does not
    /// expose them, and then read as zero limits rather than a broken series.
    pub fn from_upstream(upstream: &Upstream) -> Self {
        let total = u64::from(upstream.healthy_keys)
            + u64::from(upstream.cooling_keys)
            + u64::from(upstream.disabled_keys);
        Self::from_counts(
            upstream.healthy_keys,
            u32::try_from(total).unwrap_or(u32::MAX),
            upstream.limited_1h.unwrap_or(0),
        )
    }
}

/// Which figure of a [`Sample`] a series covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Keys,
    Limited,
}

/// Per-peer, per-upstream rings. Bounded by [`MAX_SERIES`] series of [`CAPACITY`] samples;
/// the least recently pushed series is dropped first.
#[derive(Debug, Clone)]
pub struct UpstreamHistory {
    capacity: usize,
    seq: u64,
    rings: HashMap<(String, String), Ring>,
}

#[derive(Debug, Clone)]
struct Ring {
    samples: VecDeque<Sample>,
    last_push: u64,
}

impl UpstreamHistory {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            seq: 0,
            rings: HashMap::new(),
        }
    }

    /// Records one sample for a peer's upstream. `FLEET_PEER` holds the aggregate of all fresh
    /// peers, sampled by the caller from the same health documents.
    pub fn push(&mut self, peer: &str, upstream: &str, sample: Sample) {
        if self.capacity == 0 {
            return;
        }
        self.seq += 1;
        let key = (peer.to_owned(), upstream.to_owned());
        if let Some(ring) = self.rings.get_mut(&key) {
            if ring.samples.len() >= self.capacity {
                ring.samples.pop_front();
            }
            ring.samples.push_back(sample);
            ring.last_push = self.seq;
            return;
        }
        if self.rings.len() >= MAX_SERIES {
            let victim = self
                .rings
                .iter()
                .min_by_key(|(_, ring)| ring.last_push)
                .map(|(k, _)| k.clone());
            if let Some(victim) = victim {
                self.rings.remove(&victim);
            }
        }
        let mut samples = VecDeque::with_capacity(self.capacity);
        samples.push_back(sample);
        self.rings.insert(
            key,
            Ring {
                samples,
                last_push: self.seq,
            },
        );
    }

    /// Raw values of one metric over the retained window, oldest first. `Keys` is already a
    /// level in 0..=8; `Limited` is the published hourly count.
    pub fn values(&self, peer: &str, upstream: &str, metric: Metric) -> Vec<u64> {
        self.rings
            .get(&(peer.to_owned(), upstream.to_owned()))
            .map_or_else(Vec::new, |ring| {
                ring.samples
                    .iter()
                    .map(|sample| match metric {
                        Metric::Keys => u64::from(sample.keys),
                        Metric::Limited => u64::from(sample.limited),
                    })
                    .collect()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_series_bound_drops_the_least_recently_pushed_upstream() {
        let mut history = UpstreamHistory::new(CAPACITY);
        for i in 0..MAX_SERIES {
            history.push(
                "peer-a",
                &format!("upstream-{i}"),
                Sample::from_counts(1, 1, 0),
            );
        }
        history.push("peer-a", "last", Sample::from_counts(1, 1, 0));
        assert!(
            history
                .values("peer-a", "upstream-0", Metric::Keys)
                .is_empty()
        );
        assert_eq!(history.values("peer-a", "last", Metric::Keys), vec![8]);
    }

    #[test]
    fn a_zero_capacity_history_keeps_nothing() {
        let mut history = UpstreamHistory::new(0);
        history.push("peer-a", "zen", Sample::from_counts(1, 1, 2));
        assert!(history.values("peer-a", "zen", Metric::Limited).is_empty());
    }
}
