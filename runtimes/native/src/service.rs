//! The native service: HTTP ingress plus one serialized durable alarm loop per
//! repository.
//!
//! # Concurrency model
//!
//! Each repository owns its own `LocalSet` task: at most one alarm slice at a
//! time, while webhook accepts run concurrently with the slice's outbound
//! awaits. The `Exclusive` gate is only held across the short SQLite critical
//! sections.
//!
//! # Multi-repository routing
//!
//! One process owns one locked data directory and may serve any number of
//! repositories. Each repository gets its own SQLite database, its own WAL
//! file set, its own durable queue and its own alarm. The registry routes a
//! delivery by its signed numeric repository ID and lazily opens the matching
//! database. A delivery for a different repository never blocks, and never
//! shares state, with another repository's work.
//!
//! # Restart
//!
//! SQLite is the only durable store. A slice interrupted before its result is
//! applied leaves the command phase as `Sending`; the next process converts it
//! to `Ambiguous` and issues the engine's read-first recovery instead of
//! repeating an ambiguous mutation. On startup the loop wakes immediately so
//! persisted work is re-armed for every discovered repository.
//!
//! # Shutdown
//!
//! `SIGTERM`/`SIGINT` stops admission and scheduling before draining the HTTP
//! listener and any in-flight repository work. Checkpoints are committed
//! before every outbound call, so anything still running is recoverable from
//! the last checkpoint.

use std::cell::Cell;
#[cfg(any(test, feature = "test-transport"))]
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, IntoFuture};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use mergespan_engine::dashboard::BackendError;
use mergespan_engine::dashboard::backend::ConflictReason;
use mergespan_engine::dashboard::bridge::{self, DashboardOperation};
use mergespan_engine::dashboard::gateway::RepoGrant;
use mergespan_engine::durable::{
    AcceptOutcome, Alarm, AlarmSchedule, Durable, Exclusive, RuntimeError,
};
use mergespan_engine::hint::HintEnvelope;
use mergespan_engine::orchestration::{
    Budget, Budgeted, Connector, Identity, InstallationLookup, TokenPresence,
    probe_repository_token, route_repository_installation,
};
use mergespan_engine::panel::PanelAction;
use mergespan_engine::platform;
use mergespan_engine::queue_api::BotIdentityCache;
use mergespan_engine::store::SqlStore;
use mergespan_github::api::{GitHubApi, Transport, TransportRequest, TransportResponse};
use mergespan_github::error::TransportError;
use mergespan_github::model::Repo;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::config::{RuntimeConfig, read_private_key, read_webhook_secret};
use crate::crypto::SigningKey;
use crate::dashboard::NativeGateway;
use crate::http::NativeTransport;
use crate::ingress::{AppState, DeliverySink, router};
use crate::lock::DataDirLock;
use crate::platform::{JsonLogSink, SqliteBackend, SystemClock, diagnostic};

/// Wall-clock budget for repository work after stop, alongside the listener's
/// 5 s drain. Unfinished slices can recover from the last checkpoint.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Retry delay after an unexpected driver error.
pub const DRIVER_RETRY_MS: u64 = 10_000;

static SYSTEM_CLOCK: SystemClock = SystemClock;
static JSON_SINK: JsonLogSink = JsonLogSink;
pub(crate) const SHUTTING_DOWN: &str = "service is shutting down";

thread_local! {
    /// Process-wide verified bot identity cache, keyed by the configured App
    /// ID. Every repository slice runs on the service's LocalSet thread, so
    /// this is shared across repositories for the process lifetime.
    static BOT_IDENTITY_CACHE: Rc<BotIdentityCache> = Rc::new(BotIdentityCache::default());
}

async fn wait_for_stop(stop: &mut watch::Receiver<bool>) {
    // A ready stop must win even if this task has exhausted its coop budget.
    let _ = tokio::task::unconstrained(stop.wait_for(|&stopped| stopped)).await;
}

/// Stable runtime error message. Never carries credentials or response bodies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceError(String);

impl ServiceError {
    fn new(message: &'static str) -> Self {
        Self(message.to_owned())
    }

    /// Construct from an owned, already-sanitized category string.
    pub fn from_message(message: String) -> Self {
        Self(message)
    }

    /// The opaque category text.
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ServiceError {}

impl RuntimeError for ServiceError {
    fn from_static(message: &'static str) -> Self {
        Self::new(message)
    }
}

/// Serializes the checkpoint critical section.
#[derive(Clone, Default)]
pub struct NativeExclusive {
    lock: Rc<tokio::sync::Mutex<()>>,
}

impl Exclusive for NativeExclusive {
    type Error = ServiceError;

    fn exclusive<R, F>(&self, body: F) -> impl Future<Output = Result<R, ServiceError>>
    where
        F: AsyncFnOnce() -> Result<R, ServiceError>,
    {
        let lock = self.lock.clone();
        async move {
            let _guard = lock.lock().await;
            body().await
        }
    }
}

/// In-process alarm store. The scheduler turns it into a monotonic sleep.
#[derive(Clone, Default)]
pub struct NativeAlarm {
    armed: Rc<Cell<Option<u64>>>,
    provisional: Rc<Cell<Option<u64>>>,
    wake: Rc<tokio::sync::Notify>,
}

impl NativeAlarm {
    /// Current armed instant, if any.
    pub fn armed_at(&self) -> Option<u64> {
        self.armed.get()
    }

    /// Wake the LocalSet scheduler so an earlier alarm set from an ingress
    /// commit is observed without waiting for the old timer.
    fn clear(&self) {
        self.armed.set(None);
        self.provisional.set(None);
    }

    fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.wake.notified()
    }

    fn schedule(&self, at_ms: u64, mode: AlarmSchedule) -> Result<(), ServiceError> {
        if at_ms == 0 {
            return Err(ServiceError::new("alarm instant is zero"));
        }
        let existing = self.armed.get();
        let (next, owned) = mode.choose(existing, self.provisional.get(), at_ms);
        self.provisional.set(owned);
        if existing == Some(next) {
            return Ok(());
        }
        self.armed.set(Some(next));
        self.wake.notify_one();
        Ok(())
    }
}

impl Alarm for NativeAlarm {
    type Error = ServiceError;

    async fn arm(&self, at_ms: u64, _: bool) -> Result<(), ServiceError> {
        self.schedule(at_ms, AlarmSchedule::Earlier)
    }

    async fn backstop(&self, at_ms: u64) -> Result<(), ServiceError> {
        self.schedule(at_ms, AlarmSchedule::Backstop)
    }

    async fn settle(&self, at_ms: u64, retry_floor: u64) -> Result<(), ServiceError> {
        self.schedule(at_ms, AlarmSchedule::Settle { retry_floor })
    }

    async fn disarm(&self) -> Result<(), ServiceError> {
        self.clear();
        self.wake.notify_one();
        Ok(())
    }

    async fn purge_store(&self) -> Result<(), ServiceError> {
        // The engine already deleted every repository row in one transaction.
        // The native runtime owns no extra storage, so only the timer remains.
        self.clear();
        self.wake.notify_one();
        Ok(())
    }
}

/// Transport selected at build time. The test variant exists only in test
/// builds and is never reachable from a released binary.
#[derive(Clone)]
pub enum RuntimeTransport {
    Native(NativeTransport),
    /// Test-only fake. The variant exists only when the crate's own test
    /// feature is enabled; production builds compile it out entirely.
    #[cfg(any(test, feature = "test-transport"))]
    Test(Rc<TestTransport>),
}

impl Transport for RuntimeTransport {
    async fn send(&self, request: TransportRequest) -> Result<TransportResponse, TransportError> {
        match self {
            Self::Native(transport) => transport.send(request).await,
            #[cfg(any(test, feature = "test-transport"))]
            Self::Test(transport) => transport.send(request).await,
        }
    }
}

#[cfg(any(test, feature = "test-transport"))]
#[derive(Default)]
pub struct TestTransport {
    pub requests: Cell<usize>,
    /// Gate consumed by the first request only, then every request returns.
    pub gate: RefCell<Option<oneshot::Receiver<()>>>,
    /// Gate consumed by every request; used to hold a slice open.
    pub always_gate: RefCell<Option<tokio::sync::broadcast::Receiver<()>>>,
    pub status: Cell<u16>,
}

#[cfg(any(test, feature = "test-transport"))]
impl Transport for TestTransport {
    async fn send(&self, _request: TransportRequest) -> Result<TransportResponse, TransportError> {
        self.requests.set(self.requests.get().saturating_add(1));
        let always = self.always_gate.borrow_mut().take();
        if let Some(mut receiver) = always {
            let _ = receiver.recv().await;
        }
        let receiver = self.gate.borrow_mut().take();
        if let Some(receiver) = receiver {
            let _ = receiver.await;
        }
        Ok(TransportResponse {
            status: match self.status.get() {
                0 => 404,
                status => status,
            },
            headers: Vec::new(),
            body: br#"{"message":"not found"}"#.to_vec(),
        })
    }
}

/// Per-slice connector.
pub struct NativeConnector {
    app_id: u64,
    key: SigningKey,
    transport: RuntimeTransport,
    budget: Rc<Budget>,
}

impl NativeConnector {
    fn new(app_id: u64, key: SigningKey, transport: RuntimeTransport) -> Self {
        Self {
            app_id,
            key,
            transport,
            budget: Rc::new(Budget::default()),
        }
    }
}

impl Connector for NativeConnector {
    type Error = ();
    type Transport = Budgeted<RuntimeTransport>;
    type Signer = SigningKey;

