//! HTTP transport boundary, REST request construction, and the generic GitHub
//! client.
//!
//! The client only talks to `https://api.github.com`. Requests carry a path and
//! validated query parameters; a URL can never be supplied by the caller. The
//! [`Transport`] implementation must not follow redirects and must not put
//! request headers into its errors. The client refuses any 3xx response unless
//! an endpoint explicitly opts into bounded redirects that stay on this fixed
//! origin and documented route shape.

use std::fmt;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::auth::{Auth, Signer, create_app_jwt};
use crate::endpoints;
use crate::error::{
    ApiError, ApiErrorKind, Error, TransportError, sanitize_message, sanitize_message_with_secret,
};
use crate::model::{
    BranchRule, CheckRun, CheckRunIdentity, CheckRunQuery, CheckRunsAll, CheckRunsPage,
    CommitComparison, CreateInstallationTokenRequest, FileContent, GITHUB_ACTIONS_APP_ID,
    GitCommit, GitTree, InstallationToken, InstallationTokenPresence, MergeBranchRequest,
    MergeCommitResponse, MergeOutcome, MergePullRequest, MergePullResult, PullRequest,
    PullRequestCommit, Repo, RepositoryInstallation, RepositoryInstallationLookup,
    RepositoryInstallationRoute, RepositorySummary, SquashExpectation, SquashReconciliation, User,
    WorkflowJob, WorkflowJobsPage, WorkflowRun, WorkflowRunQuery, WorkflowRunsPage,
};
use crate::validate::{is_git_sha, validate_ref_path};

/// GitHub API host. All requests are fixed to this host.
pub const API_HOST: &str = "api.github.com";
/// GitHub API base URL.
pub const API_BASE_URL: &str = "https://api.github.com";
/// Pinned GitHub REST API version.
pub const GITHUB_API_VERSION: &str = "2022-11-28";
/// Default User-Agent. GitHub requires a user agent on every request.
pub const DEFAULT_USER_AGENT: &str = "mergespan/0.1";
/// Upper bound on pages followed by a single high-level list call.
pub const MAX_PAGINATION_PAGES: u32 = 100;
/// Upper bound on same-origin redirects followed for a documented endpoint.
pub(crate) const MAX_SAME_ORIGIN_REDIRECTS: u8 = 3;

/// HTTP method used by the GitHub REST API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// GET.
    Get,
    /// POST.
    Post,
    /// PATCH.
    Patch,
    /// PUT.
    Put,
    /// DELETE.
    Delete,
}

impl Method {
    /// Wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
        }
    }
}

/// A request to `api.github.com`.
///
/// The path is validated to start with one `/`, must not contain `?`, `#`, or
/// `\`, and must not contain `.`/`..` path components. Query and header values
/// are validated when they are added. The authorization header is added by the
/// client, never by endpoint helpers.
#[derive(Clone)]
pub struct ApiRequest {
    method: Method,
    path: String,
    query: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    headers: Vec<(String, String)>,
    observe_only: bool,
    redirect_limit: u8,
    timeout_ms: Option<u64>,
}

impl ApiRequest {
    /// Build a request with no body.
    pub fn new(method: Method, path: impl Into<String>) -> Result<Self, Error> {
        let path = path.into();
        validate_api_path(&path)?;
        Ok(Self {
            method,
            path,
            query: Vec::new(),
            body: None,
            headers: Vec::new(),
            observe_only: false,
            redirect_limit: 0,
            timeout_ms: None,
        })
    }

    /// Build a GET request.
    pub fn get(path: impl Into<String>) -> Result<Self, Error> {
        Self::new(Method::Get, path)
    }

    /// Mark an advisory GET whose failures must not set a shared retry deadline.
    pub fn observe_only(mut self) -> Self {
        self.observe_only = self.method == Method::Get;
        self
    }

    /// Bound this one request with a runtime-enforced wall-clock timeout.
    ///
    /// This complements [`Self::observe_only`] for best-effort reads: the
    /// transport must not leave a stalled Worker `fetch` unbounded, and the
    /// caller can spend one short deadline across several advisory requests.
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        if timeout_ms > 0 {
            self.timeout_ms = Some(timeout_ms);
        }
        self
    }

    /// Opt a GET into following at most `max` redirects that stay on the fixed
    /// API origin and keep the documented request route shape. Other methods
    /// never follow redirects.
    pub(crate) fn follow_same_origin_redirects(mut self, max: u8) -> Self {
        if self.method == Method::Get {
            self.redirect_limit = max.min(MAX_SAME_ORIGIN_REDIRECTS);
        }
        self
    }

    /// Build a DELETE request.
    pub fn delete(path: impl Into<String>) -> Result<Self, Error> {
        Self::new(Method::Delete, path)
    }

    /// Build a JSON POST request.
    pub fn post_json<T: Serialize + ?Sized>(
        path: impl Into<String>,
        body: &T,
    ) -> Result<Self, Error> {
        Self::json(Method::Post, path, body)
    }

    /// Build a JSON PATCH request.
    pub fn patch_json<T: Serialize + ?Sized>(
        path: impl Into<String>,
        body: &T,
    ) -> Result<Self, Error> {
        Self::json(Method::Patch, path, body)
    }

    /// Build a JSON PUT request.
    pub fn put_json<T: Serialize + ?Sized>(
        path: impl Into<String>,
        body: &T,
    ) -> Result<Self, Error> {
        Self::json(Method::Put, path, body)
    }

    fn json<T: Serialize + ?Sized>(
        method: Method,
        path: impl Into<String>,
        body: &T,
    ) -> Result<Self, Error> {
        let mut request = Self::new(method, path)?;
        request.body = Some(
            serde_json::to_vec(body).map_err(|error| Error::Serialization(error.to_string()))?,
        );
        Ok(request)
    }

    /// Add or replace a query parameter.
    pub fn with_query(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, Error> {
        self.set_query_param(name, value)?;
        Ok(self)
    }

    /// Add or replace a query parameter.
    pub fn set_query_param(
        &mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<(), Error> {
        let name = name.into();
        let value = value.into();
        validate_query_name(&name)?;
        validate_query_value(&value)?;
        if let Some(existing) = self.query.iter_mut().find(|(key, _)| *key == name) {
            existing.1 = value;
        } else {
            self.query.push((name, value));
        }
        Ok(())
    }

    /// Set the `page` query parameter.
    pub fn set_page(&mut self, page: u32) -> Result<(), Error> {
        if page == 0 {
            return Err(Error::InvalidRequest(
                "page must be greater than zero".into(),
            ));
        }
        self.set_query_param("page", page.to_string())
    }

    /// The current `page` query parameter.
    pub fn page(&self) -> Option<u32> {
        self.query
            .iter()
            .find(|(name, _)| name == "page")
            .and_then(|(_, value)| value.parse::<u32>().ok())
            .filter(|page| *page > 0)
    }

    /// Add a non-reserved request header.
    pub fn with_header(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, Error> {
        let name = name.into();
        let value = value.into();
        validate_header_name(&name)?;
        validate_header_value(&value)?;
        if is_reserved_header(&name) {
            return Err(Error::InvalidRequest(format!(
                "header `{name}` is managed by the client"
            )));
        }
        self.headers.push((name.to_ascii_lowercase(), value));
        Ok(self)
    }

    /// Request method.
    pub fn method(&self) -> Method {
        self.method
    }

    /// Request path without a host or query string.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Raw JSON request body, when present.
    pub fn body(&self) -> Option<&[u8]> {
        self.body.as_deref()
    }

    /// Build the fixed-host URL.
    pub fn url(&self) -> Result<String, Error> {
        validate_api_path(&self.path)?;
        let mut url = String::with_capacity(API_BASE_URL.len() + self.path.len() + 64);
        url.push_str(API_BASE_URL);
        url.push_str(&self.path);
        if !self.query.is_empty() {
            url.push('?');
            for (index, (name, value)) in self.query.iter().enumerate() {
                if index > 0 {
                    url.push('&');
                }
                url.push_str(name);
                url.push('=');
                push_percent_encoded(&mut url, value);
            }
        }
        Ok(url)
    }
}

impl fmt::Debug for ApiRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ApiRequest")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("query", &self.query)
            .field("body_len", &self.body.as_ref().map(Vec::len))
            .finish_non_exhaustive()
    }
}

