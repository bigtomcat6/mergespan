// SPDX-License-Identifier: AGPL-3.0-only
//! GitHub gateway for the native dashboard.
//!
//! The dashboard service is runtime-neutral; this adapter performs the real
//! GitHub calls:
//!
//! * OAuth code exchange against `github.com`, then one `/user` read using the
//!   bearer token. The token is dropped before the function returns and is
//!   never logged or stored.
//! * Repository discovery through App installations. The installation-wide
//!   token is used only to list pages. Each listed candidate is then resolved
//!   with a token scoped to its exact numeric repository id; the canonical
//!   slug and numeric id and the collaborator permission are read with that
//!   same scoped token before a grant is emitted. A name listed for one id can
//!   therefore never authorize a different repository.
//! * Collaborator permission via the repository's scoped installation token.
//!   The response's numeric `user.id` must match the signed session subject; a
//!   login match alone never grants or caches a permission.
//!
//! Every request is fixed to its host, refuses redirects, uses TLS, and has a
//! wall-clock timeout. Only the dashboard's own gateway sees the OAuth client
//! secret; it is never placed in an error or diagnostic.

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use mergespan_engine::dashboard::{
    ActionOutcome, BackendError, DashboardBackend, DashboardConfig, DiagnosticsView, EventPage,
    EventQuery, EventView, PanelAction, Permission, RepoSummary, Session, StateView,
    backend::ActionContext,
    bridge::{DashboardOperation, idle_summary},
    gateway::{
        GatewayError, GitHubGateway, RepoGrant, RepoListLimits, RepoPage, RepoRef, UserIdentity,
    },
    setup::{self, SetupCheck, SetupContext},
};
use mergespan_engine::orchestration::Identity;
use mergespan_github::api::{ApiRequest, GitHubApi, Transport};
use mergespan_github::auth::{Auth, SecretString, Signer};
use mergespan_github::error::{ApiErrorKind, Error as GitHubError};
use mergespan_github::model::{CreateInstallationTokenRequest, InstallationToken};
use reqwest::StatusCode;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde::Deserialize;
use url::form_urlencoded;

use crate::crypto::SigningKey;
use crate::http::NativeTransport;
use crate::service::RepositoryRuntime;

type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, BackendError>> + Send + 'a>>;

