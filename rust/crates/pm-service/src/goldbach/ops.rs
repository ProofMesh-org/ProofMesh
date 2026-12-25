//! Goldbach operational snapshot and periodic sweep services (`C-055`, `C-064`).
//!
//! Wraps the storage traits from `pm-data` so `pm-host` never calls
//! `pm_data::reflux_congestion`, `pm_data::task_breaker`, or raw repository
//! trait methods directly.

use pm_data::{
    DataError, GoldbachSyncHealthRepository, RefluxCongestionRepository, TaskBreakerRepository,
};
pub use pm_data::reflux_congestion::{
    CongestionRecord, CongestionSnapshot, DEFAULT_THRESHOLD_SECONDS,
};
pub use pm_data::task_breaker::{
    BreakerPassOutcome, BreakerRecord, BreakerSnapshot, DEFAULT_FALSE_THRESHOLD,
    DEFAULT_LEASE_THRESHOLD,
};
use pm_domain::DomainError;
use serde_json::Value;
use std::sync::Arc;

/// Service boundary for `GET /api/goldbach/sync-health`.
#[derive(Clone)]
pub struct SyncHealthService {
    repo: Arc<dyn GoldbachSyncHealthRepository>,
}

impl SyncHealthService {
    pub fn new(repo: Arc<dyn GoldbachSyncHealthRepository>) -> Self {
        Self { repo }
    }

    pub async fn snapshot(&self, now: f64) -> Result<Value, DomainError> {
        self.repo
            .goldbach_sync_health(now)
            .await
            .map_err(DataError::into_domain)
    }
}

/// Service boundary for `GET /api/goldbach/reflux-congestion` and its periodic loop.
#[derive(Clone)]
pub struct RefluxCongestionService {
    repo: Arc<dyn RefluxCongestionRepository>,
}

impl RefluxCongestionService {
    pub fn new(repo: Arc<dyn RefluxCongestionRepository>) -> Self {
        Self { repo }
    }