/// A fully validated request handed to the runtime's HTTP transport.
#[derive(Clone)]
pub struct TransportRequest {
    /// Method.
    pub method: Method,
    /// Absolute `https://api.github.com/...` URL. Never contains credentials.
    pub url: String,
    /// Headers, including `authorization`. Do not log this value directly.
    pub headers: Vec<(String, String)>,
    /// Request body.
    pub body: Option<Vec<u8>>,
    /// Always `false`. Implementations must return a 3xx response instead of
    /// following it, so `Authorization` can never cross hosts.
    pub follow_redirects: bool,
    /// A best-effort read. The slice budget decorator neither spends the
    /// critical call budget nor records a shared retry deadline for it, so an
    /// advisory 429 can never starve or postpone the guarded merge.
    pub observe_only: bool,
    /// Optional runtime-enforced wall-clock bound for this one request.
    pub timeout_ms: Option<u64>,
}

impl fmt::Debug for TransportRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TransportRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("body_len", &self.body.as_ref().map(Vec::len))
            .field("follow_redirects", &self.follow_redirects)
            .finish()
    }
}

/// A raw HTTP response from the transport.
#[derive(Clone)]
pub struct TransportResponse {
    /// Status code.
    pub status: u16,
    /// Response headers.
    pub headers: Vec<(String, String)>,
    /// Response body.
    pub body: Vec<u8>,
}

impl TransportResponse {
    /// Case-insensitive response header lookup.
    pub fn header(&self, name: &str) -> Option<&str> {
        header_value(&self.headers, name)
    }
}

impl fmt::Debug for TransportResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TransportResponse")
            .field("status", &self.status)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// HTTP transport boundary implemented by the runtime.
///
/// Contract:
/// - send exactly the supplied URL, method, headers, and body;
/// - do not follow redirects (return the 3xx response unchanged);
/// - do not add credentials other than the supplied headers;
/// - do not include request headers or bodies in [`TransportError`].
#[allow(async_fn_in_trait)]
pub trait Transport {
    /// Whether this slice can admit a fixed tail of requests with no other
    /// sends in between, barring a new rate limit or lifecycle change.
    fn has_capacity(&self, _requests: u8) -> bool {
        true
    }

    /// Perform one request.
    async fn send(&self, request: TransportRequest) -> Result<TransportResponse, TransportError>;
}

/// Pagination links parsed from a `Link` header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageInfo {
    /// Next page number, when the response advertises one.
    pub next: Option<u32>,
    /// Last page number, when advertised.
    pub last: Option<u32>,
}

impl PageInfo {
    /// Parse `Link` headers relative to the current page.
    ///
    /// The parser rejects foreign hosts, malformed URLs, duplicate `page`
    /// parameters, and links that do not advance. A partial page sequence is
    /// never silently accepted.
    pub fn from_headers(headers: &[(String, String)], current_page: u32) -> Result<Self, Error> {
        Self::from_headers_for_path(headers, current_page, "")
    }

    /// Parse pagination links and require `next`/`last` targets to stay on the
    /// same request path. Unused relations such as `prev` and `first` are
    /// ignored before page-number validation.
    fn from_headers_for_path(
        headers: &[(String, String)],
        current_page: u32,
        request_path: &str,
    ) -> Result<Self, Error> {
        let mut link_values = String::new();
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("link") {
                if !link_values.is_empty() {
                    link_values.push_str(", ");
                }
                link_values.push_str(value);
            }
        }
        if link_values.is_empty() {
            return Ok(Self::default());
        }
        parse_link_header(&link_values, current_page, request_path)
    }
}

/// A typed response body plus pagination metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiResponse<T> {
    /// HTTP status.
    pub status: u16,
    /// Parsed body.
    pub body: T,
    /// Pagination links.
    pub page: PageInfo,
}

/// Generic GitHub REST client with injected transport and RS256 signer.
pub struct GitHubApi<T, S> {
    transport: T,
    signer: S,
    user_agent: String,
}

impl<T, S> GitHubApi<T, S> {
    /// Create a client with the default User-Agent.
    pub fn new(transport: T, signer: S) -> Self {
        Self {
            transport,
            signer,
            user_agent: DEFAULT_USER_AGENT.into(),
        }
    }

    /// Override the User-Agent. It is sent on every request.
    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Result<Self, Error> {
        let user_agent = user_agent.into();
        if user_agent.is_empty()
            || user_agent.len() > 256
            || user_agent.chars().any(char::is_control)
            || !user_agent.is_ascii()
        {
            return Err(Error::InvalidRequest("invalid User-Agent".into()));
        }
        self.user_agent = user_agent;
        Ok(self)
    }

    /// Borrow the transport.
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Decorate an existing transport without changing its signer or client settings.
    pub fn map_transport<U>(self, map: impl FnOnce(T) -> U) -> GitHubApi<U, S> {
        GitHubApi {
            transport: map(self.transport),
            signer: self.signer,
            user_agent: self.user_agent,
        }
    }

    /// Borrow the signer.
    pub fn signer(&self) -> &S {
        &self.signer
    }
}

impl<T: Transport, S: Signer> GitHubApi<T, S> {
    /// Create an App JWT using the injected signer.
    pub async fn create_app_jwt(&self, app_id: u64, now_unix: u64) -> Result<String, Error> {
        create_app_jwt(app_id, now_unix, &self.signer).await
    }

    /// Create a repository- and permission-scoped installation access token.
    pub async fn create_installation_token(
        &self,
        app_id: u64,
        installation_id: u64,
        request: &CreateInstallationTokenRequest,
        now_unix: u64,
    ) -> Result<InstallationToken, Error> {
        if installation_id == 0 {
            return Err(Error::InvalidRequest("installation id is zero".into()));
        }
        request.validate()?;
        let jwt = self.create_app_jwt(app_id, now_unix).await?;
        let endpoint = endpoints::create_installation_token(installation_id, request)?;
        let response = self
            .send::<InstallationToken>(endpoint, &Auth::app_jwt(jwt))
            .await?;
        if response.body.token.is_empty() {
            return Err(Error::UnexpectedResponse(
                "installation token is empty".into(),
            ));
        }
        Ok(response.body)
    }

    /// Read the installation that currently covers one repository, using an
    /// App JWT.
    ///
    /// This compatibility wrapper returns only the installation. A documented
    /// 404 is reported as an API 404 error. Use
    /// [`Self::repository_installation_lookup`] when the caller also needs the
    /// route or must distinguish 404 from transient failures without inspecting
    /// an error.
    pub async fn repository_installation(
        &self,
        app_id: u64,
        repo: &Repo,
        now_unix: u64,
    ) -> Result<RepositoryInstallation, Error> {
        let jwt = self.create_app_jwt(app_id, now_unix).await?;
        let request = endpoints::repository_installation(repo)?;
        let response = self
            .send::<RepositoryInstallation>(request, &Auth::app_jwt(jwt))
            .await?;
        Ok(response.body)
    }

    /// Read the installation that currently covers one repository, using an
    /// App JWT, and retain the route that produced the answer.
    ///
    /// The documented `GET /repos/{owner}/{repo}/installation` route answers
    /// 301 when the repository moved. Only same-origin redirects that keep this
    /// exact documented route shape are followed, at most three times. An
    /// off-origin, malformed, numeric, or otherwise unusual redirect is an
    /// error (unknown), never absence.
    ///
    /// A 404 on the final documented route is
    /// [`RepositoryInstallationLookup::NotInstalled`]. Every other non-success
    /// status, transport failure, or malformed body is an error.
    pub async fn repository_installation_lookup(
        &self,
        app_id: u64,
        repo: &Repo,
        now_unix: u64,
    ) -> Result<RepositoryInstallationLookup, Error> {
        let jwt = self.create_app_jwt(app_id, now_unix).await?;
        let auth = Auth::app_jwt(jwt);
        let request = endpoints::repository_installation(repo)?;
        let requested_path = request.path().to_owned();
        let raw = self.send_raw_unchecked(request, &auth).await?;
        let route = RepositoryInstallationRoute {
            requested_path,
            final_path: raw.final_path,
            redirects: raw.redirects,
        };
        match raw.status {
            200..=299 => {
                if raw.body.is_empty() {
                    return Err(Error::UnexpectedResponse(
                        "expected a JSON response body".into(),
                    ));
                }
                let installation: RepositoryInstallation = serde_json::from_slice(&raw.body)
                    .map_err(|error| Error::Serialization(error.to_string()))?;
                if installation.id == 0 {
                    return Err(Error::UnexpectedResponse("installation id is zero".into()));
                }
                Ok(RepositoryInstallationLookup::Installed {
                    installation,
                    route,
                })
            }
            404 => Ok(RepositoryInstallationLookup::NotInstalled { route }),
            status => Err(Error::Api(api_error(
                status,
                &raw.headers,
                &raw.body,
                Some(auth.bearer()),
            ))),
        }
    }

