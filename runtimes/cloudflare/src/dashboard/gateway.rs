// SPDX-License-Identifier: AGPL-3.0-only
//! GitHub boundary for the Cloudflare dashboard.
//!
//! The engine never talks HTTP. This adapter performs the real calls with the
//! existing GitHub App signer and bounded Workers transport:
//!
//! * OAuth code exchange against `github.com`, then one `/user` read using the
//!   bearer token. The token is dropped before the identity is returned and is
//!   never logged or stored.
//! * Repository discovery through App installations. Every page is bounded by
//!   the call budget supplied by the dashboard service; denied candidates and
//!   grant-free pages consume the same budget and return a continuation cursor
//!   instead of silently truncating.
//! * One coherent grant per repository: installation id, exact numeric
//!   repository id, canonical owner/repo and the collaborator permission. The
//!   numeric repository id is relayed to the Durable Object; there is no
//!   separate slug -> numeric-id cache.
//!
//! The App needs only its mandatory Metadata repository permission (read) for
//! the collaborator-permission endpoint; no Administration permission is used.
//! `GET /user` with a GitHub App user token requires no additional permission.
//!
//! Every endpoint is fixed to its host and redirects are refused. OAuth
//! throttling, GitHub 403/401 upstream failures and 5xx responses are
//! [`GatewayError::Upstream`]; only a rejected grant is
//! [`GatewayError::Unauthorized`]; only a 404 (and only for direct lookups) is
//! [`GatewayError::NotFound`]. Inaccessible discovery resources are skipped.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use mergespan_engine::dashboard::{
    gateway::{
        GatewayError, GitHubGateway, RepoGrant, RepoListLimits, RepoPage, RepoRef, UserIdentity,
    },
    setup::{self, SetupCheck, SetupContext},
    DashboardConfig, Permission, MAX_REPOSITORY_CURSOR_STATE_BYTES,
};
use mergespan_github::api::{
    ApiRequest, GitHubApi, Method, Transport, TransportRequest, TransportResponse,
};
use mergespan_github::auth::{Auth, SecretString};
use mergespan_github::error::{Error as GitHubError, TransportError};
use mergespan_github::model::{CreateInstallationTokenRequest, InstallationToken};
use serde::Deserialize;
use url::form_urlencoded;

use crate::crypto::RsaSigner;
use crate::dashboard::classify::{
    self, valid_login, valid_segment, CallBudget, DiscoveryCursor, GithubFailure,
};
use crate::dashboard::config::DashboardSettings;
use crate::dashboard::local;
use crate::http::{github_once, FetchClient, FetchPolicy, HttpError, HttpMethod, HttpRequest};
use crate::owners::AllowedOwners;

/// Maximum OAuth/client JSON body.
const MAX_OAUTH_BODY_BYTES: usize = 64 * 1024;
/// Maximum accepted OAuth code length.
const MAX_CODE_BYTES: usize = 512;
/// GitHub's maximum page size for installations and repositories.
const GITHUB_PER_PAGE: u32 = 100;
/// Fixed GitHub endpoints. No caller-supplied host reaches the transport.
const OAUTH_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const USER_URL: &str = "https://api.github.com/user";
const USER_AGENT: &str = "mergespan-cloudflare";

type Api = GitHubApi<DashboardTransport, RsaSigner>;

/// Workers fetch transport for the shared GitHub client.
///
/// `github_once` fixes the host to `api.github.com`, refuses redirect
/// following and bounds the response body. The client still checks redirects
/// because a 3xx response is returned unchanged.
#[derive(Clone, Copy, Debug, Default)]
struct DashboardTransport;

impl Transport for DashboardTransport {
    async fn send(&self, request: TransportRequest) -> Result<TransportResponse, TransportError> {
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
            .map_err(|_| TransportError::new("dashboard GitHub transport failed"))?;
        Ok(TransportResponse {
            status: response.status,
            headers: response.headers,
            body: response.body,
        })
    }
}

