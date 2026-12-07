//! Endpoint request builders.
//!
//! These are pure constructors: they take already-validated domain values and
//! return an [`crate::api::ApiRequest`] for the fixed `api.github.com` host.
//! Bodies are serialized here, but no network call is made.

use serde::Serialize;

use crate::api::{
    ApiRequest, encode_file_path, encode_full_ref_path, encode_path_component, encode_ref_path,
};
use crate::error::Error;
use crate::model::{
    CheckRunQuery, CreateCheckRun, CreateInstallationTokenRequest, IssueCommentRequest,
    MergeBranchRequest, MergePullRequest, UpdateCheckRun, WorkflowRunQuery,
};
use crate::validate::is_git_sha;

fn repo_path(repo: &crate::model::Repo) -> Result<String, Error> {
    Ok(format!(
        "/repos/{}/{}",
        encode_path_component(repo.owner())?,
        encode_path_component(repo.name())?
    ))
}

/// `GET /repos/{owner}/{repo}/pulls/{number}`.
pub fn get_pull_request(repo: &crate::model::Repo, number: u64) -> Result<ApiRequest, Error> {
    if number == 0 {
        return Err(Error::InvalidRequest("pull request number is zero".into()));
    }
    ApiRequest::get(format!("{}/pulls/{}", repo_path(repo)?, number))
}

/// `GET /repos/{owner}/{repo}/pulls/{number}/commits`.
///
/// The endpoint returns the pull request's commits oldest first. Callers must
/// follow every page; the route is documented to cap a response at 250
/// commits, so the caller compares the result with the pull request's commit
/// count before rebuilding a squash message.
pub fn list_pull_request_commits(
    repo: &crate::model::Repo,
    number: u64,
) -> Result<ApiRequest, Error> {
    if number == 0 {
        return Err(Error::InvalidRequest("pull request number is zero".into()));
    }
    ApiRequest::get(format!("{}/pulls/{}/commits", repo_path(repo)?, number))?
        .with_query("per_page", "100")
}

/// `GET /users/{login}`.
///
/// App bot accounts have a `[bot]` suffix, so the login is validated to allow
/// that exact syntax and is always percent-encoded as one path segment.
pub fn get_user(login: &str) -> Result<ApiRequest, Error> {
    if login.is_empty()
        || login.len() > 100
        || !login
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'[' | b']'))
    {
        return Err(Error::InvalidRequest("user login is invalid".into()));
    }
    ApiRequest::get(format!("/users/{}", encode_path_component(login)?))
}

/// `GET /repos/{owner}/{repo}/pulls` for open pull requests on a base branch.
///
/// The pulls API has no label filter, so callers filter labels from the
/// returned objects (see `GitHubApi::list_open_pull_requests`).
pub fn list_open_pull_requests(repo: &crate::model::Repo, base: &str) -> Result<ApiRequest, Error> {
    if base.trim().is_empty() {
        return Err(Error::InvalidRequest("base branch is empty".into()));
    }
    crate::validate::validate_ref_path(base)
        .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
    ApiRequest::get(format!("{}/pulls", repo_path(repo)?))?
        .with_query("state", "open")?
        .with_query("base", base)?
        .with_query("sort", "created")?
        .with_query("direction", "asc")?
        .with_query("per_page", "100")
}

/// `GET /repos/{owner}/{repo}`.
///
/// Used only to discover the repository's actual default branch. Every other
/// queue decision still reads the branch it is bound to.
pub fn get_repository(repo: &crate::model::Repo) -> Result<ApiRequest, Error> {
    ApiRequest::get(repo_path(repo)?)
}

/// `GET /repos/{owner}/{repo}/branches/{branch}`.
///
/// GitHub's branches route treats the branch name as one path parameter, so
/// slashes are encoded as `%2F`. (Git refs routes are different: they keep
/// slash-separated namespaces.)
pub fn get_branch(repo: &crate::model::Repo, branch: &str) -> Result<ApiRequest, Error> {
    crate::validate::validate_ref_path(branch)
        .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
    let path = format!(
        "{}/branches/{}",
        repo_path(repo)?,
        encode_path_component(branch)?
    );
    ApiRequest::get(path)
}

