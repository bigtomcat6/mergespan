// SPDX-License-Identifier: AGPL-3.0-only
//! Runtime-neutral dashboard service: login, API routing and policy.
//!
//! Every runtime calls [`Dashboard::handle`] with a [`Request`] and gets a
//! [`Response`] back. The service owns the OAuth state machine, session cookie
//! codec, CSRF/origin checks, the permission matrix and the 60-second grant
//! cache for read requests. It performs no I/O itself:
//!
//! * [`GitHubGateway`] exchanges the OAuth code, lists repositories and
//!   resolves collaborator permissions;
//! * [`DashboardBackend`] supplies the read model and accepts panel actions;
//! * [`StaticAssets`] supplies task B's compiled frontend.
//!
//! Signing keys and the OAuth client secret are supplied by the runtime at
//! startup and never appear in responses, logs or `Debug`.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

use mergespan_github::auth::SecretString;

use super::assets::{self, StaticAssets};
use super::backend::{
    parse_event_query, ActionContext, ActionOutcome, BackendError, ConflictReason,
    DashboardBackend, PanelAction,
};
use super::base64url;
use super::csrf::{self, CsrfOutcome};
use super::gateway::{
    GatewayError, GitHubGateway, PermissionRequest, RepoGrant, RepoListLimits, RepoPage, RepoRef,
};
use super::http::{percent_encode_query, Request, Response};

use super::oauth::{
    state_matches, Entropy, EntropyError, OAuthStateSigner, OAUTH_STATE_COOKIE_NAME,
    OAUTH_STATE_LIFETIME_MS,
};
use super::policy::Required;
use super::route;
use super::session::{
    CursorError, CursorSigner, Session, SessionError, SessionSigner, MAX_REPOSITORY_CURSOR_BYTES,
    MIN_SESSION_SECRET_BYTES, SESSION_COOKIE_NAME, SESSION_LIFETIME_MS,
};

/// How long a permission lookup made by a read (cacheable) request may be
/// reused.
///
/// The lifetime applies to the resolved grant whatever its level; it is not
/// limited to `read` grants. Mutating requests never use this cache.
pub const READ_PERMISSION_CACHE_MS: u64 = 60_000;
/// Total outgoing calls allowed for `GET /api/v1/repos`.
///
/// Cloudflare Workers Free allows 50 subrequests per request. Stay at 40 and
/// reserve [`REPOSITORY_LIST_SUMMARY_RESERVE`] for the backend's per-repo
/// summaries, leaving [`REPOSITORY_LIST_GITHUB_CALLS`] for GitHub discovery.
pub const REPOSITORY_LIST_SUBREQUEST_BUDGET: usize = 40;
/// Calls reserved for the backend's repository summaries.
pub const REPOSITORY_LIST_SUMMARY_RESERVE: usize = 10;
/// Outgoing GitHub calls allowed while discovering one repositories page.
pub const REPOSITORY_LIST_GITHUB_CALLS: usize =
    REPOSITORY_LIST_SUBREQUEST_BUDGET - REPOSITORY_LIST_SUMMARY_RESERVE;
/// Maximum repository grants returned on one repositories page.
pub const REPOSITORY_LIST_MAX_GRANTS: usize = REPOSITORY_LIST_SUMMARY_RESERVE;
/// Signed repository-page cursor lifetime.
pub const REPOSITORY_CURSOR_LIFETIME_MS: u64 = 5 * 60 * 1000;
/// Maximum OAuth code length accepted from GitHub.
const MAX_OAUTH_CODE_BYTES: usize = 512;
/// Maximum OAuth state length accepted from GitHub.
const MAX_OAUTH_STATE_BYTES: usize = 128;
/// Maximum mutation body the engine will inspect.
const MAX_ACTION_BODY_BYTES: usize = 1024;

/// Public dashboard configuration.
#[derive(Clone)]
pub struct DashboardConfig {
    origin: String,
    client_id: String,
    client_secret: SecretString,
    session_secret: Vec<u8>,
}

impl fmt::Debug for DashboardConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DashboardConfig")
            .field("origin", &self.origin)
            .field("client_id", &self.client_id)
            .field("client_secret", &"***")
            .field("session_secret", &"***")
            .finish()
    }
}

/// Configuration errors. Messages are static and contain no secret values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    InvalidOrigin,
    InvalidClientId,
    InvalidClientSecret,
    WeakSessionSecret,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidOrigin => formatter.write_str("dashboard origin must be an https origin"),
            Self::InvalidClientId => formatter.write_str("GitHub OAuth client id is invalid"),
            Self::InvalidClientSecret => {
                formatter.write_str("GitHub OAuth client secret is invalid")
            }
            Self::WeakSessionSecret => {
                formatter.write_str("session secret must be at least 32 bytes")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

impl DashboardConfig {
    /// Validate and normalise the runtime configuration.
    pub fn new(
        origin: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        session_secret: impl AsRef<[u8]>,
    ) -> Result<Self, ConfigError> {
        let origin = normalise_origin(origin.into())?;
        let client_id = client_id.into();
        if client_id.is_empty()
            || client_id.len() > 128
            || !client_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(ConfigError::InvalidClientId);
        }
        let client_secret = client_secret.into();
        if client_secret.is_empty()
            || client_secret.len() > 4096
            || client_secret.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err(ConfigError::InvalidClientSecret);
        }
        let session_secret = session_secret.as_ref().to_vec();
        if !(MIN_SESSION_SECRET_BYTES..=4096).contains(&session_secret.len()) {
            return Err(ConfigError::WeakSessionSecret);
        }
        Ok(Self {
            origin,
            client_id,
            client_secret: SecretString::new(client_secret),
            session_secret,
        })
    }

    /// Public origin with no trailing slash, lowercase scheme and host.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// The OAuth callback URL registered with the GitHub App.
    pub fn callback_url(&self) -> String {
        format!("{}/auth/callback", self.origin)
    }

    /// The OAuth client id. Not secret.
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Expose the OAuth client secret to the runtime's gateway constructor.
    ///
    /// This is the only place the secret leaves the config; implementations
    /// must use it solely in the token-exchange request and never log it.
    pub fn client_secret(&self) -> &str {
        self.client_secret.expose()
    }
}

