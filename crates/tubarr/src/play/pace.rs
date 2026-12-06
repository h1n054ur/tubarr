use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use tokio::{
    sync,
    time::{Instant, sleep_until},
};

use super::lock;

const IDLE: Duration = Duration::from_secs(60);
/// A trip needs about 100 requests in under 2.35 s. A URL quiet for 10 s is treated as expired.
const RATE_REFUSAL_RECENT: Duration = Duration::from_secs(10);

pub(super) struct Pacer {
    gap: Duration,
    urls: Mutex<HashMap<String, Arc<Entry>>>,
}

impl Pacer {
    pub(super) fn new(reads_per_second: u32) -> Self {
        let gap = if reads_per_second == 0 {
            Duration::ZERO
        } else {
            Duration::from_nanos(1_000_000_000_u64.div_ceil(u64::from(reads_per_second)))
        };
        Self {
            gap,
            urls: Mutex::default(),
        }
    }

    pub(super) fn entry(&self, url: &str) -> Arc<Entry> {
        let mut urls = lock(&self.urls);
        if let Some(entry) = urls.get(url) {
            return entry.clone();
        }
        let now = Instant::now();
        urls.retain(|_, entry| {
            if Arc::strong_count(entry) > 1 {
                return true;
            }
            let timing = lock(&entry.timing);
            now < timing.next || now.duration_since(timing.last_used) < IDLE
        });
        let entry = Arc::new(Entry {
            gap: self.gap,
            queue: sync::Mutex::default(),
            timing: Mutex::new(Timing {
                next: now,
                last_used: now,
                last_success: None,
            }),
        });
        urls.insert(url.to_owned(), entry.clone());
        entry
    }
}

pub(super) struct Entry {
    gap: Duration,
    queue: sync::Mutex<()>,
    timing: Mutex<Timing>,
}

struct Timing {
    next: Instant,
    last_used: Instant,
    last_success: Option<SystemTime>,
}

impl Entry {
    /// The first waiter holds the queue while it sleeps. A refusal can move its deadline later,
    /// so it checks the deadline again before claiming the slot.
    pub(super) async fn wait(&self) {
        let _turn = self.queue.lock().await;
        loop {
            let next = {
                let mut timing = lock(&self.timing);
                let now = Instant::now();
                if now >= timing.next {
                    timing.next = now + self.gap;
                    timing.last_used = now;
                    return;
                }
                timing.next
            };
            sleep_until(next).await;
        }
    }

    pub(super) fn succeeded(&self, now: SystemTime) {
        let mut timing = lock(&self.timing);
        timing.last_success = Some(now);
        timing.last_used = Instant::now();
    }

    /// Reports whether a 401 is a rate refusal and holds the URL if a retry is available.
    pub(super) fn rate_refused(&self, now: SystemTime, retry_wait: Option<Duration>) -> bool {
        let mut timing = lock(&self.timing);
        let recent = timing.last_success.is_some_and(|last| {
            now.duration_since(last)
                .is_ok_and(|age| age <= RATE_REFUSAL_RECENT)
        });
        if recent && let Some(wait) = retry_wait {
            timing.next = timing.next.max(Instant::now() + wait);
        }
        recent
    }
}
