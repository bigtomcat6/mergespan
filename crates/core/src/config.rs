//! Queue configuration, loaded from `.github/mergespan.toml`.
//!
//! Parsing is pure: the runtime reads the file and hands its contents to
//! [`Config::from_toml`]. v0.1 only supports squash merges, so there is no
//! merge-method setting.
//!
//! Unknown top-level settings are ignored for forward compatibility. Callers
//! that want to show them use [`Config::from_toml_with_warnings`]. The optional
//! `min_version` key is checked against this build but, like warnings, is not
//! part of the persisted [`Config`] shape.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;

use semver::Version;
use serde::de::{self, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize};

pub const DEFAULT_BASE: &str = "main";
pub const DEFAULT_QUEUE_LABEL: &str = "queue";
pub const DEFAULT_URGENT_LABEL: &str = "urgent";
pub const DEFAULT_TIMEOUT_MINUTES: u64 = 60;

const MIN_VERSION_FIELD: &str = "min_version";
const KNOWN_TOP_LEVEL_FIELDS: [&str; 8] = [
    "base",
    "queue_label",
    "urgent_label",
    "required_checks",
    "timeout_minutes",
    "same_repo_only",
    "ci_mode",
    MIN_VERSION_FIELD,
];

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
///
/// Unknown keys are ignored so older builds tolerate newer settings. Use
/// [`Config::from_toml_with_warnings`] when the ignored names must be shown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

/// One ignored top-level setting, with a close known key when one exists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigWarning {
    /// Unknown top-level key as written in the file.
    pub field: String,
    /// Known key one or two character edits away, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

impl ConfigWarning {
    /// Human-readable text for setup evidence and logs.
    pub fn message(&self) -> String {
        match &self.suggestion {
            Some(suggestion) => format!("`{}` (Did you mean `{suggestion}`?)", self.field),
            None => format!("`{}`", self.field),
        }
    }
}

impl Config {
    /// Parse and validate the repository configuration file.
    ///
    /// Unknown top-level settings are ignored. Use
    /// [`Self::from_toml_with_warnings`] to receive them.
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
        Self::from_toml_with_default_base_and_warnings(source, default_base)
            .map(|(config, _)| config)
    }

    /// Parse and validate, returning ignored top-level settings separately.
    ///
    /// Warnings are parse evidence only; they are never part of [`Config`].
    /// Uses [`DEFAULT_BASE`] for the omitted `base` field; callers that need
    /// the repository's actual default branch should use
    /// [`Self::from_toml_with_default_base_and_warnings`].
    pub fn from_toml_with_warnings(
        source: &str,
    ) -> Result<(Self, Vec<ConfigWarning>), ConfigError> {
        Self::from_toml_with_default_base_and_warnings(source, DEFAULT_BASE)
    }

    /// Parse with an explicit default for an omitted `base` and return ignored
    /// top-level settings.
    ///
    /// Combines [`Self::from_toml_with_default_base`] with
    /// [`Self::from_toml_with_warnings`]: `min_version` is enforced, an omitted
    /// `base` resolves to `default_base`, and unknown top-level keys are
    /// reported without changing queue policy.
    pub fn from_toml_with_default_base_and_warnings(
        source: &str,
        default_base: impl Into<String>,
    ) -> Result<(Self, Vec<ConfigWarning>), ConfigError> {
        let default_base = default_base.into();
        // Scan first: unknown fields are read as `IgnoredAny`, so values that
        // only the typed deserializer can represent (for example a `u64`
        // above `i64::MAX` in an unknown key) do not fail the file.
        let scan: TopLevelScan =
            toml::from_str(source).map_err(|error| ConfigError::Parse(error.to_string()))?;
        if let Some(min_version) = scan.min_version {
            check_min_version(min_version)?;
        }

        let mut config: Self =
            toml::from_str(source).map_err(|error| ConfigError::Parse(error.to_string()))?;
        // TOML omission resolves to the repository's actual default branch.
        // Persisted legacy snapshots are deserialized directly through serde,
        // whose field default stays `main` for compatibility.
        if !scan.fields.iter().any(|field| field == "base") {
            config.base = default_base;
        }
        config.validate()?;
        Ok((config, warnings_from_fields(scan.fields)))
    }

    /// Unknown top-level settings in a syntactically valid file.
    ///
    /// Returns no warnings when the TOML itself cannot be parsed, so callers
    /// can still show hints next to a typed or validation failure.
    pub fn warnings_from_toml(source: &str) -> Vec<ConfigWarning> {
        match toml::from_str::<TopLevelScan>(source) {
            Ok(scan) => warnings_from_fields(scan.fields),
            Err(_) => Vec::new(),
        }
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

fn is_known_top_level(key: &str) -> bool {
    KNOWN_TOP_LEVEL_FIELDS.contains(&key)
}

fn warnings_from_fields(fields: Vec<String>) -> Vec<ConfigWarning> {
    let mut warnings: Vec<ConfigWarning> = fields
        .into_iter()
        .filter(|key| !is_known_top_level(key))
        .map(|field| ConfigWarning {
            suggestion: suggest_key(&field).map(str::to_owned),
            field,
        })
        .collect();
    warnings.sort_by(|left, right| left.field.cmp(&right.field));
    warnings
}

/// Top-level keys and the raw `min_version` value.
///
/// This visitor reads each value as [`IgnoredAny`] instead of materializing a
/// [`toml::Value`], so values that only the typed deserializer can represent
/// (for example `u64` above `i64::MAX`) do not turn a valid file into a parse
/// error.
#[derive(Default)]
struct TopLevelScan {
    fields: Vec<String>,
    min_version: Option<MinVersionField>,
}

impl<'de> Deserialize<'de> for TopLevelScan {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        struct TopLevelVisitor;
        impl<'de> Visitor<'de> for TopLevelVisitor {
            type Value = TopLevelScan;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a TOML table")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut scan = TopLevelScan::default();
                while let Some(key) = map.next_key::<String>()? {
                    if key == MIN_VERSION_FIELD {
                        scan.min_version = Some(map.next_value()?);
                    } else {
                        map.next_value::<IgnoredAny>()?;
                        scan.fields.push(key);
                    }
                }
                Ok(scan)
            }
        }
        deserializer.deserialize_map(TopLevelVisitor)
    }
}