/// `GET /repos/{owner}/{repo}/rules/branches/{branch}`.
///
/// The effective rules endpoint layers every active ruleset for the branch.
/// GitHub treats the branch as one path parameter, like the branches route.
pub fn rules_for_branch(repo: &crate::model::Repo, branch: &str) -> Result<ApiRequest, Error> {
    crate::validate::validate_ref_path(branch)
        .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
    let path = format!(
        "{}/rules/branches/{}",
        repo_path(repo)?,
        encode_path_component(branch)?
    );
    ApiRequest::get(path)?.with_query("per_page", "100")
}

/// `GET /repos/{owner}/{repo}/git/ref/{ref}` after removing `refs/`.
pub fn get_git_ref(repo: &crate::model::Repo, full_ref: &str) -> Result<ApiRequest, Error> {
    let path = format!(
        "{}/git/ref/{}",
        repo_path(repo)?,
        encode_full_ref_path(full_ref)?
    );
    ApiRequest::get(path)
}

/// `POST /repos/{owner}/{repo}/git/refs` creating a branch ref.
pub fn create_branch_ref(
    repo: &crate::model::Repo,
    branch: &str,
    sha: &str,
) -> Result<ApiRequest, Error> {
    crate::validate::validate_ref_path(branch)
        .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
    if !is_git_sha(sha) {
        return Err(Error::InvalidRequest(
            "ref sha is not a git object id".into(),
        ));
    }
    #[derive(Serialize)]
    struct Body<'a> {
        r#ref: String,
        sha: &'a str,
    }
    ApiRequest::post_json(
        format!("{}/git/refs", repo_path(repo)?),
        &Body {
            r#ref: format!("refs/heads/{branch}"),
            sha,
        },
    )
}

/// `DELETE /repos/{owner}/{repo}/git/refs/heads/{branch}`.
pub fn delete_branch_ref(repo: &crate::model::Repo, branch: &str) -> Result<ApiRequest, Error> {
    crate::validate::validate_ref_path(branch)
        .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
    let path = format!(
        "{}/git/refs/heads/{}",
        repo_path(repo)?,
        encode_ref_path(branch)?
    );
    ApiRequest::delete(path)
}

/// `POST /repos/{owner}/{repo}/merges`.
pub fn merge_branch(
    repo: &crate::model::Repo,
    body: &MergeBranchRequest,
) -> Result<ApiRequest, Error> {
    if body.base.trim().is_empty() {
        return Err(Error::InvalidRequest("merge base is empty".into()));
    }
    crate::validate::validate_ref_path(&body.base)
        .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
    if body.head.trim().is_empty() {
        return Err(Error::InvalidRequest("merge head is empty".into()));
    }
    if !is_git_sha(&body.head) {
        // Allow branch names as well as commit SHAs.
        crate::validate::validate_ref_path(&body.head)
            .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
    }
    if body
        .commit_message
        .as_ref()
        .is_some_and(|message| message.chars().count() > 10_000)
    {
        return Err(Error::InvalidRequest(
            "merge commit message is too long".into(),
        ));
    }
    ApiRequest::post_json(format!("{}/merges", repo_path(repo)?), body)
}

/// `GET /repos/{owner}/{repo}/compare/{base}...{head}`.
///
/// Both sides must be immutable object IDs. Branch names are intentionally not
/// accepted: the reuse proof compares the exact base and PR head SHAs it read.
pub fn compare_commits(
    repo: &crate::model::Repo,
    base_sha: &str,
    head_sha: &str,
) -> Result<ApiRequest, Error> {
    if !is_git_sha(base_sha) || !is_git_sha(head_sha) {
        return Err(Error::InvalidRequest(
            "compare shas are not git object ids".into(),
        ));
    }
    ApiRequest::get(format!(
        "{}/compare/{}...{}",
        repo_path(repo)?,
        base_sha,
        head_sha
    ))
}