fn normalise_origin(origin: String) -> Result<String, ConfigError> {
    let trimmed = origin.trim_end_matches('/');
    // The dashboard is a public HTTPS surface. TLS terminates in front of the
    // runtime's listener, but the browser-facing origin is always HTTPS and
    // both cookies are always Secure.
    let Some(authority) = trimmed.strip_prefix("https://") else {
        return Err(ConfigError::InvalidOrigin);
    };
    if authority.is_empty()
        || authority
            .chars()
            .any(|ch| matches!(ch, '/' | '?' | '#' | '@' | '\\'))
    {
        return Err(ConfigError::InvalidOrigin);
    }
    let (host, port) = split_authority(authority);
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'[' | b']'))
    {
        return Err(ConfigError::InvalidOrigin);
    }
    if !port.is_empty() && (!port.bytes().all(|byte| byte.is_ascii_digit()) || port == "0") {
        return Err(ConfigError::InvalidOrigin);
    }
    let default_port = port == "443";
    Ok(format!(
        "https://{}{}",
        host.to_ascii_lowercase(),
        if port.is_empty() || default_port {
            String::new()
        } else {
            format!(":{port}")
        }
    ))
}

fn split_authority(authority: &str) -> (&str, &str) {
    if let Some(rest) = authority.strip_prefix('[') {
        if let Some((host, after)) = rest.split_once(']') {
            let port = after.strip_prefix(':').unwrap_or("");
            return (&authority[..host.len() + 2], port);
        }
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => (host, port),
        _ => (authority, ""),
    }
}

#[derive(Clone, Debug)]
struct CachedGrant {
    grant: RepoGrant,
    expires_at_ms: u64,
}

#[derive(Clone, Debug)]
struct CachedSetup {
    view: super::setup::SetupView,
    expires_at_ms: u64,
}

/// The dashboard service, generic over its three injected boundaries.
pub struct Dashboard<B, G, A> {
    config: DashboardConfig,
    sessions: SessionSigner,
    oauth: OAuthStateSigner,
    cursors: CursorSigner,
    backend: B,
    gateway: G,
    assets: A,
    permission_cache: Mutex<HashMap<String, CachedGrant>>,
    setup_cache: Mutex<HashMap<String, CachedSetup>>,
}

impl<B, G, A> fmt::Debug for Dashboard<B, G, A> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Dashboard")
            .field("origin", &self.config.origin)
            .finish_non_exhaustive()
    }
}

