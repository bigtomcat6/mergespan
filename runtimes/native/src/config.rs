//! Native runtime configuration and credential loading.
//!
//! # Credentials
//!
//! Credential *values* are never accepted on the command line, in environment
//! variables, or in the config file. Only file *paths* are configured. By
//! default the paths resolve inside systemd's `$CREDENTIALS_DIRECTORY`
//! (populated by `LoadCredential=`), and an explicit path may be supplied for
//! non-systemd deployments.
//!
//! # Defaults
//!
//! * `listen` defaults to `127.0.0.1:8080` — put TLS or a tunnel in front.
//! * `data_dir` has no default; it must be explicit so the advisory lock and
//!   SQLite file live in a predictable, backed-up location.
//! * `app_id` has no default; it is not a secret.

use std::fmt;
use std::path::{Path, PathBuf};

use clap::Parser;

/// Credential file name for the GitHub App private key inside
/// `$CREDENTIALS_DIRECTORY`.
pub const CREDENTIAL_APP_PRIVATE_KEY: &str = "github-app-private-key";
/// Credential file name for the webhook HMAC secret.
pub const CREDENTIAL_WEBHOOK_SECRET: &str = "github-webhook-secret";
/// Credential file name for the GitHub App OAuth client secret.
pub const CREDENTIAL_APP_CLIENT_SECRET: &str = "github-app-client-secret";
/// Credential file name for the dashboard session HMAC secret.
pub const CREDENTIAL_SESSION_SECRET: &str = "session-secret";

/// Default HTTP listen address. HTTP only: terminate TLS in a proxy or tunnel.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8080";

/// Native runtime CLI. Every option also has an environment fallback except
/// credentials, which are read only from files.
#[derive(Debug, Parser)]
#[command(
    name = "mergespan",
    version,
    about = "MergeSpan native GitHub merge queue"
)]
pub struct Cli {
    /// GitHub App numeric ID (not a secret).
    #[arg(long, env = "MERGESPAN_APP_ID")]
    pub app_id: Option<u64>,

    /// Optional TOML config file. Command-line flags override its values.
    #[arg(long, env = "MERGESPAN_CONFIG")]
    pub config: Option<PathBuf>,

    /// Directory holding `mergespan.sqlite3` and the advisory lock.
    #[arg(long, env = "MERGESPAN_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// HTTP listen address. Defaults to 127.0.0.1:8080 (HTTP only).
    #[arg(long, env = "MERGESPAN_LISTEN")]
    pub listen: Option<String>,

    /// Path to the GitHub App private key PEM. Defaults to
    /// `$CREDENTIALS_DIRECTORY/github-app-private-key`.
    #[arg(long, env = "MERGESPAN_APP_PRIVATE_KEY_FILE")]
    pub app_private_key_file: Option<PathBuf>,

    /// Path to the webhook HMAC secret file. Defaults to
    /// `$CREDENTIALS_DIRECTORY/github-webhook-secret`.
    #[arg(long, env = "MERGESPAN_WEBHOOK_SECRET_FILE")]
    pub webhook_secret_file: Option<PathBuf>,

    /// Repository owner, used only to pre-seed identity before the first
    /// webhook. Normally learned from signed deliveries.
    #[arg(long, env = "MERGESPAN_REPOSITORY_OWNER")]
    pub repository_owner: Option<String>,

    /// Repository name, paired with `repository_owner`.
    #[arg(long, env = "MERGESPAN_REPOSITORY_NAME")]
    pub repository_name: Option<String>,

    /// Public dashboard origin, e.g. `https://mergespan.example.com`. When
    /// set, the GitHub OAuth client id/secrets must also be configured.
    #[arg(long, env = "MERGESPAN_DASHBOARD_ORIGIN")]
    pub dashboard_origin: Option<String>,

    /// GitHub App OAuth client id (not a secret).
    #[arg(long, env = "MERGESPAN_APP_CLIENT_ID")]
    pub app_client_id: Option<String>,

    /// Path to the GitHub App OAuth client secret file. Defaults to
    /// `$CREDENTIALS_DIRECTORY/github-app-client-secret`.
    #[arg(long, env = "MERGESPAN_APP_CLIENT_SECRET_FILE")]
    pub app_client_secret_file: Option<PathBuf>,