impl DashboardBackend for RepositoryRuntime {
    fn state<'a>(
        &'a self,
        grant: &'a RepoGrant,
        _: &'a Session,
        now_ms: u64,
    ) -> BackendFuture<'a, StateView> {
        Box::pin(self.dashboard(
            grant,
            DashboardOperation::State {
                permission: grant.permission.into(),
                now_ms,
            },
        ))
    }

    fn events<'a>(
        &'a self,
        grant: &'a RepoGrant,
        query: &'a EventQuery,
    ) -> BackendFuture<'a, EventPage> {
        Box::pin(self.dashboard(
            grant,
            DashboardOperation::Events {
                query: query.clone(),
            },
        ))
    }

    fn pr_events<'a>(&'a self, grant: &'a RepoGrant, pr: u64) -> BackendFuture<'a, Vec<EventView>> {
        Box::pin(self.dashboard(grant, DashboardOperation::PrEvents { pr }))
    }

    fn event_by_id<'a>(&'a self, grant: &'a RepoGrant, id: u64) -> BackendFuture<'a, EventView> {
        Box::pin(self.dashboard(grant, DashboardOperation::EventById { id }))
    }

    fn diagnostics<'a>(
        &'a self,
        grant: &'a RepoGrant,
        now_ms: u64,
    ) -> BackendFuture<'a, DiagnosticsView> {
        Box::pin(self.dashboard(
            grant,
            DashboardOperation::Diagnostics {
                permission: grant.permission.into(),
                now_ms,
            },
        ))
    }

    fn stats<'a>(
        &'a self,
        grant: &'a RepoGrant,
        query: &'a mergespan_engine::stats::StatsQuery,
        now_ms: u64,
    ) -> BackendFuture<'a, mergespan_engine::stats::StatsView> {
        Box::pin(self.dashboard(
            grant,
            DashboardOperation::Stats {
                query: query.clone(),
                now_ms,
            },
        ))
    }

    fn setup_context<'a>(
        &'a self,
        grant: &'a RepoGrant,
        now_ms: u64,
    ) -> BackendFuture<'a, mergespan_engine::dashboard::setup::SetupContext> {
        Box::pin(self.dashboard(grant, DashboardOperation::Setup { now_ms }))
    }

    fn raw_state<'a>(&'a self, grant: &'a RepoGrant) -> BackendFuture<'a, Option<String>> {
        Box::pin(self.dashboard(grant, DashboardOperation::RawState))
    }

    fn action<'a>(
        &'a self,
        grant: &'a RepoGrant,
        action: PanelAction,
        context: ActionContext<'a>,
    ) -> BackendFuture<'a, ActionOutcome> {
        let identity = Identity::from_parts(
            grant.repository_id,
            grant.installation_id,
            &grant.repo.owner,
            &grant.repo.repo,
        );
        Box::pin(async move {
            let identity = identity.map_err(|_| BackendError::NotFound)?;
            self.dashboard(
                grant,
                DashboardOperation::action(
                    action,
                    identity,
                    context.actor.to_owned(),
                    context.request_id.to_owned(),
                    grant.permission.into(),
                    context.acknowledged,
                    mergespan_engine::platform::now_ms().unwrap_or(0),
                ),
            )
            .await
        })
    }

    fn repositories<'a>(
        &'a self,
        _: &'a Session,
        grants: &'a [RepoGrant],
    ) -> BackendFuture<'a, Vec<RepoSummary>> {
        Box::pin(async move {
            let now_ms = mergespan_engine::platform::now_ms().unwrap_or(0);
            let mut summaries = Vec::with_capacity(grants.len());
            for grant in grants {
                let operation = DashboardOperation::Summary {
                    repo: grant.repo.clone(),
                    permission: grant.permission.into(),
                    now_ms,
                };
                match self.dashboard(grant, operation).await {
                    Ok(summary) => summaries.push(summary),
                    Err(BackendError::NotFound) => {
                        summaries.push(idle_summary(grant.repo.clone(), grant.permission))
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(summaries)
        })
    }
}

/// GitHub's maximum page size for discovery endpoints.
const DISCOVERY_PER_PAGE: u32 = 100;
/// OAuth/token HTTP timeout.
const DASHBOARD_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// Fixed GitHub endpoints. No caller-supplied host reaches reqwest.
const OAUTH_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const USER_URL: &str = "https://api.github.com/user";
/// OAuth and `/user` response cap.
const MAX_OAUTH_BODY_BYTES: usize = 64 * 1024;

/// The collaborator-permission response. Only the numeric ID and level are
/// used; the response must not be trusted by login alone.
#[derive(Deserialize)]
struct CollaboratorPermissionBody {
    permission: String,
    user: Option<GitHubUserRef>,
}

#[derive(Deserialize)]
struct GitHubUserRef {
    id: u64,
}

/// Require GitHub's numeric `user.id` to equal the signed session subject.
///
/// A missing user or mismatched ID is `NotFound`, so no permission is granted
/// or cached. Unknown permission values fail closed too.
fn verified_permission(
    identity: &UserIdentity,
    body: &CollaboratorPermissionBody,
) -> Result<Permission, GatewayError> {
    if identity.id == 0 || body.user.as_ref().is_none_or(|user| user.id != identity.id) {
        return Err(GatewayError::NotFound);
    }
    Permission::from_github(&body.permission).ok_or(GatewayError::NotFound)
}

/// Convert one collaborator lookup into a discovery result.
///
/// An invisible repository (404 or no verified collaborator permission) is
/// skipped; credential, throttle and transport failures still abort discovery.
fn discovered_grant(
    user_id: u64,
    installation_id: u64,
    repository_id: u64,
    repo: RepoRef,
    permission: Result<Permission, GatewayError>,
) -> Result<Option<RepoGrant>, GatewayError> {
    match permission {
        Ok(permission) => Ok(Some(RepoGrant {
            user_id,
            installation_id,
            repository_id,
            repo,
            permission,
        })),
        Err(GatewayError::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Create an App JWT with the shared GitHub client.
async fn app_jwt<T, S>(api: &GitHubApi<T, S>, app_id: u64) -> Result<Auth, GatewayError>
where
    T: Transport,
    S: Signer,
{
    let jwt = api
        .create_app_jwt(app_id, now_unix())
        .await
        .map_err(|_| GatewayError::Upstream)?;
    Ok(Auth::app_jwt(jwt))
}

/// Mint an installation token, optionally scoped to one repository by name.
async fn installation_token<T, S>(
    api: &GitHubApi<T, S>,
    app_id: u64,
    installation_id: u64,
    repository: Option<&str>,
) -> Result<InstallationToken, GatewayError>
where
    T: Transport,
    S: Signer,
{
    let request = CreateInstallationTokenRequest {
        repositories: repository.map(|name| vec![name.to_owned()]),
        repository_ids: None,
        permissions: None,
    };
    api.create_installation_token(app_id, installation_id, &request, now_unix())
        .await
        .map_err(gateway_error)
}

/// Mint a token scoped to the exact numeric repository id returned by the
/// installation's repository list.
async fn repository_token<T, S>(
    api: &GitHubApi<T, S>,
    app_id: u64,
    installation_id: u64,
    repository_id: u64,
) -> Result<InstallationToken, GatewayError>
where
    T: Transport,
    S: Signer,
{
    if repository_id == 0 {
        return Err(GatewayError::NotFound);
    }
    let request = CreateInstallationTokenRequest {
        repositories: None,
        repository_ids: Some(vec![repository_id]),
        permissions: None,
    };
    api.create_installation_token(app_id, installation_id, &request, now_unix())
        .await
        .map_err(gateway_error)
}

/// Read the canonical repository with the supplied scoped token.
async fn canonical_repository<T, S>(
    api: &GitHubApi<T, S>,
    token: &InstallationToken,
    repo: &RepoRef,
) -> Result<CanonicalRepository, GatewayError>
where
    T: Transport,
    S: Signer,
{
    let request = ApiRequest::get(format!("/repos/{}/{}", repo.owner, repo.repo))
        .map_err(|_| GatewayError::NotFound)?;
    let response = api
        .send::<CanonicalRepository>(request, &Auth::installation_token(token.token.expose()))
        .await
        .map_err(gateway_error)?;
    if response.body.id == 0 {
        return Err(GatewayError::Upstream);
    }
    Ok(response.body)
}

/// Read the signed user's collaborator permission with the same scoped token.
async fn collaborator_permission_with_token<T, S>(
    api: &GitHubApi<T, S>,
    token: &InstallationToken,
    identity: &UserIdentity,
    repo: &RepoRef,
) -> Result<Permission, GatewayError>
where
    T: Transport,
    S: Signer,
{
    let request = ApiRequest::get(format!(
        "/repos/{}/{}/collaborators/{}/permission",
        repo.owner, repo.repo, identity.login
    ))
    .map_err(|_| GatewayError::Upstream)?;
    let response = api
        .send::<CollaboratorPermissionBody>(
            request,
            &Auth::installation_token(token.token.expose()),
        )
        .await
        .map_err(gateway_error)?;
    verified_permission(identity, &response.body)
}

/// Resolve one coherent grant with a token scoped to the repository.
///
/// `expected_id` is the numeric id returned by the installation's repository
/// list. A canonical id or slug mismatch is `Ok(None)`: the listed candidate is
/// invisible or stale. A true 404 from the canonical read is also `Ok(None)`
/// during discovery. Any other credential, throttle or transport failure
/// propagates. A direct lookup passes `None` and turns `Ok(None)` into 404.
async fn resolve_grant<T, S>(
    api: &GitHubApi<T, S>,
    installation_id: u64,
    identity: &UserIdentity,
    expected_id: Option<u64>,
    requested: &RepoRef,
    token: &InstallationToken,
) -> Result<Option<RepoGrant>, GatewayError>
where
    T: Transport,
    S: Signer,
{
    let canonical = match canonical_repository(api, token, requested).await {
        Ok(canonical) => canonical,
        Err(GatewayError::NotFound) => return Ok(None),
        Err(error) => return Err(error),
    };
    if expected_id.is_some_and(|id| canonical.id != id) {
        return Ok(None);
    }
    let canonical_repo = RepoRef::new(canonical.owner.login, canonical.name);
    if canonical_repo.cache_key() != requested.cache_key() {
        return Ok(None);
    }
    let permission =
        collaborator_permission_with_token(api, token, identity, &canonical_repo).await;
    discovered_grant(
        identity.id,
        installation_id,
        canonical.id,
        canonical_repo,
        permission,
    )
}

/// Enumerate every repository grant visible to one user.
///
/// Listing is the only step that uses the installation-wide token. Each listed
/// candidate is resolved by [`resolve_grant`] with a token minted for its exact
/// numeric id, and only the result of that scoped token is granted. Invisible
/// installations, pages, mints and canonical reads are skipped; credential,
/// throttle and transport failures abort.
async fn discover_repositories<T, S>(
    api: &GitHubApi<T, S>,
    app_id: u64,
    identity: &UserIdentity,
) -> Result<Vec<RepoGrant>, GatewayError>
where
    T: Transport,
    S: Signer,
{
    #[derive(Deserialize)]
    struct Installation {
        id: u64,
    }
    #[derive(Deserialize)]
    struct Repository {
        id: u64,
        name: String,
        owner: Owner,
    }
    #[derive(Deserialize)]
    struct Owner {
        login: String,
    }
    #[derive(Deserialize)]
    struct RepositoriesPage {
        repositories: Vec<Repository>,
    }

    let auth = app_jwt(api, app_id).await?;
    let mut installations = Vec::new();
    let mut page = 1u32;
    loop {
        let mut request =
            ApiRequest::get("/app/installations").map_err(|_| GatewayError::Upstream)?;
        request
            .set_query_param("per_page", DISCOVERY_PER_PAGE.to_string())
            .map_err(|_| GatewayError::Upstream)?;
        request.set_page(page).map_err(|_| GatewayError::Upstream)?;
        let response = api
            .send::<Vec<Installation>>(request, &auth)
            .await
            .map_err(gateway_error)?;
        installations.extend(response.body.into_iter().filter(|item| item.id != 0));
        match response.page.next {
            Some(next) => page = next,
            None => break,
        }
    }

    let mut seen = BTreeSet::new();
    let mut grants = Vec::new();
    for installation in installations {
        // The installation-wide token is needed only to page the list. It is
        // never used to read a candidate's canonical slug, permission or data.
        let list_token = match installation_token(api, app_id, installation.id, None).await {
            Ok(token) => token,
            Err(GatewayError::NotFound) => continue,
            Err(error) => return Err(error),
        };
        let mut page = 1u32;
        loop {
            let mut request = ApiRequest::get("/installation/repositories")
                .map_err(|_| GatewayError::Upstream)?;
            request
                .set_query_param("per_page", DISCOVERY_PER_PAGE.to_string())
                .map_err(|_| GatewayError::Upstream)?;
            request.set_page(page).map_err(|_| GatewayError::Upstream)?;
            let response = match api
                .send::<RepositoriesPage>(
                    request,
                    &Auth::installation_token(list_token.token.expose()),
                )
                .await
            {
                Ok(response) => response,
                Err(error) => match gateway_error(error) {
                    // The installation became inaccessible after it was listed.
                    GatewayError::NotFound => break,
                    other => return Err(other),
                },
            };
            for repository in response.body.repositories {
                if repository.id == 0 {
                    continue;
                }
                let repo = RepoRef::new(repository.owner.login, repository.name);
                if !seen.insert(repo.cache_key()) {
                    continue;
                }
                let token =
                    match repository_token(api, app_id, installation.id, repository.id).await {
                        Ok(token) => token,
                        // The listed repository is no longer selected for this
                        // installation.
                        Err(GatewayError::NotFound) => continue,
                        Err(error) => return Err(error),
                    };
                match resolve_grant(
                    api,
                    installation.id,
                    identity,
                    Some(repository.id),
                    &repo,
                    &token,
                )
                .await
                {
                    Ok(Some(grant)) => grants.push(grant),
                    Ok(None) | Err(GatewayError::NotFound) => {}
                    Err(error) => return Err(error),
                }
            }
            match response.page.next {
                Some(next) => page = next,
                None => break,
            }
        }
    }
    Ok(grants)
}

/// Decode the token response without surfacing response content or credentials.
async fn oauth_access_token(mut response: reqwest::Response) -> Result<String, GatewayError> {
    #[derive(Deserialize)]
    struct TokenResponse {
        access_token: Option<String>,
        error: Option<String>,
    }

    let status = response.status();
    if !matches!(
        status,
        StatusCode::OK | StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED
    ) {
        return Err(GatewayError::Upstream);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| GatewayError::Upstream)? {
        if body.len().saturating_add(chunk.len()) > MAX_OAUTH_BODY_BYTES {
            return Err(GatewayError::Upstream);
        }
        body.extend_from_slice(&chunk);
    }
    if !body.trim_ascii_start().starts_with(b"{") {
        return Err(GatewayError::Upstream);
    }
    let token: TokenResponse = serde_json::from_slice(&body).map_err(|_| GatewayError::Upstream)?;
    match (status, token.access_token, token.error.as_deref()) {
        (StatusCode::OK, Some(token), None) if !token.is_empty() => Ok(token),
        // GitHub can report grant errors with HTTP 200; OAuth 2.0 uses invalid_grant.
        (_, None, Some("bad_verification_code" | "invalid_grant")) => {
            Err(GatewayError::Unauthorized)
        }
        _ => Err(GatewayError::Upstream),
    }
}

fn gateway_error(error: GitHubError) -> GatewayError {
    match &error {
        GitHubError::Api(api) => match api.kind {
            // Only a true 404 is "invisible"; a 401/403 is a credential or
            // permission failure and must surface as upstream.
            ApiErrorKind::NotFound => GatewayError::NotFound,
            _ => GatewayError::Upstream,
        },
        _ => GatewayError::Upstream,
    }
}

/// Errors are static categories; no response bodies or credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeGatewayError {
    Configuration,
    Http,
}

impl fmt::Display for NativeGatewayError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration => {
                formatter.write_str("dashboard GitHub gateway is not configured")
            }
            Self::Http => formatter.write_str("dashboard HTTP client could not be built"),
        }
    }
}