/// `GET /repos/{owner}/{repo}/git/commits/{sha}`.
pub fn get_git_commit(repo: &crate::model::Repo, sha: &str) -> Result<ApiRequest, Error> {
    if !is_git_sha(sha) {
        return Err(Error::InvalidRequest(
            "commit sha is not a git object id".into(),
        ));
    }
    ApiRequest::get(format!(
        "{}/git/commits/{}",
        repo_path(repo)?,
        encode_path_component(sha)?
    ))
}

/// `GET /repos/{owner}/{repo}/git/trees/{sha}`.
pub fn get_git_tree(
    repo: &crate::model::Repo,
    sha: &str,
    recursive: bool,
) -> Result<ApiRequest, Error> {
    if !is_git_sha(sha) {
        return Err(Error::InvalidRequest(
            "tree sha is not a git object id".into(),
        ));
    }
    let mut request = ApiRequest::get(format!(
        "{}/git/trees/{}",
        repo_path(repo)?,
        encode_path_component(sha)?
    ))?;
    if recursive {
        request = request.with_query("recursive", "1")?;
    }
    Ok(request)
}

/// `GET /repos/{owner}/{repo}/commits/{sha}/check-runs`.
pub fn list_check_runs_for_commit(
    repo: &crate::model::Repo,
    sha: &str,
    query: &CheckRunQuery,
) -> Result<ApiRequest, Error> {
    if !is_git_sha(sha) {
        return Err(Error::InvalidRequest(
            "check run head_sha is not a git object id".into(),
        ));
    }
    query.validate()?;
    let mut request = ApiRequest::get(format!(
        "{}/commits/{}/check-runs",
        repo_path(repo)?,
        encode_path_component(sha)?
    ))?
    .with_query("filter", "all")?
    .with_query("per_page", query.per_page.to_string())?;
    if let Some(app_id) = query.app_id {
        request = request.with_query("app_id", app_id.to_string())?;
    }
    if let Some(name) = &query.check_name {
        request = request.with_query("check_name", name)?;
    }
    Ok(request)
}

/// `POST /repos/{owner}/{repo}/check-runs`.
pub fn create_check_run(
    repo: &crate::model::Repo,
    body: &CreateCheckRun,
) -> Result<ApiRequest, Error> {
    body.validate()?;
    ApiRequest::post_json(format!("{}/check-runs", repo_path(repo)?), body)
}

/// `PATCH /repos/{owner}/{repo}/check-runs/{id}`.
pub fn update_check_run(
    repo: &crate::model::Repo,
    check_run_id: u64,
    body: &UpdateCheckRun,
) -> Result<ApiRequest, Error> {
    if check_run_id == 0 {
        return Err(Error::InvalidRequest("check run id is zero".into()));
    }
    body.validate()?;
    ApiRequest::patch_json(
        format!("{}/check-runs/{}", repo_path(repo)?, check_run_id),
        body,
    )
}

/// `GET /repos/{owner}/{repo}/check-runs/{id}`.
pub fn get_check_run(repo: &crate::model::Repo, check_run_id: u64) -> Result<ApiRequest, Error> {
    if check_run_id == 0 {
        return Err(Error::InvalidRequest("check run id is zero".into()));
    }
    ApiRequest::get(format!("{}/check-runs/{}", repo_path(repo)?, check_run_id))
}

