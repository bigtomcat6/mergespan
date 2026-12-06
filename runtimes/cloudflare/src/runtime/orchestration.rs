//! Cloudflare adapters for the runtime-neutral engine orchestration.
//!
//! Only platform edges live here: the wasm clock, the Workers console sink, the
//! HTTPS fetch transport, WebCrypto signing and reading the App ID/private key
//! from the Worker environment. The session lifecycle, credential exchange and
//! command dispatch are shared and live in `mergespan-engine`.

use std::rc::Rc;

use mergespan_engine::orchestration::{
    probe_repository_token, route_repository_installation, Budget, Budgeted, Connector,
    InstallationLookup, TokenPresence,
};
use mergespan_engine::platform::{self, LogSink};
use mergespan_engine::queue_api::BotIdentityCache;
use mergespan_github::api::{GitHubApi, Method, Transport, TransportRequest, TransportResponse};
use mergespan_github::auth::Signer;
use mergespan_github::error::{SignerError, TransportError};
use mergespan_github::model::Repo;
use worker::{Env, Error};

use crate::config::{GITHUB_APP_ID, GITHUB_APP_PRIVATE_KEY};
use crate::crypto::RsaSigner;
use crate::http::{github_once, HttpMethod, HttpRequest};
use crate::token_marker;

pub use crate::runtime::clock::now;
pub use mergespan_engine::orchestration::Identity;

/// Builds a runtime error with a stable, non-sensitive message.
pub fn unavailable(message: &str) -> Error {
    Error::RustError(message.into())
}

/// Emits engine log records through the Workers console.
pub struct ConsoleSink;

impl LogSink for ConsoleSink {
    fn emit(&self, record: &str) {
        worker::console_log!("{}", record);
    }
}

static CONSOLE_SINK: ConsoleSink = ConsoleSink;

/// Installs the console sink used by the engine's structured records.
/// Idempotent, so it is safe to call from both the Worker `start` event and
/// each Durable Object constructor. The clock is installed by
/// [`crate::runtime::install_adapters`].
pub fn install_log_sink() {
    platform::install_log_sink(&CONSOLE_SINK);
}

/// Workers `fetch` transport. No retries: the durable outbox owns retries and
/// the slice budget decorator owns call accounting.
pub struct FetchTransport;

impl Transport for FetchTransport {
    async fn send(
        &self,
        request: TransportRequest,
    ) -> std::result::Result<TransportResponse, TransportError> {
        let token_exchange = token_marker::is_token_exchange(request.method, &request.url);
        let timeout = request.timeout_ms.map(std::time::Duration::from_millis);
        let http = HttpRequest {
            method: match request.method {
                Method::Get => HttpMethod::Get,
                Method::Post => HttpMethod::Post,
                Method::Put => HttpMethod::Put,
                Method::Patch => HttpMethod::Patch,
                Method::Delete => HttpMethod::Delete,
            },
            url: request.url,
            headers: request.headers,
            body: request.body,
        };
        let response = github_once(&http, timeout)
            .await
            .map_err(|_| TransportError::new("GitHub transport failed"))?;
        let response = TransportResponse {
            status: response.status,
            headers: response.headers,
            body: response.body,
        };
        if let Some(marker) = token_exchange
            .then_some(&response)
            .and_then(token_marker::marker)
        {
            platform::log(marker.into());
        }
        Ok(response)
    }
}

impl Signer for RsaSigner {
    async fn sign_rs256(&self, message: &[u8]) -> std::result::Result<Vec<u8>, SignerError> {
        self.sign_sha256(message)
            .await
            .map_err(|_| SignerError::new("WebCrypto signing failed"))
    }
}

/// Per-slice session source. It owns the slice budget that the transport
/// decorator shares.
pub struct CloudflareConnector<'a> {
    env: &'a Env,
    budget: Rc<Budget>,
}

thread_local! {
    /// Verified bot identity cache for this Worker isolate, keyed by App ID.
    /// Workers do not share memory between isolates, so a cold isolate
    /// resolves the identity again; the five-minute TTL still removes repeat
    /// `/app` and `/users` reads from every slice handled by a warm isolate.
    static BOT_IDENTITY_CACHE: Rc<BotIdentityCache> = Rc::new(BotIdentityCache::default());
}

impl<'a> CloudflareConnector<'a> {
    pub fn new(env: &'a Env) -> Self {
        Self {
            env,
            budget: Rc::new(Budget::default()),
        }
    }
}

impl Connector for CloudflareConnector<'_> {
    type Error = ();
    type Transport = Budgeted<FetchTransport>;
    type Signer = RsaSigner;

    async fn api(
        &self,
    ) -> std::result::Result<GitHubApi<Self::Transport, Self::Signer>, Self::Error> {
        let pem = self
            .env
            .secret(GITHUB_APP_PRIVATE_KEY)
            .map_err(|_| ())?
            .to_string();
        let signer = RsaSigner::from_github_pem(&pem).await.map_err(|_| ())?;
        Ok(GitHubApi::new(
            Budgeted::new(self.budget.clone(), FetchTransport),
            signer,
        ))
    }

    fn app_id(&self) -> Option<u64> {
        self.env
            .var(GITHUB_APP_ID)
            .or_else(|_| self.env.secret(GITHUB_APP_ID))
            .ok()?
            .to_string()
            .parse::<u64>()
            .ok()
            .filter(|id| *id != 0)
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
