// SPDX-License-Identifier: AGPL-3.0-only
//! Runtime-neutral dashboard: GitHub login, API, policy and static hosting.
//!
//! The engine owns every decision that does not need a concrete HTTP server:
//! OAuth state and callback validation, the HMAC-signed session cookie, CSRF
//! and Origin checks, GitHub permission resolution (through an injected
//! gateway), the API request/response contract and the 60-second read-only
//! permission cache.
//!
//! Runtimes provide exactly three things:
//!
//! * [`GitHubGateway`] — OAuth code exchange, repository discovery and
//!   collaborator permission lookups;
//! * [`DashboardBackend`] — the read model and panel actions (task A);
//! * [`StaticAssets`] — the compiled `web/` frontend (task B).
//!
//! The runtimes use the shared [`bridge`] to reach the durable read model and
//! panel operations.

pub mod assets;
pub mod backend;
mod base64url;
pub mod bridge;
pub mod csrf;
pub mod gateway;
pub mod http;
pub mod model;
pub mod oauth;
pub mod policy;
pub mod relay;
pub mod route;
pub mod service;
pub mod session;
pub mod setup;

pub use assets::{Asset, NoAssets, StaticAssets};
pub use backend::{
    parse_event_query, ActionContext, ActionOutcome, BackendError, ConflictReason,
    DashboardBackend, EventPage, EventQuery, EventQueryNeedle, PanelAction, StubBackend,
};
pub use csrf::{CSRF_HEADER_NAME, REQUEST_ID_HEADER_NAME};
pub use gateway::{
    GatewayError, GitHubGateway, PermissionRequest, RepoGrant, RepoListLimits, RepoPage, RepoRef,
    UserIdentity,
};
pub use http::{
    apply_security_headers, security_headers, Request, Response, MAX_DASHBOARD_BODY_BYTES,
};
pub use model::{
    ActiveView, BlockedEntry, CheckView, DeliveryView, DiagnosticsView, EventKind, EventShas,
    EventSource, EventView, ExpectedActual, ManualHoldView, OutboxView, PausedView, QueueEntry,
    ReconcileView, RepoSummary, SnapshotView, StateView, Status,
};
pub use oauth::{CounterEntropy, Entropy, EntropyError};
pub use policy::Permission;
pub use relay::{do_relay_signer, DASHBOARD_DO_KEY_LABEL};
pub use route::{classify_public, ApiRoute, PublicRoute};
pub use service::{
    ConfigError, Dashboard, DashboardConfig, DashboardService, READ_PERMISSION_CACHE_MS,
    REPOSITORY_CURSOR_LIFETIME_MS, REPOSITORY_LIST_GITHUB_CALLS, REPOSITORY_LIST_MAX_GRANTS,
    REPOSITORY_LIST_SUBREQUEST_BUDGET, REPOSITORY_LIST_SUMMARY_RESERVE,
};
pub use session::{
    CursorError, CursorSigner, Session, SessionError, SessionSigner, MAX_REPOSITORY_CURSOR_BYTES,
    MAX_REPOSITORY_CURSOR_STATE_BYTES, MIN_SESSION_SECRET_BYTES, SESSION_COOKIE_NAME,
    SESSION_LIFETIME_MS,
};
pub use setup::{SetupCheck, SetupContext, SetupView, SETUP_CACHE_MS};