/// `GET /repos/{owner}/{repo}/actions/runs`.
pub fn list_workflow_runs(
    repo: &crate::model::Repo,
    query: &WorkflowRunQuery,
) -> Result<ApiRequest, Error> {
    query.validate()?;
    let mut request = ApiRequest::get(format!("{}/actions/runs", repo_path(repo)?))?
        .with_query("per_page", query.per_page.to_string())?;
    if let Some(head_sha) = &query.head_sha {
        request = request.with_query("head_sha", head_sha)?;
    }
    if let Some(event) = &query.event {
        request = request.with_query("event", event)?;
    }
    if let Some(branch) = &query.branch {
        request = request.with_query("branch", branch)?;
    }
    if let Some(status) = &query.status {
        request = request.with_query("status", status)?;
    }
    Ok(request)
}

/// `GET /repos/{owner}/{repo}/actions/runs/{id}/attempts/{attempt}/jobs`.
pub fn list_workflow_attempt_jobs(
    repo: &crate::model::Repo,
    run_id: u64,
    attempt: u64,
) -> Result<ApiRequest, Error> {
    if run_id == 0 || attempt == 0 {
        return Err(Error::InvalidRequest(
            "missing workflow attempt identity".into(),
        ));
    }
    ApiRequest::get(format!(
        "{}/actions/runs/{run_id}/attempts/{attempt}/jobs",
        repo_path(repo)?
    ))?
    .with_query("per_page", "100")
}

/// `POST /repos/{owner}/{repo}/actions/runs/{id}/cancel`.
pub fn cancel_workflow_run(repo: &crate::model::Repo, run_id: u64) -> Result<ApiRequest, Error> {
    if run_id == 0 {
        return Err(Error::InvalidRequest("workflow run id is zero".into()));
    }
    ApiRequest::new(
        crate::api::Method::Post,
        format!("{}/actions/runs/{}/cancel", repo_path(repo)?, run_id),
    )
}

/// `PUT /repos/{owner}/{repo}/pulls/{number}/merge`.
pub fn merge_pull_request(
    repo: &crate::model::Repo,
    number: u64,
    body: &MergePullRequest,
) -> Result<ApiRequest, Error> {
    if number == 0 {
        return Err(Error::InvalidRequest("pull request number is zero".into()));
    }
    body.validate()?;
    ApiRequest::put_json(format!("{}/pulls/{}/merge", repo_path(repo)?, number), body)
}

/// `DELETE /repos/{owner}/{repo}/issues/{number}/labels/{name}`.
pub fn remove_label(
    repo: &crate::model::Repo,
    issue_number: u64,
    label: &str,
) -> Result<ApiRequest, Error> {
    if issue_number == 0 {
        return Err(Error::InvalidRequest("issue number is zero".into()));
    }
    crate::model::validate_remove_label(label)?;
    // A slash belongs to the label name, not to the path structure.
    let encoded_label = encode_path_component(label)?;
    ApiRequest::delete(format!(
        "{}/issues/{}/labels/{}",
        repo_path(repo)?,
        issue_number,
        encoded_label
    ))
}

/// `POST /repos/{owner}/{repo}/issues/{number}/comments`.
pub fn create_issue_comment(
    repo: &crate::model::Repo,
    issue_number: u64,
    body: &IssueCommentRequest,
) -> Result<ApiRequest, Error> {
    if issue_number == 0 {
        return Err(Error::InvalidRequest("issue number is zero".into()));
    }
    ApiRequest::post_json(
        format!("{}/issues/{}/comments", repo_path(repo)?, issue_number),
        body,
    )
}

/// `PATCH /repos/{owner}/{repo}/issues/comments/{comment_id}`.
///
/// The single MergeSpan status comment is updated in place; historic comments
/// are never patched, only appended to.
pub fn update_issue_comment(
    repo: &crate::model::Repo,
    comment_id: u64,
    body: &IssueCommentRequest,
) -> Result<ApiRequest, Error> {
    if comment_id == 0 {
        return Err(Error::InvalidRequest("comment id is zero".into()));
    }
    ApiRequest::patch_json(
        format!("{}/issues/comments/{}", repo_path(repo)?, comment_id),
        body,
    )
}