    pub async fn snapshot(&self, now: f64) -> Result<Value, DomainError> {
        self.repo
            .reflux_congestion(now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn run_pass_if_enabled(
        &self,
        now: f64,
    ) -> Result<Option<CongestionSnapshot>, DomainError> {
        if !self
            .repo
            .reflux_congestion_enabled()
            .await
            .unwrap_or(false)
        {
            return Ok(None);
        }
        let threshold = self
            .repo
            .threshold_seconds()
            .await
            .unwrap_or(DEFAULT_THRESHOLD_SECONDS);
        self.repo
            .run_reflux_congestion_pass(now, threshold)
            .await
            .map(Some)
            .map_err(DataError::into_domain)
    }
}

/// Service boundary for `GET /api/goldbach/task-breaker` and its periodic loop.
#[derive(Clone)]
pub struct TaskBreakerService {
    repo: Arc<dyn TaskBreakerRepository>,
}

impl TaskBreakerService {
    pub fn new(repo: Arc<dyn TaskBreakerRepository>) -> Self {
        Self { repo }
    }

    pub async fn snapshot(&self, now: f64) -> Result<Value, DomainError> {
        self.repo
            .task_breaker(now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn run_pass_if_enabled(
        &self,
        now: f64,
    ) -> Result<Option<BreakerPassOutcome>, DomainError> {
        if !self.repo.task_breaker_enabled().await.unwrap_or(false) {
            return Ok(None);
        }
        let false_threshold = self
            .repo
            .false_threshold()
            .await
            .unwrap_or(DEFAULT_FALSE_THRESHOLD);
        let lease_threshold = self
            .repo
            .lease_threshold()
            .await
            .unwrap_or(DEFAULT_LEASE_THRESHOLD);
        let auto_pause = self.repo.auto_pause_enabled().await.unwrap_or(false);
        self.repo
            .run_task_breaker_pass(now, false_threshold, lease_threshold, auto_pause)
            .await
            .map(Some)
            .map_err(DataError::into_domain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct MockSyncHealth {
        fail: bool,
    }

    #[async_trait]
    impl GoldbachSyncHealthRepository for MockSyncHealth {
        async fn goldbach_sync_health(&self, now: f64) -> Result<Value, DataError> {
            if self.fail {
                Err(DataError::Unavailable("sync health unavailable".into()))
            } else {
                Ok(json!({ "ok": true, "now": now }))
            }
        }
    }

    struct MockRefluxRepo {
        enabled: bool,
        threshold: f64,
        pass_calls: AtomicUsize,
    }

    #[async_trait]
    impl RefluxCongestionRepository for MockRefluxRepo {
        async fn reflux_congestion(&self, now: f64) -> Result<Value, DataError> {
            Ok(json!({ "now": now }))
        }
        async fn reflux_congestion_enabled(&self) -> Result<bool, DataError> {
            Ok(self.enabled)
        }
        async fn threshold_seconds(&self) -> Result<f64, DataError> {
            Ok(self.threshold)
        }
        async fn run_reflux_congestion_pass(
            &self,
            now: f64,
            threshold_seconds: f64,
        ) -> Result<CongestionSnapshot, DataError> {
            self.pass_calls.fetch_add(1, Ordering::SeqCst);
            Ok(CongestionSnapshot {
                schema_version: 1,
                scanned_at: now,
                threshold_seconds,
                first_seen: BTreeMap::new(),
                records: Vec::new(),
            })
        }
    }

    struct MockBreakerRepo {
        enabled: bool,
        auto_pause: bool,
        saw_auto_pause: AtomicBool,
        pass_calls: AtomicUsize,
    }

    #[async_trait]
    impl TaskBreakerRepository for MockBreakerRepo {
        async fn task_breaker(&self, now: f64) -> Result<Value, DataError> {
            Ok(json!({ "now": now }))
        }
        async fn task_breaker_enabled(&self) -> Result<bool, DataError> {
            Ok(self.enabled)
        }
        async fn false_threshold(&self) -> Result<i64, DataError> {
            Ok(4)
        }
        async fn lease_threshold(&self) -> Result<i64, DataError> {
            Ok(5)
        }
        async fn auto_pause_enabled(&self) -> Result<bool, DataError> {
            Ok(self.auto_pause)
        }
        async fn run_task_breaker_pass(
            &self,
            now: f64,
            false_threshold: i64,
            lease_threshold: i64,
            auto_pause: bool,
        ) -> Result<BreakerPassOutcome, DataError> {
            self.saw_auto_pause.store(auto_pause, Ordering::SeqCst);
            self.pass_calls.fetch_add(1, Ordering::SeqCst);
            Ok(BreakerPassOutcome {
                snapshot: BreakerSnapshot {
                    schema_version: 1,
                    scanned_at: now,
                    false_threshold,
                    lease_threshold,
                    records: Vec::new(),
                    trip_state: BTreeMap::new(),
                },
                alerts: Vec::new(),
                paused_now: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn sync_health_service_delegates_and_maps_errors() {
        let ok_svc = SyncHealthService::new(Arc::new(MockSyncHealth { fail: false }));
        assert_eq!(ok_svc.snapshot(42.0).await.unwrap()["now"], json!(42.0));

        let err_svc = SyncHealthService::new(Arc::new(MockSyncHealth { fail: true }));
        assert!(matches!(
            err_svc.snapshot(42.0).await,
            Err(DomainError::ServiceUnavailable(_))
        ));
    }

    #[tokio::test]
    async fn reflux_and_breaker_services_respect_runtime_enable_flag() {
        let disabled_reflux = Arc::new(MockRefluxRepo {
            enabled: false,
            threshold: 120.0,
            pass_calls: AtomicUsize::new(0),
        });
        let svc = RefluxCongestionService::new(disabled_reflux.clone());
        assert!(svc.run_pass_if_enabled(100.0).await.unwrap().is_none());
        assert_eq!(disabled_reflux.pass_calls.load(Ordering::SeqCst), 0);

        let enabled_reflux = Arc::new(MockRefluxRepo {
            enabled: true,
            threshold: 240.0,
            pass_calls: AtomicUsize::new(0),
        });
        let svc = RefluxCongestionService::new(enabled_reflux.clone());
        let snap = svc.run_pass_if_enabled(100.0).await.unwrap().unwrap();
        assert_eq!(snap.threshold_seconds, 240.0);
        assert_eq!(enabled_reflux.pass_calls.load(Ordering::SeqCst), 1);

        let disabled_breaker = Arc::new(MockBreakerRepo {
            enabled: false,
            auto_pause: true,
            saw_auto_pause: AtomicBool::new(false),
            pass_calls: AtomicUsize::new(0),
        });
        let bsvc = TaskBreakerService::new(disabled_breaker.clone());
        assert!(bsvc.run_pass_if_enabled(100.0).await.unwrap().is_none());
        assert_eq!(disabled_breaker.pass_calls.load(Ordering::SeqCst), 0);

        let enabled_breaker = Arc::new(MockBreakerRepo {
            enabled: true,
            auto_pause: true,
            saw_auto_pause: AtomicBool::new(false),
            pass_calls: AtomicUsize::new(0),
        });
        let bsvc = TaskBreakerService::new(enabled_breaker.clone());
        let outcome = bsvc.run_pass_if_enabled(100.0).await.unwrap().unwrap();
        assert_eq!(outcome.snapshot.false_threshold, 4);
        assert_eq!(outcome.snapshot.lease_threshold, 5);
        assert!(enabled_breaker.saw_auto_pause.load(Ordering::SeqCst));
        assert_eq!(enabled_breaker.pass_calls.load(Ordering::SeqCst), 1);
    }
}
