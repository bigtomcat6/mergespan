// SPDX-License-Identifier: AGPL-3.0-only
//! Defensive host test: unauthenticated API requests never reach the DO
//! backend. The Worker-side backend is the only path to the repository DO.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use mergespan_engine::dashboard::backend::{
    ActionContext, ActionOutcome, BackendError, DashboardBackend, EventPage, EventQuery,
    PanelAction,
};
use mergespan_engine::dashboard::gateway::stub::StubGateway;
use mergespan_engine::dashboard::gateway::RepoGrant;
use mergespan_engine::dashboard::http::Request;
use mergespan_engine::dashboard::model::{DiagnosticsView, RepoSummary, StateView};
use mergespan_engine::dashboard::oauth::CounterEntropy;
use mergespan_engine::dashboard::service::Dashboard;
use mergespan_engine::dashboard::session::Session;
use mergespan_engine::dashboard::setup::SetupContext;
use mergespan_engine::dashboard::{EventView, NoAssets};
use mergespan_engine::stats::{StatsQuery, StatsView};

const NOW: u64 = 1_700_000_000_000;
const ORIGIN: &str = "https://dashboard.example.com";

fn block_on<F: Future>(future: F) -> F::Output {
    struct ThreadWake;
    impl Wake for ThreadWake {
        fn wake(self: Arc<Self>) {}
    }
    let waker = Waker::from(Arc::new(ThreadWake));
    let mut context = Context::from_waker(&waker);
    let mut future = Box::pin(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

#[derive(Clone, Default)]
struct CountingBackend {
    calls: Arc<AtomicUsize>,
}

impl CountingBackend {
    fn reached() -> ! {
        panic!("the repository DO backend was reached without a session")
    }
}

impl DashboardBackend for CountingBackend {
    fn state<'a>(
        &'a self,
        _grant: &'a RepoGrant,
        _session: &'a Session,
        _now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<StateView, BackendError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Self::reached() })
    }

    fn events<'a>(
        &'a self,
        _grant: &'a RepoGrant,
        _query: &'a EventQuery,
    ) -> Pin<Box<dyn Future<Output = Result<EventPage, BackendError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Self::reached() })
    }

    fn pr_events<'a>(
        &'a self,
        _grant: &'a RepoGrant,
        _pr: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<EventView>, BackendError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Self::reached() })
    }

    fn event_by_id<'a>(
        &'a self,
        _grant: &'a RepoGrant,
        _id: u64,
    ) -> Pin<Box<dyn Future<Output = Result<EventView, BackendError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Self::reached() })
    }

    fn diagnostics<'a>(
        &'a self,
        _grant: &'a RepoGrant,
        _now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<DiagnosticsView, BackendError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Self::reached() })
    }

    fn stats<'a>(
        &'a self,
        _grant: &'a RepoGrant,
        _query: &'a StatsQuery,
        _now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<StatsView, BackendError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Self::reached() })
    }

    fn setup_context<'a>(
        &'a self,
        _grant: &'a RepoGrant,
        _now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<SetupContext, BackendError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Self::reached() })
    }

    fn raw_state<'a>(
        &'a self,
        _grant: &'a RepoGrant,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, BackendError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Self::reached() })
    }

    fn action<'a>(
        &'a self,
        _grant: &'a RepoGrant,
        _action: PanelAction,
        _context: ActionContext<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ActionOutcome, BackendError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Self::reached() })
    }

    fn repositories<'a>(
        &'a self,
        _session: &'a Session,
        _grants: &'a [RepoGrant],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<RepoSummary>, BackendError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Self::reached() })
    }
}

#[test]
fn unauthenticated_api_never_reaches_the_do_backend() {
    let backend = CountingBackend::default();
    let calls = Arc::clone(&backend.calls);
    let config = mergespan_engine::dashboard::DashboardConfig::new(
        ORIGIN,
        "Iv1.client",
        "test-client-secret",
        [0x37u8; 32],
    )
    .expect("test config is valid");
    let dashboard: Dashboard<CountingBackend, StubGateway, NoAssets> =
        Dashboard::new(config, backend, StubGateway::new(), NoAssets)
            .expect("test config is valid");
    let entropy = CounterEntropy::new();
    for path in [
        "/api/v1/me",
        "/api/v1/repos/acme/demo/state",
        "/api/v1/repos/acme/demo/events",
        "/api/v1/nope",
    ] {
        let response = block_on(dashboard.handle(Request::new("GET", path), NOW, &entropy));
        assert_eq!(response.status, 401, "{path}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