/// `GET /repos/{owner}/{repo}/contents/{path}`.
pub fn get_repository_content(
    repo: &crate::model::Repo,
    path: &str,
    git_ref: Option<&str>,
) -> Result<ApiRequest, Error> {
    crate::validate::validate_repo_path(path)
        .map_err(|message| Error::InvalidRequest(message.to_owned()))?;
    let mut request = ApiRequest::get(format!(
        "{}/contents/{}",
        repo_path(repo)?,
        encode_file_path(path)?
    ))?;
    if let Some(git_ref) = git_ref {
        if git_ref.trim().is_empty() {
            return Err(Error::InvalidRequest("git ref is empty".into()));
        }
        request = request.with_query("ref", git_ref)?;
    }
    Ok(request)
}

/// `POST /app/installations/{installation_id}/access_tokens`.
pub fn create_installation_token(
    installation_id: u64,
    body: &CreateInstallationTokenRequest,
) -> Result<ApiRequest, Error> {
    if installation_id == 0 {
        return Err(Error::InvalidRequest("installation id is zero".into()));
    }
    body.validate()?;
    ApiRequest::post_json(
        format!("/app/installations/{}/access_tokens", installation_id),
        body,
    )
}

/// `GET /repos/{owner}/{repo}/installation`.
///
/// Returns the installation that currently covers the repository, or 404 if
/// the App is not installed on this repository.
///
/// This route is name-based. A rename, a transfer, or reuse of the old name
/// makes a 404 ambiguous, so retention must not use it as deletion evidence.
/// The documented 301 for a renamed repository is followed only when it stays
/// on `api.github.com` and points at this same documented route shape.
pub fn repository_installation(repo: &crate::model::Repo) -> Result<ApiRequest, Error> {
    let path = format!("{}/installation", repo_path(repo)?);
    Ok(ApiRequest::get(path)?.follow_same_origin_redirects(crate::api::MAX_SAME_ORIGIN_REDIRECTS))
}

