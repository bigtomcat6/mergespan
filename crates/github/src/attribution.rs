//! Squash-merge commit-message attribution.
//!
//! GitHub builds the default squash commit message from the pull request's
//! commits. When the merge API receives an explicit `commit_message`, GitHub
//! uses it verbatim and does not add its own `Co-authored-by` trailers. The
//! queue therefore rebuilds the parts of GitHub's message that must be kept
//! and appends this App's bot identity as the last co-author.
//!
//! The rebuild follows the observed GitHub defaults:
//!
//! - merge commits are omitted from the commit list but their authors and
//!   explicit co-authors still count;
//! - a one-commit pull request keeps the commit body;
//! - a multi-commit pull request lists `* <subject>` followed by the body;
//! - existing `Co-authored-by` trailers are kept;
//! - the pull request author is not repeated as a co-author;
//! - generated trailers follow a `---------` separator and are deduplicated.
//!
//! The commit title is always `<pull request title> (#<number>)`.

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

/// Build the attributed squash commit message, or `None` when the default
/// GitHub message already credits this App.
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
    // A bot-authored pull request already authors the squash commit.
    if pull_author.is_some_and(|author| identity_matches_bot(author, bot)) {
        return Ok(None);
    }
    let title = commit_title(number, pull_title);
    let body = commit_listing(commits);
    let mut identities = Vec::new();
    for commit in commits {
        collect_commit_identities(commit, &mut identities);
    }
    let author_exclusions = pull_author.map(AuthorExclusion::from);
    identities.retain(|identity| {
        !author_exclusions
            .as_ref()
            .is_some_and(|excluded| excluded.matches(identity))
    });
    dedup_identities(&mut identities);
    // GitHub already attributes this App when it authored or co-authored any
    // commit; do not add a duplicate trailer.
    if identities
        .iter()
        .any(|identity| identity_matches_bot_identity(identity, bot))
    {
        return Ok(None);
    }
    identities.push(Identity {
        name: bot.login.clone(),
        email: bot.email(),
        login: Some(bot.login.clone()),
    });
    dedup_identities(&mut identities);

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
    let message = message.replace("\r\n", "\n");
    let message = message.trim_end_matches('\n');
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

fn dedup_identities(identities: &mut Vec<Identity>) {
    let mut seen = std::collections::BTreeSet::new();
    identities.retain(|identity| {
        let key = identity.email.to_ascii_lowercase();
        !key.is_empty() && seen.insert(key)
    });
}

fn identity_matches_bot(author: &User, bot: &BotIdentity) -> bool {
    author.login.eq_ignore_ascii_case(bot.login()) || author.id == Some(bot.id())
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

/// Parse explicit `Co-authored-by` trailers from the final commit-message
/// paragraph.
///
/// Git and GitHub only recognize trailers in the message's trailer block, so
/// lookalike lines quoted in the body are ignored. The key is matched
/// case-insensitively and the value must end in `<email>`. Malformed lines are
/// ignored instead of being guessed at.
pub fn parse_coauthor_trailers(message: &str) -> Vec<(String, String)> {
    let mut trailers = Vec::new();
    let message = message.replace("\r\n", "\n");
    let block = message
        .trim_end_matches('\n')
        .rsplit("\n\n")
        .next()
        .unwrap_or("");
    for line in block.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("Co-authored-by") {
            continue;
        }
        let value = value.trim();
        let Some(open) = value.rfind('<') else {
            continue;
        };
        if !value.ends_with('>') || open + 1 >= value.len() {
            continue;
        }
        let name = value[..open].trim();
        let email = &value[open + 1..value.len() - 1];
        if is_usable_identity(name, email) {
            trailers.push((name.to_owned(), email.to_owned()));
        }
    }
    trailers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{GitPerson, PullRequestCommitDetails, User};

    fn user(login: &str, id: u64) -> User {
        User {
            login: login.into(),
            id: Some(id),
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
        let trailers: Vec<&str> = trailer_block
            .lines()
            .filter(|line| line.starts_with("Co-authored-by:"))
            .collect();
        assert_eq!(
            trailers,
            vec![
                "Co-authored-by: Bob <bob@example.com>",
                "Co-authored-by: Carol <carol@example.com>",
                "Co-authored-by: mergespan[bot] <4242+mergespan[bot]@users.noreply.github.com>",
            ]
        );
        assert_eq!(trailers.len(), 3, "Bob's explicit trailer is deduplicated");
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
    fn a_bot_authored_pr_gets_no_custom_message() {
        let commits = vec![commit("app: work", 1)];
        assert_eq!(
            build_squash_attribution(
                7,
                "app: work",
                Some(&user("mergespan[bot]", 4242)),
                &commits,
                &bot()
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn an_existing_bot_trailer_is_not_duplicated() {
        let mut commits = vec![commit("app: work", 1)];
        commits[0].commit.message = format!("app: work\n\n{}", bot().trailer());
        assert_eq!(
            build_squash_attribution(7, "app: work", Some(&user("alice", 11)), &commits, &bot())
                .unwrap(),
            None
        );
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
            "subject\n\nCo-authored-by: broken\nCo-authored-by: <only@example.com>\n\
             Co-Authored-By: Real Name <real@example.com>\nnot a trailer",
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
}