fn page_response(
    cursor: &DiscoveryCursor,
    grants: Vec<RepoGrant>,
    complete: bool,
) -> Result<RepoPage, GatewayError> {
    let next_cursor = if complete {
        None
    } else {
        let state = serde_json::to_string(cursor).map_err(|_| GatewayError::Upstream)?;
        // Keep the continuation within the engine's shared adapter-state
        // bound; the signed cursor then stays below the service's inbound
        // limit. Fail explicitly rather than emit a broken Link.
        if state.len() > MAX_REPOSITORY_CURSOR_STATE_BYTES {
            return Err(GatewayError::Upstream);
        }
        Some(state)
    };
    Ok(RepoPage {
        grants,
        next_cursor,
    })
}

/// A repository from `/installation/repositories` or `/repos/{owner}/{repo}`.
#[derive(Clone, Deserialize)]
struct Repository {
    id: u64,
    name: String,
    owner: Owner,
}

#[derive(Clone, Deserialize)]
struct Owner {
    login: String,
}

impl Repository {
    fn repo_ref(&self) -> Option<RepoRef> {
        if self.id == 0 || !valid_segment(&self.owner.login) || !valid_segment(&self.name) {
            return None;
        }
        Some(RepoRef::new(self.owner.login.clone(), self.name.clone()))
    }
}

/// Cloudflare implementation of the dashboard's GitHub boundary.
#[derive(Clone)]
pub struct CloudflareGateway {
    app_id: u64,
    private_key_pem: String,
    client_id: String,
    client_secret: SecretString,
    callback_url: String,
    allowed_owners: AllowedOwners,
    oauth: FetchClient,
}

impl fmt::Debug for CloudflareGateway {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CloudflareGateway")
            .field("app_id", &self.app_id)
            .field("client_id", &self.client_id)
            .field("callback_url", &self.callback_url)
            .field("client_secret", &"***")
            .field("private_key_pem", &"***")
            .finish_non_exhaustive()
    }
}

impl CloudflareGateway {
    /// Build the gateway from validated dashboard settings.
    pub fn new(settings: &DashboardSettings) -> Self {
        Self::from_parts(
            settings.app_id(),
            settings.private_key_pem(),
            settings.config(),
            settings.allowed_owners().clone(),
        )
    }

    /// Build the gateway from its individual values. The configuration must
    /// already be validated; callers normally use [`Self::new`].
    pub fn from_parts(
        app_id: u64,
        private_key_pem: &str,
        config: &DashboardConfig,
        allowed_owners: AllowedOwners,
    ) -> Self {
        Self {
            app_id,
            private_key_pem: private_key_pem.to_owned(),
            client_id: config.client_id().to_owned(),
            client_secret: SecretString::new(config.client_secret().to_owned()),
            callback_url: config.callback_url(),
            allowed_owners,
            oauth: FetchClient::new(FetchPolicy {
                max_redirects: 0,
                max_response_bytes: MAX_OAUTH_BODY_BYTES,
            }),
        }
    }

    /// Exchange an OAuth authorization code for a verified identity.
    ///
    /// The access token exists only in this function and is dropped before the
    /// identity is returned.
    pub async fn exchange_code(&self, code: &str) -> Result<UserIdentity, GatewayError> {
        if code.is_empty()
            || code.len() > MAX_CODE_BYTES
            || code.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err(GatewayError::Unauthorized);
        }