    /// Probe whether the App can mint an installation token scoped to exactly
    /// one numeric repository.
    ///
    /// HTTP 201 is [`InstallationTokenPresence::Present`]. An authenticated 404
    /// is [`InstallationTokenPresence::Unavailable`]. Every other status —
    /// including 422, which GitHub also uses for validation or spam — and any
    /// transport or response failure is an error and must be treated as
    /// unknown, never as absence.
    pub async fn repository_token_presence(
        &self,
        app_id: u64,
        installation_id: u64,
        repository_id: u64,
        now_unix: u64,
    ) -> Result<InstallationTokenPresence, Error> {
        if installation_id == 0 {
            return Err(Error::InvalidRequest("installation id is zero".into()));
        }
        if repository_id == 0 {
            return Err(Error::InvalidRequest("repository id is zero".into()));
        }
        let request = CreateInstallationTokenRequest {
            repository_ids: Some(vec![repository_id]),
            ..Default::default()
        };
        match self
            .create_installation_token(app_id, installation_id, &request, now_unix)
            .await
        {
            Ok(token) => Ok(InstallationTokenPresence::Present(token)),
            Err(Error::Api(error)) if error.status == 404 => {
                Ok(InstallationTokenPresence::Unavailable)
            }
            Err(error) => Err(error),
        }
    }

    /// List every repository exposed by one installation access token.
    ///
    /// Uses the documented `GET /installation/repositories` route and follows
    /// every page. A partial page, changed total, duplicate repository ID,
    /// skipped or contradictory page link, transport failure, or any non-success
    /// response is an error; callers must not treat it as absence.
    pub async fn list_installation_repositories(
        &self,
        auth: &Auth,
    ) -> Result<Vec<RepositorySummary>, Error> {
        let mut request = endpoints::installation_repositories()?;
        let mut current_page = request.page().unwrap_or(1);
        let mut pages = 0_u32;
        let mut total: Option<u64> = None;
        let mut last_page: Option<u32> = None;
        let mut seen_ids = std::collections::BTreeSet::new();
        let mut repositories = Vec::new();

        loop {
            let response = self
                .send::<InstallationRepositoriesPage>(request.clone(), auth)
                .await?;
            pages += 1;

            let page_total = response.body.total_count;
            if total.is_some_and(|previous| previous != page_total) {
                return Err(Error::Incomplete(
                    "installation repositories total_count changed during pagination".into(),
                ));
            }
            total = Some(page_total);

            if let Some(last) = response.page.last {
                if last < current_page || last_page.is_some_and(|previous| previous != last) {
                    return Err(Error::Incomplete(
                        "installation repositories last page contradicted the current or previous page"
                            .into(),
                    ));
                }
                last_page = Some(last);
            }

            if response.body.repositories.len() > 100 {
                return Err(Error::Incomplete(
                    "installation repository page exceeds per_page".into(),
                ));
            }
            for repository in response.body.repositories {
                if repository.id == 0 {
                    return Err(Error::Incomplete(
                        "installation repository id is zero".into(),
                    ));
                }
                if !seen_ids.insert(repository.id) {
                    return Err(Error::Incomplete(format!(
                        "duplicate installation repository id {}",
                        repository.id
                    )));
                }
                repositories.push(repository);
            }

            let collected = repositories.len() as u64;
            if collected > page_total {
                return Err(Error::Incomplete(format!(
                    "received {collected} installation repositories but GitHub reported {page_total}"
                )));
            }

            let Some(next) = response.page.next else {
                if last_page.is_some_and(|last| current_page < last) {
                    return Err(Error::Incomplete(
                        "installation repositories omitted the next link before the last page"
                            .into(),
                    ));
                }
                if collected != page_total {
                    return Err(Error::Incomplete(format!(
                        "received {collected} installation repositories but GitHub reported {page_total}"
                    )));
                }
                break;
            };
            if next != current_page + 1 {
                return Err(Error::Incomplete(
                    "installation repositories next page did not advance exactly one page".into(),
                ));
            }
            if last_page.is_some_and(|last| next > last) {
                return Err(Error::Incomplete(
                    "installation repositories next page contradicted the last page".into(),
                ));
            }
            if collected >= page_total {
                return Err(Error::Incomplete(
                    "installation repositories advertised another page after total_count was reached"
                        .into(),
                ));
            }
            if pages >= MAX_PAGINATION_PAGES {
                return Err(Error::Incomplete(format!(
                    "more than {MAX_PAGINATION_PAGES} pages; refusing a partial list"
                )));
            }
            request.set_page(next)?;
            current_page = next;
        }

        Ok(repositories)
    }

    /// Send a request and parse a JSON body.
    pub async fn send<R: DeserializeOwned>(
        &self,
        request: ApiRequest,
        auth: &Auth,
    ) -> Result<ApiResponse<R>, Error> {
        let page = request.page().unwrap_or(1);
        let path = request.path().to_owned();
        let raw = self.send_raw(request, auth).await?;
        if raw.body.is_empty() {
            return Err(Error::UnexpectedResponse(
                "expected a JSON response body".into(),
            ));
        }
        let body: R = serde_json::from_slice(&raw.body)
            .map_err(|error| Error::Serialization(error.to_string()))?;
        let page = PageInfo::from_headers_for_path(&raw.headers, page, &path)?;
        Ok(ApiResponse {
            status: raw.status,
            body,
            page,
        })
    }

    /// Send a request and discard the (usually empty) successful body.
    pub async fn send_discard(&self, request: ApiRequest, auth: &Auth) -> Result<u16, Error> {
        let raw = self.send_raw(request, auth).await?;
        Ok(raw.status)
    }

    /// Follow `Link: rel="next"` pages and collect items.
    ///
    /// The entire call fails if any page fails, if a link is foreign or
    /// malformed, if a page number does not advance, or if `max_pages` would be
    /// exceeded. No partial list is returned.
    pub async fn paginate<R, Item, F>(
        &self,
        request: ApiRequest,
        auth: &Auth,
        max_pages: u32,
        extract: F,
    ) -> Result<Vec<Item>, Error>
    where
        R: DeserializeOwned,
        F: Fn(R) -> Vec<Item>,
    {
        let (items, _) = self
            .paginate_meta(request, auth, max_pages, move |body| (extract(body), None))
            .await?;
        Ok(items)
    }

    async fn paginate_meta<R, Item, F>(
        &self,
        mut request: ApiRequest,
        auth: &Auth,
        max_pages: u32,
        extract: F,
    ) -> Result<(Vec<Item>, Option<u64>), Error>
    where
        R: DeserializeOwned,
        F: Fn(R) -> (Vec<Item>, Option<u64>),
    {
        if max_pages == 0 {
            return Err(Error::InvalidRequest(
                "max_pages must be greater than zero".into(),
            ));
        }
        if max_pages > 1_000 {
            return Err(Error::InvalidRequest(
                "max_pages must be at most 1000".into(),
            ));
        }

        let mut current_page = request.page().unwrap_or(1);
        let mut pages = 0_u32;
        let mut items = Vec::new();
        let mut total: Option<u64> = None;

        loop {
            let response = self.send::<R>(request.clone(), auth).await?;
            pages += 1;
            let (page_items, page_total) = extract(response.body);
            if page_total.is_some_and(|current| total.is_some_and(|previous| previous != current)) {
                return Err(Error::Incomplete(
                    "total_count changed during pagination".into(),
                ));
            }
            if let Some(page_total) = page_total {
                total = Some(page_total);
            }
            items.extend(page_items);

            let Some(next) = response.page.next else {
                break;
            };
            if next <= current_page {
                return Err(Error::Incomplete("pagination link did not advance".into()));
            }
            if pages >= max_pages {
                return Err(Error::Incomplete(format!(
                    "more than {max_pages} pages; refusing a partial list"
                )));
            }
            request.set_page(next)?;
            current_page = next;
        }

        Ok((items, total))
    }

    /// List every open pull request for a base branch, optionally restricted to
    /// one label. Used to rebuild the queue after missed webhooks.
    pub async fn list_open_pull_requests(
        &self,
        repo: &Repo,
        base: &str,
        label: Option<&str>,
        auth: &Auth,
    ) -> Result<Vec<PullRequest>, Error> {
        if label.is_some_and(|label| label.trim().is_empty()) {
            return Err(Error::InvalidRequest("label is empty".into()));
        }
        let request = endpoints::list_open_pull_requests(repo, base)?;
        let mut pulls = self
            .paginate::<Vec<PullRequest>, _, _>(request, auth, MAX_PAGINATION_PAGES, |page| page)
            .await?;
        if let Some(label) = label {
            pulls.retain(|pull| pull.has_label(label));
        }
        Ok(pulls)
    }