/// The raw `min_version` value without committing to a concrete type.
#[derive(Debug)]
enum MinVersionField {
    Text(String),
    Other,
}

impl<'de> Deserialize<'de> for MinVersionField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        struct MinVersionVisitor;
        impl<'de> Visitor<'de> for MinVersionVisitor {
            type Value = MinVersionField;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string containing a strict SemVer version")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(MinVersionField::Text(value.to_owned()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(MinVersionField::Text(value))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MinVersionField::Other)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(MinVersionField::Other)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(MinVersionField::Other)
            }

            fn visit_i128<E: de::Error>(self, _: i128) -> Result<Self::Value, E> {
                Ok(MinVersionField::Other)
            }

            fn visit_u128<E: de::Error>(self, _: u128) -> Result<Self::Value, E> {
                Ok(MinVersionField::Other)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MinVersionField::Other)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(MinVersionField::Other)
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(MinVersionField::Other)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: de::Deserializer<'de>,
            {
                deserializer.deserialize_any(MinVersionVisitor)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: de::SeqAccess<'de>,
            {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MinVersionField::Other)
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(MinVersionField::Other)
            }
        }

        deserializer.deserialize_any(MinVersionVisitor)
    }
}

fn check_min_version(value: MinVersionField) -> Result<(), ConfigError> {
    let MinVersionField::Text(raw) = value else {
        return Err(ConfigError::Invalid(
            "`min_version` must be a string containing a strict SemVer version, for example `0.2.0`"
                .into(),
        ));
    };
    let required = Version::parse(&raw).map_err(|_| {
        ConfigError::Invalid(format!(
            "`min_version` must be a strict SemVer string, for example `0.2.0`; got `{raw}`"
        ))
    })?;
    let current =
        Version::parse(env!("CARGO_PKG_VERSION")).expect("the crate version is valid SemVer");
    if current.cmp_precedence(&required) == Ordering::Less {
        return Err(ConfigError::Invalid(format!(
            "`min_version` requires MergeSpan {required} or newer; this build is {current}"
        )));
    }
    Ok(())
}

fn suggest_key(field: &str) -> Option<&'static str> {
    KNOWN_TOP_LEVEL_FIELDS
        .iter()
        .copied()
        .filter_map(|known| {
            let distance = edit_distance(field, known);
            (1..=2).contains(&distance).then_some((distance, known))
        })
        .min_by_key(|(distance, known)| (*distance, *known))
        .map(|(_, known)| known)
}

fn edit_distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0; right.len() + 1];
    for (row, left_char) in left.chars().enumerate() {
        current[0] = row + 1;
        for (column, right_char) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_char != *right_char);
            current[column + 1] = (previous[column + 1] + 1)
                .min(current[column] + 1)
                .min(substitution);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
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

    #[test]
    fn warnings_returned_for_unknown_keys() {
        let source = "required_checks = ['ci']\nrequird_checks = ['build']\n";
        let (config, warnings) = Config::from_toml_with_warnings(source).unwrap();
        assert_eq!(config.required_checks, vec!["ci"]);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].field, "requird_checks");
        assert_eq!(warnings[0].suggestion.as_deref(), Some("required_checks"));
    }

    #[test]
    fn min_version_accepted_when_satisfied() {
        let source = format!(
            "required_checks = ['ci']\nmin_version = \"{}\"\n",
            env!("CARGO_PKG_VERSION")
        );
        let config = Config::from_toml(&source).unwrap();
        assert_eq!(config.required_checks, vec!["ci"]);
    }

    #[test]
    fn min_version_rejected_when_newer() {
        let source = "required_checks = ['ci']\nmin_version = \"999.0.0\"\n";
        let error = Config::from_toml(source).expect_err("invalid minimum must fail closed");
        assert!(matches!(error, ConfigError::Invalid(_)));
        assert!(format!("{error}").contains("min_version"));
    }

    #[test]
    fn min_version_rejected_when_invalid() {
        let source = "required_checks = ['ci']\nmin_version = 123\n";
        let error = Config::from_toml(source).expect_err("non-string min_version must fail closed");
        assert!(matches!(error, ConfigError::Invalid(_)));
    }

    #[test]
    fn unknown_keys_do_not_affect_deserialization() {
        let source = "required_checks = ['ci']\nunknown_key = true\n";
        let config = Config::from_toml(source).unwrap();
        assert_eq!(config.required_checks, vec!["ci"]);
    }

    #[test]
    fn parse_with_base_injects_default_and_returns_warnings() {
        let source = "required_checks = ['ci']\n";
        let (config, warnings) =
            Config::from_toml_with_default_base_and_warnings(source, "trunk").unwrap();
        assert_eq!(config.base, "trunk");
        assert!(warnings.is_empty());
    }
}
