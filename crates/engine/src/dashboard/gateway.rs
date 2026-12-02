// SPDX-License-Identifier: AGPL-3.0-only
//! Runtime-neutral GitHub boundary for the dashboard.
//!
//! The engine never talks HTTP. A runtime adapter implements this trait with
//! its transport and credential handling. The OAuth exchange returns only the
//! verified identity: the implementation must drop the access token before
//! returning, and must never log or persist credential values.
//!
//! Every authenticated gateway operation carries the signed numeric account
//! identity. A login alone is not an authorisation subject: it can be renamed
//! or recycled, so adapters must compare it with GitHub's numeric `user.id`
//! before granting access or caching a permission.
//!
//! A [`RepoGrant`] is one coherent, based-on-today GitHub result. It carries
//! the signed numeric user, the installation and repository numeric ids, the
//! canonical owner/repo and the collaborator permission. Runtimes relay the
//! numeric repository id from this grant directly; they must not maintain a
//! separate slug -> numeric-id cache, because an old slug can be reused by a
//! different repository.

use std::future::Future;
use std::pin::Pin;

use super::policy::Permission;
use super::setup::{SetupCheck, SetupContext};

/// A repository path component pair.
///
/// The adapter validates GitHub naming rules; the engine only needs a stable,
/// case-insensitive identity for caching and lookups.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RepoRef {
    pub owner: String,
    pub repo: String,
}

impl RepoRef {
    pub fn new(owner: impl Into<String>, repo: impl Into<String>) -> Self {
        Self {
            owner: owner.into(),
            repo: repo.into(),
        }
    }

    /// Lowercase identity used for permission-cache keys.
    pub fn cache_key(&self) -> String {
        format!(
            "{}/{}",
            self.owner.to_ascii_lowercase(),
            self.repo.to_ascii_lowercase()
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserIdentity {
    /// GitHub numeric user ID. Stable across renames and used as the
    /// authorisation subject when querying collaborator permissions.
    pub id: u64,
    /// GitHub login. Used for display and as the collaborator lookup name;
    /// every successful lookup must also match [`Self::id`].
    pub login: String,
}

/// One verified repository authorization.
///
/// All fields come from the same GitHub grant resolution. The numeric ids are
/// the relay identity; `repo` is GitHub's canonical owner/repo at that moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoGrant {
    /// Signed numeric user id this grant was resolved for.
    pub user_id: u64,
    /// Installation that owns the repository, from the exact list/mint result.
    pub installation_id: u64,
    /// Numeric repository id. This is also the durable-object identity.
    pub repository_id: u64,
    /// Canonical owner/repo returned by GitHub for this numeric repository.
    pub repo: RepoRef,
    /// Collaborator permission for `user_id` on this exact repository.
    pub permission: Permission,
}

impl RepoGrant {
    /// Validate that this grant authorizes exactly the signed user and the
    /// requested repository.
    ///
    /// A zero or mismatched numeric identity fails closed. The canonical name
    /// comparison is case-insensitive because GitHub owner/repo names are.
    pub fn verify(&self, user_id: u64, requested: &RepoRef) -> Result<(), GatewayError> {
        if self.user_id == 0
            || user_id == 0
            || self.user_id != user_id
            || self.installation_id == 0
            || self.repository_id == 0
            || self.repo.cache_key() != requested.cache_key()
        {
            return Err(GatewayError::NotFound);
        }
        Ok(())
    }
}

/// One open pull request shown by the console's add picker.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OpenPull {
    pub number: u64,
    pub title: String,
    pub author: String,
    pub draft: bool,
    pub base_ref: String,
}

/// One page of repository discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoPage {
    pub grants: Vec<RepoGrant>,
    /// Adapter-private continuation state. The dashboard service signs and
    /// expiring-binds this value to the session user before putting it in a
    /// `Link` header.
    pub next_cursor: Option<String>,
}

/// Per-page call limits supplied by the service.
///
/// The Cloudflare Worker has a hard 50-subrequest limit on the Free plan. The
/// service uses a conservative 40-call budget: [`Self::max_calls`] bounds the
/// GitHub calls made while discovering/denying candidates, and
/// [`Self::max_grants`] bounds the repository summaries the backend may still
/// have to fetch for this page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepoListLimits {
    pub max_calls: usize,
    pub max_grants: usize,
}

/// GitHub boundary failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GatewayError {
    /// The OAuth grant itself is invalid. The caller maps this to 401.
    Unauthorized,
    /// The repository/account does not exist or is not visible to the App.
    /// Never distinguish this from an upstream failure.
    NotFound,
    /// Transport, 5xx, rate limit, an invalid installation credential or any
    /// other upstream failure. Never a 404 substitute.
    Upstream,
}