    /// Compare two exact commits and read their merge base.
    ///
    /// The endpoint is not paginated for ancestry reads: only the comparison
    /// metadata is needed, and the commits list is ignored by the typed model.
    /// Callers that inspect `files` receive GitHub's first page only; the model
    /// marks that list as optional and the caller must treat 300 entries as
    /// capped. Both identities are immutable SHAs, never branch names.
    pub async fn compare_commits(
        &self,
        repo: &Repo,
        base_sha: &str,
        head_sha: &str,
        auth: &Auth,
    ) -> Result<CommitComparison, Error> {
        if !is_git_sha(base_sha) || !is_git_sha(head_sha) {
            return Err(Error::InvalidRequest(
                "compare shas are not git object ids".into(),
            ));
        }
        self.send::<CommitComparison>(endpoints::compare_commits(repo, base_sha, head_sha)?, auth)
            .await
            .map(|response| response.body)
    }

    /// Best-effort comparison read for diagnostics.
    ///
    /// The request is marked [`ApiRequest::observe_only`] so a rate-limit
    /// response does not defer the rest of the slice, and `timeout_ms` bounds
    /// the runtime `fetch` on the Worker as well as the native client.
    pub async fn compare_commits_advisory(
        &self,
        repo: &Repo,
        base_sha: &str,
        head_sha: &str,
        timeout_ms: u64,
        auth: &Auth,
    ) -> Result<CommitComparison, Error> {
        if !is_git_sha(base_sha) || !is_git_sha(head_sha) {
            return Err(Error::InvalidRequest(
                "compare shas are not git object ids".into(),
            ));
        }
        self.send::<CommitComparison>(
            endpoints::compare_commits(repo, base_sha, head_sha)?
                .observe_only()
                .with_timeout_ms(timeout_ms),
            auth,
        )
        .await
        .map(|response| response.body)
    }

    /// List every GitHub Actions check run for an exact commit.
    ///
    /// The API query is filtered to the Actions app and `filter=all`; this
    /// method additionally verifies that every page was received.
    pub async fn list_actions_check_runs(
        &self,
        repo: &Repo,
        head_sha: &str,
        auth: &Auth,
    ) -> Result<CheckRunsAll, Error> {
        self.read_actions_check_runs(repo, head_sha, None, auth)
            .await
    }

    /// List all attempts for a named GitHub Actions check on an exact commit.
    pub async fn list_named_actions_check_runs(
        &self,
        repo: &Repo,
        head_sha: &str,
        name: &str,
        auth: &Auth,
    ) -> Result<CheckRunsAll, Error> {
        self.read_actions_check_runs(repo, head_sha, Some(name), auth)
            .await
    }

    async fn read_actions_check_runs(
        &self,
        repo: &Repo,
        head_sha: &str,
        name: Option<&str>,
        auth: &Auth,
    ) -> Result<CheckRunsAll, Error> {
        if !is_git_sha(head_sha) {
            return Err(Error::InvalidRequest(
                "check head_sha is not a git object id".into(),
            ));
        }
        let query = CheckRunQuery {
            app_id: Some(GITHUB_ACTIONS_APP_ID),
            check_name: name.map(str::to_owned),
            per_page: 100,
        };
        let mut request = endpoints::list_check_runs_for_commit(repo, head_sha, &query)?;
        if name.is_some() {
            request = request.observe_only();
        }
        let (runs, total) = self
            .paginate_meta::<CheckRunsPage, _, _>(request, auth, MAX_PAGINATION_PAGES, |page| {
                (page.check_runs, Some(page.total_count))
            })
            .await?;
        let total_count =
            total.ok_or_else(|| Error::Incomplete("check-runs total_count is missing".into()))?;
        if runs.len() as u64 != total_count {
            return Err(Error::Incomplete(format!(
                "received {} check runs but GitHub reported {total_count}",
                runs.len()
            )));
        }
        if name.is_some() {
            let mut ids = std::collections::BTreeSet::new();
            if runs.iter().any(|run| !ids.insert(run.id)) {
                return Err(Error::Incomplete(
                    "duplicate check-run id in named enumeration".into(),
                ));
            }
        }
        Ok(CheckRunsAll { total_count, runs })
    }

    /// Find this App's prior check run for a PR head and external ID.
    ///
    /// The query is filtered by name and app ID; results are then checked for
    /// exact `head_sha` and `external_id`. Zero matches returns `None`; more
    /// than one returns [`Error::Ambiguous`] so the caller can decide instead of
    /// silently updating the wrong check.
    pub async fn find_check_run_by_external_id(
        &self,
        repo: &Repo,
        identity: &CheckRunIdentity,
        auth: &Auth,
    ) -> Result<Option<u64>, Error> {
        let runs = self
            .list_check_runs_for_identity(repo, identity, auth)
            .await?;
        crate::checks::reconcile_check_run_id(&runs, identity)
    }

    /// List every run for this App and check name on one exact commit.
    ///
    /// One list lets a caller reconcile both the current generation identity
    /// and a pre-fencing legacy identity without guessing from same-head
    /// history. The query is filtered by app and name; every returned run still
    /// carries the exact head for the caller's ownership check.
    pub async fn list_check_runs_for_identity(
        &self,
        repo: &Repo,
        identity: &CheckRunIdentity,
        auth: &Auth,
    ) -> Result<Vec<CheckRun>, Error> {
        identity.validate()?;
        let query = CheckRunQuery {
            app_id: Some(identity.app_id),
            check_name: Some(identity.name.clone()),
            per_page: 100,
        };
        let request = endpoints::list_check_runs_for_commit(repo, &identity.head_sha, &query)?;
        let (runs, total) = self
            .paginate_meta::<CheckRunsPage, _, _>(request, auth, MAX_PAGINATION_PAGES, |page| {
                (page.check_runs, Some(page.total_count))
            })
            .await?;
        let total_count =
            total.ok_or_else(|| Error::Incomplete("check-runs total_count is missing".into()))?;
        if runs.len() as u64 != total_count {
            return Err(Error::Incomplete(format!(
                "received {} check runs but GitHub reported {total_count}",
                runs.len()
            )));
        }
        Ok(runs)
    }

    /// Read one check run by id.
    ///
    /// The caller must already own the id through a persisted cache or an
    /// exact external-id reconciliation; this is a read-only follow-up.
    pub async fn get_check_run(
        &self,
        repo: &Repo,
        check_run_id: u64,
        auth: &Auth,
    ) -> Result<CheckRun, Error> {
        self.send::<CheckRun>(endpoints::get_check_run(repo, check_run_id)?, auth)
            .await
            .map(|response| response.body)
    }

    /// List next-page workflow runs for an exact push to the candidate branch.
    ///
    /// The API query is already narrowed to SHA/event/branch, but every returned
    /// run is re-checked against the exact SHA, `push` event, and candidate
    /// branch. Any mismatch fails closed.
    pub async fn list_push_workflow_runs(
        &self,
        repo: &Repo,
        candidate_sha: &str,
        candidate_branch: &str,
        auth: &Auth,
    ) -> Result<Vec<WorkflowRun>, Error> {
        if !is_git_sha(candidate_sha) {
            return Err(Error::InvalidRequest(
                "candidate sha is not a git object id".into(),
            ));
        }
        validate_ref_path(candidate_branch)
            .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
        let query = WorkflowRunQuery {
            head_sha: Some(candidate_sha.to_owned()),
            event: Some("push".into()),
            branch: Some(candidate_branch.to_owned()),
            status: None,
            per_page: 100,
        };
        let request = endpoints::list_workflow_runs(repo, &query)?;
        let (runs, total) = self
            .paginate_meta::<WorkflowRunsPage, _, _>(request, auth, MAX_PAGINATION_PAGES, |page| {
                (page.workflow_runs, Some(page.total_count))
            })
            .await?;
        let total_count = total
            .ok_or_else(|| Error::Incomplete("workflow runs total_count is missing".into()))?;
        if runs.len() as u64 != total_count {
            return Err(Error::Incomplete(format!(
                "received {} workflow runs but GitHub reported {total_count}",
                runs.len()
            )));
        }
        for run in &runs {
            if !run.is_exact_push_run(candidate_sha, candidate_branch) {
                return Err(Error::Ambiguous(
                    "workflow run list did not match the exact SHA, push event, and branch".into(),
                ));
            }
        }
        Ok(runs)
    }