        #[derive(Deserialize)]
        struct TokenResponse {
            #[serde(default)]
            access_token: Option<String>,
            #[serde(default)]
            error: Option<String>,
        }
        #[derive(Deserialize)]
        struct User {
            id: u64,
            login: String,
        }

        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &self.client_id)
            .append_pair("client_secret", self.client_secret.expose())
            .append_pair("code", code)
            .append_pair("redirect_uri", &self.callback_url)
            .finish();
        let request = HttpRequest {
            method: HttpMethod::Post,
            url: OAUTH_TOKEN_URL.to_owned(),
            headers: vec![
                ("accept".into(), "application/json".into()),
                (
                    "content-type".into(),
                    "application/x-www-form-urlencoded".into(),
                ),
                ("user-agent".into(), USER_AGENT.into()),
            ],
            body: Some(body.into_bytes()),
        };
        let response = self.oauth.send(request).await.map_err(oauth_transport)?;
        if !(200..300).contains(&response.status) {
            return Err(classify::oauth_exchange_status(response.status));
        }
        let token: TokenResponse =
            serde_json::from_slice(&response.body).map_err(|_| GatewayError::Upstream)?;
        let access_token = match (token.access_token, token.error.as_deref()) {
            (Some(token), None) if !token.is_empty() => token,
            (None, Some(error)) => return Err(classify::oauth_error_code(error)),
            // Ambiguous responses and empty tokens are never accepted.
            _ => return Err(GatewayError::Upstream),
        };

        let request = HttpRequest::get(USER_URL)
            .with_header("authorization", format!("Bearer {access_token}"))
            .with_header("accept", "application/vnd.github+json")
            .with_header("x-github-api-version", "2022-11-28")
            .with_header("user-agent", USER_AGENT);
        let response = self.oauth.send(request).await.map_err(user_transport)?;
        // The token is not needed after this request. Drop it before parsing
        // the identity so it cannot survive in locals longer than necessary.
        drop(access_token);
        if !(200..300).contains(&response.status) {
            return Err(GatewayError::Upstream);
        }
        let user: User =
            serde_json::from_slice(&response.body).map_err(|_| GatewayError::Upstream)?;
        if user.id == 0 || !valid_login(&user.login) {
            return Err(GatewayError::Upstream);
        }
        Ok(UserIdentity {
            id: user.id,
            login: user.login,
        })
    }

    /// Enumerate one budgeted page of repositories.
    async fn discover(
        &self,
        user: &UserIdentity,
        cursor: Option<&str>,
        limits: RepoListLimits,
    ) -> Result<RepoPage, GatewayError> {
        if !valid_login(&user.login) {
            return Err(GatewayError::Unauthorized);
        }
        let mut state = match cursor {
            Some(value) => serde_json::from_str::<DiscoveryCursor>(value)
                .map_err(|_| GatewayError::Upstream)?,
            None => DiscoveryCursor::default(),
        };
        let mut budget = CallBudget::new(limits.max_calls);
        let mut grants = Vec::new();
        let complete = self
            .walk_installations(user, &mut state, &mut budget, limits, &mut grants)
            .await?;
        if complete {
            Ok(RepoPage {
                grants,
                next_cursor: None,
            })
        } else {
            page_response(&state, grants, false)
        }
    }

    /// Walk installations and repositories until either all work is done or
    /// the call budget is exhausted. Returns `true` only when the traversal is
    /// complete.
    async fn walk_installations(
        &self,
        user: &UserIdentity,
        state: &mut DiscoveryCursor,
        budget: &mut CallBudget,
        limits: RepoListLimits,
        grants: &mut Vec<RepoGrant>,
    ) -> Result<bool, GatewayError> {
        let api = self.api().await?;
        let app_auth = self.app_auth(&api).await?;

        while !state.installations_done {
            if !budget.take() {
                return Ok(false);
            }
            let mut request =
                ApiRequest::get("/app/installations").map_err(|_| GatewayError::Upstream)?;
            request
                .set_query_param("per_page", GITHUB_PER_PAGE.to_string())
                .map_err(|_| GatewayError::Upstream)?;
            request
                .set_page(state.installations_page)
                .map_err(|_| GatewayError::Upstream)?;
            let response = api
                .send::<Vec<Installation>>(request, &app_auth)
                .await
                .map_err(failure("app_installations"))?;
            for installation in response.body {
                // An account this deployment does not serve is skipped before
                // it can spend the call budget.
                if installation.id != 0
                    && self.allowed_owners.allows(installation.owner())
                    && !state.installations.contains(&installation.id)
                {
                    state.installations.push(installation.id);
                }
            }
            match response.page.next {
                Some(next) => state.installations_page = next,
                None => state.installations_done = true,
            }
        }

        while state.installation < state.installations.len() {
            if grants.len() >= limits.max_grants {
                return Ok(false);
            }
            // A repository page needs one installation-token mint and one
            // repository-list call before any candidate can be checked.
            if budget.remaining() < 2 {
                return Ok(false);
            }
            let installation_id = state.installations[state.installation];
            budget.take();
            let token = match self.installation_token(&api, installation_id, None).await {
                Ok(token) => token,
                Err(GatewayError::NotFound) => {
                    state.advance_installation();
                    continue;
                }
                Err(error) => return Err(error),
            };

            budget.take();
            let mut request = ApiRequest::get("/installation/repositories")
                .map_err(|_| GatewayError::Upstream)?;
            request
                .set_query_param("per_page", GITHUB_PER_PAGE.to_string())
                .map_err(|_| GatewayError::Upstream)?;
            request
                .set_page(state.repositories_page)
                .map_err(|_| GatewayError::Upstream)?;
            let response = match api
                .send::<RepositoriesPage>(request, &Auth::installation_token(token.token.expose()))
                .await
            {
                Ok(response) => response,
                Err(error) if classify::discovery_skippable(github_failure(&error)) => {
                    state.advance_installation();
                    continue;
                }
                Err(error) => return Err(failure("installation_repositories")(error)),
            };

            while state.repository_offset < response.body.repositories.len() {
                if grants.len() >= limits.max_grants {
                    return Ok(false);
                }
                // A candidate costs one scoped token mint, one canonical
                // repository read and one collaborator-permission read.
                // Denied candidates consume the same calls.
                if budget.remaining() < 3 {
                    return Ok(false);
                }
                let repository = &response.body.repositories[state.repository_offset];
                let Some(listed) = repository.repo_ref() else {
                    state.repository_offset += 1;
                    continue;
                };

                budget.take();
                let repo_token = match self
                    .repository_token(&api, installation_id, repository.id)
                    .await
                {
                    Ok(token) => token,
                    Err(GatewayError::NotFound) => {
                        state.repository_offset += 1;
                        continue;
                    }
                    Err(error) => return Err(error),
                };

                budget.take();
                let canonical = match self.canonical_repository(&api, &repo_token, &listed).await {
                    Ok(repository) => repository,
                    Err(GatewayError::NotFound) => {
                        state.repository_offset += 1;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if canonical.id != repository.id {
                    state.repository_offset += 1;
                    continue;
                }
                let Some(canonical_ref) = canonical.repo_ref() else {
                    state.repository_offset += 1;
                    continue;
                };
                if canonical_ref.cache_key() != listed.cache_key() {
                    state.repository_offset += 1;
                    continue;
                }

                budget.take();
                match self
                    .collaborator_permission(&api, &repo_token, user, &canonical_ref)
                    .await
                {
                    Ok(permission) => {
                        grants.push(RepoGrant {
                            user_id: user.id,
                            installation_id,
                            repository_id: canonical.id,
                            repo: canonical_ref,
                            permission,
                        });
                    }
                    Err(GatewayError::NotFound) => {}
                    Err(error) => return Err(error),
                }
                state.repository_offset += 1;
            }

            if response.page.next.is_some() {
                state.next_repositories_page();
            } else {
                state.advance_installation();
            }
        }
        Ok(true)
    }

    /// Resolve one coherent grant for a direct repository request.
    async fn resolve_grant(
        &self,
        user: &UserIdentity,
        repo: &RepoRef,
    ) -> Result<RepoGrant, GatewayError> {
        if !valid_login(&user.login) {
            return Err(GatewayError::Unauthorized);
        }
        if !valid_segment(&repo.owner) || !valid_segment(&repo.repo) {
            return Err(GatewayError::NotFound);
        }
        // Every repository request passes here before its Durable Object, so
        // the console cannot create a queue for an account that is not served.
        if !self.allowed_owners.allows(&repo.owner) {
            return Err(GatewayError::NotFound);
        }
        let api = self.api().await?;
        let app_auth = self.app_auth(&api).await?;
        let installation_id = self.installation_for_repo(&api, &app_auth, repo).await?;
        // Mint a token scoped to this repository by name. The canonical read
        // below uses the same token and fails closed on a rename redirect or a
        // different numeric repository.
        let token = self
            .installation_token(&api, installation_id, Some(&repo.repo))
            .await?;
        let canonical = self.canonical_repository(&api, &token, repo).await?;
        if canonical.id == 0 {
            return Err(GatewayError::Upstream);
        }
        let Some(canonical_ref) = canonical.repo_ref() else {
            return Err(GatewayError::NotFound);
        };
        if canonical_ref.cache_key() != repo.cache_key() {
            return Err(GatewayError::NotFound);
        }
        let permission = self
            .collaborator_permission(&api, &token, user, &canonical_ref)
            .await?;
        Ok(RepoGrant {
            user_id: user.id,
            installation_id,
            repository_id: canonical.id,
            repo: canonical_ref,
            permission,
        })
    }

    async fn installation_for_repo(
        &self,
        api: &Api,
        auth: &Auth,
        repo: &RepoRef,
    ) -> Result<u64, GatewayError> {
        #[derive(Deserialize)]
        struct Installation {
            id: u64,
        }
        let request = ApiRequest::get(format!("/repos/{}/{}/installation", repo.owner, repo.repo))
            .map_err(|_| GatewayError::NotFound)?;
        let installation = api
            .send::<Installation>(request, auth)
            .await
            .map_err(failure("repo_installation"))?
            .body
            .id;
        if installation == 0 {
            return Err(GatewayError::Upstream);
        }
        Ok(installation)
    }

    async fn setup_checks(
        &self,
        grant: &RepoGrant,
        context: &SetupContext,
    ) -> Result<Vec<SetupCheck>, GatewayError> {
        let api = self.api().await?;
        let now = now_unix()?;
        Ok(setup::remote_checks(&api, self.app_id, grant, context, now).await)
    }

    async fn api(&self) -> Result<Api, GatewayError> {
        let signer = RsaSigner::from_github_pem(&self.private_key_pem)
            .await
            .map_err(|_| {
                log_failure("app_signer", None);
                GatewayError::Upstream
            })?;
        Ok(GitHubApi::new(DashboardTransport, signer))
    }

    async fn app_auth(&self, api: &Api) -> Result<Auth, GatewayError> {
        let jwt = api
            .create_app_jwt(self.app_id, now_unix()?)
            .await
            .map_err(|_| {
                log_failure("app_jwt", None);
                GatewayError::Upstream
            })?;
        Ok(Auth::app_jwt(jwt))
    }

    /// Mint an installation token. When `repository` is set it is scoped to
    /// that repository by name; [`Self::repository_token`] scopes by exact id.
    async fn installation_token(
        &self,
        api: &Api,
        installation_id: u64,
        repository: Option<&str>,
    ) -> Result<InstallationToken, GatewayError> {
        let request = CreateInstallationTokenRequest {
            repositories: repository.map(|name| vec![name.to_owned()]),
            repository_ids: None,
            permissions: None,
        };
        api.create_installation_token(self.app_id, installation_id, &request, now_unix()?)
            .await
            .map_err(failure("installation_token"))
    }

    /// Mint a per-repository token from an exact numeric id returned by the
    /// installation's repository list.
    async fn repository_token(
        &self,
        api: &Api,
        installation_id: u64,
        repository_id: u64,
    ) -> Result<InstallationToken, GatewayError> {
        if repository_id == 0 {
            return Err(GatewayError::NotFound);
        }
        let request = CreateInstallationTokenRequest {
            repositories: None,
            repository_ids: Some(vec![repository_id]),
            permissions: None,
        };
        api.create_installation_token(self.app_id, installation_id, &request, now_unix()?)
            .await
            .map_err(failure("repository_token"))
    }

    /// Read the canonical owner/repo with a repository-scoped token.
    async fn canonical_repository(
        &self,
        api: &Api,
        token: &InstallationToken,
        repo: &RepoRef,
    ) -> Result<Repository, GatewayError> {
        let request = ApiRequest::get(format!("/repos/{}/{}", repo.owner, repo.repo))
            .map_err(|_| GatewayError::NotFound)?;
        let response = api
            .send::<Repository>(request, &Auth::installation_token(token.token.expose()))
            .await
            .map_err(failure("canonical_repository"))?;
        if response.body.id == 0 {
            return Err(GatewayError::Upstream);
        }
        Ok(response.body)
    }

    async fn open_pulls(
        &self,
        grant: &RepoGrant,
        query: &str,
        limit: usize,
    ) -> Result<Vec<mergespan_engine::dashboard::gateway::OpenPull>, GatewayError> {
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
        let api = self.api().await?;
        let token = self
            .repository_token(&api, grant.installation_id, grant.repository_id)
            .await?;
        let mut request = ApiRequest::get(format!(
            "/repos/{}/{}/pulls",
            grant.repo.owner, grant.repo.repo
        ))
        .map_err(|_| GatewayError::Upstream)?;
        for (name, value) in [
            ("state", "open"),
            ("per_page", "100"),
            ("sort", "created"),
            ("direction", "desc"),
        ] {
            request
                .set_query_param(name, value.to_owned())
                .map_err(|_| GatewayError::Upstream)?;
        }
        let response = api
            .send::<Vec<Pull>>(request, &Auth::installation_token(token.token.expose()))
            .await
            .map_err(failure("open_pull_requests"))?;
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
    }

    async fn collaborator_permission(
        &self,
        api: &Api,
        token: &InstallationToken,
        user: &UserIdentity,
        repo: &RepoRef,
    ) -> Result<Permission, GatewayError> {
        #[derive(Deserialize)]
        struct PermissionBody {
            permission: String,
            user: Option<Collaborator>,
        }
        #[derive(Deserialize)]
        struct Collaborator {
            id: u64,
        }

        let request = ApiRequest::get(format!(
            "/repos/{}/{}/collaborators/{}/permission",
            repo.owner, repo.repo, user.login
        ))
        .map_err(|_| GatewayError::NotFound)?;
        let response = api
            .send::<PermissionBody>(request, &Auth::installation_token(token.token.expose()))
            .await
            .map_err(failure("collaborator_permission"))?
            .body;
        // The response's `user` is nullable. A missing, zero or mismatched
        // numeric id means the login no longer resolves to the signed-in
        // account.
        let collaborator_id = response.user.as_ref().map(|user| user.id);
        if user.id == 0 || collaborator_id != Some(user.id) {
            return Err(GatewayError::NotFound);
        }
        Permission::from_github(&response.permission).ok_or(GatewayError::NotFound)
    }
}

#[derive(Deserialize)]
struct Installation {
    id: u64,
    #[serde(default)]
    account: Option<InstallationAccount>,
}

#[derive(Deserialize)]
struct InstallationAccount {
    #[serde(default)]
    login: String,
}

impl Installation {
    /// Login of the account the App is installed on. Empty when GitHub gives
    /// none, which a limited deployment does not serve.
    fn owner(&self) -> &str {
        self.account
            .as_ref()
            .map_or("", |account| account.login.as_str())
    }
}

#[derive(Deserialize)]
struct RepositoriesPage {
    repositories: Vec<Repository>,
}

impl GitHubGateway for CloudflareGateway {
    fn exchange_code<'a>(
        &'a self,
        code: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<UserIdentity, GatewayError>> + Send + 'a>> {
        // Cloning the small gateway lets the `!Send` WebCrypto/fetch future run
        // on the local executor without borrowing the trait's `self` lifetime.
        let gateway = self.clone();
        let code = code.to_owned();
        Box::pin(local::spawn(
            async move { gateway.exchange_code(&code).await },
        ))
    }

    fn list_repositories<'a>(
        &'a self,
        identity: &'a UserIdentity,
        cursor: Option<&'a str>,
        limits: RepoListLimits,
    ) -> Pin<Box<dyn Future<Output = Result<RepoPage, GatewayError>> + Send + 'a>> {
        let gateway = self.clone();
        let identity = identity.clone();
        let cursor = cursor.map(str::to_owned);
        Box::pin(local::spawn(async move {
            gateway.discover(&identity, cursor.as_deref(), limits).await
        }))
    }

    fn grant<'a>(
        &'a self,
        identity: &'a UserIdentity,
        repo: &'a RepoRef,
    ) -> Pin<Box<dyn Future<Output = Result<RepoGrant, GatewayError>> + Send + 'a>> {
        let gateway = self.clone();
        let identity = identity.clone();
        let repo = repo.clone();
        Box::pin(local::spawn(async move {
            gateway.resolve_grant(&identity, &repo).await
        }))
    }

    fn setup_checks<'a>(
        &'a self,
        grant: &'a RepoGrant,
        context: &'a SetupContext,
        _now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SetupCheck>, GatewayError>> + Send + 'a>> {
        let gateway = self.clone();
        let grant = grant.clone();
        let context = context.clone();
        Box::pin(local::spawn(async move {
            gateway.setup_checks(&grant, &context).await
        }))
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
        let gateway = self.clone();
        let grant = grant.clone();
        let query = query.to_owned();
        Box::pin(local::spawn(async move {
            gateway.open_pulls(&grant, &query, limit).await
        }))
    }
}

