//! Squash-merge commit-message attribution.
//!
//! GitHub builds the default squash commit message from the pull request's
//! commits. When the merge API receives an explicit `commit_message`, GitHub
//! uses it verbatim and does not add its own `Co-authored-by` trailers. The
//! queue therefore rebuilds the parts of GitHub's message that must be kept
//! and appends this App's bot identity as the canonical last co-author.
//!
//! The rebuild follows the observed GitHub defaults:
//!
//! - merge commits are omitted from the commit list but their authors and
//!   explicit co-authors still count;
//! - a one-commit pull request keeps the commit body;
//! - a multi-commit pull request lists `* <subject>` followed by the body;
//! - existing `Co-authored-by` trailers are recognised only in a legitimate
//!   final Git trailer block, removed from the copied body and re-emitted once
//!   in the generated trailer block;
//! - the pull request author is not repeated as a co-author;
//! - the App bot is always the last trailer, exactly once, even when the pull
//!   request was opened by the bot or an exact bot trailer already exists.
//!
//! The commit title is always `<pull request title> (#<number>)`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::model::{PullRequestCommit, User};
use crate::validate::is_ascii_token;

/// The bot identity of a GitHub App installation.
///
/// GitHub bot accounts use a login ending in `[bot]` and the no-reply address
/// `<user id>+<login>@users.noreply.github.com`, which is what the co-author
/// trailer must contain for GitHub to link the contribution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotIdentity {
    id: u64,
    login: String,
}

impl BotIdentity {
    /// Build a verified bot identity from the numeric user id and App slug.
    pub fn new(user_id: u64, slug: &str) -> Result<Self, Error> {
        if user_id == 0 {
            return Err(Error::InvalidRequest("bot user id is zero".into()));
        }
        if slug.is_empty()
            || slug.len() > 100
            || !slug
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(Error::InvalidRequest("GitHub App slug is invalid".into()));
        }
        let login = format!("{slug}[bot]");
        if !is_ascii_token(&login) {
            return Err(Error::InvalidRequest("bot login is invalid".into()));
        }
        Ok(Self { id: user_id, login })
    }

    /// Numeric GitHub user id.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Bot login, including the `[bot]` suffix.
    pub fn login(&self) -> &str {
        &self.login
    }

    /// GitHub no-reply address that links the co-author trailer to this bot.
    pub fn email(&self) -> String {
        format!("{}+{}@users.noreply.github.com", self.id, self.login)
    }

    /// The complete `Co-authored-by` trailer line.
    pub fn trailer(&self) -> String {
        format!("Co-authored-by: {} <{}>", self.login, self.email())
    }
}

/// A rebuilt squash commit title and message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SquashAttribution {
    /// Commit title, `<pull request title> (#<number>)`.
    pub title: String,
    /// Commit message: GitHub-equivalent commit listing plus trailers.
    pub message: String,
}

/// GitHub's generated trailer separator.
pub const TRAILER_SEPARATOR: &str = "---------";

/// Conservative bound for a squash commit message. Larger messages fail open
/// so the queue never turns an oversized attribution into a refused merge.
pub const MAX_ATTRIBUTION_MESSAGE_CHARS: usize = 60_000;

/// One identity discovered in a pull request commit.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Identity {
    name: String,
    email: String,
    login: Option<String>,
}

