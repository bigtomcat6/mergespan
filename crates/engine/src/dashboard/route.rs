// SPDX-License-Identifier: AGPL-3.0-only
//! Route classification shared by every runtime.
//!
//! [`classify_public`] is the single source of truth for which paths are
//! reachable without authentication. It preserves the existing webhook/health
//! contract exactly and adds only the dashboard's public surface:
//!
//! * page paths (`/`, `/{owner}/{repo}`, and the two drill-down suffixes),
//! * `/auth/*` (login and callback; logout requires a session),
//! * `/api/v1/*` (every path under it answers 401 before route matching),
//! * embedded static assets.
//!
//! Unknown paths stay [`PublicRoute::NotFound`], and method mismatches on the
//! existing health/webhook routes remain 404, matching the Worker.

use super::gateway::RepoRef;
use super::http::{percent_decode_path, RequestError};

/// Maximum GitHub owner or repository path component length.
pub const MAX_PATH_SEGMENT: usize = 100;

/// Public route category. Detailed API matching happens after authentication,
/// so unauthenticated callers cannot probe which endpoints exist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicRoute {
    Health,
    Webhook,
    Page,
    Asset,
    Auth,
    Api,
    NotFound,
}

/// Classify a request using only its method and raw path.
pub fn classify_public(method: &str, path: &str) -> PublicRoute {
    match (method, path) {
        ("GET", "/health") => return PublicRoute::Health,
        ("POST", "/webhook") => return PublicRoute::Webhook,
        _ => {}
    }
    if path == "/api/v1" || path.starts_with("/api/v1/") {
        return PublicRoute::Api;
    }
    match (method, path) {
        ("GET", "/auth/login") | ("GET", "/auth/callback") => return PublicRoute::Auth,
        ("POST", "/auth/logout") => return PublicRoute::Auth,
        _ => {}
    }
    // A page pattern wins over the dotted-file heuristic. Repository
    // components may contain dots (`/acme/client.js`), and the service prefers
    // an exact embedded asset before falling back to the SPA document.
    if method == "GET" && is_page_path(path) {
        return PublicRoute::Page;
    }
    if method == "GET" && is_asset_path(path) {
        return PublicRoute::Asset;
    }
    PublicRoute::NotFound
}

/// The dashboard page routes. The frontend uses history routing and the
/// server returns `index.html` for all of them.
fn is_page_path(path: &str) -> bool {
    if path == "/" {
        return true;
    }
    let Some(segments) = path_segments(path) else {
        return false;
    };
    if matches!(
        segments.first().copied(),
        Some("auth" | "api" | "health" | "webhook" | "internal" | "assets" | "mock")
    ) {
        return false;
    }
    match segments.as_slice() {
        [owner, repo] => valid_segment(owner) && valid_segment(repo),
        [owner, repo, page] => {
            valid_segment(owner)
                && valid_segment(repo)
                && matches!(*page, "events" | "diagnostics" | "statistics")
        }
        _ => false,
    }
}

/// Static assets are exact embedded files. A path with a dotted last segment,
/// `/assets/*` or `/mock/*` is an asset; a missing asset is a 404 rather than
/// an SPA document so a browser never executes HTML as JavaScript. Two-segment
/// owner/repository paths are classified as pages first, so a valid dotted
/// repository name is not mistaken for a file; the service still serves an
/// exact embedded asset at that path when one exists.
fn is_asset_path(path: &str) -> bool {
    if path.starts_with("/mock/") || path.starts_with("/assets/") {
        return path_segments(path).is_some();
    }
    match path_segments(path) {
        Some(segments) if !segments.is_empty() => {
            let last = segments.last().expect("checked non-empty");
            last.contains('.')
        }
        _ => false,
    }
}

fn path_segments(path: &str) -> Option<Vec<&str>> {
    let stripped = path.strip_prefix('/')?;
    if stripped.is_empty() {
        return Some(Vec::new());
    }
    if stripped.ends_with('/') {
        return None;
    }
    let segments: Vec<&str> = stripped.split('/').collect();
    if segments
        .iter()
        .any(|segment| segment.is_empty() || *segment == "." || *segment == "..")
    {
        return None;
    }
    Some(segments)
}

fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= MAX_PATH_SEGMENT
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && segment != "."
        && segment != ".."
}

/// Parse a decoded repository path component.
fn parse_repo_segment(raw: &str) -> Result<String, RequestError> {
    let decoded = percent_decode_path(raw)?;
    if !valid_segment(&decoded) {
        return Err(RequestError::InvalidPercentEncoding);
    }
    Ok(decoded)
}

fn parse_pr(raw: &str) -> Result<u64, RequestError> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(RequestError::InvalidPercentEncoding);
    }
    let number: u64 = raw
        .parse()
        .map_err(|_| RequestError::InvalidPercentEncoding)?;
    if number == 0 {
        return Err(RequestError::InvalidPercentEncoding);
    }
    Ok(number)
}

/// A matched API endpoint. Method mismatches are `Unknown`, which is a 404
/// after authentication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiRoute {
    Me,
    Repos,
    State {
        repo: RepoRef,
    },
    Events {
        repo: RepoRef,
    },
    OpenPulls {
        repo: RepoRef,
    },
    PrEvents {
        repo: RepoRef,
        pr: u64,
    },
    EventById {
        repo: RepoRef,
        id: u64,
    },
    Diagnostics {
        repo: RepoRef,
    },
    Stats {
        repo: RepoRef,
    },
    Setup {
        repo: RepoRef,
    },
    StateJson {
        repo: RepoRef,
    },
    Urgent {
        repo: RepoRef,
        pr: u64,
    },
    Dequeue {
        repo: RepoRef,
        pr: u64,
    },
    Reconcile {
        repo: RepoRef,
    },
    Resume {
        repo: RepoRef,
    },
    Enqueue {
        repo: RepoRef,
        pr: u64,
    },
    Pause {
        repo: RepoRef,
    },
    Unpause {
        repo: RepoRef,
    },
    Freeze {
        repo: RepoRef,
    },
    Unfreeze {
        repo: RepoRef,
    },
    /// Any other shape under `/api/v1`.
    Unknown,
}

