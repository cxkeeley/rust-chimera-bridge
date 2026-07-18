use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;

/// Circuit breaker states.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CircuitState {
    Closed,
    Open,
    HalfOpen,
}

/// Inner state that can change.
struct Inner {
    state: CircuitState,
    failure_count: u32,
    half_open_successes: u32,
    last_failure_time: Option<Instant>,
}

/// Network circuit breaker for upstream connections.
///
/// - Threshold: 20 failures before opening
/// - Timeout: 30 seconds before transitioning to half-open
/// - Half-open: 3 consecutive successes to close
pub struct CircuitBreaker {
    inner: RwLock<Inner>,
    threshold: u32,
    timeout_secs: u64,
    // Atomic counters for metrics
    pub total_requests: AtomicU32,
    pub total_failures: AtomicU32,
    pub circuit_breaker_trips: AtomicU32,
}

impl CircuitBreaker {
    pub fn new(threshold: u32, timeout_secs: u64) -> Arc<Self> {
        Arc::new(Self {
            inner: RwLock::new(Inner {
                state: CircuitState::Closed,
                failure_count: 0,
                half_open_successes: 0,
                last_failure_time: None,
            }),
            threshold,
            timeout_secs,
            total_requests: AtomicU32::new(0),
            total_failures: AtomicU32::new(0),
            circuit_breaker_trips: AtomicU32::new(0),
        })
    }

    /// Check if a request can be made.
    pub async fn can_request(&self) -> bool {
        let mut inner = self.inner.write().await;
        match inner.state {
            CircuitState::Closed => true,
            CircuitState::Open => {
                if let Some(last_failure) = inner.last_failure_time {
                    if last_failure.elapsed().as_secs() >= self.timeout_secs {
                        inner.state = CircuitState::HalfOpen;
                        inner.half_open_successes = 0;
                        return true;
                    }
                }
                false
            }
            CircuitState::HalfOpen => true,
        }
    }

    /// Record a successful request.
    pub async fn record_success(&self) {
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        let mut inner = self.inner.write().await;
        if inner.state == CircuitState::HalfOpen {
            inner.half_open_successes += 1;
            if inner.half_open_successes >= 3 {
                inner.state = CircuitState::Closed;
                inner.half_open_successes = 0;
            }
        }
        inner.failure_count = 0;
    }

    /// Record a failed request.
    pub async fn record_failure(&self) {
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        self.total_failures.fetch_add(1, Ordering::Relaxed);
        let mut inner = self.inner.write().await;
        inner.failure_count += 1;
        inner.last_failure_time = Some(Instant::now());
        inner.half_open_successes = 0;

        if inner.failure_count >= self.threshold && inner.state != CircuitState::Open {
            inner.state = CircuitState::Open;
            self.circuit_breaker_trips.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Get the current state.
    pub async fn state(&self) -> CircuitState {
        self.inner.read().await.state
    }

    /// Get the current failure count.
    pub async fn failure_count(&self) -> u32 {
        self.inner.read().await.failure_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_initial_state_closed() {
        let cb = CircuitBreaker::new(5, 30);
        assert_eq!(cb.state().await, CircuitState::Closed);
        assert!(cb.can_request().await);
    }

    #[tokio::test]
    async fn test_opens_after_threshold_failures() {
        let cb = CircuitBreaker::new(3, 30);
        for _ in 0..3 {
            cb.record_failure().await;
        }
        assert_eq!(cb.state().await, CircuitState::Open);
        assert!(!cb.can_request().await);
    }

    #[tokio::test]
    async fn test_success_resets_failure_count() {
        let cb = CircuitBreaker::new(3, 30);
        cb.record_failure().await;
        cb.record_failure().await;
        cb.record_success().await;
        cb.record_failure().await;
        // Only 1 failure after the success reset
        assert_eq!(cb.failure_count().await, 1);
    }
}