impl<B, G, A> Dashboard<B, G, A>
where
    B: DashboardBackend,
    G: GitHubGateway,
    A: StaticAssets,
{
    /// Build the service. The configuration must already be validated.
    pub fn new(
        config: DashboardConfig,
        backend: B,
        gateway: G,
        assets: A,
    ) -> Result<Self, ConfigError> {
        let sessions = SessionSigner::new(&config.session_secret)
            .map_err(|_| ConfigError::WeakSessionSecret)?;
        let oauth = OAuthStateSigner::new(&config.session_secret)
            .map_err(|_| ConfigError::WeakSessionSecret)?;
        let cursors = CursorSigner::new(&config.session_secret)
            .map_err(|_| ConfigError::WeakSessionSecret)?;
        Ok(Self {
            config,
            sessions,
            oauth,
            cursors,
            backend,
            gateway,
            assets,
            permission_cache: Mutex::new(HashMap::new()),
            setup_cache: Mutex::new(HashMap::new()),
        })
    }

    /// The configured public origin.
    pub fn origin(&self) -> &str {
        &self.config.origin
    }

    /// Dispatch one request. This is the only entry point a runtime needs.
    pub async fn handle(&self, request: Request, now_ms: u64, entropy: &dyn Entropy) -> Response {
        if request.path.len() > 2048 {
            return json_error(414, "uri_too_long", "the request path is too long");
        }
        if request.body.len() > super::http::MAX_DASHBOARD_BODY_BYTES {
            return json_error(413, "payload_too_large", "the request body is too large");
        }
        match route::classify_public(&request.method, &request.path) {
            PublicRoute::Health | PublicRoute::Webhook | PublicRoute::NotFound => {
                json_error(404, "not_found", "the requested resource does not exist")
            }
            PublicRoute::Page => self.page_response(&request.path),
            PublicRoute::Asset => self.asset_response(&request.path),
            PublicRoute::Auth => self.auth_response(&request, now_ms, entropy).await,
            PublicRoute::Api => self.api_response(&request, now_ms).await,
        }
    }

    fn page_response(&self, path: &str) -> Response {
        // A dotted repository name can look like a file path. Prefer an exact
        // embedded asset if one exists, then fall back to the SPA document.
        let (body, content_type) = match self.assets.get(path).or_else(|| self.assets.index()) {
            Some(asset) => (asset.body, asset.content_type),
            None => (assets::PLACEHOLDER_INDEX, assets::HTML_CONTENT_TYPE),
        };
        let mut response = Response::new(200, Some(content_type), body);
        response.set_header("cache-control", "no-cache");
        response
    }

    fn asset_response(&self, path: &str) -> Response {
        match self.assets.get(path) {
            Some(asset) => {
                let mut response = Response::new(200, Some(asset.content_type), asset.body);
                response.set_header("cache-control", "no-cache");
                response
            }
            None => json_error(404, "not_found", "the requested resource does not exist"),
        }
    }

    async fn auth_response(
        &self,
        request: &Request,
        now_ms: u64,
        entropy: &dyn Entropy,
    ) -> Response {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/auth/login") => self.login(now_ms, entropy),
            ("GET", "/auth/callback") => self.callback(request, now_ms, entropy).await,
            ("POST", "/auth/logout") => self.logout(request, now_ms),
            _ => json_error(404, "not_found", "the requested resource does not exist"),
        }
    }

    fn login(&self, now_ms: u64, entropy: &dyn Entropy) -> Response {
        let (state, cookie) = match self.oauth.issue(now_ms, entropy) {
            Ok(value) => value,
            Err(EntropyError) => {
                return json_error(503, "entropy_unavailable", "the login flow cannot start");
            }
        };
        let location = format!(
            "https://github.com/login/oauth/authorize?client_id={}&redirect_uri={}&state={}&allow_signup=false",
            percent_encode_query(&self.config.client_id),
            percent_encode_query(&self.config.callback_url()),
            percent_encode_query(&state.state)
        );
        let mut response = Response::redirect(location);
        response.push_header("set-cookie", oauth_state_cookie(&cookie));
        response
    }

    async fn callback(&self, request: &Request, now_ms: u64, entropy: &dyn Entropy) -> Response {
        let code = match request.query_param("code") {
            Ok(Some(code)) if !code.is_empty() && code.len() <= MAX_OAUTH_CODE_BYTES => code,
            _ => return self.callback_error(400, "invalid_request", "the login code is missing"),
        };
        let state = match request.query_param("state") {
            Ok(Some(state)) if !state.is_empty() && state.len() <= MAX_OAUTH_STATE_BYTES => state,
            _ => return self.callback_error(400, "invalid_state", "the login state is invalid"),
        };
        let cookie = match request.cookie(OAUTH_STATE_COOKIE_NAME) {
            Ok(Some(cookie)) => cookie.to_owned(),
            _ => return self.callback_error(400, "invalid_state", "the login state is invalid"),
        };
        let expected = match self.oauth.verify(&cookie, now_ms) {
            Ok(expected) => expected,
            Err(error) => {
                if matches!(error, SessionError::Expired) {
                    return self.callback_error(
                        400,
                        "invalid_state",
                        "the login state has expired",
                    );
                }
                return self.callback_error(400, "invalid_state", "the login state is invalid");
            }
        };
        if !state_matches(&expected.state, &state) {
            return self.callback_error(400, "invalid_state", "the login state is invalid");
        }

        let identity = match self.gateway.exchange_code(&code).await {
            Ok(identity) => identity,
            Err(GatewayError::Unauthorized) => {
                return self.callback_error(401, "unauthorized", "GitHub rejected the login code");
            }
            Err(_) => {
                return self.callback_error(
                    502,
                    "upstream_error",
                    "GitHub login could not be completed",
                );
            }
        };
        if !valid_login(&identity.login) {
            return self.callback_error(502, "upstream_error", "GitHub returned an invalid login");
        }

        let mut csrf_bytes = [0u8; 32];
        if entropy.fill(&mut csrf_bytes).is_err() {
            return self.callback_error(503, "entropy_unavailable", "the session cannot be issued");
        }
        let session = Session {
            user_id: identity.id,
            login: identity.login,
            csrf_token: base64url::encode(&csrf_bytes),
            expires_at_ms: now_ms.saturating_add(SESSION_LIFETIME_MS),
        };
        let token = self.sessions.issue(&session);
        let mut response = Response::redirect("/".into());
        response.push_header("set-cookie", session_cookie(&token));
        response.push_header("set-cookie", clear_oauth_state_cookie());
        response.set_header("cache-control", "no-store");
        response
    }

    fn callback_error(&self, status: u16, code: &'static str, message: &'static str) -> Response {
        let mut response = json_error(status, code, message);
        response.push_header("set-cookie", clear_oauth_state_cookie());
        response
    }

    fn logout(&self, request: &Request, now_ms: u64) -> Response {
        let session = match self.authenticate(request, now_ms) {
            Ok(session) => session,
            Err(response) => return response,
        };
        if let Err(response) = self.check_csrf(request, &session) {
            return response;
        }
        let mut response = Response::empty(204);
        response.push_header("set-cookie", clear_session_cookie());
        response.set_header("cache-control", "no-store");
        response
    }

    async fn api_response(&self, request: &Request, now_ms: u64) -> Response {
        let session = match self.authenticate(request, now_ms) {
            Ok(session) => session,
            Err(response) => return response,
        };
        if request.method == "POST" {
            if let Err(response) = self.check_csrf(request, &session) {
                return response;
            }
        }
        let route = match route::parse_api(&request.method, &request.path) {
            Ok(ApiRoute::Unknown) => {
                return json_error(404, "not_found", "the requested resource does not exist");
            }
            Ok(route) => route,
            Err(_) => return json_error(400, "invalid_request", "the request path is invalid"),
        };
        match route {
            ApiRoute::Me => json_no_store(
                200,
                serde_json::json!({"login": session.login, "csrf_token": session.csrf_token}),
            ),
            ApiRoute::Repos => self.list_repositories(&session, request, now_ms).await,
            ApiRoute::State { repo } => self.state(&session, &repo, now_ms).await,
            ApiRoute::Events { repo } => self.events(&session, &repo, request, now_ms).await,
            ApiRoute::OpenPulls { repo } => self.open_pulls(&session, &repo, request, now_ms).await,
            ApiRoute::PrEvents { repo, pr } => self.pr_events(&session, &repo, pr, now_ms).await,
            ApiRoute::EventById { repo, id } => self.event_by_id(&session, &repo, id, now_ms).await,
            ApiRoute::Diagnostics { repo } => self.diagnostics(&session, &repo, now_ms).await,
            ApiRoute::Stats { repo } => self.stats(&session, &repo, request, now_ms).await,
            ApiRoute::Setup { repo } => self.setup(&session, &repo, request, now_ms).await,
            ApiRoute::StateJson { repo } => self.state_json(&session, &repo, now_ms).await,
            ApiRoute::Urgent { repo, pr } => {
                self.action(
                    request,
                    &session,
                    &repo,
                    PanelAction::Urgent { pr },
                    now_ms,
                    Required::Write,
                )
                .await
            }
            ApiRoute::Dequeue { repo, pr } => {
                self.action(
                    request,
                    &session,
                    &repo,
                    PanelAction::Dequeue { pr },
                    now_ms,
                    Required::Write,
                )
                .await
            }
            ApiRoute::Reconcile { repo } => {
                self.action(
                    request,
                    &session,
                    &repo,
                    PanelAction::Reconcile,
                    now_ms,
                    Required::Write,
                )
                .await
            }
            ApiRoute::Resume { repo } => self.resume(request, &session, &repo, now_ms).await,
            ApiRoute::Enqueue { repo, pr } => {
                self.enqueue(request, &session, &repo, pr, now_ms).await
            }
            ApiRoute::Pause { repo } => {
                self.manual_hold(request, &session, &repo, now_ms, true, false)
                    .await
            }
            ApiRoute::Unpause { repo } => {
                self.manual_hold(request, &session, &repo, now_ms, false, false)
                    .await
            }
            ApiRoute::Freeze { repo } => {
                self.manual_hold(request, &session, &repo, now_ms, true, true)
                    .await
            }
            ApiRoute::Unfreeze { repo } => {
                self.manual_hold(request, &session, &repo, now_ms, false, true)
                    .await
            }
            ApiRoute::Unknown => unreachable!("handled above"),
        }
    }

    fn authenticate(&self, request: &Request, now_ms: u64) -> Result<Session, Response> {
        let cookie = match request.cookie(SESSION_COOKIE_NAME) {
            Ok(Some(cookie)) => cookie.to_owned(),
            Ok(None) => return Err(json_error(401, "unauthorized", "a session is required")),
            Err(_) => return Err(json_error(401, "unauthorized", "the session is invalid")),
        };
        match self.sessions.verify(&cookie, now_ms) {
            Ok(session) => Ok(session),
            Err(SessionError::Expired) => {
                Err(json_error(401, "unauthorized", "the session has expired"))
            }
            Err(_) => Err(json_error(401, "unauthorized", "the session is invalid")),
        }
    }

    fn check_csrf(&self, request: &Request, session: &Session) -> Result<(), Response> {
        match csrf::verify(request, session, &self.config.origin) {
            CsrfOutcome::Valid => Ok(()),
            CsrfOutcome::TokenMismatch => Err(json_error(
                403,
                "csrf_invalid",
                "the CSRF token is missing or does not match",
            )),
            CsrfOutcome::OriginMismatch => Err(json_error(
                403,
                "origin_invalid",
                "the request origin is not permitted",
            )),
        }
    }

    /// Resolve one coherent grant and enforce its permission.
    ///
    /// The grant carries the exact numeric repository id that a runtime may
    /// relay. There is no separate slug -> id cache. A grant resolved for a
    /// cacheable read request is reused for at most
    /// [`READ_PERMISSION_CACHE_MS`], whatever its level (`read`, `write` or
    /// `admin`). Mutating requests are always resolved freshly and never read
    /// or write this cache.
    async fn permission(
        &self,
        session: &Session,
        repo: &RepoRef,
        request: PermissionRequest,
        now_ms: u64,
        required: Required,
    ) -> Result<RepoGrant, Response> {
        let key = format!("{}|{}", session.user_id, repo.cache_key());
        if request == PermissionRequest::Cached {
            let cached = self
                .permission_cache
                .lock()
                .expect("permission cache poisoned")
                .get(&key)
                .cloned();
            if let Some(entry) = cached.filter(|entry| entry.expires_at_ms > now_ms) {
                if entry.grant.verify(session.user_id, repo).is_ok() {
                    return if entry.grant.permission.allows(required.level()) {
                        Ok(entry.grant)
                    } else {
                        Err(json_error(
                            403,
                            "forbidden",
                            "the session user does not have the required permission",
                        ))
                    };
                }
            }
        }
        let identity = session_identity(session);
        let grant = match self.gateway.grant(&identity, repo).await {
            Ok(grant) => grant,
            Err(GatewayError::NotFound) => {
                return Err(json_error(
                    404,
                    "not_found",
                    "the repository is not available to this account",
                ));
            }
            Err(GatewayError::Unauthorized) => {
                return Err(json_error(
                    401,
                    "unauthorized",
                    "GitHub authorization failed",
                ));
            }
            Err(GatewayError::Upstream) => {
                return Err(json_error(
                    502,
                    "upstream_error",
                    "GitHub could not be reached",
                ));
            }
        };
        // A gateway must return the grant for the same signed user and the
        // exact requested slug. Anything else is a stale rename or an adapter
        // integrity failure and must not authorize a relay.
        if grant.verify(session.user_id, repo).is_err() {
            return Err(json_error(
                404,
                "not_found",
                "the repository is not available to this account",
            ));
        }
        if request == PermissionRequest::Cached {
            // Cache every grant level for cacheable read requests. Mutating
            // requests never populate this cache.
            self.permission_cache
                .lock()
                .expect("permission cache poisoned")
                .insert(
                    key,
                    CachedGrant {
                        grant: grant.clone(),
                        expires_at_ms: now_ms.saturating_add(READ_PERMISSION_CACHE_MS),
                    },
                );
        }
        if grant.permission.allows(required.level()) {
            Ok(grant)
        } else {
            Err(json_error(
                403,
                "forbidden",
                "the session user does not have the required permission",
            ))
        }
    }

    async fn list_repositories(
        &self,
        session: &Session,
        request: &Request,
        now_ms: u64,
    ) -> Response {
        let cursor_state = match request.query_param("cursor") {
            Ok(None) => None,
            Ok(Some(value)) if value.is_empty() => None,
            Ok(Some(value)) if value.len() <= MAX_REPOSITORY_CURSOR_BYTES => {
                match self.cursors.verify(&value, session.user_id, now_ms) {
                    Ok(state) => Some(state),
                    Err(CursorError::Expired)
                    | Err(CursorError::Invalid)
                    | Err(CursorError::TooLarge) => {
                        return json_error(
                            400,
                            "invalid_cursor",
                            "the repository cursor is invalid or has expired",
                        );
                    }
                }
            }
            Ok(Some(_)) | Err(_) => {
                return json_error(400, "invalid_cursor", "the repository cursor is invalid");
            }
        };

        let identity = session_identity(session);
        let page: RepoPage = match self
            .gateway
            .list_repositories(
                &identity,
                cursor_state.as_deref(),
                RepoListLimits {
                    max_calls: REPOSITORY_LIST_GITHUB_CALLS,
                    max_grants: REPOSITORY_LIST_MAX_GRANTS,
                },
            )
            .await
        {
            Ok(page) => page,
            Err(GatewayError::Unauthorized) => {
                return json_error(401, "unauthorized", "GitHub authorization failed");
            }
            Err(_) => return json_error(502, "upstream_error", "GitHub could not be reached"),
        };
        if page.grants.len() > REPOSITORY_LIST_MAX_GRANTS
            || page.grants.iter().any(|grant| {
                grant.user_id != identity.id
                    || grant.installation_id == 0
                    || grant.repository_id == 0
            })
        {
            // A gateway may not truncate or return a grant for another user.
            return json_error(502, "upstream_error", "GitHub returned an invalid grant");
        }
        let repositories = match self.backend.repositories(session, &page.grants).await {
            Ok(repositories) => repositories,
            Err(backend_error) => return backend_error_response(backend_error),
        };
        let mut response = json_no_store(200, repositories);
        if let Some(next) = page.next_cursor {
            let cursor = match self.cursors.issue(
                session.user_id,
                now_ms.saturating_add(REPOSITORY_CURSOR_LIFETIME_MS),
                &next,
            ) {
                Ok(cursor) => cursor,
                Err(_) => {
                    // Never put a cursor in `Link` that the next request would
                    // reject (or accept as a different user).
                    return json_error(
                        502,
                        "upstream_error",
                        "the repository list could not be continued",
                    );
                }
            };
            let location = format!("/api/v1/repos?cursor={}", percent_encode_query(&cursor));
            response.set_header("link", format!("<{location}>; rel=\"next\""));
        }
        response
    }

    async fn state(&self, session: &Session, repo: &RepoRef, now_ms: u64) -> Response {
        let grant = match self
            .permission(
                session,
                repo,
                PermissionRequest::Cached,
                now_ms,
                Required::Read,
            )
            .await
        {
            Ok(grant) => grant,
            Err(response) => return response,
        };
        match self.backend.state(&grant, session, now_ms).await {
            Ok(mut state) => {
                state.permission = grant.permission;
                json_no_store(200, state)
            }
            // The repository is authorized but has no durable snapshot yet.
            // Reads are idle, never 404; a GET must not create state.
            Err(BackendError::NotFound) => json_no_store(200, StateView::idle(grant.permission)),
            Err(backend_error) => backend_error_response(backend_error),
        }
    }

    async fn events(
        &self,
        session: &Session,
        repo: &RepoRef,
        request: &Request,
        now_ms: u64,
    ) -> Response {
        let grant = match self
            .permission(
                session,
                repo,
                PermissionRequest::Cached,
                now_ms,
                Required::Read,
            )
            .await
        {
            Ok(grant) => grant,
            Err(response) => return response,
        };
        let query = match parse_event_query(request) {
            Ok(query) => query,
            Err(_) => return json_error(400, "invalid_request", "a query parameter is invalid"),
        };
        match self.backend.events(&grant, &query).await {
            Ok(page) => json_no_store(200, page),
            Err(BackendError::NotFound) => json_no_store(
                200,
                EventPage {
                    events: Vec::new(),
                    next_cursor: None,
                },
            ),
            Err(backend_error) => backend_error_response(backend_error),
        }
    }

    async fn open_pulls(
        &self,
        session: &Session,
        repo: &RepoRef,
        request: &Request,
        now_ms: u64,
    ) -> Response {
        let grant = match self
            .permission(
                session,
                repo,
                PermissionRequest::Fresh,
                now_ms,
                Required::Write,
            )
            .await
        {
            Ok(grant) => grant,
            Err(response) => return response,
        };
        let query = match request.query_param("q") {
            Ok(Some(value)) if value.chars().count() <= 100 => value.to_owned(),
            Ok(None) | Ok(Some(_)) => String::new(),
            Err(_) => return json_error(400, "invalid_request", "the query is invalid"),
        };
        match self.gateway.open_pull_requests(&grant, &query, 50).await {
            Ok(pulls) => json_no_store(200, pulls),
            Err(GatewayError::NotFound) => {
                json_no_store(200, Vec::<crate::dashboard::gateway::OpenPull>::new())
            }
            Err(GatewayError::Unauthorized) => {
                json_error(401, "unauthorized", "GitHub authorization failed")
            }
            Err(GatewayError::Upstream) => {
                json_error(502, "upstream_error", "GitHub could not be reached")
            }
        }
    }

    async fn pr_events(&self, session: &Session, repo: &RepoRef, pr: u64, now_ms: u64) -> Response {
        let grant = match self
            .permission(
                session,
                repo,
                PermissionRequest::Cached,
                now_ms,
                Required::Read,
            )
            .await
        {
            Ok(grant) => grant,
            Err(response) => return response,
        };
        match self.backend.pr_events(&grant, pr).await {
            Ok(events) => json_no_store(200, events),
            Err(BackendError::NotFound) => json_no_store(200, Vec::<EventView>::new()),
            Err(backend_error) => backend_error_response(backend_error),
        }
    }

    async fn event_by_id(
        &self,
        session: &Session,
        repo: &RepoRef,
        id: u64,
        now_ms: u64,
    ) -> Response {
        let grant = match self
            .permission(
                session,
                repo,
                PermissionRequest::Cached,
                now_ms,
                Required::Read,
            )
            .await
        {
            Ok(grant) => grant,
            Err(response) => return response,
        };
        match self.backend.event_by_id(&grant, id).await {
            Ok(event) => json_no_store(200, event),
            Err(BackendError::NotFound) => {
                json_error(404, "not_found", "the event is not retained")
            }
            Err(error) => backend_error_response(error),
        }
    }

    async fn diagnostics(&self, session: &Session, repo: &RepoRef, now_ms: u64) -> Response {
        let grant = match self
            .permission(
                session,
                repo,
                PermissionRequest::Cached,
                now_ms,
                Required::Read,
            )
            .await
        {
            Ok(grant) => grant,
            Err(response) => return response,
        };
        let key = setup_cache_key(&grant);
        let mut view = match self.backend.diagnostics(&grant, now_ms).await {
            Ok(view) => view,
            Err(BackendError::NotFound) => DiagnosticsView {
                status: "idle".into(),
                ..DiagnosticsView::default()
            },
            Err(backend_error) => return backend_error_response(backend_error),
        };
        // Reuse the short-lived setup evidence cache: it already holds the
        // parsed `repository_config` warnings. Diagnostics must never fail or
        // trigger extra GitHub reads just to report them.
        // Best‑effort refresh on a cache miss: attempt to compute the config
        // view once and store it for future cold diagnostics calls, but never
        // let a failure affect the response.
        if self
            .setup_cache
            .lock()
            .expect("setup cache poisoned")
            .get(&key)
            .map(|e| e.expires_at_ms <= now_ms)
            .unwrap_or(true)
        {
            if let Ok(context) = self.backend.setup_context(&grant, now_ms).await {
                if let Ok(checks) = self.gateway.setup_checks(&grant, &context, now_ms).await {
                    let view = super::setup::combine(now_ms, false, checks, context.checks);
                    let mut cache = self.setup_cache.lock().expect("setup cache poisoned");
                    let expires = now_ms.saturating_add(super::setup::SETUP_CACHE_MS);
                    cache.insert(
                        key.clone(),
                        CachedSetup {
                            view,
                            expires_at_ms: expires,
                        },
                    );
                }
            }
        }
        // Pull warnings from cache (either pre-existing or just inserted)
        view.ignored_fields = self
            .setup_cache
            .lock()
            .expect("setup cache poisoned")
            .get(&key)
            .filter(|entry| entry.expires_at_ms > now_ms)
            .and_then(|entry| {
                entry
                    .view
                    .checks
                    .iter()
                    .find(|check| check.id == "repository_config")
            })
            .map(|check| check.warnings.clone())
            .unwrap_or_default();
        // Build identity is a property of the running service, not of the
        // repository snapshot, so initialized and uninitialized repositories
        // report the same version and commit.
        view.version = crate::build_info::VERSION.to_owned();
        view.commit = crate::build_info::GIT_COMMIT.to_owned();
        json_no_store(200, view)
    }

    async fn stats(
        &self,
        session: &Session,
        repo: &RepoRef,
        request: &Request,
        now_ms: u64,
    ) -> Response {
        let grant = match self
            .permission(
                session,
                repo,
                PermissionRequest::Cached,
                now_ms,
                Required::Read,
            )
            .await
        {
            Ok(grant) => grant,
            Err(response) => return response,
        };
        let query = match super::backend::parse_stats_query(request, now_ms) {
            Ok(query) => query,
            Err(_) => return json_error(400, "invalid_request", "a query parameter is invalid"),
        };
        match self.backend.stats(&grant, &query, now_ms).await {
            Ok(view) => json_no_store(200, view),
            Err(BackendError::NotFound) => json_no_store(200, crate::stats::empty(&query, now_ms)),
            Err(backend_error) => backend_error_response(backend_error),
        }
    }

    async fn setup(
        &self,
        session: &Session,
        repo: &RepoRef,
        request: &Request,
        now_ms: u64,
    ) -> Response {
        let grant = match self
            .permission(
                session,
                repo,
                PermissionRequest::Cached,
                now_ms,
                Required::Read,
            )
            .await
        {
            Ok(grant) => grant,
            Err(response) => return response,
        };
        let force = matches!(request.query_param("refresh"), Ok(Some(value)) if value == "1");
        let key = setup_cache_key(&grant);
        // The cached GitHub checks do not authorize access to this queue.
        // Validate the binding at the durable reader even on a cache hit.
        let context = match self.backend.setup_context(&grant, now_ms).await {
            Ok(context) => context,
            Err(backend_error) => return backend_error_response(backend_error),
        };
        if !force {
            let cached = self
                .setup_cache
                .lock()
                .expect("setup cache poisoned")
                .get(&key)
                .cloned();
            if let Some(mut entry) = cached.filter(|entry| entry.expires_at_ms > now_ms) {
                entry.view.cached = true;
                return json_no_store(200, entry.view);
            }
        }
        let remote = match self.gateway.setup_checks(&grant, &context, now_ms).await {
            Ok(checks) => checks,
            Err(GatewayError::Unauthorized) => {
                return json_error(401, "unauthorized", "GitHub authorization failed")
            }
            Err(_) => return json_error(502, "upstream_error", "GitHub could not be reached"),
        };
        let view = super::setup::combine(now_ms, false, remote, context.checks);
        self.setup_cache
            .lock()
            .expect("setup cache poisoned")
            .insert(
                key,
                CachedSetup {
                    view: view.clone(),
                    expires_at_ms: now_ms.saturating_add(super::setup::SETUP_CACHE_MS),
                },
            );
        json_no_store(200, view)
    }

    async fn state_json(&self, session: &Session, repo: &RepoRef, now_ms: u64) -> Response {
        let grant = match self
            .permission(
                session,
                repo,
                PermissionRequest::Fresh,
                now_ms,
                Required::Write,
            )
            .await
        {
            Ok(grant) => grant,
            Err(response) => return response,
        };
        match self.backend.raw_state(&grant).await {
            Ok(Some(raw)) => {
                let mut response = Response::new(200, Some("application/json"), raw);
                response.set_header("cache-control", "no-store");
                response
            }
            Ok(None) | Err(BackendError::NotFound) => {
                json_error(404, "snapshot_not_found", "no state snapshot exists")
            }
            Err(backend_error) => backend_error_response(backend_error),
        }
    }

    async fn action(
        &self,
        request: &Request,
        session: &Session,
        repo: &RepoRef,
        action: PanelAction,
        now_ms: u64,
        required: Required,
    ) -> Response {
        let grant = match self
            .permission(session, repo, PermissionRequest::Fresh, now_ms, required)
            .await
        {
            Ok(grant) => grant,
            Err(response) => return response,
        };
        let Some(request_id) = csrf::request_id(request) else {
            return json_error(400, "invalid_request", "X-MergeSpan-Request-Id is required");
        };
        match self
            .backend
            .action(
                &grant,
                action,
                ActionContext {
                    actor: &session.login,
                    request_id: &request_id,
                    permission: grant.permission,
                    acknowledged: true,
                },
            )
            .await
        {
            Ok(ActionOutcome { request_id }) => {
                json_no_store(202, serde_json::json!({"request_id": request_id}))
            }
            Err(backend_error) => backend_error_response(backend_error),
        }
    }

    async fn enqueue(
        &self,
        request: &Request,
        session: &Session,
        repo: &RepoRef,
        pr: u64,
        now_ms: u64,
    ) -> Response {
        #[derive(serde::Deserialize)]
        struct Body {
            #[serde(default)]
            urgent: bool,
        }
        if request.body.len() > MAX_ACTION_BODY_BYTES {
            return json_error(413, "payload_too_large", "the request body is too large");
        }
        let body: Body = if request.body.is_empty() {
            Body { urgent: false }
        } else {
            match serde_json::from_slice(&request.body) {
                Ok(body) => body,
                Err(_) => return json_error(400, "invalid_request", "the add body is invalid"),
            }
        };
        self.submit_panel_action(
            request,
            session,
            repo,
            PanelAction::Enqueue {
                pr,
                urgent: body.urgent,
            },
            now_ms,
            Required::Write,
        )
        .await
    }

    async fn manual_hold(
        &self,
        request: &Request,
        session: &Session,
        repo: &RepoRef,
        now_ms: u64,
        set: bool,
        freeze: bool,
    ) -> Response {
        let action = if set {
            #[derive(serde::Deserialize)]
            struct Body {
                reason: String,
            }
            if request.body.len() > MAX_ACTION_BODY_BYTES {
                return json_error(413, "payload_too_large", "the request body is too large");
            }
            let body: Body = match serde_json::from_slice(&request.body) {
                Ok(body) => body,
                Err(_) => return json_error(400, "invalid_request", "the hold body is invalid"),
            };
            if freeze {
                PanelAction::Freeze {
                    reason: body.reason,
                }
            } else {
                PanelAction::Pause {
                    reason: body.reason,
                }
            }
        } else if freeze {
            PanelAction::Unfreeze
        } else {
            PanelAction::Unpause
        };
        self.submit_panel_action(request, session, repo, action, now_ms, Required::Write)
            .await
    }

    async fn submit_panel_action(
        &self,
        request: &Request,
        session: &Session,
        repo: &RepoRef,
        action: PanelAction,
        now_ms: u64,
        required: Required,
    ) -> Response {
        let grant = match self
            .permission(session, repo, PermissionRequest::Fresh, now_ms, required)
            .await
        {
            Ok(grant) => grant,
            Err(response) => return response,
        };
        let Some(request_id) = csrf::request_id(request) else {
            return json_error(400, "invalid_request", "X-MergeSpan-Request-Id is required");
        };
        match self
            .backend
            .action(
                &grant,
                action,
                ActionContext {
                    actor: &session.login,
                    request_id: &request_id,
                    permission: grant.permission,
                    acknowledged: true,
                },
            )
            .await
        {
            Ok(ActionOutcome { request_id }) => {
                json_no_store(202, serde_json::json!({"request_id": request_id}))
            }
            Err(backend_error) => backend_error_response(backend_error),
        }
    }

    async fn resume(
        &self,
        request: &Request,
        session: &Session,
        repo: &RepoRef,
        now_ms: u64,
    ) -> Response {
        let grant = match self
            .permission(
                session,
                repo,
                PermissionRequest::Fresh,
                now_ms,
                Required::Admin,
            )
            .await
        {
            Ok(grant) => grant,
            Err(response) => return response,
        };
        let Some(request_id) = csrf::request_id(request) else {
            return json_error(400, "invalid_request", "X-MergeSpan-Request-Id is required");
        };
        #[derive(serde::Deserialize)]
        struct ResumeBody {
            pr: u64,
            acknowledged: bool,
        }
        if request.body.len() > MAX_ACTION_BODY_BYTES {
            return json_error(413, "payload_too_large", "the request body is too large");
        }
        let body: ResumeBody = match serde_json::from_slice(&request.body) {
            Ok(body) => body,
            Err(_) => return json_error(400, "invalid_request", "the resume body is invalid"),
        };
        if body.pr == 0 || !body.acknowledged {
            return json_error(
                400,
                "invalid_request",
                "resume requires a pull request and acknowledgement",
            );
        }
        match self
            .backend
            .action(
                &grant,
                PanelAction::Resume { pr: body.pr },
                ActionContext {
                    actor: &session.login,
                    request_id: &request_id,
                    permission: grant.permission,
                    acknowledged: body.acknowledged,
                },
            )
            .await
        {
            Ok(ActionOutcome { request_id }) => {
                json_no_store(202, serde_json::json!({"request_id": request_id}))
            }
            Err(backend_error) => backend_error_response(backend_error),
        }
    }
}