    /// List every workflow run for an exact commit, across events.
    ///
    /// Callers must still prove that each run is associated with the pull
    /// request they are validating. The API query is narrowed by the exact SHA
    /// and the complete count is verified, so a partially visible run list is
    /// never treated as evidence.
    pub async fn list_commit_workflow_runs(
        &self,
        repo: &Repo,
        head_sha: &str,
        auth: &Auth,
    ) -> Result<Vec<WorkflowRun>, Error> {
        if !is_git_sha(head_sha) {
            return Err(Error::InvalidRequest(
                "workflow run head_sha is not a git object id".into(),
            ));
        }
        let query = WorkflowRunQuery {
            head_sha: Some(head_sha.to_owned()),
            event: None,
            branch: None,
            status: None,
            per_page: 100,
        };
        let request = endpoints::list_workflow_runs(repo, &query)?;
        let (runs, total) = self
            .paginate_meta::<WorkflowRunsPage, _, _>(request, auth, MAX_PAGINATION_PAGES, |page| {
                (page.workflow_runs, Some(page.total_count))
            })
            .await?;
        let total_count = total
            .ok_or_else(|| Error::Incomplete("workflow runs total_count is missing".into()))?;
        if runs.len() as u64 != total_count {
            return Err(Error::Incomplete(format!(
                "received {} workflow runs but GitHub reported {total_count}",
                runs.len()
            )));
        }
        if runs.iter().any(|run| run.head_sha != head_sha) {
            return Err(Error::Ambiguous(
                "workflow run list did not match the exact head SHA".into(),
            ));
        }
        Ok(runs)
    }

    /// Read jobs scoped to a specific attempt. Refuse a partial page rather
    /// than exceeding the queue's per-slice API budget for large matrices.
    pub async fn list_workflow_attempt_jobs(
        &self,
        repo: &Repo,
        run_id: u64,
        attempt: u64,
        auth: &Auth,
    ) -> Result<Vec<WorkflowJob>, Error> {
        let request = endpoints::list_workflow_attempt_jobs(repo, run_id, attempt)?;
        let response = self.send::<WorkflowJobsPage>(request, auth).await?;
        if response.page.next.is_some()
            || response.body.total_count != response.body.jobs.len() as u64
        {
            return Err(Error::Incomplete(
                "workflow attempt jobs did not fit one page".into(),
            ));
        }
        Ok(response.body.jobs)
    }

    /// Merge an exact PR head commit into the candidate branch.
    ///
    /// HTTP 204 is reported as [`MergeOutcome::AlreadyUpToDate`] rather than an
    /// error, because the candidate already contains the head. Any created
    /// commit must have a valid `sha`.
    pub async fn merge_head_into_candidate(
        &self,
        repo: &Repo,
        base_branch: &str,
        head_sha: &str,
        commit_message: Option<&str>,
        auth: &Auth,
    ) -> Result<MergeOutcome, Error> {
        validate_ref_path(base_branch)
            .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
        if !is_git_sha(head_sha) {
            return Err(Error::InvalidRequest(
                "merge head is not a git object id".into(),
            ));
        }
        let body = MergeBranchRequest {
            base: base_branch.to_owned(),
            head: head_sha.to_owned(),
            commit_message: commit_message.map(str::to_owned),
        };
        let request = endpoints::merge_branch(repo, &body)?;
        let raw = self.send_raw(request, auth).await?;
        if raw.status == 204 {
            return Ok(MergeOutcome::AlreadyUpToDate);
        }
        let merged: MergeCommitResponse = serde_json::from_slice(&raw.body)
            .map_err(|error| Error::Serialization(error.to_string()))?;
        if !is_git_sha(&merged.sha) {
            return Err(Error::UnexpectedResponse(
                "merge response has no valid commit sha".into(),
            ));
        }
        Ok(MergeOutcome::Merged(merged))
    }

    /// Squash-merge a pull request with `sha` pinned to the validated head.
    ///
    /// A 2xx response with `merged: false` is an error. Callers should then run
    /// [`Self::reconcile_squash_merge`] to recover from an ambiguous network
    /// failure.
    pub async fn squash_merge(
        &self,
        repo: &Repo,
        pull_number: u64,
        body: &MergePullRequest,
        auth: &Auth,
    ) -> Result<MergePullResult, Error> {
        body.validate()?;
        let response = self
            .send::<MergePullResult>(
                endpoints::merge_pull_request(repo, pull_number, body)?,
                auth,
            )
            .await?;
        if !response.body.merged {
            return Err(Error::MergeNotPerformed(sanitize_message(
                &response.body.message,
            )));
        }
        match &response.body.sha {
            Some(sha) if is_git_sha(sha) => {}
            Some(_) => {
                return Err(Error::UnexpectedResponse(
                    "merge response has an invalid commit sha".into(),
                ));
            }
            None => {
                return Err(Error::UnexpectedResponse(
                    "merge response is missing its commit sha".into(),
                ));
            }
        }
        Ok(response.body)
    }

    /// Reconcile a squash merge after a timeout or ambiguous transport failure.
    ///
    /// Fetches the pull request and, if merged, its merge commit. Verifies:
    /// PR head is still the validated head; the squash commit has exactly one
    /// parent; that parent is the validated base; and its tree equals the
    /// validated candidate tree.
    pub async fn reconcile_squash_merge(
        &self,
        repo: &Repo,
        pull_number: u64,
        expected: &SquashExpectation,
        auth: &Auth,
    ) -> Result<SquashReconciliation, Error> {
        expected.validate()?;
        let pull = self
            .send::<PullRequest>(endpoints::get_pull_request(repo, pull_number)?, auth)
            .await?
            .body;
        if pull.head.sha != expected.head_sha {
            return Ok(SquashReconciliation::HeadChanged {
                expected: expected.head_sha.clone(),
                actual: pull.head.sha,
            });
        }
        if !pull.merged {
            return Ok(SquashReconciliation::NotMerged {
                head_sha: pull.head.sha,
            });
        }
        let Some(merge_commit_sha) = pull.merge_commit_sha else {
            return Ok(SquashReconciliation::MergeCommitMissing);
        };
        if !is_git_sha(&merge_commit_sha) {
            return Err(Error::UnexpectedResponse(
                "merge_commit_sha is not a git object id".into(),
            ));
        }
        let commit = self
            .send::<GitCommit>(endpoints::get_git_commit(repo, &merge_commit_sha)?, auth)
            .await?
            .body;
        if commit.sha != merge_commit_sha {
            return Err(Error::UnexpectedResponse(
                "merge commit response did not match the requested commit".into(),
            ));
        }
        let parents: Vec<String> = commit
            .parents
            .into_iter()
            .map(|parent| parent.sha)
            .collect();
        if parents.len() != 1 {
            return Ok(SquashReconciliation::ParentCountMismatch {
                merge_commit_sha,
                parents,
            });
        }
        if parents[0] != expected.base_sha {
            return Ok(SquashReconciliation::BaseMismatch {
                expected: expected.base_sha.clone(),
                parents,
            });
        }
        if commit.tree.sha != expected.tree_sha {
            return Ok(SquashReconciliation::TreeMismatch {
                expected: expected.tree_sha.clone(),
                actual: commit.tree.sha,
            });
        }
        Ok(SquashReconciliation::Verified { merge_commit_sha })
    }

    /// Resolve one GitHub user by login.
    ///
    /// Bot logins end in `[bot]`. The returned login is checked against the
    /// requested one so a canonical redirect cannot silently swap identities.
    /// This is an advisory attribution read: a rate limit here must not spend
    /// the merge's call budget or set its retry deadline.
    pub async fn get_user(&self, login: &str, auth: &Auth) -> Result<User, Error> {
        let user = self
            .send::<User>(endpoints::get_user(login)?.observe_only(), auth)
            .await?
            .body;
        if !user.login.eq_ignore_ascii_case(login) {
            return Err(Error::UnexpectedResponse(
                "GitHub returned a different user than requested".into(),
            ));
        }
        if user.id.is_none_or(|id| id == 0) {
            return Err(Error::UnexpectedResponse(
                "GitHub user response is missing its numeric id".into(),
            ));
        }
        Ok(user)
    }

    /// List every commit on a pull request, oldest first.
    ///
    /// The route is paginated and documented to return at most 250 commits.
    /// Callers compare the length with the pull request's `commits` count
    /// before using the list to rebuild a squash message. This is an advisory
    /// attribution read: an incomplete or rate-limited list never spends the
    /// merge's call budget or sets its retry deadline.
    pub async fn list_pull_request_commits(
        &self,
        repo: &Repo,
        pull_number: u64,
        auth: &Auth,
    ) -> Result<Vec<PullRequestCommit>, Error> {
        if pull_number == 0 {
            return Err(Error::InvalidRequest("pull request number is zero".into()));
        }
        let request = endpoints::list_pull_request_commits(repo, pull_number)?.observe_only();
        self.paginate::<Vec<PullRequestCommit>, _, _>(request, auth, MAX_PAGINATION_PAGES, |page| {
            page
        })
        .await
    }