impl std::fmt::Display for GatewayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized => formatter.write_str("github authorization failed"),
            Self::NotFound => formatter.write_str("github resource not found"),
            Self::Upstream => formatter.write_str("github upstream failure"),
        }
    }
}

impl std::error::Error for GatewayError {}

/// How a permission lookup may be cached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionRequest {
    /// A read (non-mutating) endpoint. The service may cache the resolved
    /// grant for 60s, whatever its permission level.
    Cached,
    /// A mutating endpoint. Always resolved against the current state and
    /// never reads or writes the cache.
    Fresh,
}

/// The injected GitHub operations the dashboard service needs.
pub trait GitHubGateway: Send + Sync {
    /// Exchange an OAuth authorization code for a verified identity.
    ///
    /// Implementations must discard the access token before returning and
    /// must not expose it through `Debug`, errors, logs or storage.
    fn exchange_code<'a>(
        &'a self,
        code: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<UserIdentity, GatewayError>> + Send + 'a>>;

    /// Enumerate repositories the authenticated user can at least read.
    ///
    /// Adapters must resolve each repository's collaborator permission and
    /// require its numeric `user.id` to equal `identity.id`. The page must
    /// contain at most `limits.max_grants` grants, and must spend at most
    /// `limits.max_calls` outgoing GitHub calls; if work remains, it must
    /// return `next_cursor` instead of truncating silently.
    fn list_repositories<'a>(
        &'a self,
        identity: &'a UserIdentity,
        cursor: Option<&'a str>,
        limits: RepoListLimits,
    ) -> Pin<Box<dyn Future<Output = Result<RepoPage, GatewayError>> + Send + 'a>>;

    /// Resolve one coherent repository grant for the authenticated numeric
    /// identity. A login match alone is never sufficient, and a redirect or
    /// canonical mismatch must fail closed.
    fn grant<'a>(
        &'a self,
        identity: &'a UserIdentity,
        repo: &'a RepoRef,
    ) -> Pin<Box<dyn Future<Output = Result<RepoGrant, GatewayError>> + Send + 'a>>;

    /// Read-only setup evidence with the App's existing credentials.
    fn setup_checks<'a>(
        &'a self,
        _grant: &'a RepoGrant,
        _context: &'a SetupContext,
        _now_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SetupCheck>, GatewayError>> + Send + 'a>> {
        Box::pin(async move { Ok(super::setup::unavailable_remote()) })
    }

    /// List open pull requests for the add picker using the already verified
    /// grant. Implementations use a repository-scoped installation token and
    /// return at most `limit` bounded summaries. `query` filters number/title
    /// locally; it is never sent to GitHub.
    fn open_pull_requests<'a>(
        &'a self,
        grant: &'a RepoGrant,
        query: &'a str,
        limit: usize,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<OpenPull>, GatewayError>> + Send + 'a>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_identity_is_case_insensitive_for_caches() {
        let repo = RepoRef::new("Acme", "Demo");
        assert_eq!(repo.cache_key(), "acme/demo");
    }

    #[test]
    fn identity_key_includes_the_numeric_id() {
        let first = UserIdentity {
            id: 7,
            login: "alice".into(),
        };
        let recycled_login = UserIdentity {
            id: 8,
            login: "alice".into(),
        };
        assert_ne!(first, recycled_login);
    }

    #[test]
    fn a_grant_must_match_the_signed_user_and_requested_slug() {
        let requested = RepoRef::new("acme", "demo");
        let grant = RepoGrant {
            user_id: 7,
            installation_id: 11,
            repository_id: 42,
            repo: RepoRef::new("acme", "demo"),
            permission: Permission::Read,
        };
        assert_eq!(grant.verify(7, &requested), Ok(()));
        assert_eq!(
            grant.verify(8, &requested),
            Err(GatewayError::NotFound),
            "a recycled login is not the signed account"
        );
        assert_eq!(
            grant.verify(7, &RepoRef::new("acme", "renamed"),),
            Err(GatewayError::NotFound),
            "a stale slug never authorizes the numeric repository behind it"
        );
        for broken in [
            RepoGrant {
                user_id: 0,
                ..grant.clone()
            },
            RepoGrant {
                installation_id: 0,
                ..grant.clone()
            },
            RepoGrant {
                repository_id: 0,
                ..grant.clone()
            },
        ] {
            assert_eq!(broken.verify(7, &requested), Err(GatewayError::NotFound));
        }
    }
}