impl std::error::Error for NativeGatewayError {}

/// Native implementation of the dashboard's GitHub boundary.
#[derive(Clone)]
pub struct NativeGateway {
    app_id: u64,
    key: SigningKey,
    transport: NativeTransport,
    client_id: String,
    client_secret: SecretString,
    oauth_client: reqwest::Client,
}

impl fmt::Debug for NativeGateway {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NativeGateway")
            .field("app_id", &self.app_id)
            .field("client_id", &self.client_id)
            .field("client_secret", &"***")
            .finish_non_exhaustive()
    }
}

impl NativeGateway {
    /// Build the gateway from the already-validated dashboard configuration.
    ///
    /// The transport is the same strict `api.github.com`-only client the
    /// coordinator uses; the OAuth client is a separate reqwest client because
    /// the token exchange host is `github.com`, not the API host.
    pub fn new(
        app_id: u64,
        key: SigningKey,
        transport: NativeTransport,
        config: &DashboardConfig,
    ) -> Result<Self, NativeGatewayError> {
        let oauth_client = reqwest::Client::builder()
            .use_rustls_tls()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(DASHBOARD_HTTP_TIMEOUT)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| NativeGatewayError::Http)?;
        Ok(Self {
            app_id,
            key,
            transport,
            client_id: config.client_id().to_owned(),
            client_secret: SecretString::new(config.client_secret().to_owned()),
            oauth_client,
        })
    }

    fn api(&self) -> GitHubApi<NativeTransport, SigningKey> {
        GitHubApi::new(self.transport.clone(), self.key.clone())
    }

    async fn installation_for_repo(&self, repo: &RepoRef) -> Result<u64, GatewayError> {
        #[derive(Deserialize)]
        struct Installation {
            id: u64,
        }
        let request = ApiRequest::get(format!("/repos/{}/{}/installation", repo.owner, repo.repo))
            .map_err(|_| GatewayError::Upstream)?;
        let api = self.api();
        let auth = app_jwt(&api, self.app_id).await?;
        let response = api
            .send::<Installation>(request, &auth)
            .await
            .map_err(gateway_error)?;
        if response.body.id == 0 {
            return Err(GatewayError::Upstream);
        }
        Ok(response.body.id)
    }

    async fn exchange_identity(&self, code: &str) -> Result<UserIdentity, GatewayError> {
        #[derive(Deserialize)]
        struct User {
            id: u64,
            login: String,
        }

        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &self.client_id)
            .append_pair("client_secret", self.client_secret.expose())
            .append_pair("code", code)
            .finish();
        let response = self
            .oauth_client
            .post(OAUTH_TOKEN_URL)
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(USER_AGENT, "mergespan-native")
            .body(body)
            .send()
            .await
            .map_err(|_| GatewayError::Upstream)?;
        let access_token = oauth_access_token(response).await?;

        // The token exists only in this local scope. It is used once and
        // dropped before the identity is returned; it is never logged or
        // persisted.
        let user_response = self
            .oauth_client
            .get(USER_URL)
            .header(AUTHORIZATION, format!("Bearer {access_token}"))
            .header(ACCEPT, "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28")
            .header(USER_AGENT, "mergespan-native")
            .send()
            .await
            .map_err(|_| GatewayError::Upstream)?;
        let status = user_response.status();
        drop(access_token);
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(GatewayError::Unauthorized);
        }
        if !status.is_success() {
            return Err(GatewayError::Upstream);
        }
        if user_response
            .content_length()
            .is_some_and(|length| length > MAX_OAUTH_BODY_BYTES as u64)
        {
            return Err(GatewayError::Upstream);
        }
        let body = user_response
            .bytes()
            .await
            .map_err(|_| GatewayError::Upstream)?;
        if body.len() > MAX_OAUTH_BODY_BYTES {
            return Err(GatewayError::Upstream);
        }
        let user: User = serde_json::from_slice(&body).map_err(|_| GatewayError::Upstream)?;
        if user.id == 0 || user.login.is_empty() {
            return Err(GatewayError::Upstream);
        }
        Ok(UserIdentity {
            id: user.id,
            login: user.login,
        })
    }

    async fn discover(&self, identity: &UserIdentity) -> Result<Vec<RepoGrant>, GatewayError> {
        let api = self.api();
        discover_repositories(&api, self.app_id, identity).await
    }
}