    /// Path to the dashboard session HMAC secret file (at least 32 bytes).
    /// Defaults to `$CREDENTIALS_DIRECTORY/session-secret`.
    #[arg(long, env = "MERGESPAN_SESSION_SECRET_FILE")]
    pub session_secret_file: Option<PathBuf>,
}

/// File-based configuration. Unknown fields are rejected so a typo cannot
/// silently fall back to a default.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    pub app_id: Option<u64>,
    pub data_dir: Option<PathBuf>,
    pub listen: Option<String>,
    pub app_private_key_file: Option<PathBuf>,
    pub webhook_secret_file: Option<PathBuf>,
    pub repository_owner: Option<String>,
    pub repository_name: Option<String>,
    pub dashboard_origin: Option<String>,
    pub app_client_id: Option<String>,
    pub app_client_secret_file: Option<PathBuf>,
    pub session_secret_file: Option<PathBuf>,
}

/// Fully resolved runtime configuration.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub app_id: u64,
    pub data_dir: PathBuf,
    pub listen: String,
    pub app_private_key_file: PathBuf,
    pub webhook_secret_file: PathBuf,
    pub repository: Option<(String, String)>,
    /// Dashboard OAuth/session settings. `None` disables login and the API
    /// while leaving static pages, `/health` and `/webhook` untouched.
    pub dashboard: Option<DashboardSettings>,
}

/// Dashboard configuration with credential *paths*, never credential values.
#[derive(Debug, Clone)]
pub struct DashboardSettings {
    pub origin: String,
    pub client_id: String,
    pub client_secret_file: PathBuf,
    pub session_secret_file: PathBuf,
}

impl RuntimeConfig {
    /// Merge CLI flags over the optional config file, applying defaults and
    /// validating that every required value is present.
    pub fn resolve(cli: Cli) -> Result<Self, ConfigError> {
        let file = match &cli.config {
            Some(path) => {
                let source = std::fs::read_to_string(path).map_err(|_| ConfigError::Unreadable)?;
                toml::from_str::<ConfigFile>(&source).map_err(|_| ConfigError::InvalidFile)?
            }
            None => ConfigFile::default(),
        };

        let app_id = cli
            .app_id
            .or(file.app_id)
            .filter(|id| *id != 0)
            .ok_or(ConfigError::MissingAppId)?;
        let data_dir = cli
            .data_dir
            .or(file.data_dir)
            .ok_or(ConfigError::MissingDataDir)?;
        if data_dir.as_os_str().is_empty() {
            return Err(ConfigError::MissingDataDir);
        }
        let listen = cli
            .listen
            .or(file.listen)
            .unwrap_or_else(|| DEFAULT_LISTEN.to_owned());
        parse_listen(&listen)?;

        let app_private_key_file = cli
            .app_private_key_file
            .or(file.app_private_key_file)
            .or_else(|| credential_path(CREDENTIAL_APP_PRIVATE_KEY))
            .ok_or(ConfigError::MissingCredentialDirectory)?;
        let webhook_secret_file = cli
            .webhook_secret_file
            .or(file.webhook_secret_file)
            .or_else(|| credential_path(CREDENTIAL_WEBHOOK_SECRET))
            .ok_or(ConfigError::MissingCredentialDirectory)?;

        let owner = cli.repository_owner.or(file.repository_owner);
        let name = cli.repository_name.or(file.repository_name);
        let repository = match (owner, name) {
            (Some(owner), Some(name)) if !owner.trim().is_empty() && !name.trim().is_empty() => {
                Some((owner, name))
            }
            (None, None) => None,
            _ => return Err(ConfigError::IncompleteRepository),
        };

        let dashboard_origin = cli.dashboard_origin.or(file.dashboard_origin);
        let app_client_id = cli.app_client_id.or(file.app_client_id);
        let app_client_secret_file = cli.app_client_secret_file.or(file.app_client_secret_file);
        let session_secret_file = cli.session_secret_file.or(file.session_secret_file);
        let dashboard = match dashboard_origin {
            Some(origin) => {
                let origin = origin.trim().to_owned();
                if origin.is_empty() {
                    return Err(ConfigError::InvalidDashboard);
                }
                let client_id = app_client_id
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
                    .ok_or(ConfigError::IncompleteDashboard)?;
                let client_secret_file = app_client_secret_file
                    .or_else(|| credential_path(CREDENTIAL_APP_CLIENT_SECRET))
                    .ok_or(ConfigError::MissingCredentialDirectory)?;
                let session_secret_file = session_secret_file
                    .or_else(|| credential_path(CREDENTIAL_SESSION_SECRET))
                    .ok_or(ConfigError::MissingCredentialDirectory)?;
                Some(DashboardSettings {
                    origin,
                    client_id,
                    client_secret_file,
                    session_secret_file,
                })
            }
            None => {
                if app_client_id.is_some()
                    || app_client_secret_file.is_some()
                    || session_secret_file.is_some()
                {
                    return Err(ConfigError::IncompleteDashboard);
                }
                None
            }
        };

        Ok(Self {
            app_id,
            data_dir,
            listen,
            app_private_key_file,
            webhook_secret_file,
            repository,
            dashboard,
        })
    }
}