/// Build the attributed squash commit message.
///
/// The result always carries the canonical App bot trailer as its last line.
/// The only error is a request/message-shape failure; callers treat it as a
/// fail-open signal and use the default merge body.
pub fn build_squash_attribution(
    number: u64,
    pull_title: &str,
    pull_author: Option<&User>,
    commits: &[PullRequestCommit],
    bot: &BotIdentity,
) -> Result<Option<SquashAttribution>, Error> {
    if number == 0 {
        return Err(Error::InvalidRequest("pull request number is zero".into()));
    }
    if bot.id == 0 {
        return Err(Error::InvalidRequest("bot user id is zero".into()));
    }
    let title = commit_title(number, pull_title);
    let body = commit_listing(commits);
    let mut identities = Vec::new();
    for commit in commits {
        collect_commit_identities(commit, &mut identities);
    }
    // GitHub's default message does not repeat the pull request author. This
    // also covers a bot-opened pull request: the bot is removed here and then
    // re-added once, canonically, as the final trailer.
    if let Some(author) = pull_author {
        let excluded = AuthorExclusion::from(author);
        identities.retain(|identity| !excluded.matches(identity));
    }
    dedup_identities(&mut identities, commits);
    // An exact copied bot trailer, or the bot's own commit authorship, must not
    // duplicate the canonical line that is always appended last.
    identities.retain(|identity| !identity_matches_bot_identity(identity, bot));
    identities.push(Identity {
        name: bot.login.clone(),
        email: bot.email(),
        login: Some(bot.login.clone()),
    });

    let mut message = body;
    if !message.is_empty() {
        message.push_str("\n\n");
    }
    message.push_str(TRAILER_SEPARATOR);
    message.push_str("\n\n");
    for (index, identity) in identities.iter().enumerate() {
        if index > 0 {
            message.push('\n');
        }
        message.push_str("Co-authored-by: ");
        message.push_str(&identity.name);
        message.push_str(" <");
        message.push_str(&identity.email);
        message.push('>');
    }
    if message.chars().count() > MAX_ATTRIBUTION_MESSAGE_CHARS {
        return Err(Error::InvalidRequest(
            "squash attribution message is too long".into(),
        ));
    }
    Ok(Some(SquashAttribution { title, message }))
}

fn commit_title(number: u64, pull_title: &str) -> String {
    let title = pull_title.trim().replace(['\r', '\n'], " ");
    let suffix = format!("(#{number})");
    if title.ends_with(&suffix) {
        title
    } else if title.is_empty() {
        suffix
    } else {
        format!("{title} {suffix}")
    }
}

fn commit_listing(commits: &[PullRequestCommit]) -> String {
    let mut ordinary: Vec<&PullRequestCommit> = commits
        .iter()
        .filter(|commit| commit.parents.len() <= 1 && !commit.commit.message.trim().is_empty())
        .collect();
    if ordinary.is_empty() {
        // A pull request whose only commits are merges has no GitHub-style
        // listing. Keep those bodies instead of discarding the only content.
        ordinary = commits
            .iter()
            .filter(|commit| !commit.commit.message.trim().is_empty())
            .collect();
    }
    if ordinary.len() == 1 {
        return split_commit_message(&ordinary[0].commit.message).1;
    }
    let mut listing = String::new();
    for commit in ordinary {
        let (subject, body) = split_commit_message(&commit.commit.message);
        if !listing.is_empty() {
            listing.push_str("\n\n");
        }
        listing.push_str("* ");
        listing.push_str(&subject);
        if !body.is_empty() {
            listing.push_str("\n\n");
            listing.push_str(&body);
        }
    }
    listing
}

fn split_commit_message(message: &str) -> (String, String) {
    let message = strip_coauthor_trailers(message);
    match message.split_once('\n') {
        Some((subject, body)) => (
            subject.trim_end().to_owned(),
            body.trim_matches('\n').trim_end().to_owned(),
        ),
        None => (message.trim_end().to_owned(), String::new()),
    }
}

fn collect_commit_identities(commit: &PullRequestCommit, identities: &mut Vec<Identity>) {
    if let Some(git_author) = &commit.commit.author {
        let name = git_author.name.clone().unwrap_or_default();
        let email = git_author.email.clone().unwrap_or_default();
        if is_usable_identity(&name, &email) {
            identities.push(Identity {
                name,
                email,
                login: commit.author.as_ref().map(|author| author.login.clone()),
            });
        } else if let Some(author) = &commit.author {
            push_user_identity(author, identities);
        }
    } else if let Some(author) = &commit.author {
        push_user_identity(author, identities);
    }
    for (name, email) in parse_coauthor_trailers(&commit.commit.message) {
        if is_usable_identity(&name, &email) {
            identities.push(Identity {
                name,
                email,
                login: None,
            });
        }
    }
}

