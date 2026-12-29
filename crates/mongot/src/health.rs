//! Process health: SERVING once replication has initialized, NOT_SERVING for good at shutdown.

use std::sync::atomic::{AtomicBool, Ordering};

use tonic_health::ServingStatus;
use tonic_health::server::HealthReporter;

pub struct Health {
    healthy: AtomicBool,
    terminal: AtomicBool,
    reporter: HealthReporter,
    router: axum::Router,
}

impl Health {
    pub async fn new() -> Self {
        let (reporter, service) = tonic_health::server::health_reporter();
        reporter.set_service_status("", ServingStatus::NotServing).await;
        Self {
            healthy: AtomicBool::new(false),
            terminal: AtomicBool::new(false),
            reporter,
            router: tonic::service::Routes::new(service).prepare().into_axum_router(),
        }
    }

    pub fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Relaxed)
    }

    /// Sets the state, unless shutdown has made it NOT_SERVING for good.
    pub async fn set_healthy(&self, healthy: bool) {
        if self.terminal.load(Ordering::Relaxed) {
            return;
        }
        self.healthy.store(healthy, Ordering::Relaxed);
        let status = if healthy { ServingStatus::Serving } else { ServingStatus::NotServing };
        self.reporter.set_service_status("", status).await;
    }

    pub async fn enter_terminal_state(&self) {
        self.set_healthy(false).await;
        self.terminal.store(true, Ordering::Relaxed);
    }

    /// The `grpc.health.v1.Health` service.
    pub fn grpc_router(&self) -> axum::Router {
        self.router.clone()
    }
}