/// `GET /installation/repositories`.
///
/// Uses the installation access token in the request `Authorization` header.
/// Callers must follow every page before treating the result as complete.
pub fn installation_repositories() -> Result<ApiRequest, Error> {
    ApiRequest::get("/installation/repositories")?.with_query("per_page", "100")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pull_request_endpoint_contains_number() {
        let repo = crate::model::Repo::new("acme", "demo").unwrap();
        let request = get_pull_request(&repo, 42).unwrap();
        assert_eq!(
            request.url().unwrap(),
            "https://api.github.com/repos/acme/demo/pulls/42"
        );
    }

    #[test]
    fn repository_installation_reads_the_repository_scoped_installation() {
        let repo = crate::model::Repo::new("acme", "demo").unwrap();
        let request = repository_installation(&repo).unwrap();
        assert_eq!(
            request.url().unwrap(),
            "https://api.github.com/repos/acme/demo/installation"
        );
        assert_eq!(request.method(), crate::api::Method::Get);
    }

    #[test]
    fn installation_repositories_uses_the_documented_installation_route() {
        let request = installation_repositories().unwrap();
        assert_eq!(
            request.url().unwrap(),
            "https://api.github.com/installation/repositories?per_page=100"
        );
        assert_eq!(request.method(), crate::api::Method::Get);
    }

    #[test]
    fn label_with_slash_is_percent_encoded() {
        let repo = crate::model::Repo::new("acme", "demo").unwrap();
        let request = remove_label(&repo, 7, "needs/review").unwrap();
        assert_eq!(
            request.url().unwrap(),
            "https://api.github.com/repos/acme/demo/issues/7/labels/needs%2Freview"
        );
    }

    #[test]
    fn branch_parameter_encodes_slashes_but_git_refs_keep_namespaces() {
        let repo = crate::model::Repo::new("acme", "demo").unwrap();
        let branch = get_branch(&repo, "mergespan/queue/42").unwrap();
        assert_eq!(
            branch.url().unwrap(),
            "https://api.github.com/repos/acme/demo/branches/mergespan%2Fqueue%2F42"
        );
        let git_ref = get_git_ref(&repo, "refs/heads/mergespan/queue/42").unwrap();
        assert_eq!(
            git_ref.url().unwrap(),
            "https://api.github.com/repos/acme/demo/git/ref/heads/mergespan/queue/42"
        );
    }

    #[test]
    fn effective_rules_endpoint_keeps_the_branch_as_one_path_parameter() {
        let repo = crate::model::Repo::new("acme", "demo").unwrap();
        let request = rules_for_branch(&repo, "release/next").unwrap();
        assert_eq!(
            request.url().unwrap(),
            "https://api.github.com/repos/acme/demo/rules/branches/release%2Fnext?per_page=100"
        );
    }

    #[test]
    fn create_branch_request_uses_refs_heads() {
        let repo = crate::model::Repo::new("acme", "demo").unwrap();
        let request =
            create_branch_ref(&repo, "mergespan/queue/1", "a".repeat(40).as_str()).unwrap();
        assert_eq!(
            request.url().unwrap(),
            "https://api.github.com/repos/acme/demo/git/refs"
        );
        let body: serde_json::Value = serde_json::from_slice(request.body().unwrap()).unwrap();
        assert_eq!(body["ref"], "refs/heads/mergespan/queue/1");
    }

    #[test]
    fn update_issue_comment_patches_body_in_place() {
        let repo = crate::model::Repo::new("acme", "demo").unwrap();
        let body = IssueCommentRequest::new("updated body".to_owned()).unwrap();
        let request = update_issue_comment(&repo, 99, &body).unwrap();
        assert_eq!(
            request.url().unwrap(),
            "https://api.github.com/repos/acme/demo/issues/comments/99"
        );
        let parsed: serde_json::Value = serde_json::from_slice(request.body().unwrap()).unwrap();
        assert_eq!(parsed["body"], "updated body");
    }

    #[test]
    fn compare_endpoint_uses_exact_sha_ranges_and_refuses_names() {
        let repo = crate::model::Repo::new("acme", "demo").unwrap();
        let base = "a".repeat(40);
        let head = "b".repeat(40);
        let request = compare_commits(&repo, &base, &head).unwrap();
        assert_eq!(
            request.url().unwrap(),
            format!("https://api.github.com/repos/acme/demo/compare/{base}...{head}")
        );
        assert_eq!(request.method(), crate::api::Method::Get);
        assert!(compare_commits(&repo, "main", &head).is_err());
        assert!(compare_commits(&repo, &base, "topic").is_err());
    }

    #[test]
    fn merge_pr_uses_squash() {
        let repo = crate::model::Repo::new("acme", "demo").unwrap();
        let body = MergePullRequest::squash("a".repeat(40)).unwrap();
        let request = merge_pull_request(&repo, 9, &body).unwrap();
        let body: serde_json::Value = serde_json::from_slice(request.body().unwrap()).unwrap();
        assert_eq!(body["merge_method"], "squash");
    }

    #[test]
    fn pull_request_commits_are_paginated_one_hundred_at_a_time() {
        let repo = crate::model::Repo::new("acme", "demo").unwrap();
        let request = list_pull_request_commits(&repo, 42).unwrap();
        assert_eq!(
            request.url().unwrap(),
            "https://api.github.com/repos/acme/demo/pulls/42/commits?per_page=100"
        );
        assert!(list_pull_request_commits(&repo, 0).is_err());
    }

    #[test]
    fn bot_login_is_encoded_as_one_user_path_segment() {
        let request = get_user("mergespan[bot]").unwrap();
        assert_eq!(
            request.url().unwrap(),
            "https://api.github.com/users/mergespan%5Bbot%5D"
        );
        assert!(get_user("").is_err());
        assert!(get_user("bad/login").is_err());
    }
}