    /// Cancel an exact workflow run ID.
    pub async fn cancel_workflow_run(
        &self,
        repo: &Repo,
        run_id: u64,
        auth: &Auth,
    ) -> Result<(), Error> {
        if run_id == 0 {
            return Err(Error::InvalidRequest("workflow run id is zero".into()));
        }
        self.send_discard(endpoints::cancel_workflow_run(repo, run_id)?, auth)
            .await?;
        Ok(())
    }

    /// Delete a candidate branch ref.
    ///
    /// GitHub reports a missing ref as 404 or 422 depending on the route, so
    /// both are treated as already deleted. The candidate name is validated
    /// before the request, and this method is only used for the exact branch
    /// the runtime created.
    pub async fn delete_branch_ref(
        &self,
        repo: &Repo,
        branch: &str,
        auth: &Auth,
    ) -> Result<(), Error> {
        validate_ref_path(branch).map_err(|message| Error::InvalidRequest(message.to_owned()))?;
        match self
            .send_discard(endpoints::delete_branch_ref(repo, branch)?, auth)
            .await
        {
            Ok(_) => Ok(()),
            Err(Error::Api(error)) if matches!(error.status, 404 | 422) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Fetch and base64-decode a repository file.
    ///
    /// This is the supported way to load `.github/mergespan.toml`; TOML parsing
    /// belongs to the core crate.
    pub async fn get_file_bytes(
        &self,
        repo: &Repo,
        path: &str,
        git_ref: Option<&str>,
        auth: &Auth,
    ) -> Result<Vec<u8>, Error> {
        let response = self
            .send::<serde_json::Value>(
                endpoints::get_repository_content(repo, path, git_ref)?,
                auth,
            )
            .await?
            .body;
        if response.is_array() {
            return Err(Error::UnexpectedResponse(
                "repository path is a directory".into(),
            ));
        }
        let file: FileContent = serde_json::from_value(response)
            .map_err(|error| Error::Serialization(error.to_string()))?;
        file.decoded_bytes()
    }

    /// List the effective branch rules for one branch, following every page.
    ///
    /// Required-check inference reads these rules; the paginated caller refuses
    /// partial lists instead of guessing a truncated policy.
    pub async fn list_branch_rules(
        &self,
        repo: &Repo,
        branch: &str,
        auth: &Auth,
    ) -> Result<Vec<BranchRule>, Error> {
        let request = endpoints::rules_for_branch(repo, branch)?;
        self.paginate::<Vec<BranchRule>, _, _>(request, auth, MAX_PAGINATION_PAGES, |page| page)
            .await
    }

    /// Read and validate the repository's actual default branch.
    ///
    /// The default branch is advisory for webhook routing and authoritative
    /// only as the bootstrap base: the returned name is validated as a ref
    /// path and a missing or empty value is an error, never a guess.
    pub async fn get_repository_default_branch(
        &self,
        repo: &Repo,
        auth: &Auth,
    ) -> Result<String, Error> {
        let metadata = self
            .send::<crate::model::RepositoryMetadata>(endpoints::get_repository(repo)?, auth)
            .await?
            .body;
        // Owner/name identity is case-insensitive on GitHub. Compare the
        // canonical lowercased full names; the branch below stays exact and
        // case-sensitive.
        if !metadata.full_name.eq_ignore_ascii_case(&repo.full_name()) {
            return Err(Error::UnexpectedResponse(
                "repository metadata names a different repository".into(),
            ));
        }
        let default_branch = metadata
            .default_branch
            .filter(|branch| !branch.trim().is_empty())
            .ok_or_else(|| {
                Error::UnexpectedResponse("repository metadata has no default branch".into())
            })?;
        validate_ref_path(&default_branch).map_err(|message| {
            Error::UnexpectedResponse(format!("repository default branch is invalid: {message}"))
        })?;
        Ok(default_branch)
    }

    /// Prove a repository path is absent from the exact commit's tree.
    ///
    /// A contents 404 alone is ambiguous: the commit may be unresolved or not
    /// visible. This walks non-recursive Git trees from the commit, one exact
    /// path segment at a time. `Ok(true)` means the final path is conclusively
    /// absent. `Ok(false)` means the path exists (including as a directory).
    /// Truncated, ambiguous, unreadable, or non-directory intermediate trees
    /// return an error instead of guessing absence.
    pub async fn prove_path_absent_at_commit(
        &self,
        repo: &Repo,
        commit: &str,
        path: &[&str],
        auth: &Auth,
    ) -> Result<bool, Error> {
        if !is_git_sha(commit) {
            return Err(Error::InvalidRequest(
                "commit is not a git object id".into(),
            ));
        }
        if path.is_empty()
            || path.iter().any(|segment| {
                segment.is_empty() || matches!(*segment, "." | "..") || segment.contains('/')
            })
        {
            return Err(Error::InvalidRequest(
                "tree path segments must be non-empty names".into(),
            ));
        }

        let mut tree_sha = commit.to_owned();
        for (index, segment) in path.iter().enumerate() {
            let tree = self
                .send::<GitTree>(endpoints::get_git_tree(repo, &tree_sha, false)?, auth)
                .await?
                .body;
            if tree.sha != tree_sha {
                return Err(Error::UnexpectedResponse(
                    "GitHub returned a different tree than requested".into(),
                ));
            }
            if tree.truncated {
                return Err(Error::Incomplete(
                    "git tree was truncated; absence is unproven".into(),
                ));
            }
            let mut names = std::collections::BTreeSet::new();
            for entry in &tree.tree {
                if entry.path.is_empty()
                    || matches!(entry.path.as_str(), "." | "..")
                    || entry.path.contains(['/', '\0'])
                    || !is_git_sha(&entry.sha)
                    || !matches!(
                        (entry.object_type.as_str(), entry.mode.as_str()),
                        ("tree", "040000")
                            | ("blob", "100644" | "100755" | "120000")
                            | ("commit", "160000")
                    )
                {
                    return Err(Error::UnexpectedResponse(
                        "invalid non-recursive tree entry".into(),
                    ));
                }
                if !names.insert(entry.path.as_str()) {
                    return Err(Error::Ambiguous("tree contains duplicate entries".into()));
                }
            }
            let Some(entry) = tree.tree.iter().find(|entry| entry.path == *segment) else {
                return Ok(true);
            };
            if index + 1 == path.len() {
                return Ok(false);
            }
            if entry.object_type != "tree" {
                return Err(Error::UnexpectedResponse(format!(
                    "tree path component `{segment}` is not a directory"
                )));
            }
            tree_sha = entry.sha.clone();
        }
        Err(Error::UnexpectedResponse(
            "tree path proof ended without a result".into(),
        ))
    }

    async fn send_raw(&self, request: ApiRequest, auth: &Auth) -> Result<RawResponse, Error> {
        let raw = self.send_raw_unchecked(request, auth).await?;
        if !(200..=299).contains(&raw.status) {
            return Err(Error::Api(api_error(
                raw.status,
                &raw.headers,
                &raw.body,
                Some(auth.bearer()),
            )));
        }
        Ok(raw)
    }

    /// Send one request, following only redirects the request opted into.
    ///
    /// The transport never follows redirects. This loop validates any
    /// `Location` before sending again, always keeps the fixed API origin, and
    /// returns the final non-redirect response even when it is a 4xx/5xx so a
    /// caller can classify a documented 404 separately from transient errors.
    async fn send_raw_unchecked(
        &self,
        request: ApiRequest,
        auth: &Auth,
    ) -> Result<RawResponse, Error> {
        auth.validate()?;
        let mut url = request.url()?;
        let mut redirects = 0_u8;
        loop {
            let mut headers = Vec::with_capacity(5 + request.headers.len());
            headers.push(("accept".into(), "application/vnd.github+json".to_owned()));
            headers.push(("x-github-api-version".into(), GITHUB_API_VERSION.to_owned()));
            headers.push(("user-agent".into(), self.user_agent.clone()));
            headers.push(("authorization".into(), format!("Bearer {}", auth.bearer())));
            if request.body.is_some() {
                headers.push(("content-type".into(), "application/json".to_owned()));
            }
            headers.extend(request.headers.iter().cloned());

            let transport_request = TransportRequest {
                method: request.method,
                url: url.clone(),
                headers,
                body: request.body.clone(),
                follow_redirects: false,
                observe_only: request.observe_only,
                timeout_ms: request.timeout_ms,
            };

            let response = self
                .transport
                .send(transport_request)
                .await
                .map_err(|error| {
                    Error::Transport(TransportError::new(sanitize_message_with_secret(
                        error.message(),
                        Some(auth.bearer()),
                    )))
                })?;

            if !(100..=599).contains(&response.status) {
                return Err(Error::UnexpectedResponse(format!(
                    "transport returned invalid HTTP status {}",
                    response.status
                )));
            }
            if (300..=399).contains(&response.status) {
                let followable = response.status == 301;
                if request.redirect_limit == 0 || !followable || redirects >= request.redirect_limit
                {
                    return Err(Error::RedirectRefused {
                        status: response.status,
                    });
                }
                let location = header_value(&response.headers, "location").ok_or_else(|| {
                    Error::UnexpectedResponse("redirect response has no Location header".into())
                })?;
                let next = same_origin_documented_redirect(location, response.status)?;
                if next == url {
                    return Err(Error::UnexpectedResponse(
                        "redirect did not advance the request URL".into(),
                    ));
                }
                url = next;
                redirects += 1;
                continue;
            }

            let final_path = api_path_from_url(&url)?;
            return Ok(RawResponse {
                status: response.status,
                headers: response.headers,
                body: response.body,
                final_path,
                redirects,
            });
        }
    }
}

struct RawResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    final_path: String,
    redirects: u8,
}

#[derive(serde::Deserialize)]
struct InstallationRepositoriesPage {
    total_count: u64,
    repositories: Vec<RepositorySummary>,
}

#[derive(serde::Deserialize)]
struct ApiErrorBody {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    documentation_url: Option<String>,
}

fn api_error(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    secret: Option<&str>,
) -> ApiError {
    let parsed: Option<ApiErrorBody> = serde_json::from_slice(body).ok();
    let message = parsed
        .as_ref()
        .and_then(|body| body.message.clone())
        .filter(|message| !message.trim().is_empty())
        .unwrap_or_else(|| {
            if body.is_empty() {
                format!("GitHub returned HTTP {status}")
            } else {
                String::from_utf8_lossy(body).into_owned()
            }
        });
    let message = sanitize_message_with_secret(&message, secret);
    let documentation_url = parsed
        .and_then(|body| body.documentation_url)
        .filter(|url| {
            url.starts_with("https://docs.github.com/")
                || url.starts_with("https://developer.github.com/")
        });

    let retry_after_seconds =
        header_value(headers, "retry-after").and_then(|value| value.parse().ok());
    let rate_limit_reset = header_value(headers, "x-ratelimit-reset")
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .map(str::to_owned);
    let rate_limit_exhausted =
        header_value(headers, "x-ratelimit-remaining").is_some_and(|value| value.trim() == "0");
    let kind = match status {
        401 => ApiErrorKind::Unauthorized,
        403 if rate_limit_exhausted || retry_after_seconds.is_some() => ApiErrorKind::RateLimited,
        403 => ApiErrorKind::Forbidden,
        404 => ApiErrorKind::NotFound,
        409 => ApiErrorKind::Conflict,
        422 => ApiErrorKind::Unprocessable,
        429 => ApiErrorKind::RateLimited,
        500..=599 => ApiErrorKind::Server,
        _ => ApiErrorKind::Unknown,
    };

    ApiError {
        status,
        kind,
        message,
        documentation_url,
        retry_after_seconds,
        rate_limit_reset,
    }
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// Validate an opted-in redirect target.
///
/// Only the fixed API origin is accepted, and the target must stay on the
/// documented repository installation route shape. Anything else is refused
/// before another request is built, so the App JWT never leaves the configured
/// origin and an undocumented numeric route can never become negative proof.
fn same_origin_documented_redirect(location: &str, status: u16) -> Result<String, Error> {
    let location = location.trim();
    if location.is_empty()
        || location
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        || location.contains(['#', '\\', '?'])
    {
        return Err(Error::RedirectRefused { status });
    }
    let target = if let Some(rest) = location.strip_prefix(API_BASE_URL) {
        if !rest.starts_with('/') || rest.starts_with("//") {
            return Err(Error::RedirectRefused { status });
        }
        location.to_owned()
    } else if location.starts_with('/') && !location.starts_with("//") {
        format!("{API_BASE_URL}{location}")
    } else {
        return Err(Error::RedirectRefused { status });
    };
    let path = target
        .strip_prefix(API_BASE_URL)
        .ok_or(Error::RedirectRefused { status })?;
    if validate_api_path(path).is_err() || !is_repository_installation_path(path) {
        return Err(Error::RedirectRefused { status });
    }
    Ok(target)
}

/// Whether `path` is exactly the documented repository installation route.
fn is_repository_installation_path(path: &str) -> bool {
    let mut segments = path.split('/');
    if segments.next() != Some("") {
        return false;
    }
    match (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) {
        (Some("repos"), Some(owner), Some(repo), Some("installation"), None) => {
            crate::validate::validate_repo_component(owner).is_ok()
                && crate::validate::validate_repo_component(repo).is_ok()
                && !owner.contains('%')
                && !repo.contains('%')
        }
        _ => false,
    }
}

/// The path portion of a validated URL on the fixed API origin.
fn api_path_from_url(url: &str) -> Result<String, Error> {
    let rest = url.strip_prefix(API_BASE_URL).ok_or_else(|| {
        Error::UnexpectedResponse("request URL left the GitHub API origin".into())
    })?;
    let path = rest.split_once('?').map_or(rest, |(path, _)| path);
    if !path.starts_with('/') || path.is_empty() {
        return Err(Error::UnexpectedResponse(
            "request URL has no API path".into(),
        ));
    }
    Ok(path.to_owned())
}

fn parse_link_header(
    value: &str,
    current_page: u32,
    request_path: &str,
) -> Result<PageInfo, Error> {
    let mut next = None;
    let mut last = None;

    for part in value.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (target, parameters) = part
            .split_once(';')
            .ok_or_else(|| Error::Incomplete("malformed Link header".into()))?;
        let target = target.trim();
        let target = target
            .strip_prefix('<')
            .and_then(|target| target.strip_suffix('>'))
            .ok_or_else(|| Error::Incomplete("malformed Link target".into()))?;
        let mut rels: Vec<&str> = Vec::new();
        for parameter in parameters.split(';') {
            let Some((name, value)) = parameter.trim().split_once('=') else {
                continue;
            };
            if name.trim().eq_ignore_ascii_case("rel") {
                let value = value.trim().trim_matches('"');
                rels.extend(value.split_ascii_whitespace());
            }
        }
        let wants_next = rels.iter().any(|rel| rel.eq_ignore_ascii_case("next"));
        let wants_last = rels.iter().any(|rel| rel.eq_ignore_ascii_case("last"));
        if !wants_next && !wants_last {
            // Real Link headers include prev/first with lower page numbers.
            // Unused relations must not fail the forward-page checks.
            continue;
        }

        let page = page_from_link_url(target, current_page, request_path)?;
        if wants_next && next.replace(page).is_some() {
            return Err(Error::Incomplete("multiple next links".into()));
        }
        if wants_last {
            last = Some(page);
        }
    }

    Ok(PageInfo { next, last })
}

fn page_from_link_url(url: &str, current_page: u32, request_path: &str) -> Result<u32, Error> {
    let rest = url
        .strip_prefix("https://api.github.com/")
        .ok_or_else(|| Error::Incomplete("pagination link is not an api.github.com URL".into()))?;
    if rest.contains('#') {
        return Err(Error::Incomplete("pagination link has a fragment".into()));
    }
    let (path, query) = rest
        .split_once('?')
        .map_or((rest, ""), |(path, query)| (path, query));
    // GitHub may canonicalize the repository prefix. Only the page is used;
    // pagination still sends the original request with its original filters.
    if !request_path.is_empty()
        && request_path.strip_prefix('/') != Some(path)
        && !matches!(
            (
                request_path.strip_prefix("/repos/").and_then(|path| path.splitn(3, '/').nth(2)),
                path.strip_prefix("repositories/").and_then(|path| path.split_once('/')),
            ),
            (Some(expected), Some((id, suffix)))
                if id.parse::<u64>().is_ok_and(|id| id > 0)
                    && id.bytes().all(|byte| byte.is_ascii_digit())
                    && expected == suffix
        )
    {
        return Err(Error::Incomplete(
            "pagination link changed the request path".into(),
        ));
    }
    let mut page = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = pair
            .split_once('=')
            .ok_or_else(|| Error::Incomplete("malformed pagination query".into()))?;
        if name == "page" {
            if page.is_some() {
                return Err(Error::Incomplete(
                    "pagination link has duplicate page parameters".into(),
                ));
            }
            let parsed = value
                .parse::<u32>()
                .ok()
                .filter(|page| *page > 0)
                .ok_or_else(|| Error::Incomplete("pagination page is invalid".into()))?;
            page = Some(parsed);
        }
    }
    let page = page.ok_or_else(|| Error::Incomplete("pagination link has no page".into()))?;
    if page <= current_page {
        return Err(Error::Incomplete("pagination link did not advance".into()));
    }
    Ok(page)
}