    async fn api(&self) -> Result<GitHubApi<Self::Transport, Self::Signer>, Self::Error> {
        Ok(GitHubApi::new(
            Budgeted::new(self.budget.clone(), self.transport.clone()),
            self.key.clone(),
        ))
    }

    fn app_id(&self) -> Option<u64> {
        Some(self.app_id)
    }

    fn retry_at(&self) -> u64 {
        self.budget.retry_at()
    }

    fn bot_identity_cache(&self) -> Option<Rc<BotIdentityCache>> {
        Some(BOT_IDENTITY_CACHE.with(Rc::clone))
    }

    fn budget_exhausted(&self) -> bool {
        self.budget.exhausted()
    }

    async fn repository_token_presence(
        &self,
        app_id: u64,
        installation_id: u64,
        repository_id: u64,
        now_unix: u64,
    ) -> TokenPresence {
        let Ok(api) = self.api().await else {
            return TokenPresence::Unknown;
        };
        probe_repository_token(&api, app_id, installation_id, repository_id, now_unix).await
    }

    async fn repository_installation_lookup(
        &self,
        app_id: u64,
        repo: &Repo,
        now_unix: u64,
    ) -> InstallationLookup {
        let Ok(api) = self.api().await else {
            return InstallationLookup::Unknown;
        };
        route_repository_installation(&api, app_id, repo, now_unix).await
    }
}

/// Shared, LocalSet-owned repository state.
struct Core {
    repo_id: u64,
    store: SqlStore<SqliteBackend>,
    gate: NativeExclusive,
    alarm: NativeAlarm,
    app_id: u64,
    key: SigningKey,
    transport: RuntimeTransport,
    #[cfg(test)]
    slice_probe: SliceProbe,
}

#[cfg(test)]
#[derive(Clone, Default)]
struct SliceProbe {
    runs: Rc<Cell<u64>>,
    gate: Rc<RefCell<Option<oneshot::Receiver<()>>>>,
}

impl Core {
    fn durable(&self) -> Durable<'_, SqliteBackend, NativeExclusive, NativeAlarm> {
        Durable {
            store: &self.store,
            gate: &self.gate,
            alarm: &self.alarm,
        }
    }
}

/// Build one repository core and validate any persisted snapshot identity.
fn open_repository_core(
    data_dir: &Path,
    repo_id: u64,
    app_id: u64,
    key: SigningKey,
    transport: RuntimeTransport,
    #[cfg(test)] slice_probe: SliceProbe,
) -> Result<Rc<Core>, ServiceError> {
    let database = repo_database_path(data_dir, repo_id);
    let backend = SqliteBackend::open(&database)
        .map_err(|_| ServiceError::new("SQLite database could not be opened"))?;
    let store = SqlStore::open(backend)
        .map_err(|_| ServiceError::new("SQLite schema could not be applied"))?;
    let core = Rc::new(Core {
        repo_id,
        store,
        gate: NativeExclusive::default(),
        alarm: NativeAlarm::default(),
        app_id,
        key,
        transport,
        #[cfg(test)]
        slice_probe,
    });
    if let Some((_revision, snapshot)) = core
        .durable()
        .load()
        .map_err(|_| ServiceError::new("SQLite snapshot could not be read"))?
    {
        if snapshot.identity.id() != repo_id {
            return Err(ServiceError::new(
                "repository database identity does not match its file",
            ));
        }
        // Native already discovers these stores on startup, including ones
        // that can only run an access probe.
        core.alarm.armed.set(Some(platform::now_ms().unwrap_or(1)));
    }
    Ok(core)
}

fn repo_database_path(data_dir: &Path, repo_id: u64) -> PathBuf {
    data_dir
        .join("repos")
        .join(format!("repo-{repo_id}.sqlite3"))
}

/// Public handle used by the HTTP layer.
#[derive(Clone)]
pub struct RepositoryRuntime {
    commands: mpsc::Sender<RepositoryCommand>,
    stop: watch::Receiver<bool>,
}

impl RepositoryRuntime {
    /// Commit one verified delivery and only then acknowledge it.
    pub async fn accept_delivery(
        &self,
        identity: Identity,
        hint: HintEnvelope,
    ) -> Result<AcceptOutcome, ServiceError> {
        let (reply, response) = oneshot::channel();
        let mut stop = self.stop.clone();
        tokio::select! {
            biased;
            () = wait_for_stop(&mut stop) => return Err(ServiceError::new(SHUTTING_DOWN)),
            result = self.commands.send(RepositoryCommand::Accept(Box::new(AcceptCommand { identity, hint, reply }))) => {
                result.map_err(|_| ServiceError::new("queue runtime is unavailable"))?;
            }
        }
        // An already-started commit can still return its durable result.
        response.await.map_err(|_| {
            ServiceError::new(if *self.stop.borrow() {
                SHUTTING_DOWN
            } else {
                "queue runtime stopped"
            })
        })?
    }

    pub(crate) async fn dashboard<T: serde::de::DeserializeOwned>(
        &self,
        grant: &RepoGrant,
        operation: DashboardOperation,
    ) -> Result<T, BackendError> {
        let (reply, response) = oneshot::channel();
        let mut stop = self.stop.clone();
        let command = RepositoryCommand::Dashboard {
            grant: grant.clone(),
            operation: Box::new(operation),
            reply,
        };
        tokio::select! {
            biased;
            () = wait_for_stop(&mut stop) => return Err(BackendError::Unavailable),
            result = self.commands.send(command) => result.map_err(|_| BackendError::Unavailable)?,
        }
        let value = response.await.map_err(|_| BackendError::Unavailable)??;
        serde_json::from_value(value).map_err(|_| BackendError::Unavailable)
    }
}

impl DeliverySink for RepositoryRuntime {
    fn accept(
        &self,
        identity: Identity,
        hint: HintEnvelope,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AcceptOutcome, ServiceError>> + Send + '_>,
    > {
        Box::pin(self.accept_delivery(identity, hint))
    }
}

struct AcceptCommand {
    identity: Identity,
    hint: HintEnvelope,
    reply: oneshot::Sender<Result<AcceptOutcome, ServiceError>>,
}

// Dashboard operations share the same actor and checkpoint gate as deliveries.
enum RepositoryCommand {
    Accept(Box<AcceptCommand>),
    Dashboard {
        grant: RepoGrant,
        operation: Box<DashboardOperation>,
        reply: oneshot::Sender<Result<serde_json::Value, BackendError>>,
    },
}

struct Registry {
    data_dir: PathBuf,
    app_id: u64,
    key: SigningKey,
    transport: RuntimeTransport,
    expected_repository: Option<(String, String)>,
    repos: BTreeMap<u64, mpsc::Sender<RepositoryCommand>>,
    actors: JoinSet<()>,
    stop: watch::Receiver<bool>,
    #[cfg(test)]
    slice_probe: SliceProbe,
}

impl Registry {
    /// Validate the locked data directory and rediscover every persisted
    /// repository queue without touching any data.
    fn startup(
        data_dir: &Path,
        app_id: u64,
        key: SigningKey,
        transport: RuntimeTransport,
        expected_repository: Option<(String, String)>,
        stop: watch::Receiver<bool>,
        #[cfg(test)] slice_probe: SliceProbe,
    ) -> Result<Self, ServiceError> {
        // Refuse to ignore a legacy or unexpected database file. No production
        // native installs exist yet, so silently adopting (or dropping) such a
        // file would be a data-integrity bug; the operator must move it aside.
        for entry in std::fs::read_dir(data_dir)
            .map_err(|_| ServiceError::new("data directory could not be read"))?
        {
            let entry = entry.map_err(|_| ServiceError::new("data directory could not be read"))?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "mergespan.lock" || name == "repos" {
                continue;
            }
            if name.ends_with(".sqlite3")
                || name.ends_with(".sqlite3-wal")
                || name.ends_with(".sqlite3-shm")
                || name.ends_with(".sqlite3-journal")
            {
                return Err(ServiceError::new(
                    "unexpected legacy database in the data directory; refusing to start",
                ));
            }
        }

        let repos_dir = data_dir.join("repos");
        match std::fs::symlink_metadata(&repos_dir) {
            Ok(metadata) if metadata.is_dir() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&repos_dir)
                    .map_err(|_| ServiceError::new("repository directory could not be created"))?;
            }
            _ => return Err(ServiceError::new("invalid repository directory")),
        }

