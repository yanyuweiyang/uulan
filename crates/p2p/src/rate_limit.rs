use iroh::EndpointId;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
#[derive(Default)]
pub(crate) struct Attempts {
    failures: u32,
    until: Option<Instant>,
}
impl Attempts {
    pub fn locked(&self) -> bool {
        self.until.is_some_and(|t| t > Instant::now())
    }
    pub fn record(&mut self, status: u8) {
        if status == 0 {
            *self = Self::default();
        }
        if status != 1 {
            return;
        }
        self.failures = self.failures.saturating_add(1);
        if self.failures >= 5 {
            let seconds = if self.failures >= 10 {
                300
            } else {
                (30u64 << (self.failures - 5)).min(300)
            };
            self.until = Some(Instant::now() + Duration::from_secs(seconds));
        }
    }
}
type Entry = Arc<tokio::sync::Mutex<Attempts>>;
#[derive(Default)]
pub(crate) struct RateLimit(Mutex<HashMap<EndpointId, (Instant, Entry)>>);
impl RateLimit {
    // Serialize the check and ACK for each identity, including across connections.
    pub fn entry(&self, id: EndpointId) -> Entry {
        let mut map = self.0.lock().unwrap();
        map.retain(|_, (seen, e)| {
            seen.elapsed() < Duration::from_secs(900) || Arc::strong_count(e) > 1
        });
        let (seen, entry) = map
            .entry(id)
            .or_insert_with(|| (Instant::now(), Entry::default()));
        *seen = Instant::now();
        entry.clone()
    }
}