fn push_user_identity(author: &User, identities: &mut Vec<Identity>) {
    let Some(id) = author.id.filter(|id| *id > 0) else {
        return;
    };
    identities.push(Identity {
        name: author.login.clone(),
        email: noreply_email(id, &author.login),
        login: Some(author.login.clone()),
    });
}

struct AuthorExclusion {
    login: String,
    emails: Vec<String>,
}

impl AuthorExclusion {
    fn matches(&self, identity: &Identity) -> bool {
        identity
            .login
            .as_ref()
            .is_some_and(|login| login.eq_ignore_ascii_case(&self.login))
            || self
                .emails
                .iter()
                .any(|email| identity.email.eq_ignore_ascii_case(email))
    }
}

impl From<&User> for AuthorExclusion {
    fn from(author: &User) -> Self {
        let mut emails = Vec::new();
        if let Some(id) = author.id.filter(|id| *id > 0) {
            emails.push(noreply_email(id, &author.login));
        }
        emails.push(format!(
            "{}@users.noreply.github.com",
            author.login.to_ascii_lowercase()
        ));
        Self {
            login: author.login.clone(),
            emails,
        }
    }
}

/// Dedup the exact no-reply aliases of GitHub-linked authors by login, and
/// all other addresses by normalized email, keeping the first occurrence.
fn dedup_identities(identities: &mut Vec<Identity>, commits: &[PullRequestCommit]) {
    let mut aliases = BTreeMap::new();
    for author in commits.iter().filter_map(|commit| commit.author.as_ref()) {
        let Some(id) = author.id.filter(|id| *id > 0) else {
            continue;
        };
        let login = author.login.to_ascii_lowercase();
        let stem = login.strip_suffix("[bot]").unwrap_or(&login);
        if stem.is_empty()
            || !stem
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            continue;
        }
        aliases.insert(noreply_email(id, &login), login.clone());
        aliases.insert(format!("{login}@users.noreply.github.com"), login);
    }
    let mut seen = BTreeSet::new();
    identities.retain(|identity| {
        let email = identity.email.to_ascii_lowercase();
        !email.is_empty() && seen.insert(aliases.get(&email).cloned().unwrap_or(email))
    });
}

fn identity_matches_bot_identity(identity: &Identity, bot: &BotIdentity) -> bool {
    identity.email.eq_ignore_ascii_case(&bot.email())
        || identity
            .login
            .as_ref()
            .is_some_and(|login| login.eq_ignore_ascii_case(bot.login()))
}

fn is_usable_identity(name: &str, email: &str) -> bool {
    !name.trim().is_empty()
        && !email.trim().is_empty()
        && !email.chars().any(char::is_control)
        && !email.chars().any(char::is_whitespace)
        && email.contains('@')
        && email.len() <= 320
        && name.len() <= 320
}

fn noreply_email(user_id: u64, login: &str) -> String {
    format!("{user_id}+{login}@users.noreply.github.com")
}

