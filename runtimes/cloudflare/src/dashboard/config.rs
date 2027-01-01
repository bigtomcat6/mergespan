// SPDX-License-Identifier: AGPL-3.0-only
//! Worker environment bindings for the dashboard.
//!
//! Only binding *names* live here; values are read at request/Worker startup
//! and never formatted into logs or errors. The GitHub App id/private key keep
//! their existing names from [`crate::config`].
//!
//! The public origin must be the exact origin registered as the GitHub App
//! OAuth callback base. It is supplied by the route adapter from the validated
//! request URL (or an explicit deployment setting) rather than read from a
//! fourth binding; the engine validates that it is an HTTPS origin.

use std::fmt;

use mergespan_engine::dashboard::{ConfigError as EngineConfigError, DashboardConfig};
use worker::Env;

use crate::config::{
    GITHUB_APP_CLIENT_ID, GITHUB_APP_CLIENT_SECRET, GITHUB_APP_ID, GITHUB_APP_PRIVATE_KEY,
    SESSION_SECRET,
};
use crate::owners::AllowedOwners;

/// A validated dashboard configuration plus the App credentials the gateway
/// needs. Secret values are only reachable through accessors, and `Debug`
/// never renders them.
#[derive(Clone)]
pub struct DashboardSettings {
    config: DashboardConfig,
    app_id: u64,
    private_key_pem: String,
    allowed_owners: AllowedOwners,
    fingerprint: u64,
}

impl fmt::Debug for DashboardSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DashboardSettings")
            .field("config", &self.config)
            .field("app_id", &self.app_id)
            .field("private_key_pem", &"***")
            .finish()
    }
}

impl DashboardSettings {
    /// Read and validate all dashboard bindings with an explicit public
    /// origin. The route adapter derives it from the request URL.
    pub fn load(env: &Env, origin: impl Into<String>) -> Result<Self, SettingsError> {
        use std::hash::{Hash, Hasher};

        let origin = origin.into();
        let client_id = plain_binding(env, GITHUB_APP_CLIENT_ID)
            .ok_or(SettingsError::Missing(GITHUB_APP_CLIENT_ID))?;
        let client_secret = secret_binding(env, GITHUB_APP_CLIENT_SECRET)
            .ok_or(SettingsError::Missing(GITHUB_APP_CLIENT_SECRET))?;
        let session_secret =
            secret_binding(env, SESSION_SECRET).ok_or(SettingsError::Missing(SESSION_SECRET))?;
        let app_id = binding(env, GITHUB_APP_ID)
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|id| *id != 0)
            .ok_or(SettingsError::InvalidAppId)?;
        let private_key_pem = secret_binding(env, GITHUB_APP_PRIVATE_KEY)
            .ok_or(SettingsError::Missing(GITHUB_APP_PRIVATE_KEY))?;
        let allowed_owners = AllowedOwners::from_env(env);

        // Cache key for the per-isolate dashboard service. Values are never
        // exposed; only a local hash is retained.
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        origin.hash(&mut hasher);
        client_id.hash(&mut hasher);
        client_secret.hash(&mut hasher);
        session_secret.hash(&mut hasher);
        app_id.hash(&mut hasher);
        private_key_pem.hash(&mut hasher);
        allowed_owners.hash(&mut hasher);
        let fingerprint = hasher.finish();

        let config =
            DashboardConfig::new(origin, client_id, client_secret, session_secret.as_bytes())
                .map_err(SettingsError::InvalidDashboard)?;
        Ok(Self {
            config,
            app_id,
            private_key_pem,
            allowed_owners,
            fingerprint,
        })
    }

    /// The validated OAuth/session configuration.
    pub fn config(&self) -> &DashboardConfig {
        &self.config
    }

    /// GitHub App numeric id.
    pub fn app_id(&self) -> u64 {
        self.app_id
    }

    /// GitHub App private key PEM. Only the gateway needs this value.
    pub fn private_key_pem(&self) -> &str {
        &self.private_key_pem
    }

    /// Accounts this deployment serves.
    pub fn allowed_owners(&self) -> &AllowedOwners {
        &self.allowed_owners
    }

    /// Local-only cache key for the composed dashboard service.
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }
}

/// Configuration failures. Messages are static and never include a binding
/// value (the missing name is the only detail).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsError {
    /// A required binding is absent or empty.
    Missing(&'static str),
    /// The GitHub App id is not a positive integer.
    InvalidAppId,
    /// The dashboard origin/client id/client secret/session secret failed the
    /// engine's validation.
    InvalidDashboard(EngineConfigError),
}

impl fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(name) => write!(formatter, "dashboard binding `{name}` is missing"),
            Self::InvalidAppId => formatter.write_str("GITHUB_APP_ID is not a positive integer"),
            Self::InvalidDashboard(error) => write!(formatter, "dashboard configuration: {error}"),
        }
    }
}

impl std::error::Error for SettingsError {}

fn binding(env: &Env, name: &str) -> Option<String> {
    env.var(name)
        .map(|value| value.to_string())
        .or_else(|_| env.secret(name).map(|value| value.to_string()))
        .ok()
        .filter(|value| !value.is_empty())
}

fn plain_binding(env: &Env, name: &str) -> Option<String> {
    binding(env, name).map(|value| value.trim().to_owned())
}

fn secret_binding(env: &Env, name: &str) -> Option<String> {
    binding(env, name)
}
