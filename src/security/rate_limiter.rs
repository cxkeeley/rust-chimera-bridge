use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;

/// Sliding window rate limiter.
pub struct RateLimiter {
    max_requests: u32,
    window_secs: f64,
    enabled: bool,
    inner: Mutex<RateLimiterInner>,
}

struct RateLimiterInner {
    requests: Vec<Instant>,
}

impl RateLimiter {
    pub fn new(max_requests: u32, window_secs: f64, enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            max_requests,
            window_secs,
            enabled,
            inner: Mutex::new(RateLimiterInner {
                requests: Vec::new(),
            }),
        })
    }

    /// Check if a request is allowed under the rate limit.
    pub async fn is_allowed(&self) -> bool {
        if !self.enabled {
            return true;
        }

        let mut inner = self.inner.lock().await;
        let now = Instant::now();

        // Remove expired entries
        inner
            .requests
            .retain(|t| now.duration_since(*t).as_secs_f64() < self.window_secs);

        if inner.requests.len() >= self.max_requests as usize {
            return false;
        }

        inner.requests.push(now);
        true
    }

    /// Get the number of seconds to wait before retrying.
    pub async fn get_retry_after(&self) -> u64 {
        let inner = self.inner.lock().await;
        if let Some(oldest) = inner.requests.first() {
            let elapsed = oldest.elapsed().as_secs_f64();
            let retry = (self.window_secs - elapsed).ceil() as u64;
            retry.max(1)
        } else {
            0
        }
    }

    /// Get the current request count in the window.
    pub async fn request_count(&self) -> usize {
        let inner = self.inner.lock().await;
        inner.requests.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_disabled_allows_all() {
        let rl = RateLimiter::new(5, 1.0, false);
        for _ in 0..100 {
            assert!(rl.is_allowed().await);
        }
    }

    #[tokio::test]
    async fn test_enabled_blocks_at_limit() {
        let rl = RateLimiter::new(3, 60.0, true);
        assert!(rl.is_allowed().await);
        assert!(rl.is_allowed().await);
        assert!(rl.is_allowed().await);
        assert!(!rl.is_allowed().await);
    }
}