/// Parse explicit `Co-authored-by` trailers from a legitimate final Git
/// trailer block.
///
/// Git and GitHub only recognize trailers in the message's trailer block, so
/// lookalike lines quoted in the body are ignored. A block is legitimate only
/// when its final paragraph consists solely of `key: value` trailers and their
/// indented continuations; indented lookalike prose is never promoted to a
/// trailer. The key is matched case-insensitively and the value must end in
/// `<email>`. Malformed lines are ignored instead of being guessed at.
pub fn parse_coauthor_trailers(message: &str) -> Vec<(String, String)> {
    let mut trailers = Vec::new();
    let message = message.replace("\r\n", "\n");
    let Some(block) = trailer_block(&message) else {
        return trailers;
    };
    let mut lines = block.lines().peekable();
    while let Some(line) = lines.next() {
        // An indented line continues the previous trailer; it is never a new
        // trailer key, even when it looks like `Co-authored-by:`.
        if is_trailer_continuation(line) {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if !is_coauthor_key(key) {
            continue;
        }
        let mut unfolded = value.trim().to_owned();
        let mut lookalike = false;
        while lines
            .peek()
            .is_some_and(|line| is_trailer_continuation(line))
        {
            let continuation = lines.next().unwrap().trim();
            lookalike |= continuation
                .split_once(':')
                .is_some_and(|(key, _)| is_coauthor_key(key));
            unfolded.push(' ');
            unfolded.push_str(continuation);
        }
        if !lookalike && let Some(identity) = trailer_identity(&unfolded) {
            trailers.push(identity);
        }
    }
    trailers
}

/// The message's final Git trailer block, if the last paragraph is one.
///
/// `git interpret-trailers` only recognises trailers when the final paragraph
/// is entirely trailers/continuations and is separated from the body by a
/// blank line. Mirroring that prevents prose such as
/// `Body\nCo-authored-by: quoted` from being promoted into a real trailer.
fn trailer_block(message: &str) -> Option<&str> {
    let trimmed = message.trim_end_matches('\n');
    let block = trimmed.rsplit("\n\n").next().unwrap_or("");
    if block.is_empty() {
        return None;
    }
    let mut saw_trailer = false;
    let mut continuation_allowed = false;
    for line in block.lines() {
        if is_trailer_continuation(line) {
            if !continuation_allowed {
                return None;
            }
        } else if is_trailer_line(line) {
            saw_trailer = true;
            continuation_allowed = true;
        } else {
            return None;
        }
    }
    saw_trailer.then_some(block)
}

fn is_trailer_continuation(line: &str) -> bool {
    line.starts_with([' ', '\t'])
}

fn is_coauthor_key(key: &str) -> bool {
    key.trim().eq_ignore_ascii_case("Co-authored-by")
}

fn is_trailer_line(line: &str) -> bool {
    let Some((key, _)) = line.split_once(':') else {
        return false;
    };
    !key.is_empty()
        && !key.starts_with(' ')
        && !key.starts_with('\t')
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn trailer_identity(value: &str) -> Option<(String, String)> {
    let value = value.trim();
    let open = value.rfind('<')?;
    if !value.ends_with('>') || open + 1 >= value.len() {
        return None;
    }
    let name = value[..open].trim();
    let email = &value[open + 1..value.len() - 1];
    is_usable_identity(name, email).then(|| (name.to_owned(), email.to_owned()))
}

/// Remove `Co-authored-by` trailers from a legitimate final trailer block.
///
/// The copied commit listing must not repeat identities that are collected and
/// emitted once in the generated trailer block. Other trailers (for example
/// `Signed-off-by`) stay in place. A block that becomes empty is dropped.
fn strip_coauthor_trailers(message: &str) -> String {
    let normalized = message.replace("\r\n", "\n");
    let trimmed = normalized.trim_end_matches('\n');
    let Some(block) = trailer_block(trimmed) else {
        return trimmed.to_owned();
    };
    let prefix = &trimmed[..trimmed.len() - block.len()];
    let mut kept: Vec<&str> = Vec::new();
    let mut skip_continuation = false;
    let mut removed = false;
    for line in block.lines() {
        if is_trailer_continuation(line) {
            if skip_continuation {
                removed = true;
                continue;
            }
            kept.push(line);
            continue;
        }
        let is_coauthor = line
            .split_once(':')
            .is_some_and(|(key, _)| is_coauthor_key(key));
        if is_coauthor {
            skip_continuation = true;
            removed = true;
        } else {
            skip_continuation = false;
            kept.push(line);
        }
    }
    if !removed {
        return trimmed.to_owned();
    }
    let mut out = prefix.to_owned();
    if kept.is_empty() {
        while out.ends_with('\n') {
            out.pop();
        }
    } else {
        out.push_str(&kept.join("\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{GitPerson, PullRequestCommitDetails, User};

    fn user(login: &str, id: u64) -> User {
        User {
            login: login.into(),
            id: Some(id),
            account_type: None,
        }
    }

    fn commit(message: &str, parents: usize) -> PullRequestCommit {
        PullRequestCommit {
            sha: "a".repeat(40),
            commit: PullRequestCommitDetails {
                author: Some(GitPerson {
                    name: Some("Alice".into()),
                    email: Some("alice@example.com".into()),
                    date: None,
                }),
                message: message.into(),
            },
            author: Some(user("alice", 11)),
            parents: (0..parents)
                .map(|index| crate::model::GitShaRef {
                    sha: format!("{index}").repeat(40),
                    url: None,
                })
                .collect(),
        }
    }

    fn bot() -> BotIdentity {
        BotIdentity::new(4242, "mergespan").unwrap()
    }

    fn bot_trailer() -> String {
        "Co-authored-by: mergespan[bot] <4242+mergespan[bot]@users.noreply.github.com>".into()
    }

    fn trailer_lines(message: &str) -> Vec<&str> {
        message
            .lines()
            .filter(|line| line.starts_with("Co-authored-by:"))
            .collect()
    }

    #[test]
    fn bot_email_uses_the_id_and_full_login() {
        let bot = bot();
        assert_eq!(bot.email(), "4242+mergespan[bot]@users.noreply.github.com");
        assert_eq!(
            bot.trailer(),
            "Co-authored-by: mergespan[bot] <4242+mergespan[bot]@users.noreply.github.com>"
        );
    }

    #[test]
    fn single_commit_keeps_its_body_and_adds_the_bot_last() {
        let commits = vec![commit("docs: subject\n\nBody line one.\nBody line two.", 1)];
        let attribution = build_squash_attribution(
            7,
            "docs: pull title",
            Some(&user("alice", 11)),
            &commits,
            &bot(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(attribution.title, "docs: pull title (#7)");
        assert_eq!(
            attribution.message,
            "Body line one.\nBody line two.\n\n---------\n\nCo-authored-by: mergespan[bot] \
             <4242+mergespan[bot]@users.noreply.github.com>"
        );
    }

    #[test]
    fn multi_commit_lists_subjects_and_bodies_and_skips_merge_commits() {
        let commits = vec![
            commit("first: one\n\nFirst body.", 1),
            commit("Merge branch 'main'", 2),
            commit("second: two", 1),
        ];
        // The merge commit's author is the pull request author here, so no
        // extra co-author appears from it.
        let attribution = build_squash_attribution(
            9,
            "combined work",
            Some(&user("alice", 11)),
            &commits,
            &bot(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(attribution.title, "combined work (#9)");
        assert_eq!(
            attribution.message,
            "* first: one\n\nFirst body.\n\n* second: two\n\n---------\n\nCo-authored-by: \
             mergespan[bot] <4242+mergespan[bot]@users.noreply.github.com>"
        );
    }

    #[test]
    fn implicit_authors_are_deduplicated_and_the_bot_stays_last() {
        let mut other = commit("second: two", 1);
        other.commit.author = Some(GitPerson {
            name: Some("Bob".into()),
            email: Some("bob@example.com".into()),
            date: None,
        });
        other.author = Some(user("bob", 22));
        let mut coauthored = commit("third: three\n\nCo-authored-by: Bob <bob@example.com>", 1);
        coauthored.author = Some(user("carol", 33));
        coauthored.commit.author = Some(GitPerson {
            name: Some("Carol".into()),
            email: Some("carol@example.com".into()),
            date: None,
        });
        let attribution = build_squash_attribution(
            10,
            "bundle",
            Some(&user("alice", 11)),
            &[commit("first: one", 1), other, coauthored],
            &bot(),
        )
        .unwrap()
        .unwrap();
        let (_, trailer_block) = attribution
            .message
            .split_once("---------\n\n")
            .expect("generated trailer block");
        assert_eq!(
            trailer_lines(trailer_block),
            vec![
                "Co-authored-by: Bob <bob@example.com>",
                "Co-authored-by: Carol <carol@example.com>",
                "Co-authored-by: mergespan[bot] <4242+mergespan[bot]@users.noreply.github.com>",
            ]
        );
        // The copied commit body must not repeat Bob's explicit trailer.
        assert_eq!(
            trailer_lines(&attribution.message).len(),
            3,
            "{:?}",
            attribution.message
        );
        assert!(
            !attribution
                .message
                .contains("* third: three\n\nCo-authored-by:")
        );
    }

    #[test]
    fn only_verified_github_noreply_aliases_dedup_by_linked_login() {
        let mut bob = commit("second: two", 1);
        bob.author = Some(user("bob", 42));
        bob.commit.author.as_mut().unwrap().name = Some("Bob".into());
        bob.commit.author.as_mut().unwrap().email = Some("42+bob@users.noreply.github.com".into());
        let explicit = commit(
            "third: three\n\nCo-authored-by: Bob <BOB@users.noreply.github.com>\n\
             Co-authored-by: Other ID <43+bob@users.noreply.github.com>\n\
             Co-authored-by: Other Domain <bob@example.com>\n\
             Co-authored-by: Unlinked <eve@users.noreply.github.com>\n\
             Co-authored-by: Unlinked with ID <99+eve@users.noreply.github.com>",
            1,
        );
        let attribution = build_squash_attribution(
            10,
            "bundle",
            Some(&user("alice", 11)),
            &[bob, explicit],
            &bot(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            trailer_lines(&attribution.message),
            [
                "Co-authored-by: Bob <42+bob@users.noreply.github.com>",
                "Co-authored-by: Other ID <43+bob@users.noreply.github.com>",
                "Co-authored-by: Other Domain <bob@example.com>",
                "Co-authored-by: Unlinked <eve@users.noreply.github.com>",
                "Co-authored-by: Unlinked with ID <99+eve@users.noreply.github.com>",
                bot_trailer().as_str(),
            ]
        );
    }

    #[test]
    fn a_merge_only_pull_request_keeps_the_only_commit_body() {
        let commits = vec![commit("Merge branch 'main'\n\nKept body.", 2)];
        let attribution =
            build_squash_attribution(11, "merge only", Some(&user("alice", 11)), &commits, &bot())
                .unwrap()
                .unwrap();
        assert_eq!(attribution.title, "merge only (#11)");
        assert_eq!(
            attribution.message,
            "Kept body.\n\n---------\n\nCo-authored-by: mergespan[bot] \
             <4242+mergespan[bot]@users.noreply.github.com>"
        );
    }

    #[test]
    fn a_bot_authored_pr_always_gets_the_canonical_bot_trailer_last() {
        let mut commits = vec![commit("app: work", 1)];
        commits[0].author = Some(user("mergespan[bot]", 4242));
        commits[0].commit.author = Some(GitPerson {
            name: Some("mergespan[bot]".into()),
            email: Some("4242+mergespan[bot]@users.noreply.github.com".into()),
            date: None,
        });
        let attribution = build_squash_attribution(
            7,
            "app: work",
            Some(&user("mergespan[bot]", 4242)),
            &commits,
            &bot(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            trailer_lines(&attribution.message),
            vec![bot_trailer().as_str()]
        );
        assert!(attribution.message.ends_with(&bot_trailer()));
    }

    #[test]
    fn an_existing_bot_trailer_is_deduplicated_and_the_canonical_line_is_last() {
        let mut commits = vec![commit(
            "app: work\n\nBody.\n\nCo-authored-by: mergespan[bot] \
             <4242+mergespan[bot]@users.noreply.github.com>",
            1,
        )];
        commits[0].author = Some(user("alice", 11));
        let attribution =
            build_squash_attribution(7, "app: work", Some(&user("alice", 11)), &commits, &bot())
                .unwrap()
                .unwrap();
        assert_eq!(
            trailer_lines(&attribution.message),
            vec![bot_trailer().as_str()]
        );
        assert!(attribution.message.ends_with(&bot_trailer()));
        assert!(!attribution.message.contains("Body.\nCo-authored-by:"));
    }

    #[test]
    fn title_number_is_not_repeated() {
        let commits = vec![commit("subject", 1)];
        let attribution = build_squash_attribution(
            7,
            "already (#7)",
            Some(&user("alice", 11)),
            &commits,
            &bot(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(attribution.title, "already (#7)");
    }

    #[test]
    fn malformed_trailers_are_ignored() {
        let trailers = parse_coauthor_trailers(
            "subject\n\nnot a trailer\n\nCo-authored-by: broken\n\
             Co-authored-by: <only@example.com>\n\
             Co-Authored-By: Real Name <real@example.com>",
        );
        assert_eq!(
            trailers,
            vec![("Real Name".to_owned(), "real@example.com".to_owned())]
        );
    }

    #[test]
    fn quoted_lookalikes_in_the_body_are_not_trailers() {
        let trailers = parse_coauthor_trailers(
            "subject\n\nDocument that a PR may contain\nCo-authored-by: Quoted <quoted@example.com>\n\
             in its description.\n\nCo-authored-by: Real <real@example.com>",
        );
        assert_eq!(
            trailers,
            vec![("Real".to_owned(), "real@example.com".to_owned())]
        );
    }

    #[test]
    fn indented_lookalikes_are_never_promoted_to_trailers() {
        let trailers = parse_coauthor_trailers(
            "subject\n\nBody\n\nCo-authored-by: Real <real@example.com>\n\
             Signed-off-by: Alice <alice@example.com>\n Co-authored-by: Indented <indented@example.com>",
        );
        assert_eq!(
            trailers,
            vec![("Real".to_owned(), "real@example.com".to_owned())]
        );
        assert!(parse_coauthor_trailers(
            "subject\n\nCo-authored-by: Incomplete\n\tCo-authored-by: Indented <indented@example.com>",
        ).is_empty());
    }

    #[test]
    fn folded_git_coauthor_is_reemitted_and_other_trailers_stay_folded() {
        // `git interpret-trailers --parse` reads Bob <bob@example.com>.
        let fixture = "subject\n\nBody.\n\nCo-authored-by: Bob\n <bob@example.com>\n\
                       Signed-off-by: Alice\n <alice@example.com>";
        let attribution = build_squash_attribution(
            7,
            "squash",
            Some(&user("alice", 11)),
            &[commit(fixture, 1)],
            &bot(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            attribution.message,
            format!(
                "Body.\n\nSigned-off-by: Alice\n <alice@example.com>\n\n---------\n\nCo-authored-by: Bob <bob@example.com>\n{}",
                bot_trailer()
            )
        );
    }

    #[test]
    fn a_prose_final_paragraph_is_not_a_trailer_block() {
        let trailers = parse_coauthor_trailers(
            "subject\n\nBody text\nCo-authored-by: NotATrailer <not@example.com>",
        );
        assert!(trailers.is_empty());
    }

    #[test]
    fn stripping_keeps_other_trailers_and_drops_an_emptied_block() {
        let stripped = strip_coauthor_trailers(
            "subject\n\nBody\n\nCo-authored-by: Gone <gone@example.com>\nSigned-off-by: Keep <keep@example.com>",
        );
        assert_eq!(
            stripped,
            "subject\n\nBody\n\nSigned-off-by: Keep <keep@example.com>"
        );
        let emptied =
            strip_coauthor_trailers("subject\n\nBody\n\nCo-authored-by: Gone <gone@example.com>");
        assert_eq!(emptied, "subject\n\nBody");
    }
}