        let mut ids = BTreeSet::new();
        let mut sidecars = BTreeSet::new();
        for entry in std::fs::read_dir(&repos_dir)
            .map_err(|_| ServiceError::new("repository directory could not be read"))?
        {
            let entry =
                entry.map_err(|_| ServiceError::new("repository directory could not be read"))?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
                return Err(ServiceError::new(
                    "repository databases and sidecars must be regular files",
                ));
            }
            let Some((base, suffix)) = name
                .strip_prefix("repo-")
                .and_then(|name| name.split_once(".sqlite3"))
            else {
                return Err(ServiceError::new("invalid repository database name"));
            };
            let id: u64 = base
                .parse()
                .map_err(|_| ServiceError::new("invalid repository id"))?;
            if id == 0 || base != id.to_string() {
                return Err(ServiceError::new("invalid repository database name"));
            }
            match suffix {
                "" => ids.insert(id),
                "-wal" | "-shm" | "-journal" => sidecars.insert(id),
                _ => return Err(ServiceError::new("invalid repository database name")),
            };
        }
        if !sidecars.is_subset(&ids) {
            return Err(ServiceError::new(
                "orphaned SQLite sidecar without its repository database; refusing to start",
            ));
        }

        let mut registry = Self {
            data_dir: data_dir.to_owned(),
            app_id,
            key,
            transport,
            expected_repository,
            repos: BTreeMap::new(),
            actors: JoinSet::new(),
            stop,
            #[cfg(test)]
            slice_probe,
        };
        for id in ids {
            registry.start_repo(id)?;
        }
        diagnostic(&serde_json::json!({
            "event": "startup_recovered",
            "repositories": registry.repos.len(),
        }));
        Ok(registry)
    }

    fn start_repo(&mut self, id: u64) -> Result<(), ServiceError> {
        let core = open_repository_core(
            &self.data_dir,
            id,
            self.app_id,
            self.key.clone(),
            self.transport.clone(),
            #[cfg(test)]
            self.slice_probe.clone(),
        )?;
        let (commands, inbox) = mpsc::channel(64);
        self.actors
            .spawn_local(actor_loop(core, inbox, self.stop.clone()));
        self.repos.insert(id, commands);
        Ok(())
    }

    fn allows_repo(&self, owner: &str, name: &str) -> bool {
        self.expected_repository
            .as_ref()
            .is_none_or(|(o, n)| owner.eq_ignore_ascii_case(o) && name.eq_ignore_ascii_case(n))
    }

    async fn dispatch(mut self, mut inbox: mpsc::Receiver<RepositoryCommand>) {
        loop {
            let command = tokio::select! {
                biased;
                () = wait_for_stop(&mut self.stop) => break,
                command = inbox.recv() => command,
            };
            let Some(command) = command else { break };
            let (id, command) = match command {
                RepositoryCommand::Accept(accept) => {
                    if !self
                        .allows_repo(&accept.hint.repository_owner, &accept.hint.repository_name)
                    {
                        let _ = accept.reply.send(Ok(AcceptOutcome::IdentityMismatch));
                        continue;
                    }
                    let id = accept.hint.repository_id;
                    if !self.repos.contains_key(&id)
                        && let Err(error) = self.start_repo(id)
                    {
                        let _ = accept.reply.send(Err(error));
                        continue;
                    }
                    (id, RepositoryCommand::Accept(accept))
                }
                RepositoryCommand::Dashboard {
                    grant,
                    operation,
                    reply,
                } => {
                    let id = grant.repository_id;
                    if !self.allows_repo(&grant.repo.owner, &grant.repo.repo) {
                        let _ = reply.send(Err(BackendError::NotFound));
                        continue;
                    }
                    if !self.repos.contains_key(&id) {
                        // A console reconcile is the only dashboard write that
                        // may create the repository checkpoint. Every other
                        // write must match the Cloudflare DO and report the
                        // actionable conflict instead of a generic 404. Reads
                        // keep their existing not-found answer and never
                        // create state.
                        let missing = match operation.as_ref() {
                            DashboardOperation::Action {
                                action: PanelAction::Reconcile,
                                ..
                            } => {
                                if self.start_repo(id).is_err() {
                                    let _ = reply.send(Err(BackendError::Unavailable));
                                    continue;
                                }
                                None
                            }
                            DashboardOperation::Action { .. } => {
                                Some(BackendError::ConflictWith(ConflictReason::NotInitialized))
                            }
                            _ => Some(BackendError::NotFound),
                        };
                        if let Some(error) = missing {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                    }
                    (
                        id,
                        RepositoryCommand::Dashboard {
                            grant,
                            operation,
                            reply,
                        },
                    )
                }
            };
            // Forward the original reply; do not block other repos on a commit.
            if let Err(error) = self.repos[&id].try_send(command) {
                match error.into_inner() {
                    RepositoryCommand::Accept(accept) => {
                        let _ = accept
                            .reply
                            .send(Err(ServiceError::new("repository queue is busy")));
                    }
                    RepositoryCommand::Dashboard { reply, .. } => {
                        let _ = reply.send(Err(BackendError::Unavailable));
                    }
                }
            }
        }

        // Dropping the receiver fails every queued reply without acknowledging it.
        drop(inbox);
        self.repos.clear();
        let drain = async { while self.actors.join_next().await.is_some() {} };
        if tokio::time::timeout(DRAIN_TIMEOUT, drain).await.is_err() {
            self.actors.shutdown().await;
        }
    }
}

/// Run the service until shutdown. Consumes the data-dir lock for the whole
/// process lifetime.
pub async fn run(
    config: RuntimeConfig,
    lock: DataDirLock,
    shutdown: impl Future<Output = ()>,
) -> Result<(), ServiceError> {
    run_with_transport_builder(config, lock, shutdown, || {
        NativeTransport::new()
            .map(RuntimeTransport::Native)
            .map_err(|_| ServiceError::new("GitHub HTTPS transport is unavailable"))
    })
    .await
}

/// Build and run the service with an explicit transport. Only the production
/// entry point above constructs the native variant; tests inject an in-process
/// fake so no release binary exposes an authentication or TLS switch.
#[doc(hidden)]
pub async fn run_with_transport_builder<F>(
    config: RuntimeConfig,
    lock: DataDirLock,
    shutdown: impl Future<Output = ()>,
    build_transport: F,
) -> Result<(), ServiceError>
where
    F: FnOnce() -> Result<RuntimeTransport, ServiceError>,
{
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(run_local(config, shutdown, build_transport))
        .await;
    // Even on cancellation the LocalSet owns all DB work and drops before the lock.
    drop(local);
    drop(lock);
    result
}

async fn run_local<F>(
    config: RuntimeConfig,
    shutdown: impl Future<Output = ()>,
    build_transport: F,
) -> Result<(), ServiceError>
where
    F: FnOnce() -> Result<RuntimeTransport, ServiceError>,
{
    platform::install_clock(&SYSTEM_CLOCK);
    platform::install_log_sink(&JSON_SINK);

    let warmed = mergespan_engine::hint::warm_webhook_path();
    diagnostic(&serde_json::json!({
        "event": "startup_warmup",
        "result": if warmed { "ok" } else { "failed" },
    }));

    let key = read_private_key(&config.app_private_key_file)
        .and_then(|pem| {
            SigningKey::from_pem(&pem).map_err(|_| crate::config::ConfigError::EmptyCredential)
        })
        .map_err(|_| ServiceError::new("GitHub App private key is unusable"))?;
    let secret = read_webhook_secret(&config.webhook_secret_file)
        .map_err(|_| ServiceError::new("webhook secret is unusable"))?;

    let (stop_tx, stop) = watch::channel(false);
    let (commands, inbox) = mpsc::channel(64);
    let runtime = RepositoryRuntime {
        commands,
        stop: stop.clone(),
    };
    let dashboard = match &config.dashboard {
        Some(settings) => {
            let session_secret = read_webhook_secret(&settings.session_secret_file)
                .map_err(|_| ServiceError::new("dashboard session secret is unusable"))?;
            let client_secret = read_webhook_secret(&settings.client_secret_file)
                .map_err(|_| ServiceError::new("GitHub OAuth client secret is unusable"))?;
            let dashboard_config = mergespan_engine::dashboard::DashboardConfig::new(
                settings.origin.clone(),
                settings.client_id.clone(),
                client_secret,
                session_secret.as_bytes(),
            )
            .map_err(|_| ServiceError::new("dashboard configuration is invalid"))?;
            let gateway = NativeGateway::new(
                config.app_id,
                key.clone(),
                NativeTransport::new()
                    .map_err(|_| ServiceError::new("dashboard GitHub transport is unavailable"))?,
                &dashboard_config,
            )
            .map_err(|_| ServiceError::new("dashboard GitHub client is unavailable"))?;
            let dashboard = mergespan_engine::dashboard::Dashboard::new(
                dashboard_config,
                runtime.clone(),
                gateway,
                crate::assets::EmbeddedAssets,
            )
            .map_err(|_| ServiceError::new("dashboard configuration is invalid"))?;
            Some(Arc::new(dashboard))
        }
        None => None,
    };

    let transport = build_transport()?;

    let listener = tokio::net::TcpListener::bind(&config.listen)
        .await
        .map_err(|_| ServiceError::new("HTTP listener could not bind"))?;
    let registry = Registry::startup(
        &config.data_dir,
        config.app_id,
        key,
        transport,
        config.repository.clone(),
        stop.clone(),
        #[cfg(test)]
        SliceProbe::default(),
    )
    .inspect_err(|error| {
        diagnostic(&serde_json::json!({
            "event": "startup_error",
            "message": error.message(),
        }));
    })?;

    let sink: Arc<dyn DeliverySink> = Arc::new(runtime);
    let state = AppState::new(secret, sink).with_dashboard(dashboard);

    diagnostic(&serde_json::json!({
        "event": "startup",
        "listen": config.listen,
        "app_id": config.app_id,
        "data_dir": config.data_dir.display().to_string(),
        "repository": config.repository.as_ref().map(|(o, n)| format!("{o}/{n}")),
        "repositories": registry.repos.len(),
        "dashboard": config.dashboard.is_some(),
    }));

    let mut listener_stop = stop;
    let server = axum::serve(listener, router(state))
        .with_graceful_shutdown(async move { wait_for_stop(&mut listener_stop).await })
        .into_future();
    let dispatcher = registry.dispatch(inbox);
    tokio::pin!(server);
    tokio::pin!(dispatcher);
    tokio::pin!(shutdown);

    tokio::select! {
        biased;
        _ = &mut shutdown => {}
        result = &mut server => {
            stop_tx.send_replace(true);
            dispatcher.await;
            return result.map_err(|_| ServiceError::new("HTTP server failed"));
        }
        () = &mut dispatcher => return Err(ServiceError::new("queue runtime stopped")),
    }

    stop_tx.send_replace(true);
    diagnostic(&serde_json::json!({"event": "shutdown", "phase": "listener"}));
    let _ = tokio::join!(
        tokio::time::timeout(Duration::from_secs(5), &mut server),
        dispatcher
    );
    diagnostic(&serde_json::json!({"event": "shutdown", "phase": "complete"}));
    Ok(())
}