/// Resolve a credential path inside `$CREDENTIALS_DIRECTORY`.
fn credential_path(name: &str) -> Option<PathBuf> {
    let directory = std::env::var_os("CREDENTIALS_DIRECTORY")?;
    if directory.is_empty() {
        return None;
    }
    Some(Path::new(&directory).join(name))
}

fn parse_listen(value: &str) -> Result<(), ConfigError> {
    value
        .parse::<std::net::SocketAddr>()
        .map(|_| ())
        .map_err(|_| ConfigError::InvalidListen)
}

/// Load the private key PEM. The value is not logged.
pub fn read_private_key(path: &Path) -> Result<String, ConfigError> {
    let pem = std::fs::read_to_string(path).map_err(|_| ConfigError::UnreadableCredential)?;
    if pem.trim().is_empty() {
        return Err(ConfigError::EmptyCredential);
    }
    Ok(pem)
}

/// Load the webhook HMAC secret. Trailing whitespace from a file is stripped;
/// the result is not logged.
pub fn read_webhook_secret(path: &Path) -> Result<String, ConfigError> {
    let secret = std::fs::read_to_string(path).map_err(|_| ConfigError::UnreadableCredential)?;
    let secret = secret.trim().to_owned();
    if secret.is_empty() {
        return Err(ConfigError::EmptyCredential);
    }
    Ok(secret)
}

/// Configuration failures. Messages are static: they never include paths,
/// values or credential contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    MissingAppId,
    MissingDataDir,
    MissingCredentialDirectory,
    IncompleteRepository,
    InvalidListen,
    InvalidFile,
    Unreadable,
    UnreadableCredential,
    EmptyCredential,
    IncompleteDashboard,
    InvalidDashboard,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingAppId => f.write_str("a non-zero GitHub App ID is required"),
            Self::MissingDataDir => f.write_str("a data directory is required"),
            Self::MissingCredentialDirectory => {
                f.write_str("credential paths are unset and CREDENTIALS_DIRECTORY is not present")
            }
            Self::IncompleteRepository => {
                f.write_str("repository owner and name must be set together")
            }
            Self::InvalidListen => f.write_str("listen must be an ip:port socket address"),
            Self::InvalidFile => f.write_str("config file is invalid"),
            Self::Unreadable => f.write_str("config file could not be read"),
            Self::UnreadableCredential => f.write_str("credential file could not be read"),
            Self::EmptyCredential => f.write_str("credential file is empty"),
            Self::IncompleteDashboard => f.write_str(
                "dashboard origin, OAuth client id and secret files must be set together",
            ),
            Self::InvalidDashboard => f.write_str("dashboard origin is empty"),
        }
    }
}