impl GitHubGateway for NativeGateway {
    fn exchange_code<'a>(
        &'a self,
        code: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<UserIdentity, GatewayError>> + Send + 'a>> {
        Box::pin(self.exchange_identity(code))
    }

    fn list_repositories<'a>(
        &'a self,
        identity: &'a UserIdentity,
        cursor: Option<&'a str>,
        limits: RepoListLimits,
    ) -> Pin<Box<dyn Future<Output = Result<RepoPage, GatewayError>> + Send + 'a>> {
        Box::pin(async move {
            let offset = match cursor {
                Some(value) => value.parse::<usize>().map_err(|_| GatewayError::Upstream)?,
                None => 0,
            };
            let grants = self.discover(identity).await?;
            if offset > grants.len() || limits.max_grants == 0 {
                return Err(GatewayError::Upstream);
            }
            let end = offset.saturating_add(limits.max_grants).min(grants.len());
            Ok(RepoPage {
                grants: grants[offset..end].to_vec(),
                next_cursor: (end < grants.len()).then(|| end.to_string()),
            })
        })
    }

    fn grant<'a>(
        &'a self,
        identity: &'a UserIdentity,
        repo: &'a RepoRef,
    ) -> Pin<Box<dyn Future<Output = Result<RepoGrant, GatewayError>> + Send + 'a>> {
        Box::pin(async move {
            let installation_id = self.installation_for_repo(repo).await?;
            let api = self.api();
            // Scope the token to the requested repository by name, then use
            // that same token for the canonical read and the permission check.
            let token =
                installation_token(&api, self.app_id, installation_id, Some(&repo.repo)).await?;
            match resolve_grant(&api, installation_id, identity, None, repo, &token).await? {
                Some(grant) => Ok(grant),
                None => Err(GatewayError::NotFound),
            }
        })
    }

    fn setup_checks<'a>(
        &'a self,
        grant: &'a RepoGrant,
        context: &'a SetupContext,
        _now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SetupCheck>, GatewayError>> + Send + 'a>> {
        Box::pin(async move {
            let api = self.api();
            Ok(setup::remote_checks(&api, self.app_id, grant, context, now_unix()).await)
        })
    }

    fn open_pull_requests<'a>(
        &'a self,
        grant: &'a RepoGrant,
        query: &'a str,
        limit: usize,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        Vec<mergespan_engine::dashboard::gateway::OpenPull>,
                        GatewayError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            #[derive(Deserialize)]
            struct Pull {
                number: u64,
                title: String,
                #[serde(default)]
                draft: bool,
                base: Base,
                #[serde(default)]
                user: Option<User>,
            }
            #[derive(Deserialize)]
            struct Base {
                #[serde(rename = "ref")]
                base_ref: String,
            }
            #[derive(Deserialize)]
            struct User {
                login: String,
            }
            let api = self.api();
            let token = repository_token(
                &api,
                self.app_id,
                grant.installation_id,
                grant.repository_id,
            )
            .await?;
            let request = ApiRequest::get(format!(
                "/repos/{}/{}/pulls",
                grant.repo.owner, grant.repo.repo
            ))
            .map_err(|_| GatewayError::Upstream)?
            .with_query("state", "open")
            .map_err(|_| GatewayError::Upstream)?
            .with_query("per_page", "100")
            .map_err(|_| GatewayError::Upstream)?
            .with_query("sort", "created")
            .map_err(|_| GatewayError::Upstream)?
            .with_query("direction", "desc")
            .map_err(|_| GatewayError::Upstream)?;
            let response = api
                .send::<Vec<Pull>>(request, &Auth::installation_token(token.token.expose()))
                .await
                .map_err(gateway_error)?;
            let needle = query.to_ascii_lowercase();
            let mut pulls: Vec<_> = response
                .body
                .into_iter()
                .filter(|pull| pull.number != 0)
                .filter(|pull| {
                    needle.is_empty()
                        || pull.number.to_string().contains(&needle)
                        || pull.title.to_ascii_lowercase().contains(&needle)
                })
                .take(limit.clamp(1, 50))
                .map(|pull| mergespan_engine::dashboard::gateway::OpenPull {
                    number: pull.number,
                    title: pull.title,
                    author: pull.user.map(|user| user.login).unwrap_or_default(),
                    draft: pull.draft,
                    base_ref: pull.base.base_ref,
                })
                .collect();
            pulls.sort_by_key(|pull| pull.number);
            Ok(pulls)
        })
    }
}