/// Test/development gateway with fixed answers.
///
/// Production runtimes must implement [`GitHubGateway`] with real GitHub
/// calls. This helper exists so the auth, CSRF and permission matrix can be
/// exercised without network access. Grants are keyed by numeric ID *and*
/// login, so a session whose login now resolves to another account is denied.
pub mod stub {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Mutex;

    #[derive(Clone)]
    struct StoredGrant {
        identity: UserIdentity,
        grant: RepoGrant,
    }

    #[derive(Clone, Default)]
    pub struct StubGateway {
        grants: std::sync::Arc<Mutex<BTreeMap<String, StoredGrant>>>,
        overrides: std::sync::Arc<Mutex<BTreeMap<String, RepoGrant>>>,
        fixed_grants: std::sync::Arc<Mutex<Vec<RepoGrant>>>,
        pages: std::sync::Arc<Mutex<Vec<RepoPage>>>,
        permission_calls: std::sync::Arc<AtomicUsize>,
        exchange_calls: std::sync::Arc<AtomicUsize>,
        next_repository_id: std::sync::Arc<AtomicU64>,
        setup_checks: std::sync::Arc<Mutex<Vec<SetupCheck>>>,
        setup_calls: std::sync::Arc<AtomicUsize>,
        open_pulls: std::sync::Arc<Mutex<Vec<OpenPull>>>,
    }

    impl StubGateway {
        pub fn new() -> Self {
            Self::default()
        }

        /// Allow one numeric identity (ID and login) to access `repo`.
        pub fn allow(
            self,
            user_id: u64,
            login: &str,
            repo: RepoRef,
            permission: Permission,
        ) -> Self {
            let key = permission_key(user_id, &repo);
            let mut grants = self.grants.lock().unwrap();
            let repository_id = grants
                .get(&key)
                .map(|stored| stored.grant.repository_id)
                .unwrap_or_else(|| self.next_repository_id.fetch_add(1, Ordering::SeqCst) + 1);
            grants.insert(
                key,
                StoredGrant {
                    identity: UserIdentity {
                        id: user_id,
                        login: login.to_owned(),
                    },
                    grant: RepoGrant {
                        user_id,
                        installation_id: 1,
                        repository_id,
                        repo,
                        permission,
                    },
                },
            );
            drop(grants);
            self
        }

        /// Supply the open pull requests the picker API returns.
        pub fn with_open_pulls(self, pulls: Vec<OpenPull>) -> Self {
            *self.open_pulls.lock().unwrap() = pulls;
            self
        }

        /// Allow an already-built grant for tests that need exact numeric ids.
        pub fn allow_grant(self, identity: UserIdentity, grant: RepoGrant) -> Self {
            self.grants.lock().unwrap().insert(
                permission_key(identity.id, &grant.repo),
                StoredGrant { identity, grant },
            );
            self
        }

        /// Return `grant` whenever `requested` is looked up, even when its
        /// canonical repo differs. Used to prove the service fails closed.
        pub fn override_grant(self, requested: RepoRef, grant: RepoGrant) -> Self {
            self.overrides
                .lock()
                .unwrap()
                .insert(requested.cache_key(), grant);
            self
        }

        /// Set the grants returned by `list_repositories`, filtered by the
        /// stored numeric/login permission exactly like `grant`.
        pub fn with_grants(self, grants: Vec<RepoGrant>) -> Self {
            *self.fixed_grants.lock().unwrap() = grants;
            self.pages.lock().unwrap().clear();
            self
        }

        /// Set the exact pages returned by `list_repositories`. The cursor is
        /// the next page index. Used to exercise denied/empty pages.
        pub fn with_pages(self, pages: Vec<RepoPage>) -> Self {
            *self.pages.lock().unwrap() = pages;
            self
        }

        pub fn permission_calls(&self) -> usize {
            self.permission_calls.load(Ordering::SeqCst)
        }

        pub fn exchange_calls(&self) -> usize {
            self.exchange_calls.load(Ordering::SeqCst)
        }

        pub fn with_setup_checks(self, checks: Vec<SetupCheck>) -> Self {
            *self.setup_checks.lock().unwrap() = checks;
            self
        }

        pub fn setup_calls(&self) -> usize {
            self.setup_calls.load(Ordering::SeqCst)
        }

        pub fn revoke(&self, user_id: u64, repo: &RepoRef) {
            self.grants
                .lock()
                .unwrap()
                .remove(&permission_key(user_id, repo));
        }
    }

