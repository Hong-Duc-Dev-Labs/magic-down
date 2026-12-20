use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant};

/// Async token-bucket bandwidth limiter supporting live rate updates.
/// A rate of `0` means unlimited.
#[derive(Clone)]
pub struct BandwidthLimiter {
    limit_bps: Arc<AtomicU64>,
    state: Arc<Mutex<BucketState>>,
}

struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

impl BandwidthLimiter {
    pub fn new(limit_bps: Option<u64>) -> Self {
        let rate = limit_bps.unwrap_or(0);
        Self {
            limit_bps: Arc::new(AtomicU64::new(rate)),
            state: Arc::new(Mutex::new(BucketState {
                tokens: rate as f64,
                last_refill: Instant::now(),
            })),
        }
    }

    pub fn set_limit(&self, limit_bps: Option<u64>) {
        self.limit_bps
            .store(limit_bps.unwrap_or(0), Ordering::Relaxed);
    }

    pub fn current_limit(&self) -> Option<u64> {
        let v = self.limit_bps.load(Ordering::Relaxed);
        if v == 0 { None } else { Some(v) }
    }

    /// Acquires permission to consume `bytes` under the configured bandwidth cap.
    pub async fn acquire(&self, bytes: u64) {
        let rate = self.limit_bps.load(Ordering::Relaxed);
        if rate == 0 || bytes == 0 {
            return;
        }

        let wait_duration = {
            let mut st = self.state.lock().await;
            let now = Instant::now();
            let elapsed = now.duration_since(st.last_refill).as_secs_f64();
            st.last_refill = now;
            let cap = (rate as f64).max(65_536.0);
            st.tokens = (st.tokens + elapsed * rate as f64).min(cap);
            st.tokens -= bytes as f64;
            if st.tokens < 0.0 {
                let deficit = -st.tokens;
                Some(Duration::from_secs_f64((deficit / rate as f64).min(2.0)))
            } else {
                None
            }
        };

        if let Some(d) = wait_duration {
            tokio::time::sleep(d).await;
        }
    }
}