/// Per-repository alarm loop.
async fn actor_loop(
    core: Rc<Core>,
    mut inbox: mpsc::Receiver<RepositoryCommand>,
    mut stop: watch::Receiver<bool>,
) {
    let mut slice: Option<std::pin::Pin<Box<dyn Future<Output = ()>>>> = None;
    loop {
        let armed = core.alarm.armed_at();
        let sleep = armed.map(|at| {
            let now = platform::now_ms().unwrap_or(at);
            Duration::from_millis(at.saturating_sub(now))
        });

        tokio::select! {
            biased;
            () = wait_for_stop(&mut stop) => break,
            _ = async { slice.as_mut().unwrap().await }, if slice.is_some() => slice = None,
            _ = core.alarm.notified() => {},
            _ = async {
                let delay = sleep.unwrap();
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
            }, if slice.is_none() && sleep.is_some() => {
                core.alarm.clear();
                let core = core.clone();
                let slice_stop = stop.clone();
                slice = Some(Box::pin(async move {
                    if *slice_stop.borrow() {
                        return;
                    }
                    #[cfg(test)]
                    {
                        let probe = &core.slice_probe;
                        probe.runs.set(probe.runs.get().saturating_add(1));
                        let receiver = probe.gate.borrow_mut().take();
                        if let Some(receiver) = receiver {
                            let _ = receiver.await;
                        }
                    }
                    run_slice(core).await;
                }));
            }
            command = inbox.recv() => {
                let Some(command) = command else { break };
                let accept = match command {
                    RepositoryCommand::Accept(accept) => accept,
                    RepositoryCommand::Dashboard { grant, operation, reply } => {
                        let Ok(identity) = Identity::from_parts(grant.repository_id, grant.installation_id, &grant.repo.owner, &grant.repo.repo) else {
                            let _ = reply.send(Err(BackendError::RepositoryMismatch));
                            continue;
                        };
                        let durable = core.durable();
                        let result = tokio::select! {
                            biased;
                            () = wait_for_stop(&mut stop) => Err(BackendError::Unavailable),
                            result = bridge::dispatch(&durable, identity, *operation) => result,
                        };
                        let _ = reply.send(result);
                        continue;
                    }
                };
                let AcceptCommand {
                    identity,
                    hint,
                    reply,
                } = *accept;
                let durable = core.durable();
                let connector = NativeConnector::new(core.app_id, core.key.clone(), core.transport.clone());
                let commit = durable.accept_hint(
                    identity,
                    &hint,
                    platform::now_ms().unwrap_or(0),
                    &connector,
                );
                let outcome = tokio::select! {
                    biased;
                    () = wait_for_stop(&mut stop) => Err(ServiceError::new(SHUTTING_DOWN)),
                    result = commit => result,
                };
                if let Err(error) = &outcome {
                    diagnostic(&serde_json::json!({
                        "event": "ingress_result",
                        "result": "error",
                        "message": error.message(),
                    }));
                }
                let _ = reply.send(outcome);
            },
        }
    }

    drop(inbox);
    if let Some(slice) = slice {
        slice.await;
    }
}

async fn run_slice(core: Rc<Core>) {
    let connector = NativeConnector::new(core.app_id, core.key.clone(), core.transport.clone());
    let result = core.durable().run_slice(&connector).await;
    match result {
        Ok(()) => {}
        Err(error) => {
            diagnostic(&serde_json::json!({
                "event": "slice_error",
                "repository_id": core.repo_id,
                "message": error.message(),
            }));
            if core.alarm.armed_at().is_none() && !matches!(core.durable().load(), Ok(None)) {
                let now = platform::now_ms().unwrap_or(0);
                let _ = Alarm::arm(&core.alarm, now.saturating_add(DRIVER_RETRY_MS), false).await;
            }
        }
    }
}

/// Public path helper for tests and external tooling: one database per
/// repository under `repos/repo-<numeric id>.sqlite3`.
pub fn repository_database_path(data_dir: &Path, repo_id: u64) -> PathBuf {
    repo_database_path(data_dir, repo_id)
}

/// Install process-wide adapters once. Tests call this before driving the
/// engine directly.
pub fn install_adapters() {
    platform::install_clock(&SYSTEM_CLOCK);
    platform::install_log_sink(&JSON_SINK);
}

#[cfg(test)]
mod tests {
    use super::*;
    use mergespan_engine::coordinator::Coordinator;
    use mergespan_engine::hint::HintData;
    use mergespan_engine::orchestration::Snapshot;
    use tempfile::TempDir;

    #[tokio::test]
    async fn dashboard_reads_fence_the_checkpoint_after_grant_lookup() {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use mergespan_core::{DequeueReason, EventDetail, EventKind, QueueEvent};
        use mergespan_engine::dashboard::{
            Dashboard, DashboardConfig, Permission, RepoRef, Session, SessionSigner, UserIdentity,
            gateway::stub::StubGateway,
        };
        use tower::ServiceExt;

        tokio::task::LocalSet::new().run_until(async {
            install_adapters();
            let dir = TempDir::new().unwrap();
            std::fs::create_dir(dir.path().join("repos")).unwrap();
            let core = open_repository_core(dir.path(), 42, 123,
                SigningKey::from_pem(&test_key_pem()).unwrap(),
                RuntimeTransport::Test(Rc::new(TestTransport::default())), SliceProbe::default()).unwrap();
            let mut snapshot = Snapshot::new(Identity::from_parts(42, 2, "acme", "demo").unwrap());
            let coordinator = Coordinator::new("acme/demo", test_config(), None);
            snapshot.coordinator = Some(coordinator.state().clone());
            core.durable().checkpoint(0, &snapshot, 100).unwrap();
            let old = RepoGrant { user_id: 7, installation_id: 2, repository_id: 42,
                repo: RepoRef::new("acme", "demo"), permission: Permission::Read };
            let new = RepoGrant { repo: RepoRef::new("acme", "renamed"), ..old.clone() };
            let recycled = [
                RepoGrant { installation_id: 99, ..new.clone() },
                RepoGrant { repository_id: 99, ..new.clone() },
            ];
            let user = UserIdentity { id: 7, login: "alice".into() };
            let gateway = StubGateway::new().allow_grant(user.clone(), old.clone()).allow_grant(user, new.clone());
            let (stop_tx, stop) = watch::channel(false);
            let (commands, mut relay) = mpsc::channel(8);
            let (actor_tx, actor_rx) = mpsc::channel(8);
            let actor = tokio::task::spawn_local(actor_loop(core.clone(), actor_rx, stop.clone()));
            const CHECK_URL: &str = "https://github.com/acme/renamed/actions/runs/42";
            let proxy = tokio::task::spawn_local(async move {
                let mut reads = 0;
                while let Some(command) = relay.recv().await {
                    reads += 1;
                    if reads == 2 {
                        assert!(matches!(&command, RepositoryCommand::Dashboard { grant, .. } if *grant == old));
                        // This commits after permission lookup, before the repository
                        // actor reads. Neither returned event needs to be a rename row.
                        snapshot.identity = Identity::from_parts(42, 2, "acme", "renamed").unwrap();
                        snapshot.coordinator.as_mut().unwrap().repo = "acme/renamed".into();
                        let event = QueueEvent::system(EventKind::Dequeued, Some(7), Some(1), Default::default(), EventDetail::Dequeued {
                            reason: DequeueReason::CheckFailed, message: None, failing_check: Some("ci".into()),
                            details_url: Some(CHECK_URL.into()), base_check_failure: None, old_head: None, new_head: None,
                        });
                        core.durable().checkpoint_events(1, &snapshot, &[event.clone(), event], 200).unwrap();
                    }
                    actor_tx.send(command).await.unwrap();
                }
            });
            let runtime = RepositoryRuntime { commands, stop };
            let secret = [0x5a; 32];
            let config = DashboardConfig::new("https://dashboard.example.com", "synthetic-client-id", "synthetic-secret", secret).unwrap();
            let dashboard = Dashboard::new(config, runtime.clone(), gateway.clone(), crate::assets::EmbeddedAssets).unwrap();
            let app = router(AppState::new("fake-webhook-key".into(), Arc::new(runtime.clone())).with_dashboard(Some(Arc::new(dashboard))));
            let token = SessionSigner::new(&secret).unwrap().issue(&Session { user_id: 7, login: "alice".into(), csrf_token: "csrf".into(), expires_at_ms: u64::MAX });
            let get = |slug: &str, path: &str| {
                let app = app.clone();
                let request = Request::builder().uri(format!("/api/v1/repos/acme/{slug}/{path}"))
                    .header("cookie", format!("mergespan_session={token}")).body(Body::empty()).unwrap();
                async move {
                    let response = app.oneshot(request).await.unwrap();
                    let status = response.status().as_u16();
                    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                    (status, String::from_utf8(body.to_vec()).unwrap())
                }
            };
            assert_eq!(get("demo", "state").await.0, 200);
            let filtered = "events?kinds=dequeued&limit=1";
            let first = get("demo", filtered).await;
            assert_eq!(first.0, 404, "{first:?}");
            let (status, page) = get("renamed", filtered).await;
            assert_eq!(status, 200, "{page}");
            assert!(page.contains(CHECK_URL));
            let page: serde_json::Value = serde_json::from_str(&page).unwrap();
            let next = format!("{filtered}&cursor={}", page["next_cursor"].as_str().unwrap());
            for path in [next.as_str(), "events/2", "prs/7/events", "state", "diagnostics"] {
                let (status, body) = get("demo", path).await;
                assert_eq!(status, 404, "{path}: {body}");
                assert!(!body.contains("renamed"), "{path}: {body}");
                let (status, body) = get("renamed", path).await;
                assert_eq!(status, 200, "{path}: {body}");
                if path.contains("events") { assert!(body.contains(CHECK_URL), "{path}: {body}"); }
            }
            assert_eq!(gateway.permission_calls(), 2, "matching grants retain the normal cache");
            for grant in recycled {
                assert_eq!(runtime.dashboard::<serde_json::Value>(&grant, DashboardOperation::PrEvents { pr: 7 }).await,
                    Err(BackendError::RepositoryMismatch));
            }
            stop_tx.send_replace(true);
            actor.await.unwrap();
            proxy.abort();
        }).await;
    }