#[derive(Deserialize)]
struct CanonicalRepository {
    id: u64,
    name: String,
    owner: CanonicalOwner,
}

#[derive(Deserialize)]
struct CanonicalOwner {
    login: String,
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mergespan_github::api::{Transport, TransportRequest, TransportResponse};
    use mergespan_github::auth::Signer;
    use mergespan_github::error::{ApiError, ApiErrorKind, SignerError, TransportError};
    use std::cell::RefCell;
    use std::collections::VecDeque;

    fn api_error(status: u16, kind: ApiErrorKind) -> GitHubError {
        GitHubError::Api(ApiError {
            status,
            kind,
            message: String::new(),
            documentation_url: None,
            retry_after_seconds: None,
            rate_limit_reset: None,
        })
    }

    fn collaborator(id: u64, permission: &str) -> CollaboratorPermissionBody {
        CollaboratorPermissionBody {
            permission: permission.into(),
            user: Some(GitHubUserRef { id }),
        }
    }

    #[derive(Default)]
    struct MockTransport {
        responses: RefCell<VecDeque<Result<TransportResponse, TransportError>>>,
        requests: RefCell<Vec<TransportRequest>>,
    }

    impl MockTransport {
        fn with_responses(responses: Vec<TransportResponse>) -> Self {
            let transport = Self::default();
            for response in responses {
                transport.responses.borrow_mut().push_back(Ok(response));
            }
            transport
        }