/// Match an authenticated API request.
pub fn parse_api(method: &str, path: &str) -> Result<ApiRoute, RequestError> {
    let Some(stripped) = path.strip_prefix("/api/v1") else {
        return Ok(ApiRoute::Unknown);
    };
    let Some(rest) = stripped.strip_prefix('/') else {
        return Ok(ApiRoute::Unknown);
    };
    if rest.is_empty() {
        return Ok(ApiRoute::Unknown);
    }
    let segments: Vec<&str> = rest.split('/').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return Ok(ApiRoute::Unknown);
    }
    match (method, segments.as_slice()) {
        ("GET", ["me"]) => Ok(ApiRoute::Me),
        ("GET", ["repos"]) => Ok(ApiRoute::Repos),
        ("GET", ["repos", owner, repo, "state"]) => Ok(ApiRoute::State {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
        }),
        ("GET", ["repos", owner, repo, "events"]) => Ok(ApiRoute::Events {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
        }),
        ("GET", ["repos", owner, repo, "open-prs"]) => Ok(ApiRoute::OpenPulls {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
        }),
        ("GET", ["repos", owner, repo, "prs", pr, "events"]) => Ok(ApiRoute::PrEvents {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
            pr: parse_pr(pr)?,
        }),
        ("GET", ["repos", owner, repo, "events", id]) => Ok(ApiRoute::EventById {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
            id: parse_pr(id)?,
        }),
        ("GET", ["repos", owner, repo, "diagnostics"]) => Ok(ApiRoute::Diagnostics {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
        }),
        ("GET", ["repos", owner, repo, "stats"])
        | ("GET", ["repos", owner, repo, "statistics"]) => Ok(ApiRoute::Stats {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
        }),
        ("GET", ["repos", owner, repo, "setup"]) => Ok(ApiRoute::Setup {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
        }),
        ("GET", ["repos", owner, repo, "diagnostics", "state.json"]) => Ok(ApiRoute::StateJson {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
        }),
        ("POST", ["repos", owner, repo, "prs", pr, "urgent"]) => Ok(ApiRoute::Urgent {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
            pr: parse_pr(pr)?,
        }),
        ("POST", ["repos", owner, repo, "prs", pr, "dequeue"]) => Ok(ApiRoute::Dequeue {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
            pr: parse_pr(pr)?,
        }),
        ("POST", ["repos", owner, repo, "reconcile"]) => Ok(ApiRoute::Reconcile {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
        }),
        ("POST", ["repos", owner, repo, "resume"]) => Ok(ApiRoute::Resume {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
        }),
        ("POST", ["repos", owner, repo, "prs", pr, "add"]) => Ok(ApiRoute::Enqueue {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
            pr: parse_pr(pr)?,
        }),
        ("POST", ["repos", owner, repo, "pause"]) => Ok(ApiRoute::Pause {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
        }),
        ("POST", ["repos", owner, repo, "unpause"]) => Ok(ApiRoute::Unpause {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
        }),
        ("POST", ["repos", owner, repo, "freeze"]) => Ok(ApiRoute::Freeze {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
        }),
        ("POST", ["repos", owner, repo, "unfreeze"]) => Ok(ApiRoute::Unfreeze {
            repo: RepoRef::new(parse_repo_segment(owner)?, parse_repo_segment(repo)?),
        }),
        _ => Ok(ApiRoute::Unknown),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_and_webhook_are_exact() {
        assert_eq!(classify_public("GET", "/health"), PublicRoute::Health);
        assert_eq!(classify_public("POST", "/webhook"), PublicRoute::Webhook);
        for (method, path) in [
            ("GET", "/health/"),
            ("POST", "/health"),
            ("HEAD", "/health"),
            ("GET", "/webhook"),
            ("PUT", "/webhook"),
            ("POST", "/webhook/"),
            ("get", "/health"),
        ] {
            assert_eq!(
                classify_public(method, path),
                PublicRoute::NotFound,
                "{method} {path}"
            );
        }
    }

    #[test]
    fn dashboard_public_routes() {
        assert_eq!(classify_public("GET", "/"), PublicRoute::Page);
        assert_eq!(classify_public("GET", "/acme/demo"), PublicRoute::Page);
        assert_eq!(
            classify_public("GET", "/acme/demo/events"),
            PublicRoute::Page
        );
        assert_eq!(
            classify_public("GET", "/acme/demo/diagnostics"),
            PublicRoute::Page
        );
        assert_eq!(
            classify_public("GET", "/acme/demo/statistics"),
            PublicRoute::Page
        );
        assert_eq!(classify_public("GET", "/app.css"), PublicRoute::Asset);
        assert_eq!(classify_public("GET", "/assets/app.js"), PublicRoute::Asset);
        assert_eq!(classify_public("GET", "/acme/client.js"), PublicRoute::Page);
        assert_eq!(classify_public("GET", "/auth/login"), PublicRoute::Auth);
        assert_eq!(classify_public("POST", "/auth/logout"), PublicRoute::Auth);
        assert_eq!(classify_public("GET", "/api/v1/me"), PublicRoute::Api);
        assert_eq!(classify_public("GET", "/api/v1/anything"), PublicRoute::Api);
        assert_eq!(
            classify_public("POST", "/api/v1/repos/o/r/reconcile"),
            PublicRoute::Api
        );
    }

    #[test]
    fn dotted_repo_names_are_pages_not_swallowed_assets() {
        assert_eq!(classify_public("GET", "/acme/client.js"), PublicRoute::Page);
        assert_eq!(
            classify_public("GET", "/acme/client.js/events"),
            PublicRoute::Page
        );
        assert_eq!(classify_public("GET", "/assets/app.js"), PublicRoute::Asset);
        assert_eq!(
            classify_public("GET", "/mock/data.json"),
            PublicRoute::Asset
        );
        // Three segments are only a page when the last one is a drill-down.
        assert_eq!(
            classify_public("GET", "/acme/demo/events.js"),
            PublicRoute::Asset
        );
    }

    #[test]
    fn unknown_and_private_shapes_are_not_public() {
        assert_eq!(
            classify_public("GET", "/internal/health"),
            PublicRoute::NotFound
        );
        assert_eq!(classify_public("GET", "/api/other"), PublicRoute::NotFound);
        assert_eq!(classify_public("GET", "/auth/other"), PublicRoute::NotFound);
        assert_eq!(classify_public("POST", "/acme/demo"), PublicRoute::NotFound);
        assert_eq!(
            classify_public("GET", "/acme/demo/other"),
            PublicRoute::NotFound
        );
    }

    #[test]
    fn api_routes_match_method_and_shape() {
        assert_eq!(parse_api("GET", "/api/v1/me").unwrap(), ApiRoute::Me);
        assert_eq!(parse_api("GET", "/api/v1/repos").unwrap(), ApiRoute::Repos);
        assert_eq!(
            parse_api("GET", "/api/v1/repos/acme/demo/state").unwrap(),
            ApiRoute::State {
                repo: RepoRef::new("acme", "demo")
            }
        );
        assert_eq!(
            parse_api("POST", "/api/v1/repos/acme/demo/prs/12/urgent").unwrap(),
            ApiRoute::Urgent {
                repo: RepoRef::new("acme", "demo"),
                pr: 12
            }
        );
        assert_eq!(
            parse_api("GET", "/api/v1/repos/acme/demo/prs/12/events").unwrap(),
            ApiRoute::PrEvents {
                repo: RepoRef::new("acme", "demo"),
                pr: 12
            }
        );
        assert_eq!(
            parse_api("GET", "/api/v1/repos/acme/demo/events/44").unwrap(),
            ApiRoute::EventById {
                repo: RepoRef::new("acme", "demo"),
                id: 44
            }
        );
        assert_eq!(
            parse_api("GET", "/api/v1/repos/acme/demo/stats").unwrap(),
            ApiRoute::Stats {
                repo: RepoRef::new("acme", "demo")
            }
        );
        assert_eq!(
            parse_api("GET", "/api/v1/repos/acme/demo/setup").unwrap(),
            ApiRoute::Setup {
                repo: RepoRef::new("acme", "demo")
            }
        );
        assert_eq!(
            parse_api("GET", "/api/v1/repos/acme/demo/diagnostics/state.json").unwrap(),
            ApiRoute::StateJson {
                repo: RepoRef::new("acme", "demo")
            }
        );
        assert_eq!(
            parse_api("POST", "/api/v1/repos/acme/demo/resume").unwrap(),
            ApiRoute::Resume {
                repo: RepoRef::new("acme", "demo")
            }
        );
        assert_eq!(
            parse_api("GET", "/api/v1/repos/acme/demo/open-prs").unwrap(),
            ApiRoute::OpenPulls {
                repo: RepoRef::new("acme", "demo")
            }
        );
        assert_eq!(
            parse_api("POST", "/api/v1/repos/acme/demo/prs/12/add").unwrap(),
            ApiRoute::Enqueue {
                repo: RepoRef::new("acme", "demo"),
                pr: 12
            }
        );
        for (method, path) in [
            ("POST", "/api/v1/repos/acme/demo/pause"),
            ("POST", "/api/v1/repos/acme/demo/unpause"),
            ("POST", "/api/v1/repos/acme/demo/freeze"),
            ("POST", "/api/v1/repos/acme/demo/unfreeze"),
        ] {
            assert_ne!(
                parse_api(method, path).unwrap(),
                ApiRoute::Unknown,
                "{method} {path}"
            );
        }
        assert_eq!(
            parse_api("PUT", "/api/v1/repos/acme/demo/state").unwrap(),
            ApiRoute::Unknown
        );
        assert_eq!(
            parse_api("GET", "/api/v1/repos/acme/demo/prs/0/events").unwrap_err(),
            RequestError::InvalidPercentEncoding
        );
        assert_eq!(
            parse_api("GET", "/api/v1/repos/acme/demo/prs/x/events").unwrap_err(),
            RequestError::InvalidPercentEncoding
        );
    }

    #[test]
    fn encoded_slash_is_rejected() {
        assert_eq!(
            parse_api("GET", "/api/v1/repos/acme%2Fdemo/demo/state").unwrap_err(),
            RequestError::InvalidPercentEncoding
        );
    }
}