    #[tokio::test]
    async fn lifecycle_regression_dashboard_api_exposes_queue_status_and_suppresses_legacy_scan() {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use mergespan_engine::dashboard::{
            Dashboard, DashboardConfig, Permission, RepoRef, Session, SessionSigner, UserIdentity,
            gateway::stub::StubGateway,
        };
        use mergespan_engine::hint::HintData;
        use tower::ServiceExt;

        tokio::task::LocalSet::new().run_until(async {
            install_adapters();
            let dir = TempDir::new().unwrap();
            let path = repo_database_path(dir.path(), 42);
            std::fs::create_dir(path.parent().unwrap()).unwrap();
            let mut config = test_config();
            config.base = "trunk".into();
            let coordinator = Coordinator::new("acme/demo", config, None);
            let mut state = coordinator.state().clone();
            for number in [6, 7] {
                use mergespan_core::{Event, HeadActor, PrState, PullRequestObservation, reduce};
                state.core = reduce(state.core, Event::PullRequestObserved(PullRequestObservation {
                    number, state: PrState::Open, draft: false,
                    base_ref: "trunk".into(), base_repo_full_name: "acme/demo".into(),
                    head_repo_full_name: "acme/demo".into(), head_sha: "b".repeat(40),
                    base_sha: "a".repeat(40), labels: [state.config.queue_label.clone()].into(),
                    head_actor: HeadActor::Unknown, seq: number,
                })).state;
            }
            let mut snapshot = pending_snapshot(42);
            snapshot.pending.clear();
            snapshot.coordinator = Some(state);
            let store = SqlStore::open(SqliteBackend::open(&path).unwrap()).unwrap();
            store.commit_inbound(mergespan_engine::store::InboundCommit {
                delivery_id: "seed".into(),
                received_at_ms: 1,
                expected_generation: None,
                new_generation: 1,
                state_json: serde_json::to_string(&snapshot).unwrap(),
                outbox: vec![],
            }).unwrap();
            drop(store);

            let legacy_path = repo_database_path(dir.path(), 43);
            let mut legacy = Snapshot::new(Identity::from_hint(&{
                let mut hint = hint_for(43, "legacy");
                hint.repository_name = "legacy".into();
                hint
            }).unwrap());
            legacy.dormant = true; // legacy snapshot has no reason
            legacy.coordinator = Some(Coordinator::new("acme/legacy", test_config(), None).state().clone());
            let store = SqlStore::open(SqliteBackend::open(&legacy_path).unwrap()).unwrap();
            store.commit_inbound(mergespan_engine::store::InboundCommit {
                delivery_id: "legacy".into(), received_at_ms: 1, expected_generation: None,
                new_generation: 1, state_json: serde_json::to_string(&legacy).unwrap(), outbox: vec![],
            }).unwrap();
            drop(store);

            let (stop_tx, stop) = watch::channel(false);
            let (commands, inbox) = mpsc::channel(64);
            let (release, latch) = oneshot::channel();
            let registry = Registry::startup(
                dir.path(), 123, SigningKey::from_pem(&test_key_pem()).unwrap(),
                RuntimeTransport::Test(Rc::new(TestTransport::default())), None, stop.clone(),
                SliceProbe { runs: Rc::new(Cell::new(0)), gate: Rc::new(RefCell::new(Some(latch))) },
            ).unwrap();
            let runtime = RepositoryRuntime { commands, stop };
            let dispatcher = tokio::task::spawn_local(registry.dispatch(inbox));

            let mut hint = hint_for(42, "label-1");
            hint.event = "pull_request".into();
            hint.action = Some("labeled".into());
            hint.data = HintData::PullRequestLabel {
                number: 7, head_sha: "b".repeat(40), changed_label: "urgent".into(),
                sender_login: Some("bob".into()),
            };
            assert_eq!(runtime.accept_delivery(snapshot.identity, hint).await.unwrap(), AcceptOutcome::Accepted);

            let grant = RepoGrant {
                user_id: 7, installation_id: 2, repository_id: 42,
                repo: RepoRef::new("acme", "demo"), permission: Permission::Admin,
            };
            let gateway = StubGateway::new().allow_grant(
                UserIdentity { id: 7, login: "alice".into() }, grant.clone(),
            ).allow_grant(UserIdentity { id: 7, login: "alice".into() }, RepoGrant {
                repository_id: 43, repo: RepoRef::new("acme", "legacy"), ..grant.clone()
            }).with_grants(vec![grant]);
            let secret = [0x5a; 32];
            let origin = "https://dashboard.example.com";
            let config = DashboardConfig::new(origin, "synthetic-client-id", "synthetic-secret", secret).unwrap();
            let dashboard = Dashboard::new(config, runtime.clone(), gateway, crate::assets::EmbeddedAssets).unwrap();
            let app = router(AppState::new("fake-webhook-key".into(), Arc::new(runtime)).with_dashboard(Some(Arc::new(dashboard))));
            let token = SessionSigner::new(&secret).unwrap().issue(&Session {
                user_id: 7, login: "alice".into(), csrf_token: "csrf".into(), expires_at_ms: u64::MAX,
            });
            let request = |method, path: &str, request_id, body| app.clone().oneshot(Request::builder()
                .method(method).uri(path).header("cookie", format!("mergespan_session={token}"))
                .header("origin", origin).header("x-mergespan-csrf", "csrf")
                .header("x-mergespan-request-id", request_id).header("content-type", "application/json")
                .body(Body::from(body)).unwrap());
            async fn json(response: axum::response::Response) -> serde_json::Value {
                serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
            }
            for _ in 0..2 {
                let response = request("POST", "/api/v1/repos/acme/demo/reconcile", "req-1", "").await.unwrap();
                assert_eq!(response.status(), StatusCode::ACCEPTED);
                assert_eq!(json(response).await, serde_json::json!({"request_id": "req-1"}));
            }
            for (suffix, request_id, body) in [
                ("prs/7/urgent", "req-1", ""),
                ("resume", "req-2", r#"{"pr":7,"acknowledged":true}"#),
            ] {
                let path = format!("/api/v1/repos/acme/demo/{suffix}");
                let response = request("POST", &path, request_id, body).await.unwrap();
                assert_eq!(response.status(), StatusCode::CONFLICT);
            }
            let response = request("GET", "/api/v1/repos/acme/demo/events?kinds=reconcile_requested", "", "").await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let page = json(response).await;
            let events = page["events"].as_array().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["kind"], "reconcile_requested");
            assert_eq!(events[0]["actor"], "alice");
            assert_eq!(events[0]["request_id"], "req-1");

            let response = request("GET", "/api/v1/repos/acme/demo/diagnostics", "", "").await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let diagnostics = json(response).await;
            assert_eq!(diagnostics["status"], "running");
            let response = request("GET", "/api/v1/repos/acme/legacy/diagnostics", "", "").await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let legacy = json(response).await;
            assert_eq!(legacy["status"], "dormant");
            assert!(legacy["reconcile"]["next_at_ms"].is_null());
            let response = request("GET", "/api/v1/repos/acme/legacy/state", "", "").await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let legacy = json(response).await;
            assert!(legacy["next_reconcile_at_ms"].is_null());
            assert_eq!(diagnostics["version"], env!("CARGO_PKG_VERSION"));
            assert_eq!(
                diagnostics["commit"],
                mergespan_engine::build_info::GIT_COMMIT
            );
            let delivery = &diagnostics["deliveries"][0];
            assert_eq!(delivery["delivery_id"], "label-1");
            assert_eq!(delivery["event"], "pull_request");
            assert_eq!(delivery["action"], "labeled");
            assert_eq!(delivery["result"], "processed");

            let response = request("GET", "/api/v1/repos/acme/demo/diagnostics/state.json", "", "").await.unwrap();
            let saved: Snapshot = serde_json::from_value(json(response).await).unwrap();
            assert!(saved.pending.iter().any(|signal| matches!(signal,
                mergespan_engine::coordinator::Signal::PullLabel { number: 7, activity }
                    if activity.label.as_deref() == Some("urgent") && activity.login.as_deref() == Some("bob")
            )));
            let response = request("GET", "/api/v1/repos", "", "").await.unwrap();
            let repos = json(response).await;
            assert_eq!(repos[0]["base"], "trunk");
            assert_eq!(repos[0]["status"], "running");
            // The earlier urgent conflicted due to the ID, not queue state.
            let response = request("POST", "/api/v1/repos/acme/demo/prs/7/urgent", "req-3", "").await.unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);

            stop_tx.send_replace(true);
            drop(release);
            dispatcher.await.unwrap();
        }).await;
    }

    #[tokio::test]
    async fn dashboard_reconcile_initializes_a_repository_before_any_webhook() {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use mergespan_engine::dashboard::{
            Dashboard, DashboardConfig, Permission, RepoRef, Session, SessionSigner, UserIdentity,
            gateway::stub::StubGateway,
        };
        use tower::ServiceExt;

        const NOT_INITIALIZED: &str =
            "MergeSpan has not received any events for this repository yet. Try Reconcile first.";

        tokio::task::LocalSet::new()
            .run_until(async {
                install_adapters();
                let dir = TempDir::new().unwrap();
                let (stop_tx, stop) = watch::channel(false);
                let (commands, inbox) = mpsc::channel(64);
                let registry = Registry::startup(
                    dir.path(),
                    123,
                    SigningKey::from_pem(&test_key_pem()).unwrap(),
                    RuntimeTransport::Test(Rc::new(TestTransport::default())),
                    None,
                    stop.clone(),
                    SliceProbe::default(),
                )
                .unwrap();
                let runtime = RepositoryRuntime { commands, stop };
                let dispatcher = tokio::task::spawn_local(registry.dispatch(inbox));

                let grant = RepoGrant {
                    user_id: 7,
                    installation_id: 2,
                    repository_id: 42,
                    repo: RepoRef::new("acme", "demo"),
                    permission: Permission::Admin,
                };
                let gateway = StubGateway::new()
                    .allow_grant(
                        UserIdentity {
                            id: 7,
                            login: "alice".into(),
                        },
                        grant.clone(),
                    )
                    .with_grants(vec![grant]);
                let secret = [0x5a; 32];
                let origin = "https://dashboard.example.com";
                let config =
                    DashboardConfig::new(origin, "synthetic-client-id", "synthetic-secret", secret)
                        .unwrap();
                let dashboard = Dashboard::new(
                    config,
                    runtime.clone(),
                    gateway,
                    crate::assets::EmbeddedAssets,
                )
                .unwrap();
                let app = router(
                    AppState::new("fake-webhook-key".into(), Arc::new(runtime))
                        .with_dashboard(Some(Arc::new(dashboard))),
                );
                let token = SessionSigner::new(&secret).unwrap().issue(&Session {
                    user_id: 7,
                    login: "alice".into(),
                    csrf_token: "csrf".into(),
                    expires_at_ms: u64::MAX,
                });
                let request = |method, path: &str, request_id, body| {
                    app.clone().oneshot(
                        Request::builder()
                            .method(method)
                            .uri(path)
                            .header("cookie", format!("mergespan_session={token}"))
                            .header("origin", origin)
                            .header("x-mergespan-csrf", "csrf")
                            .header("x-mergespan-request-id", request_id)
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                };
                async fn json(response: axum::response::Response) -> serde_json::Value {
                    serde_json::from_slice(
                        &to_bytes(response.into_body(), 1024 * 1024).await.unwrap(),
                    )
                    .unwrap()
                }

                // Reads remain read-only: an authorized repository with no
                // snapshot is idle and a GET must not create one.
                let response = request("GET", "/api/v1/repos/acme/demo/state", "", "")
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(json(response).await["status"], "idle");
                assert!(!repo_database_path(dir.path(), 42).exists());
                let response = request("GET", "/api/v1/repos/acme/demo/diagnostics", "", "")
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(json(response).await["status"], "idle");
                assert!(!repo_database_path(dir.path(), 42).exists());

                // A non-reconcile write with no snapshot is an actionable 409.
                let response = request("POST", "/api/v1/repos/acme/demo/prs/7/urgent", "req-1", "")
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::CONFLICT);
                assert_eq!(json(response).await["error"]["message"], NOT_INITIALIZED);

                // Reconcile is the one write that initializes the repository.
                let response = request("POST", "/api/v1/repos/acme/demo/reconcile", "req-2", "")
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::ACCEPTED);

                let response = request(
                    "GET",
                    "/api/v1/repos/acme/demo/events?kinds=reconcile_requested",
                    "",
                    "",
                )
                .await
                .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let page = json(response).await;
                let events = page["events"].as_array().unwrap();
                assert_eq!(events.len(), 1);
                assert_eq!(events[0]["kind"], "reconcile_requested");
                assert_eq!(events[0]["request_id"], "req-2");

                // The snapshot now exists but has no coordinator yet: every
                // other write still gets the same actionable conflict.
                let response = request("POST", "/api/v1/repos/acme/demo/prs/7/urgent", "req-3", "")
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::CONFLICT);
                assert_eq!(json(response).await["error"]["message"], NOT_INITIALIZED);

                stop_tx.send_replace(true);
                dispatcher.await.unwrap();
            })
            .await;
    }

    fn delivery(
        repo_id: u64,
        id: &'static str,
    ) -> (
        RepositoryCommand,
        oneshot::Receiver<Result<AcceptOutcome, ServiceError>>,
    ) {
        // A relevant queue-label hint, not an advisory check for some other
        // SHA. An unrelated delivery is deliberately a zero-write 202 and
        // must not be used to drive the scheduler.
        let mut hint = hint_for(repo_id, id);
        hint.event = "pull_request".into();
        hint.action = Some("labeled".into());
        hint.data = HintData::PullRequestLabel {
            number: 7,
            head_sha: "b".repeat(40),
            changed_label: "queue".into(),
            sender_login: Some("alice".into()),
        };
        let identity = Identity::from_hint(&hint).unwrap();
        let (reply, response) = oneshot::channel();
        (
            RepositoryCommand::Accept(Box::new(AcceptCommand {
                identity,
                hint,
                reply,
            })),
            response,
        )
    }

    /// Generate a synthetic 1024-bit key at test time; no key material is
    /// committed to the repository.
    fn test_key_pem() -> String {
        test_key_pem_with_bits(1024)
    }

    fn test_key_pem_with_bits(bits: usize) -> String {
        use rsa::pkcs8::{EncodePrivateKey, LineEnding};
        let mut rng = rand::thread_rng();
        let key = rsa::RsaPrivateKey::new(&mut rng, bits).expect("generate synthetic key");
        key.to_pkcs8_pem(LineEnding::LF)
            .expect("encode synthetic key")
            .to_string()
    }

    fn test_config() -> mergespan_core::Config {
        mergespan_core::Config::from_toml(
            "required_checks=['ci']\nsame_repo_only=true\nbase='main'",
        )
        .unwrap()
    }

    fn hint_for(repo_id: u64, delivery: &'static str) -> HintEnvelope {
        HintEnvelope {
            delivery_id: delivery.into(),
            event: "check_run".into(),
            action: None,
            repository_id: repo_id,
            repository_owner: "acme".into(),
            repository_name: "demo".into(),
            installation_id: 2,
            default_branch: None,
            data: mergespan_engine::hint::HintData::CheckRun {
                id: 1,
                name: "ci".into(),
                head_sha: "c".repeat(40),
                status: "completed".into(),
                conclusion: None,
                external_id: None,
                app_id: Some(15368),
                check_suite_id: None,
                pull_request_numbers: Vec::new(),
            },
        }
    }

    fn pending_snapshot(repo_id: u64) -> Snapshot {
        let mut snapshot = Snapshot::new(Identity::from_hint(&hint_for(repo_id, "seed")).unwrap());
        snapshot
            .pending
            .insert(mergespan_engine::coordinator::Signal::Pull(7));
        snapshot
    }

    fn blocked_snapshot(repo_id: u64) -> (Snapshot, &'static str) {
        let coordinator = Coordinator::new("acme/demo", test_config(), Some("cfg1".into()));
        let mut document: serde_json::Value =
            serde_json::from_str(&coordinator.encode().unwrap()).unwrap();
        document["blocked"] = serde_json::json!({"pr": null, "command_id": null, "message": "test pause", "at_ms": 1});
        let state: mergespan_engine::coordinator::CoordinatorState =
            serde_json::from_value(document).unwrap();
        let hint = HintEnvelope {
            delivery_id: "seed".into(),
            event: "check_run".into(),
            action: None,
            repository_id: repo_id,
            repository_owner: "acme".into(),
            repository_name: "demo".into(),
            installation_id: 2,
            default_branch: None,
            data: mergespan_engine::hint::HintData::CheckRun {
                id: 1,
                name: "ci".into(),
                head_sha: "c".repeat(40),
                status: "completed".into(),
                conclusion: None,
                external_id: None,
                app_id: Some(15368),
                check_suite_id: None,
                pull_request_numbers: Vec::new(),
            },
        };
        let snapshot = Snapshot {
            identity: Identity::from_hint(&hint).unwrap(),
            coordinator: Some(state),
            pending: Default::default(),
            retry_at: 0,
            failures: 0,
            bootstrap_panel_requests: Default::default(),
            dormant: false,
            dormant_reason: None,
            pending_installation: None,
            lifecycle_generation: 0,
            comment_probes: Default::default(),
            comment_probe: false,
            uninstalled_failures: 0,
            retention_deadline_ms: None,
            binding_verified: false,
            terminal_comments: Default::default(),
            spent_evidence: Default::default(),
            delivery_log: Default::default(),
            write_budget: Default::default(),
        };
        (snapshot, "seed")
    }

    #[test]
    fn startup_recovers_legacy_dormant_stores_and_pending_comment_probes() {
        install_adapters();
        let directory = TempDir::new().unwrap();
        let database = directory.path().join("repos").join("repo-1.sqlite3");
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        let mut snapshot = pending_snapshot(1);
        snapshot.dormant = true;
        snapshot.dormant_reason = Some(mergespan_engine::orchestration::DormantReason::Removed);
        snapshot.retry_at = 0;
        let backend = SqliteBackend::open(&database).unwrap();
        let store = SqlStore::open(backend).unwrap();
        store
            .commit_inbound(mergespan_engine::store::InboundCommit {
                delivery_id: "dormant-seed".into(),
                received_at_ms: 1,
                expected_generation: None,
                new_generation: 1,
                state_json: serde_json::to_string(&snapshot).unwrap(),
                outbox: Vec::new(),
            })
            .unwrap();
        drop(store);

        let core = open_repository_core(
            directory.path(),
            1,
            42,
            SigningKey::from_pem(&test_key_pem()).unwrap(),
            RuntimeTransport::Test(Rc::new(TestTransport::default())),
            SliceProbe::default(),
        )
        .unwrap();
        assert!(
            core.alarm.armed_at().is_some(),
            "startup schedules an access-only check"
        );
        let mut hint = hint_for(1, "restart-comment");
        hint.event = "issue_comment".into();
        hint.action = Some("created".into());
        hint.data = mergespan_engine::hint::HintData::IssueComment {
            number: 7,
            comment_id: 9,
            user_login: "alice".into(),
            user_id: 7,
            mention: Some("mergespan".into()),
            command: "queue".into(),
        };
        let transport = Rc::new(TestTransport::default());
        let identity = Identity::from_hint(&hint).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            assert_eq!(
                core.durable()
                    .accept_hint(
                        identity,
                        &hint,
                        platform::now_ms().unwrap(),
                        &NativeConnector::new(
                            core.app_id,
                            core.key.clone(),
                            core.transport.clone()
                        )
                    )
                    .await
                    .unwrap(),
                AcceptOutcome::Accepted
            );
            assert!(core.alarm.armed_at().is_some());
            drop(core);
            let reopened = open_repository_core(
                directory.path(),
                1,
                42,
                SigningKey::from_pem(&test_key_pem_with_bits(2048)).unwrap(),
                RuntimeTransport::Test(transport.clone()),
                SliceProbe::default(),
            )
            .unwrap();
            assert!(
                reopened.alarm.armed_at().is_some(),
                "startup must recover the accepted probe"
            );
            reopened.alarm.clear();
            run_slice(reopened.clone()).await;
            assert_eq!(transport.requests.get(), 1);
            assert!(reopened.durable().load().unwrap().unwrap().1.dormant);
            assert!(
                reopened.alarm.armed_at().is_some(),
                "only the periodic access check remains"
            );
        });
    }

    #[test]
    fn startup_rearms_a_retained_dormant_repository_for_its_recheck() {
        install_adapters();
        let directory = TempDir::new().unwrap();
        let database = directory.path().join("repos").join("repo-1.sqlite3");
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        let mut snapshot = pending_snapshot(1);
        snapshot.dormant = true;
        snapshot.dormant_reason = Some(mergespan_engine::orchestration::DormantReason::Removed);
        snapshot.retry_at = 0;
        snapshot.retention_deadline_ms = Some(
            platform::now_ms().unwrap() + mergespan_engine::orchestration::RETENTION_WINDOW_MS,
        );
        let backend = SqliteBackend::open(&database).unwrap();
        let store = SqlStore::open(backend).unwrap();
        store
            .commit_inbound(mergespan_engine::store::InboundCommit {
                delivery_id: "retained-seed".into(),
                received_at_ms: 1,
                expected_generation: None,
                new_generation: 1,
                state_json: serde_json::to_string(&snapshot).unwrap(),
                outbox: Vec::new(),
            })
            .unwrap();
        drop(store);

        let core = open_repository_core(
            directory.path(),
            1,
            42,
            SigningKey::from_pem(&test_key_pem()).unwrap(),
            RuntimeTransport::Test(Rc::new(TestTransport::default())),
            SliceProbe::default(),
        )
        .unwrap();
        assert!(
            core.alarm.armed_at().is_some(),
            "a retained dormant repository must wake for its low-frequency recheck"
        );
    }

    #[test]
    fn retention_deadline_purges_the_native_store_and_timer() {
        install_adapters();
        let directory = TempDir::new().unwrap();
        let database = directory.path().join("repos").join("repo-1.sqlite3");
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        let now = platform::now_ms().unwrap();
        let mut snapshot = pending_snapshot(1);
        snapshot.dormant = true;
        snapshot.dormant_reason = Some(mergespan_engine::orchestration::DormantReason::Removed);
        snapshot.retry_at = 0;
        // Test-only short window: the deadline is already past. The real
        // window is the fixed 30-day constant.
        snapshot.retention_deadline_ms = Some(now.saturating_sub(1));
        let backend = SqliteBackend::open(&database).unwrap();
        let store = SqlStore::open(backend).unwrap();
        store
            .commit_inbound(mergespan_engine::store::InboundCommit {
                delivery_id: "retention-seed".into(),
                received_at_ms: 1,
                expected_generation: None,
                new_generation: 1,
                state_json: serde_json::to_string(&snapshot).unwrap(),
                outbox: Vec::new(),
            })
            .unwrap();
        drop(store);

        let transport = Rc::new(TestTransport::default());
        let core = open_repository_core(
            directory.path(),
            1,
            42,
            SigningKey::from_pem(&test_key_pem_with_bits(2048)).unwrap(),
            RuntimeTransport::Test(transport.clone()),
            SliceProbe::default(),
        )
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            run_slice(core.clone()).await;
            assert_eq!(core.durable().load().unwrap(), None);
            assert_eq!(core.store.load_state().unwrap(), None);
            assert_eq!(core.store.pending_count().unwrap(), 0);
            assert!(
                !core
                    .store
                    .delivery_receipt_exists("retention-seed")
                    .unwrap()
            );
            assert_eq!(
                core.alarm.armed_at(),
                None,
                "the timer disappears with the purged state"
            );

            // A later delivery starts a completely fresh checkpoint.
            let hint = hint_for(1, "after-purge");
            assert_eq!(
                core.durable()
                    .accept(
                        Identity::from_hint(&hint).unwrap(),
                        &hint.delivery_id,
                        Some(mergespan_engine::coordinator::Signal::Pull(7)),
                        platform::now_ms().unwrap(),
                    )
                    .await
                    .unwrap(),
                AcceptOutcome::Accepted
            );
            let (generation, fresh) = core.durable().load().unwrap().unwrap();
            assert_eq!(generation, 1);
            assert!(fresh.coordinator.is_none());
            assert!(!fresh.binding_verified);
        });
    }

    #[tokio::test]
    async fn alarm_settlement_replaces_only_the_owned_backstop() {
        let alarm = NativeAlarm::default();
        alarm.backstop(120_000).await.unwrap();
        alarm.settle(1_800_000, 0).await.unwrap();
        assert_eq!(alarm.armed_at(), Some(1_800_000));

        alarm.clear(); // the scheduler, not the clock, consumes an alarm
        alarm.backstop(120_000).await.unwrap();
        alarm.arm(5_000, true).await.unwrap();
        alarm.settle(1_800_000, 0).await.unwrap();
        assert_eq!(alarm.armed_at(), Some(5_000));

        alarm.settle(1_800_000, 600_000).await.unwrap();
        assert_eq!(alarm.armed_at(), Some(600_000));
    }

    #[tokio::test]
    async fn consumed_retry_alarm_does_not_strand_an_active_slice() {
        tokio::task::LocalSet::new()
            .run_until(consumed_retry_alarm_inner())
            .await;
    }

    async fn consumed_retry_alarm_inner() {
        install_adapters();
        let directory = TempDir::new().unwrap();
        let slice_runs = Rc::new(Cell::new(0));
        let (gate_tx, gate_rx) = oneshot::channel();
        let transport = Rc::new(TestTransport {
            gate: RefCell::new(Some(gate_rx)),
            ..Default::default()
        });

        let (mut snapshot, _) = blocked_snapshot(1);
        snapshot.start_retention(platform::now_ms().unwrap());
        let database = directory.path().join("repos").join("repo-1.sqlite3");
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        let backend = SqliteBackend::open(&database).unwrap();
        let store = SqlStore::open(backend).unwrap();
        store
            .commit_inbound(mergespan_engine::store::InboundCommit {
                delivery_id: "seed".into(),
                received_at_ms: 1,
                expected_generation: None,
                new_generation: 1,
                state_json: serde_json::to_string(&snapshot).unwrap(),
                outbox: Vec::new(),
            })
            .unwrap();
        drop(store);

        let core = open_repository_core(
            directory.path(),
            1,
            42,
            SigningKey::from_pem(&test_key_pem_with_bits(2048)).unwrap(),
            RuntimeTransport::Test(transport.clone()),
            SliceProbe {
                runs: slice_runs.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        let (commands, inbox) = mpsc::channel(64);
        let (stop_tx, stop) = watch::channel(false);
        let handle = tokio::task::spawn_local(actor_loop(core, inbox, stop));

        // The first retained slice starts and blocks at the access check.
        for _ in 0..100 {
            if transport.requests.get() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(slice_runs.get(), 1, "the first slice did not start");
        assert_eq!(
            transport.requests.get(),
            1,
            "the access check did not start"
        );

        // An accept commits and arms an alarm while the slice is still active.
        let (accept, response) = delivery(1, "d-accept");
        commands.send(accept).await.unwrap();
        let outcome = response.await.unwrap().unwrap();
        assert_eq!(outcome, AcceptOutcome::Accepted);

        // The alarm becomes due while the first slice is still gated.
        tokio::time::sleep(Duration::from_millis(1200)).await;

        // Releasing the slice must wake the scheduler and start the second
        // slice even though the alarm notification was consumed earlier.
        gate_tx.send(()).unwrap();
        for _ in 0..200 {
            if slice_runs.get() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            slice_runs.get() >= 2,
            "consumed retry alarm stranded the scheduler"
        );

        stop_tx.send_replace(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_drains_an_active_slice_and_keeps_the_commit() {
        tokio::task::LocalSet::new()
            .run_until(shutdown_drains_inner())
            .await;
    }

    async fn shutdown_drains_inner() {
        install_adapters();
        let directory = TempDir::new().unwrap();
        let slice_runs = Rc::new(Cell::new(0));
        let test_slice_gate = Rc::new(RefCell::new(None));
        let (gate_tx, gate_rx) = oneshot::channel();
        *test_slice_gate.borrow_mut() = Some(gate_rx);

        let database = directory.path().join("repos").join("repo-1.sqlite3");
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        let backend = SqliteBackend::open(&database).unwrap();
        let store = SqlStore::open(backend).unwrap();
        store
            .commit_inbound(mergespan_engine::store::InboundCommit {
                delivery_id: "seed".into(),
                received_at_ms: 1,
                expected_generation: None,
                new_generation: 1,
                state_json: serde_json::to_string(&pending_snapshot(1)).unwrap(),
                outbox: Vec::new(),
            })
            .unwrap();
        drop(store);

        let core = open_repository_core(
            directory.path(),
            1,
            42,
            SigningKey::from_pem(&test_key_pem()).unwrap(),
            RuntimeTransport::Test(Rc::new(TestTransport {
                requests: Cell::new(0),
                gate: RefCell::new(None),
                always_gate: RefCell::new(None),
                status: Cell::new(404),
            })),
            SliceProbe {
                runs: slice_runs.clone(),
                gate: test_slice_gate,
            },
        )
        .unwrap();
        let (commands, inbox) = mpsc::channel(1);
        let (stop_tx, stop) = watch::channel(false);
        let handle = tokio::task::spawn_local(actor_loop(core.clone(), inbox, stop));

        for _ in 0..100 {
            if slice_runs.get() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(slice_runs.get(), 1);

        let write_permit = core.gate.lock.lock().await;
        let (waiting, waiting_response) = delivery(1, "waiting-for-writer");
        commands.try_send(waiting).unwrap();
        let (queued, queued_response) = delivery(1, "queued-before-stop");
        // The actor takes the first delivery and blocks on the gate while the
        // second stays queued. Make the gate and stop ready in the same turn.
        commands.reserve().await.unwrap().send(queued);
        drop(write_permit);
        stop_tx.send_replace(true);
        assert_eq!(
            waiting_response.await.unwrap().unwrap_err().message(),
            SHUTTING_DOWN
        );
        assert!(
            queued_response.await.is_err(),
            "queued delivery was acknowledged"
        );
        assert_eq!(core.store.load_state().unwrap().unwrap().generation, 1);
        assert!(
            !handle.is_finished(),
            "shutdown did not drain the active slice"
        );
        gate_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("gated slice did not drain")
            .unwrap();
        assert_eq!(slice_runs.get(), 1, "started another slice during drain");
        drop(core);

        // The pre-existing signal must still be durable, with a persisted
        // retry rather than a lost alarm.
        let backend = SqliteBackend::open(&database).unwrap();
        let store = SqlStore::open(backend).unwrap();
        let record = store.load_state().unwrap().expect("snapshot persisted");
        let snapshot: Snapshot = serde_json::from_str(&record.state_json).unwrap();
        assert!(
            snapshot
                .pending
                .contains(&mergespan_engine::coordinator::Signal::Pull(7))
        );
        assert!(
            snapshot.retry_at > 0 || snapshot.failures > 0,
            "active work was not checkpointed"
        );
    }

    #[tokio::test]
    async fn invalid_queue_paths_do_not_create_or_open_any_database() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let key = SigningKey::from_pem(&test_key_pem()).unwrap();
                for name in [
                    "repo-001.sqlite3",
                    "repo-001.sqlite3-wal",
                    "repo-3.sqlite3-shm",
                    "repo-3.sqlite3",
                    "repo-1.sqlite3-journal",
                ] {
                    let directory = TempDir::new().unwrap();
                    let repos = directory.path().join("repos");
                    std::fs::create_dir(&repos).unwrap();
                    let one = repos.join("repo-1.sqlite3");
                    let two = repos.join("repo-2.sqlite3");
                    std::fs::write(&one, b"").unwrap();
                    std::fs::write(&two, b"").unwrap();
                    let invalid = repos.join(name);
                    match name {
                        "repo-3.sqlite3" => std::fs::create_dir(&invalid).unwrap(),
                        #[cfg(unix)]
                        "repo-1.sqlite3-journal" => {
                            std::os::unix::fs::symlink(&two, &invalid).unwrap()
                        }
                        _ => std::fs::write(&invalid, b"").unwrap(),
                    }

                    let result = Registry::startup(
                        directory.path(),
                        42,
                        key.clone(),
                        RuntimeTransport::Test(Rc::new(TestTransport::default())),
                        None,
                        watch::channel(false).1,
                        SliceProbe::default(),
                    );
                    assert!(result.is_err(), "accepted {name}");
                    assert!(std::fs::read(&one).unwrap().is_empty(), "modified {one:?}");
                    assert!(std::fs::read(&two).unwrap().is_empty(), "modified {two:?}");
                    assert_eq!(std::fs::read_dir(&repos).unwrap().count(), 3);
                }
            })
            .await;
    }

    #[tokio::test]
    async fn canonical_queues_with_live_wal_are_rediscovered_but_not_run_after_stop() {
        tokio::task::LocalSet::new()
            .run_until(async {
                install_adapters();
                let directory = TempDir::new().unwrap();
                let repos = directory.path().join("repos");
                std::fs::create_dir(&repos).unwrap();
                let mut stores = Vec::new();
                for id in [1, 22] {
                    let store = SqlStore::open(
                        SqliteBackend::open(&repo_database_path(directory.path(), id)).unwrap(),
                    )
                    .unwrap();
                    store
                        .commit_inbound(mergespan_engine::store::InboundCommit {
                            delivery_id: "seed".into(),
                            received_at_ms: 1,
                            expected_generation: None,
                            new_generation: 1,
                            state_json: serde_json::to_string(&pending_snapshot(id)).unwrap(),
                            outbox: Vec::new(),
                        })
                        .unwrap();
                    stores.push(store);
                    assert!(repos.join(format!("repo-{id}.sqlite3-wal")).is_file());
                    assert!(repos.join(format!("repo-{id}.sqlite3-shm")).is_file());
                }

                let (stop_tx, stop) = watch::channel(false);
                let probe = SliceProbe::default();
                let registry = Registry::startup(
                    directory.path(),
                    42,
                    SigningKey::from_pem(&test_key_pem()).unwrap(),
                    RuntimeTransport::Test(Rc::new(TestTransport::default())),
                    None,
                    stop,
                    probe.clone(),
                )
                .unwrap();
                assert_eq!(registry.repos.keys().copied().collect::<Vec<_>>(), [1, 22]);
                // Both actors have an immediately due alarm, but have not run yet.
                stop_tx.send_replace(true);
                let (_commands, inbox) = mpsc::channel(1);
                registry.dispatch(inbox).await;
                assert_eq!(probe.runs.get(), 0);
                for store in stores {
                    assert_eq!(store.load_state().unwrap().unwrap().generation, 1);
                }
            })
            .await;
    }

    #[tokio::test]
    async fn shutdown_wins_a_ready_registry_permit_and_rejects_queued_work() {
        tokio::task::LocalSet::new()
            .run_until(async {
                install_adapters();
                let directory = TempDir::new().unwrap();
                let (commands, mut inbox) = mpsc::channel(2);
                let (stop_tx, stop) = watch::channel(false);
                let runtime = RepositoryRuntime {
                    commands,
                    stop: stop.clone(),
                };
                let registry = Registry::startup(
                    directory.path(),
                    42,
                    SigningKey::from_pem(&test_key_pem()).unwrap(),
                    RuntimeTransport::Test(Rc::new(TestTransport::default())),
                    None,
                    stop,
                    SliceProbe::default(),
                )
                .unwrap();
                let (first, _) = delivery(7, "first");
                runtime.commands.try_send(first).unwrap();
                let (queued, queued_response) = delivery(8, "already-queued");
                runtime.commands.try_send(queued).unwrap();
                let hint = hint_for(9, "queued");
                let identity = Identity::from_hint(&hint).unwrap();
                let waiter = runtime.accept_delivery(identity, hint);
                tokio::pin!(waiter);
                std::future::poll_fn(|cx| {
                    assert!(waiter.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;

                drop(inbox.try_recv().unwrap());
                stop_tx.send_replace(true);
                assert_eq!(waiter.await.unwrap_err().message(), SHUTTING_DOWN);
                assert_eq!(inbox.len(), 1, "admitted a delivery after stop");
                registry.dispatch(inbox).await;
                assert!(queued_response.await.is_err());
                assert_eq!(
                    std::fs::read_dir(directory.path().join("repos"))
                        .unwrap()
                        .count(),
                    0
                );
            })
            .await;
    }
}
