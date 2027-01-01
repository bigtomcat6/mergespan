//! Public configuration names shared with the future pipeline and README.
//!
//! Values are deliberately not defined here. Secrets belong in Wrangler
//! secrets (or the deployment's secret store); only the names are constants.

/// GitHub App numeric ID. Plaintext `var`, not a secret.
pub const GITHUB_APP_ID: &str = "GITHUB_APP_ID";
/// GitHub App private key (PKCS#1 or PKCS#8 PEM). Secret.
pub const GITHUB_APP_PRIVATE_KEY: &str = "GITHUB_APP_PRIVATE_KEY";
/// GitHub webhook HMAC secret. Secret.
pub const GITHUB_WEBHOOK_SECRET: &str = "GITHUB_WEBHOOK_SECRET";

/// GitHub App OAuth client id for dashboard login. Plaintext `var`.
pub const GITHUB_APP_CLIENT_ID: &str = "GITHUB_APP_CLIENT_ID";
/// GitHub App OAuth client secret for dashboard login. Secret.
pub const GITHUB_APP_CLIENT_SECRET: &str = "GITHUB_APP_CLIENT_SECRET";
/// Dashboard session HMAC secret, at least 32 bytes. Secret.
pub const SESSION_SECRET: &str = "SESSION_SECRET";

/// Optional comma-separated GitHub logins this deployment serves. Plaintext
/// `var` or secret; absent or blank means every account. See [`crate::owners`].
pub const ALLOWED_OWNERS: &str = "ALLOWED_OWNERS";

/// Durable Object namespace binding name (matches `wrangler.toml`).
pub const REPOSITORY_BINDING: &str = "REPOSITORY";
/// Durable Object class name (matches `wrangler.toml`).
pub const REPOSITORY_CLASS: &str = "RepositoryObject";

/// Public endpoints. Everything else is rejected.
pub const HEALTH_PATH: &str = "/health";
pub const WEBHOOK_PATH: &str = "/webhook";

/// Internal endpoints (reachable only through the private DO binding).
pub const DO_HEALTH_PATH: &str = "/internal/health";
pub const DO_NOTIFY_PATH: &str = "/internal/notify";
/// Authenticated dashboard read/action relay to the repository Durable Object.
/// The Worker authorizes the request before signing this internal call.
pub const DO_DASHBOARD_PATH: &str = "/internal/dashboard";
