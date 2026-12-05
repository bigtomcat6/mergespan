//! Queue configuration, loaded from `.github/mergespan.toml`.
//!
//! Parsing is pure: the runtime reads the file and hands its contents to
//! [`Config::from_toml`]. v0.1 only supports squash merges, so there is no
//! merge-method setting.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

pub const DEFAULT_BASE: &str = "main";
pub const DEFAULT_QUEUE_LABEL: &str = "queue";
pub const DEFAULT_URGENT_LABEL: &str = "urgent";
pub const DEFAULT_TIMEOUT_MINUTES: u64 = 60;

/// Which commits run repository CI. `queue_only` runs CI only on queue
/// candidates; `pr_and_queue` (the default) also runs CI on pull-request heads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiMode {
    #[default]
    PrAndQueue,
    QueueOnly,
}

impl fmt::Display for CiMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PrAndQueue => formatter.write_str("pr_and_queue"),
            Self::QueueOnly => formatter.write_str("queue_only"),
        }
    }
}

/// MergeSpan configuration for one repository and one target branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Branch that candidates are built from and merged into.
    #[serde(default = "default_base")]
    pub base: String,
    /// Label that enqueues a pull request.
    #[serde(default = "default_queue_label")]
    pub queue_label: String,
    /// Label that moves a pull request to the head of the queue.
    #[serde(default = "default_urgent_label")]
    pub urgent_label: String,
    /// Required check names that must pass on the exact candidate commit.
    pub required_checks: Vec<String>,
    /// Candidate validation timeout. Defaults to 60 minutes.
    #[serde(default = "default_timeout_minutes")]
    pub timeout_minutes: u64,
    /// When true, pull requests whose head branch lives in another repository
    /// are ignored. Defaults to false.
    #[serde(default)]
    pub same_repo_only: bool,
    /// Which commits run repository CI. Defaults to `pr_and_queue`, including
    /// for persisted checkpoints that predate this field.
    #[serde(default)]
    pub ci_mode: CiMode,
}

impl Config {
    /// Parse and validate the repository configuration file.
    ///
    /// An omitted `base` resolves to [`DEFAULT_BASE`]. The runtime uses
    /// [`Self::from_toml_with_default_base`] so a repository whose actual
    /// default branch is not `main` does not silently bind the wrong branch.
    pub fn from_toml(source: &str) -> Result<Self, ConfigError> {
        Self::from_toml_with_default_base(source, DEFAULT_BASE)
    }

    /// Parse and validate with an explicit default for an omitted `base`.
    ///
    /// `default_base` is the repository's actual default branch, already
    /// validated by the runtime. An explicit `base` in the file is preserved
    /// verbatim and the caller still compares it with the actual default.
    pub fn from_toml_with_default_base(
        source: &str,
        default_base: impl Into<String>,
    ) -> Result<Self, ConfigError> {
        let mut table: toml::Table =
            toml::from_str(source).map_err(|error| ConfigError::Parse(error.to_string()))?;
        // TOML omission resolves to the repository's actual default branch.
        // Persisted legacy snapshots are deserialized directly through serde,
        // whose field default stays `main` for compatibility.
        if !table.contains_key("base") {
            table.insert("base".into(), toml::Value::String(default_base.into()));
        }
        let config: Self = toml::Value::Table(table)
            .try_into()
            .map_err(|error: toml::de::Error| ConfigError::Parse(error.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// Build the configuration inferred from an absent repository file.
    ///
    /// Only the required checks come from GitHub branch rules; every other
    /// value uses the documented non-file defaults. The caller must still
    /// validate the result before installing it.
    pub fn inferred(base: impl Into<String>, required_checks: Vec<String>) -> Self {
        Self {
            base: base.into(),
            queue_label: default_queue_label(),
            urgent_label: default_urgent_label(),
            required_checks,
            timeout_minutes: default_timeout_minutes(),
            same_repo_only: true,
            ci_mode: CiMode::default(),
        }
    }

    /// Reject configurations that would silently merge without checks or with
    /// ambiguous labels.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.base.trim().is_empty() {
            return Err(ConfigError::Invalid("`base` must not be empty".into()));
        }
        if self.queue_label.trim().is_empty() {
            return Err(ConfigError::Invalid(
                "`queue_label` must not be empty".into(),
            ));
        }
        if self.urgent_label.trim().is_empty() {
            return Err(ConfigError::Invalid(
                "`urgent_label` must not be empty".into(),
            ));
        }
        if self.queue_label == self.urgent_label {
            return Err(ConfigError::Invalid(
                "`queue_label` and `urgent_label` must differ".into(),
            ));
        }
        if self.required_checks.is_empty() {
            return Err(ConfigError::Invalid(
                "`required_checks` must list at least one check".into(),
            ));
        }

        let mut seen = BTreeSet::new();
        for name in &self.required_checks {
            if name.trim().is_empty() {
                return Err(ConfigError::Invalid(
                    "`required_checks` must not contain an empty name".into(),
                ));
            }
            if !seen.insert(name.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "`required_checks` contains `{name}` more than once"
                )));
            }
        }

        if self.timeout_minutes == 0 {
            return Err(ConfigError::Invalid(
                "`timeout_minutes` must be greater than zero".into(),
            ));
        }

        Ok(())
    }

    /// Validation timeout in milliseconds, saturating on extreme values.
    pub fn timeout_ms(&self) -> u64 {
        self.timeout_minutes.saturating_mul(60_000)
    }
}

/// Configuration parse or validation failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    Parse(String),
    Invalid(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(message) => write!(formatter, "invalid mergespan.toml: {message}"),
            Self::Invalid(message) => write!(formatter, "invalid mergespan.toml: {message}"),
        }
    }
}

impl std::error::Error for ConfigError {}

fn default_base() -> String {
    DEFAULT_BASE.into()
}

fn default_queue_label() -> String {
    DEFAULT_QUEUE_LABEL.into()
}

fn default_urgent_label() -> String {
    DEFAULT_URGENT_LABEL.into()
}

fn default_timeout_minutes() -> u64 {
    DEFAULT_TIMEOUT_MINUTES
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUIRED: &str = "required_checks = ['ci']\nsame_repo_only = true\n";

    #[test]
    fn omitted_base_resolves_to_the_repository_default() {
        let config = Config::from_toml_with_default_base(REQUIRED, "trunk").unwrap();
        assert_eq!(config.base, "trunk");
    }

    #[test]
    fn explicit_base_is_preserved_for_the_runtime_mismatch_check() {
        let source = format!("base = 'main'\n{REQUIRED}");
        let config = Config::from_toml_with_default_base(&source, "trunk").unwrap();
        assert_eq!(config.base, "main");
    }

    #[test]
    fn legacy_snapshot_without_base_still_deserializes_to_main() {
        // Persisted checkpoints predate the repository-default resolution;
        // serde's field default stays `main` for them.
        let snapshot = serde_json::json!({
            "queue_label": "queue",
            "urgent_label": "urgent",
            "required_checks": ["ci"],
            "timeout_minutes": 60,
            "same_repo_only": true,
            "ci_mode": "pr_and_queue"
        });
        let config: Config = serde_json::from_value(snapshot).unwrap();
        assert_eq!(config.base, "main");
    }
}