fn validate_api_path(path: &str) -> Result<(), Error> {
    if path.is_empty() || !path.starts_with('/') || path.starts_with("//") {
        return Err(Error::InvalidRequest(
            "API path must start with exactly one `/`".into(),
        ));
    }
    if path.len() > 8192 {
        return Err(Error::InvalidRequest("API path is too long".into()));
    }
    if path.contains(['?', '#', '\\']) {
        return Err(Error::InvalidRequest(
            "API path must not contain `?`, `#`, or `\\`".into(),
        ));
    }
    let body = &path[1..];
    if body.is_empty() || body.ends_with('/') {
        return Err(Error::InvalidRequest(
            "API path has an empty segment".into(),
        ));
    }
    for segment in body.split('/') {
        if segment.is_empty() || matches!(segment, "." | "..") {
            return Err(Error::InvalidRequest(
                "API path has a forbidden segment".into(),
            ));
        }
        if segment
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(Error::InvalidRequest(
                "API path contains whitespace or a control character".into(),
            ));
        }
        validate_percent_escapes(segment)?;
        let lowercase = segment.to_ascii_lowercase();
        if lowercase.contains("%2e") || lowercase.contains("%5c") || lowercase.contains("%00") {
            return Err(Error::InvalidRequest(
                "API path contains a forbidden escape".into(),
            ));
        }
    }
    Ok(())
}