    fn permission_key(user_id: u64, repo: &RepoRef) -> String {
        format!("{user_id}|{}", repo.cache_key())
    }

    impl GitHubGateway for StubGateway {
        fn exchange_code<'a>(
            &'a self,
            code: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<UserIdentity, GatewayError>> + Send + 'a>> {
            Box::pin(async move {
                self.exchange_calls.fetch_add(1, Ordering::SeqCst);
                if code == "valid-code" {
                    Ok(UserIdentity {
                        id: 7,
                        login: "alice".into(),
                    })
                } else {
                    Err(GatewayError::Unauthorized)
                }
            })
        }

        fn list_repositories<'a>(
            &'a self,
            identity: &'a UserIdentity,
            cursor: Option<&'a str>,
            limits: RepoListLimits,
        ) -> Pin<Box<dyn Future<Output = Result<RepoPage, GatewayError>> + Send + 'a>> {
            Box::pin(async move {
                let index = match cursor {
                    Some(value) => value.parse::<usize>().map_err(|_| GatewayError::Upstream)?,
                    None => 0,
                };
                let pages = self.pages.lock().unwrap();
                if !pages.is_empty() {
                    if index >= pages.len() {
                        return Err(GatewayError::Upstream);
                    }
                    let page = pages[index].clone();
                    if page.grants.len() > limits.max_grants {
                        return Err(GatewayError::Upstream);
                    }
                    return Ok(RepoPage {
                        grants: page.grants,
                        next_cursor: (index + 1 < pages.len()).then(|| (index + 1).to_string()),
                    });
                }
                drop(pages);
                let grants = self.grants.lock().unwrap();
                let fixed = self.fixed_grants.lock().unwrap();
                let mut page = if fixed.is_empty() {
                    grants
                        .values()
                        .filter(|stored| stored.identity == *identity)
                        .map(|stored| stored.grant.clone())
                        .take(limits.max_grants.saturating_add(1))
                        .collect::<Vec<_>>()
                } else {
                    fixed
                        .iter()
                        .filter(|grant| {
                            grants
                                .get(&permission_key(identity.id, &grant.repo))
                                .is_some_and(|stored| stored.identity == *identity)
                        })
                        .take(limits.max_grants.saturating_add(1))
                        .cloned()
                        .collect::<Vec<_>>()
                };
                if page.len() > limits.max_grants {
                    return Err(GatewayError::Upstream);
                }
                page.sort_by(|left, right| left.repo.cache_key().cmp(&right.repo.cache_key()));
                Ok(RepoPage {
                    grants: page,
                    next_cursor: None,
                })
            })
        }

        fn setup_checks<'a>(
            &'a self,
            _grant: &'a RepoGrant,
            _context: &'a SetupContext,
            _now_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<SetupCheck>, GatewayError>> + Send + 'a>>
        {
            Box::pin(async move {
                self.setup_calls.fetch_add(1, Ordering::SeqCst);
                let checks = self.setup_checks.lock().unwrap().clone();
                Ok(if checks.is_empty() {
                    crate::dashboard::setup::unavailable_remote()
                } else {
                    checks
                })
            })
        }

        fn grant<'a>(
            &'a self,
            identity: &'a UserIdentity,
            repo: &'a RepoRef,
        ) -> Pin<Box<dyn Future<Output = Result<RepoGrant, GatewayError>> + Send + 'a>> {
            Box::pin(async move {
                self.permission_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(grant) = self
                    .overrides
                    .lock()
                    .unwrap()
                    .get(&repo.cache_key())
                    .cloned()
                {
                    return Ok(grant);
                }
                self.grants
                    .lock()
                    .unwrap()
                    .get(&permission_key(identity.id, repo))
                    .filter(|stored| stored.identity == *identity)
                    .map(|stored| stored.grant.clone())
                    .ok_or(GatewayError::NotFound)
            })
        }

        fn open_pull_requests<'a>(
            &'a self,
            _grant: &'a RepoGrant,
            query: &'a str,
            limit: usize,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<OpenPull>, GatewayError>> + Send + 'a>>
        {
            Box::pin(async move {
                let query = query.to_ascii_lowercase();
                let mut pulls = self
                    .open_pulls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|pull| {
                        query.is_empty()
                            || pull.number.to_string().contains(&query)
                            || pull.title.to_ascii_lowercase().contains(&query)
                    })
                    .take(limit)
                    .cloned()
                    .collect::<Vec<_>>();
                pulls.sort_by_key(|pull| pull.number);
                Ok(pulls)
            })
        }
    }
}