impl std::error::Error for ConfigError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli() -> Cli {
        Cli::parse_from(["mergespan"])
    }

    #[test]
    fn requires_app_id_data_dir_and_credentials() {
        let error = RuntimeConfig::resolve(cli()).unwrap_err();
        assert_eq!(error, ConfigError::MissingAppId);

        let error = RuntimeConfig::resolve(Cli {
            app_id: Some(42),
            ..cli()
        })
        .unwrap_err();
        assert_eq!(error, ConfigError::MissingDataDir);
    }

    #[test]
    fn defaults_listen_to_loopback_http() {
        let config = RuntimeConfig::resolve(Cli {
            app_id: Some(42),
            data_dir: Some(PathBuf::from("/var/lib/mergespan")),
            app_private_key_file: Some(PathBuf::from("/run/creds/key")),
            webhook_secret_file: Some(PathBuf::from("/run/creds/secret")),
            ..cli()
        })
        .unwrap();
        assert_eq!(config.listen, "127.0.0.1:8080");
        assert_eq!(config.repository, None);
        assert!(config.dashboard.is_none());
    }

    #[test]
    fn dashboard_settings_require_origin_client_id_and_both_files() {
        let base = || Cli {
            app_id: Some(42),
            data_dir: Some(PathBuf::from("/tmp/x")),
            app_private_key_file: Some(PathBuf::from("/run/creds/key")),
            webhook_secret_file: Some(PathBuf::from("/run/creds/secret")),
            ..cli()
        };
        let error = RuntimeConfig::resolve(Cli {
            dashboard_origin: Some("https://mergespan.example.com".into()),
            ..base()
        })
        .unwrap_err();
        assert_eq!(error, ConfigError::IncompleteDashboard);

        let error = RuntimeConfig::resolve(Cli {
            app_client_id: Some("Iv1.test".into()),
            ..base()
        })
        .unwrap_err();
        assert_eq!(error, ConfigError::IncompleteDashboard);

        let config = RuntimeConfig::resolve(Cli {
            dashboard_origin: Some("https://mergespan.example.com/".into()),
            app_client_id: Some("Iv1.test".into()),
            app_client_secret_file: Some(PathBuf::from("/run/creds/client")),
            session_secret_file: Some(PathBuf::from("/run/creds/session")),
            ..base()
        })
        .unwrap();
        let dashboard = config.dashboard.unwrap();
        assert_eq!(dashboard.origin, "https://mergespan.example.com/");
        assert_eq!(dashboard.client_id, "Iv1.test");
        assert_eq!(
            dashboard.client_secret_file,
            PathBuf::from("/run/creds/client")
        );
        assert_eq!(
            dashboard.session_secret_file,
            PathBuf::from("/run/creds/session")
        );
    }

    #[test]
    fn explicit_https_listen_is_still_just_a_socket_address() {
        // There is no TLS listener: the address is validated as a socket only.
        let error = RuntimeConfig::resolve(Cli {
            app_id: Some(42),
            data_dir: Some(PathBuf::from("/tmp/x")),
            listen: Some("not-an-address".into()),
            app_private_key_file: Some(PathBuf::from("/run/creds/key")),
            webhook_secret_file: Some(PathBuf::from("/run/creds/secret")),
            ..cli()
        })
        .unwrap_err();
        assert_eq!(error, ConfigError::InvalidListen);
    }

    #[test]
    fn repository_owner_and_name_are_paired() {
        let base = Cli {
            app_id: Some(42),
            data_dir: Some(PathBuf::from("/tmp/x")),
            app_private_key_file: Some(PathBuf::from("/run/creds/key")),
            webhook_secret_file: Some(PathBuf::from("/run/creds/secret")),
            ..cli()
        };
        let error = RuntimeConfig::resolve(Cli {
            repository_owner: Some("acme".into()),
            ..base
        });
        assert_eq!(error.unwrap_err(), ConfigError::IncompleteRepository);
    }

    #[test]
    fn credential_files_reject_empty_content() {
        let directory =
            std::env::temp_dir().join(format!("mergespan-native-config-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("empty");
        std::fs::write(&path, "  \n").unwrap();
        assert_eq!(
            read_webhook_secret(&path).unwrap_err(),
            ConfigError::EmptyCredential
        );
        assert_eq!(
            read_private_key(&path).unwrap_err(),
            ConfigError::EmptyCredential
        );
        let _ = std::fs::remove_dir_all(&directory);
    }
}