fn validate_percent_escapes(segment: &str) -> Result<(), Error> {
    let bytes = segment.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return Err(Error::InvalidRequest(
                    "API path has a malformed percent escape".into(),
                ));
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    Ok(())
}

fn validate_query_name(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase())
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(Error::InvalidRequest(
            "query parameter name is invalid".into(),
        ));
    }
    Ok(())
}

fn validate_query_value(value: &str) -> Result<(), Error> {
    if value.chars().any(char::is_control) {
        return Err(Error::InvalidRequest(
            "query parameter value contains a control character".into(),
        ));
    }
    Ok(())
}

fn validate_header_name(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || name.len() > 128
        || !name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
    {
        return Err(Error::InvalidRequest("header name is invalid".into()));
    }
    Ok(())
}

fn validate_header_value(value: &str) -> Result<(), Error> {
    if value.chars().any(|character| character.is_control()) {
        return Err(Error::InvalidRequest(
            "header value contains a control character".into(),
        ));
    }
    Ok(())
}

fn is_reserved_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization"
            | "host"
            | "content-length"
            | "content-type"
            | "transfer-encoding"
            | "connection"
            | "cookie"
            | "proxy-authorization"
    )
}

fn is_sensitive_header(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "accept" | "content-type" | "x-github-api-version" | "user-agent"
    )
}

struct RedactedHeaders<'a>(&'a [(String, String)]);

impl fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = formatter.debug_map();
        for (name, value) in self.0 {
            if is_sensitive_header(name) {
                map.entry(name, &"***");
            } else {
                map.entry(name, value);
            }
        }
        map.finish()
    }
}

fn push_percent_encoded(output: &mut String, value: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            output.push(byte as char);
        } else {
            output.push('%');
            output.push(HEX[(byte >> 4) as usize] as char);
            output.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
}

/// Encode one URL path component.
pub(crate) fn encode_path_component(value: &str) -> Result<String, Error> {
    if value.is_empty() {
        return Err(Error::InvalidRequest("path component is empty".into()));
    }
    if matches!(value, "." | "..") {
        return Err(Error::InvalidRequest("path component is not a name".into()));
    }
    if value.chars().any(char::is_control) {
        return Err(Error::InvalidRequest(
            "path component contains a control character".into(),
        ));
    }
    let mut output = String::with_capacity(value.len());
    push_percent_encoded(&mut output, value);
    Ok(output)
}

/// Encode a branch or ref path while preserving `/` separators.
pub(crate) fn encode_ref_path(value: &str) -> Result<String, Error> {
    validate_ref_path(value).map_err(|message| Error::InvalidRequest(message.to_owned()))?;
    let mut output = String::with_capacity(value.len());
    for (index, component) in value.split('/').enumerate() {
        if index > 0 {
            output.push('/');
        }
        output.push_str(&encode_path_component(component)?);
    }
    Ok(output)
}

/// Encode a repository-relative file path while preserving `/` separators.
pub(crate) fn encode_file_path(value: &str) -> Result<String, Error> {
    crate::validate::validate_repo_path(value)
        .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
    let mut output = String::with_capacity(value.len());
    for (index, component) in value.split('/').enumerate() {
        if index > 0 {
            output.push('/');
        }
        output.push_str(&encode_path_component(component)?);
    }
    Ok(output)
}

/// Remove the `refs/` prefix and encode a full ref path for `/git/ref/...`.
pub(crate) fn encode_full_ref_path(value: &str) -> Result<String, Error> {
    crate::validate::validate_full_ref(value)
        .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
    let rest = value
        .strip_prefix("refs/")
        .ok_or_else(|| Error::InvalidRequest("ref must start with `refs/`".into()))?;
    encode_ref_path(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_urls_are_fixed_to_github() {
        let request = ApiRequest::get("/repos/o/r/pulls").unwrap();
        assert_eq!(
            request.url().unwrap(),
            "https://api.github.com/repos/o/r/pulls"
        );
        assert!(ApiRequest::get("https://evil.example/repos").is_err());
        assert!(ApiRequest::get("//evil.example/repos").is_err());
        assert!(ApiRequest::get("/repos/../x").is_err());
        assert!(ApiRequest::get("/repos/o/r?x=1").is_err());
    }

    #[test]
    fn query_values_are_encoded() {
        let request = ApiRequest::get("/repos/o/r/check-runs")
            .unwrap()
            .with_query("check_name", "a b&c")
            .unwrap();
        assert_eq!(
            request.url().unwrap(),
            "https://api.github.com/repos/o/r/check-runs?check_name=a%20b%26c"
        );
    }

    #[test]
    fn authorization_header_is_reserved() {
        assert!(
            ApiRequest::get("/x")
                .unwrap()
                .with_header("Authorization", "x")
                .is_err()
        );
    }

    #[test]
    fn link_header_ignores_prev_and_first_and_checks_the_next_route() {
        let page = PageInfo::from_headers_for_path(
            &[(
                "Link".into(),
                "<https://api.github.com/repos/o/r/pulls?page=1>; rel=\"prev\", \
                 <https://api.github.com/repos/o/r/pulls?page=3>; rel=\"next\", \
                 <https://api.github.com/repos/o/r/pulls?page=5>; rel=\"last\", \
                 <https://api.github.com/repos/o/r/pulls?page=1>; rel=\"first\""
                    .into(),
            )],
            2,
            "/repos/o/r/pulls",
        )
        .unwrap();
        assert_eq!(page.next, Some(3));
        assert_eq!(page.last, Some(5));

        assert!(
            PageInfo::from_headers_for_path(
                &[(
                    "Link".into(),
                    "<https://api.github.com/repos/o/r/issues?page=3>; rel=\"next\"".into()
                )],
                2,
                "/repos/o/r/pulls"
            )
            .is_err(),
            "a next link on a different route must fail closed"
        );
    }

    #[test]
    fn link_header_requires_advancing_api_urls() {
        let page = PageInfo::from_headers(
            &[(
                "Link".into(),
                "<https://api.github.com/repos/o/r/pulls?page=2>; rel=\"next\", <https://api.github.com/repos/o/r/pulls?page=4>; rel=\"last\"".into(),
            )],
            1,
        )
        .unwrap();
        assert_eq!(page.next, Some(2));
        assert_eq!(page.last, Some(4));

        assert!(
            PageInfo::from_headers(
                &[(
                    "Link".into(),
                    "<https://evil.example/pulls?page=2>; rel=\"next\"".into()
                )],
                1
            )
            .is_err()
        );
        assert!(
            PageInfo::from_headers(
                &[(
                    "Link".into(),
                    "<https://api.github.com/pulls?page=1>; rel=\"next\"".into()
                )],
                1
            )
            .is_err()
        );
    }
}
