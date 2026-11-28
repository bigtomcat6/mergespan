//! Small validators shared by request construction and webhook parsing.
//!
//! They intentionally accept only what can be represented safely in a GitHub
//! REST path, query, or JSON body. Values that fail here are rejected before a
//! request is built, so they can never change the request host or path shape.

/// Return whether `value` is a 40 or 64 character hexadecimal object ID.
pub(crate) fn is_git_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Return whether `value` is a non-empty ASCII token without whitespace.
pub(crate) fn is_ascii_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 8192
        && value
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'"' && byte != b'\\')
}

/// Validate a GitHub login or repository name component.
pub(crate) fn validate_repo_component(value: &str) -> Result<(), &'static str> {
    if value.is_empty() {
        return Err("repository component is empty");
    }
    if value.len() > 100 {
        return Err("repository component is too long");
    }
    if matches!(value, "." | "..") {
        return Err("repository component is not a name");
    }
    if value
        .chars()
        .any(|character| character.is_control() || character.is_whitespace() || character == '/')
    {
        return Err("repository component contains a forbidden character");
    }
    Ok(())
}

/// Validate an `owner/name` repository full name.
pub(crate) fn validate_repo_full_name(value: &str) -> Result<(), &'static str> {
    let Some((owner, name)) = value.split_once('/') else {
        return Err("repository full name must be owner/name");
    };
    if name.contains('/') {
        return Err("repository full name must contain exactly one slash");
    }
    validate_repo_component(owner)?;
    validate_repo_component(name)
}

/// Validate a branch or tag path (without the leading `refs/heads/` or
/// `refs/tags/`), following the safe subset of `git check-ref-format`.
pub(crate) fn validate_ref_path(value: &str) -> Result<(), &'static str> {
    if value.is_empty() {
        return Err("git ref is empty");
    }
    if value.len() > 255 {
        return Err("git ref is too long");
    }
    if value.starts_with('/') || value.ends_with('/') || value.contains("//") {
        return Err("git ref has an empty path component");
    }
    if value.contains("..") || value.contains("@{") || value == "@" {
        return Err("git ref contains a forbidden sequence");
    }
    for character in value.chars() {
        if character.is_control()
            || character.is_whitespace()
            || matches!(character, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        {
            return Err("git ref contains a forbidden character");
        }
    }
    for component in value.split('/') {
        if component.is_empty()
            || component.starts_with('.')
            || component.ends_with('.')
            || component.ends_with(".lock")
        {
            return Err("git ref has a forbidden path component");
        }
    }
    Ok(())
}

/// Validate a full ref such as `refs/heads/main`.
pub(crate) fn validate_full_ref(value: &str) -> Result<(), &'static str> {
    let Some(rest) = value.strip_prefix("refs/") else {
        return Err("git ref must start with `refs/`");
    };
    if !rest.contains('/') {
        return Err("git ref must include a namespace and name");
    }
    validate_ref_path(rest)
}

/// Validate a repository-relative file path used by the contents API.
pub(crate) fn validate_repo_path(value: &str) -> Result<(), &'static str> {
    if value.is_empty() {
        return Err("repository path is empty");
    }
    if value.len() > 1024 {
        return Err("repository path is too long");
    }
    if value.starts_with('/') || value.ends_with('/') {
        return Err("repository path must be relative");
    }
    if value.contains('\\') {
        return Err("repository path contains a backslash");
    }
    for component in value.split('/') {
        if component.is_empty() || matches!(component, "." | "..") {
            return Err("repository path has a forbidden component");
        }
        if component.chars().any(char::is_control) {
            return Err("repository path contains a control character");
        }
    }
    Ok(())
}

/// Validate an action name as sent by GitHub (`labeled`, `completed`, ...).
pub(crate) fn validate_action(value: &str) -> Result<(), &'static str> {
    if value.is_empty() || value.len() > 64 {
        return Err("webhook action has an invalid length");
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err("webhook action has an invalid character");
    }
    Ok(())
}

/// Validate a webhook delivery ID. GitHub sends UUID-shaped values; this only
/// requires a bounded, header-safe printable token so it is a stable dedup key.
pub(crate) fn validate_delivery_id(value: &str) -> Result<(), &'static str> {
    if value.is_empty() || value.len() > 128 {
        return Err("delivery id has an invalid length");
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_graphic() && byte != b',' && byte != b'"')
    {
        return Err("delivery id has an invalid character");
    }
    Ok(())
}

/// Validate a label name used as one URL path component.
pub(crate) fn validate_label_name(value: &str) -> Result<(), &'static str> {
    if value.is_empty() {
        return Err("label name is empty");
    }
    if value.len() > 250 {
        return Err("label name is too long");
    }
    if value.chars().any(char::is_control) {
        return Err("label name contains a control character");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha_accepts_sha1_and_sha256_lengths() {
        assert!(is_git_sha(&"a".repeat(40)));
        assert!(is_git_sha(&"A".repeat(64)));
        assert!(!is_git_sha(&"a".repeat(39)));
        assert!(!is_git_sha(&"g".repeat(40)));
    }

    #[test]
    fn refs_reject_traversal_and_forbidden_sequences() {
        assert!(validate_ref_path("mergespan/queue/12").is_ok());
        assert!(validate_ref_path("feature/x").is_ok());
        assert!(validate_ref_path("../main").is_err());
        assert!(validate_ref_path("main..x").is_err());
        assert!(validate_ref_path("main\n").is_err());
        assert!(validate_ref_path(".hidden").is_err());
        assert!(validate_ref_path("x.lock").is_err());
        assert!(validate_full_ref("refs/heads/main").is_ok());
        assert!(validate_full_ref("heads/main").is_err());
    }
}