fn session_identity(session: &Session) -> UserIdentity {
    UserIdentity {
        id: session.user_id,
        login: session.login.clone(),
    }
}

fn setup_cache_key(grant: &RepoGrant) -> String {
    format!(
        "{}:{}:{}",
        grant.repository_id,
        grant.installation_id,
        grant.repo.cache_key()
    )
}

fn valid_login(login: &str) -> bool {
    !login.is_empty()
        && login.len() <= 39
        && login
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn backend_error_response(error: BackendError) -> Response {
    match error {
        BackendError::Conflict => json_error(
            409,
            "conflict",
            "the current state does not allow this action",
        ),
        BackendError::ConflictWith(reason) => json_conflict(reason),
        BackendError::NotFound => {
            json_error(404, "not_found", "the requested resource does not exist")
        }
        BackendError::RepositoryMismatch => json_error(
            404,
            "not_found",
            "the repository is not available to this account",
        ),
        BackendError::Forbidden => json_error(
            403,
            "forbidden",
            "the session user does not have the required permission",
        ),
        BackendError::Invalid => json_error(400, "invalid_request", "the request is invalid"),
        BackendError::Unavailable => json_error(
            503,
            "backend_unavailable",
            "the repository backend is unavailable",
        ),
    }
}

/// Stable, additive admission reason for the dashboard's localized conflict
/// copy. The public `code` and English `message` keep their existing shape.
fn json_conflict(reason: ConflictReason) -> Response {
    let reason_code = match reason {
        ConflictReason::DraftPullRequest => "draft_pull_request",
        ConflictReason::PullRequestClosed => "pull_request_closed",
        ConflictReason::BaseMismatch => "base_mismatch",
        ConflictReason::ForkNotSupported => "fork_not_supported",
        ConflictReason::NotInitialized => "not_initialized",
    };
    json_no_store(
        409,
        serde_json::json!({
            "error": {
                "code": "conflict",
                "message": reason.message(),
                "reason_code": reason_code,
            }
        }),
    )
}

fn json_error(status: u16, code: &'static str, message: &'static str) -> Response {
    json_no_store(
        status,
        serde_json::json!({"error": {"code": code, "message": message}}),
    )
}

fn json_no_store(status: u16, value: impl serde::Serialize) -> Response {
    let mut response = Response::json(status, value);
    response.set_header("cache-control", "no-store");
    response
}

fn session_cookie(token: &str) -> String {
    format!(
        "{}={}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age={}",
        SESSION_COOKIE_NAME,
        token,
        SESSION_LIFETIME_MS / 1000
    )
}

fn clear_session_cookie() -> String {
    format!(
        "{}=; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
        SESSION_COOKIE_NAME
    )
}

fn oauth_state_cookie(token: &str) -> String {
    format!(
        "{}={}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age={}",
        OAUTH_STATE_COOKIE_NAME,
        token,
        OAUTH_STATE_LIFETIME_MS / 1000
    )
}

fn clear_oauth_state_cookie() -> String {
    format!(
        "{}=; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
        OAUTH_STATE_COOKIE_NAME
    )
}

/// Re-export the model and backend types used by runtime adapters.
pub use super::backend::{EventPage, EventQuery, EventQueryNeedle};
pub use super::gateway::UserIdentity;
pub use super::model::{
    ActiveView, BlockedEntry, CheckView, DeliveryView, DiagnosticsView, EventKind, EventShas,
    EventSource, EventView, ExpectedActual, ManualHoldView, OutboxView, PausedView, QueueEntry,
    ReconcileView, RepoSummary, SnapshotView, StateView, Status,
};
pub use super::policy::Permission;
pub use super::route::{classify_public, ApiRoute, PublicRoute};
pub use super::setup::{SetupCheck, SetupContext, SetupView, SETUP_CACHE_MS};
pub use crate::stats::{StatsQuery, StatsView};

/// Convenience alias for runtimes that compose the service directly.
pub type DashboardService<B, G, A> = Dashboard<B, G, A>;

#[cfg(test)]
mod tests;