fn github_failure(error: &GitHubError) -> GithubFailure {
    GithubFailure::new(error.status())
}

/// Classify a GitHub REST failure and log which dashboard step failed.
///
/// Only the fixed step name and the HTTP status are logged: never a token,
/// URL, header, login or body.
fn failure(step: &'static str) -> impl Fn(GitHubError) -> GatewayError {
    move |error| {
        let failure = github_failure(&error);
        log_failure(step, failure.status);
        classify::direct_failure(failure)
    }
}

fn log_failure(step: &'static str, status: Option<u16>) {
    let status = status.map_or_else(|| "null".to_owned(), |status| status.to_string());
    worker::console_log!(
        r#"{{"event":"dashboard_github_failure","step":"{step}","status":{status}}}"#
    );
}

fn oauth_transport(error: HttpError) -> GatewayError {
    match error {
        HttpError::Status {
            status: 400 | 401,
            body,
        } => {
            // GitHub can return a grant error with a 400/401 status. Parse the
            // bounded body; malformed bodies stay upstream, never a 401 guess.
            #[derive(Deserialize)]
            struct ErrorBody {
                #[serde(default)]
                error: Option<String>,
            }
            match serde_json::from_str::<ErrorBody>(&body) {
                Ok(body) => body
                    .error
                    .as_deref()
                    .map_or(GatewayError::Upstream, classify::oauth_error_code),
                Err(_) => GatewayError::Upstream,
            }
        }
        HttpError::Status { status, .. } => classify::oauth_exchange_status(status),
        _ => GatewayError::Upstream,
    }
}

fn user_transport(error: HttpError) -> GatewayError {
    match error {
        // Only a rejected user token proves the login failed. Throttling,
        // forbidden upstream auth and 5xx stay upstream.
        HttpError::Status { status: 401, .. } => GatewayError::Unauthorized,
        _ => GatewayError::Upstream,
    }
}

fn now_unix() -> Result<u64, GatewayError> {
    // `std::time` has no clock on wasm32-unknown-unknown; use the same
    // `Date.now()` source and range check as the runtime clock. A bad clock
    // must fail the request instead of signing a JWT with an unusable time.
    let now_ms = js_sys::Date::now();
    if !(0.0..=8_640_000_000_000_000.0).contains(&now_ms) {
        return Err(GatewayError::Upstream);
    }
    Ok((now_ms / 1000.0) as u64)
}