        fn requests(&self) -> Vec<TransportRequest> {
            self.requests.borrow().clone()
        }
    }

    impl Transport for MockTransport {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            self.requests.borrow_mut().push(request);
            self.responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err(TransportError::new("unexpected request")))
        }
    }

    #[derive(Clone, Copy)]
    struct MockSigner;

    impl Signer for MockSigner {
        async fn sign_rs256(&self, _message: &[u8]) -> Result<Vec<u8>, SignerError> {
            Ok(vec![0x5a; 256])
        }
    }

    fn test_api(responses: Vec<TransportResponse>) -> GitHubApi<MockTransport, MockSigner> {
        GitHubApi::new(MockTransport::with_responses(responses), MockSigner)
    }

    fn json_response(status: u16, value: serde_json::Value) -> TransportResponse {
        TransportResponse {
            status,
            headers: Vec::new(),
            body: serde_json::to_vec(&value).expect("test JSON"),
        }
    }

    fn minted_token(token: &str) -> TransportResponse {
        json_response(200, serde_json::json!({"token": token}))
    }

    fn request_bearer(request: &TransportRequest) -> &str {
        request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.strip_prefix("Bearer ").unwrap_or(value))
            .expect("authorization header")
    }

    fn token_body(request: &TransportRequest) -> serde_json::Value {
        serde_json::from_slice(request.body.as_deref().expect("token request body"))
            .expect("token request JSON")
    }

    #[test]
    fn only_a_true_404_is_not_found_and_credentials_or_throttles_are_upstream() {
        assert_eq!(
            gateway_error(api_error(404, ApiErrorKind::NotFound)),
            GatewayError::NotFound
        );
        for (status, kind) in [
            (401, ApiErrorKind::Unauthorized),
            (403, ApiErrorKind::Forbidden),
            (403, ApiErrorKind::RateLimited),
            (429, ApiErrorKind::RateLimited),
            (500, ApiErrorKind::Server),
        ] {
            assert_eq!(
                gateway_error(api_error(status, kind)),
                GatewayError::Upstream,
                "{status} {kind:?}"
            );
        }
    }

    #[test]
    fn collaborator_response_must_match_the_signed_numeric_id() {
        let identity = UserIdentity {
            id: 101,
            login: "renamed-user".into(),
        };
        assert_eq!(
            verified_permission(&identity, &collaborator(101, "write")),
            Ok(Permission::Write)
        );
        assert_eq!(
            verified_permission(&identity, &collaborator(202, "write")),
            Err(GatewayError::NotFound),
            "a recycled login is not the signed account"
        );
        assert_eq!(
            verified_permission(&identity, &collaborator(101, "none")),
            Err(GatewayError::NotFound)
        );
        assert_eq!(
            verified_permission(
                &UserIdentity {
                    id: 0,
                    login: "invalid".into(),
                },
                &collaborator(0, "admin"),
            ),
            Err(GatewayError::NotFound)
        );
    }

    #[test]
    fn collaborator_without_a_user_is_not_found_and_skipped_in_discovery() {
        let identity = UserIdentity {
            id: 101,
            login: "user".into(),
        };
        for body in [
            r#"{"permission":"none","role_name":"none","user":null}"#,
            r#"{"permission":"write","user":null}"#,
            r#"{"permission":"write"}"#,
        ] {
            let permission = serde_json::from_str::<CollaboratorPermissionBody>(body)
                .map_err(|_| GatewayError::Upstream)
                .and_then(|body| verified_permission(&identity, &body));
            assert_eq!(permission, Err(GatewayError::NotFound));
            assert_eq!(
                discovered_grant(101, 11, 42, RepoRef::new("acme", "demo"), permission,),
                Ok(None)
            );
        }
    }

    #[test]
    fn discovery_skips_only_invisible_repos_and_propagates_upstream_failures() {
        let repo = RepoRef::new("acme", "demo");
        assert_eq!(
            discovered_grant(101, 11, 42, repo.clone(), Ok(Permission::Read)),
            Ok(Some(RepoGrant {
                user_id: 101,
                installation_id: 11,
                repository_id: 42,
                repo: repo.clone(),
                permission: Permission::Read
            }))
        );
        assert_eq!(
            discovered_grant(101, 11, 42, repo.clone(), Err(GatewayError::NotFound),),
            Ok(None)
        );
        let error = gateway_error(api_error(500, ApiErrorKind::Server));
        assert_eq!(
            discovered_grant(101, 11, 42, repo, Err(error)),
            Err(GatewayError::Upstream)
        );
    }

    #[tokio::test]
    async fn discovery_uses_the_list_token_only_for_listing() {
        let api = test_api(vec![
            // App JWT: installed installations.
            json_response(200, serde_json::json!([{"id": 11}])),
            // Installation-wide token for the repository list.
            minted_token("installation-wide-token"),
            json_response(
                200,
                serde_json::json!({
                    "repositories": [{
                        "id": 42,
                        "name": "demo",
                        "owner": {"login": "acme"}
                    }]
                }),
            ),
            // Scoped token for the listed numeric id.
            minted_token("scoped-repository-token"),
            json_response(
                200,
                serde_json::json!({
                    "id": 42,
                    "name": "demo",
                    "owner": {"login": "acme"}
                }),
            ),
            json_response(
                200,
                serde_json::json!({
                    "permission": "read",
                    "user": {"id": 101}
                }),
            ),
        ]);
        let identity = UserIdentity {
            id: 101,
            login: "alice".into(),
        };
        let grants = discover_repositories(&api, 42, &identity).await.unwrap();
        assert_eq!(
            grants,
            vec![RepoGrant {
                user_id: 101,
                installation_id: 11,
                repository_id: 42,
                repo: RepoRef::new("acme", "demo"),
                permission: Permission::Read,
            }]
        );

        let requests = api.transport().requests();
        assert_eq!(requests.len(), 6);
        assert_eq!(
            token_body(&requests[3]),
            serde_json::json!({"repository_ids": [42]}),
            "the candidate token is scoped by the listed id"
        );
        assert_eq!(
            request_bearer(&requests[2]),
            "installation-wide-token",
            "the list page uses the installation token"
        );
        for request in &requests[4..] {
            assert_eq!(
                request_bearer(request),
                "scoped-repository-token",
                "the canonical read and permission check use only the scoped token"
            );
        }
    }

    #[tokio::test]
    async fn discovery_resolves_a_listed_id_only_with_its_own_scoped_token() {
        let api = test_api(vec![
            minted_token("scoped-repository-token"),
            json_response(
                200,
                serde_json::json!({
                    "id": 42,
                    "name": "demo",
                    "owner": {"login": "acme"}
                }),
            ),
            json_response(
                200,
                serde_json::json!({
                    "permission": "write",
                    "user": {"id": 101}
                }),
            ),
        ]);
        let identity = UserIdentity {
            id: 101,
            login: "alice".into(),
        };
        let requested = RepoRef::new("acme", "demo");
        let token = repository_token(&api, 42, 11, 42).await.unwrap();
        let grant = resolve_grant(&api, 11, &identity, Some(42), &requested, &token)
            .await
            .unwrap();
        assert_eq!(
            grant,
            Some(RepoGrant {
                user_id: 101,
                installation_id: 11,
                repository_id: 42,
                repo: requested.clone(),
                permission: Permission::Write,
            })
        );

        let requests = api.transport().requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[0].url,
            "https://api.github.com/app/installations/11/access_tokens"
        );
        assert_eq!(
            token_body(&requests[0]),
            serde_json::json!({"repository_ids": [42]}),
            "the token is scoped by the listed numeric id, not the installation"
        );
        // The canonical read and the permission check use exactly the scoped
        // token; the installation-wide token is never reused here.
        for request in &requests[1..] {
            assert_eq!(request_bearer(request), "scoped-repository-token");
        }
        assert_eq!(requests[1].url, "https://api.github.com/repos/acme/demo");
        assert_eq!(
            requests[2].url,
            "https://api.github.com/repos/acme/demo/collaborators/alice/permission"
        );
    }

    #[tokio::test]
    async fn a_listed_id_with_a_different_canonical_id_or_slug_is_not_granted() {
        let identity = UserIdentity {
            id: 101,
            login: "alice".into(),
        };
        let requested = RepoRef::new("acme", "demo");

        // The name now resolves to a different numeric repository.
        let api = test_api(vec![
            minted_token("scoped-repository-token"),
            json_response(
                200,
                serde_json::json!({
                    "id": 43,
                    "name": "demo",
                    "owner": {"login": "acme"}
                }),
            ),
        ]);
        let token = repository_token(&api, 42, 11, 42).await.unwrap();
        assert_eq!(
            resolve_grant(&api, 11, &identity, Some(42), &requested, &token)
                .await
                .unwrap(),
            None
        );
        assert_eq!(api.transport().requests().len(), 2, "no permission read");

        // GitHub's canonical slug differs from the listed name.
        let api = test_api(vec![
            minted_token("scoped-repository-token"),
            json_response(
                200,
                serde_json::json!({
                    "id": 42,
                    "name": "renamed",
                    "owner": {"login": "acme"}
                }),
            ),
        ]);
        let token = repository_token(&api, 42, 11, 42).await.unwrap();
        assert_eq!(
            resolve_grant(&api, 11, &identity, Some(42), &requested, &token)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn only_true_inaccessible_candidates_are_ignored() {
        let identity = UserIdentity {
            id: 101,
            login: "alice".into(),
        };
        let requested = RepoRef::new("acme", "demo");

        // The scoped token for the listed id is gone.
        let api = test_api(vec![json_response(
            404,
            serde_json::json!({"message": "Not Found"}),
        )]);
        assert_eq!(
            repository_token(&api, 42, 11, 42).await.unwrap_err(),
            GatewayError::NotFound
        );
        assert_eq!(
            repository_token(&api, 42, 11, 0).await.unwrap_err(),
            GatewayError::NotFound,
            "a zero id is never minted"
        );

        // The canonical read says the repository is not visible.
        let api = test_api(vec![
            minted_token("scoped-repository-token"),
            json_response(404, serde_json::json!({"message": "Not Found"})),
        ]);
        let token = repository_token(&api, 42, 11, 42).await.unwrap();
        assert_eq!(
            resolve_grant(&api, 11, &identity, Some(42), &requested, &token)
                .await
                .unwrap(),
            None
        );

        // A 403 or 5xx from the same scoped read must abort, never be skipped.
        for status in [403, 500] {
            let api = test_api(vec![
                minted_token("scoped-repository-token"),
                json_response(
                    200,
                    serde_json::json!({
                        "id": 42,
                        "name": "demo",
                        "owner": {"login": "acme"}
                    }),
                ),
                json_response(status, serde_json::json!({"message": "failure"})),
            ]);
            let token = repository_token(&api, 42, 11, 42).await.unwrap();
            assert_eq!(
                resolve_grant(&api, 11, &identity, Some(42), &requested, &token)
                    .await
                    .unwrap_err(),
                GatewayError::Upstream,
                "status {status} must not be treated as an invisible repository"
            );
        }
    }

    async fn token_response(status: u16, body: &'static str) -> Result<String, GatewayError> {
        let response = axum::http::Response::builder()
            .status(status)
            .body(body)
            .unwrap();
        oauth_access_token(response.into()).await
    }

    const GITHUB_BAD_CODE: &str = r#"{"error":"bad_verification_code"}"#;

    #[tokio::test]
    async fn oauth_accepts_a_token_or_recognizes_a_rejected_grant() {
        assert_eq!(
            token_response(200, r#"{"access_token":"test-token"}"#).await,
            Ok("test-token".into())
        );
        for (status, body) in [
            (200, GITHUB_BAD_CODE),
            (400, r#"{"error":"invalid_grant"}"#),
            (401, GITHUB_BAD_CODE),
        ] {
            assert_eq!(
                token_response(status, body).await,
                Err(GatewayError::Unauthorized),
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn oauth_client_errors_and_unexpected_responses_are_upstream_not_401() {
        for (status, body) in [
            (200, r#"{"error":"incorrect_client_credentials"}"#),
            (401, r#"{"error":"incorrect_client_credentials"}"#),
            (401, r#"{"error":"invalid_client"}"#),
            (400, r#"{"error":"redirect_uri_mismatch"}"#),
            (200, r#"{"error":"unknown_error"}"#),
            (200, r#"[null,"bad_verification_code"]"#),
            (
                200,
                r#"{"access_token":"test-token","error":"bad_verification_code"}"#,
            ),
            (400, ""),
            (401, "malformed"),
            (302, GITHUB_BAD_CODE),
            (429, GITHUB_BAD_CODE),
            (500, GITHUB_BAD_CODE),
            (503, r#"{"error":"temporarily_unavailable"}"#),
        ] {
            assert_eq!(
                token_response(status, body).await,
                Err(GatewayError::Upstream),
                "{status}"
            );
        }
    }
}
