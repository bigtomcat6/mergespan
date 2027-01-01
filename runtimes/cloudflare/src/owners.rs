// SPDX-License-Identifier: AGPL-3.0-only
//! Optional limit on the GitHub accounts this deployment serves.
//!
//! [`ALLOWED_OWNERS`](crate::config::ALLOWED_OWNERS) is a comma-separated list
//! of user or organization logins. Without it every account that installs the
//! App is served, which is right for a private App. A deployment whose App is
//! public sets it so that a stranger's installation never creates a queue.
//!
//! The split ingress Worker applies the same rule in JavaScript; the shared
//! `allowed_owners` vectors keep the two in step.

use crate::coordinator::Signal;
use crate::hint::HintEnvelope;

/// The accounts this deployment serves. Logins compare ASCII
/// case-insensitively, as GitHub treats them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AllowedOwners(Option<Vec<String>>);

impl AllowedOwners {
    /// Parse the binding's text. A blank value means no limit. A value that
    /// has separators but no login names nobody, so nobody is served.
    pub fn parse(value: &str) -> Self {
        if value.trim().is_empty() {
            return Self(None);
        }
        Self(Some(
            value
                .split(',')
                .map(|owner| owner.trim().to_ascii_lowercase())
                .filter(|owner| !owner.is_empty())
                .collect(),
        ))
    }

    /// Read the optional binding. A binding that is present but is not text,
    /// such as a TOML array, serves nobody: a mistake in the limit must not
    /// remove it.
    #[cfg(target_arch = "wasm32")]
    pub fn from_env(env: &worker::Env) -> Self {
        use worker::wasm_bindgen::JsValue;

        let name = JsValue::from_str(crate::config::ALLOWED_OWNERS);
        match js_sys::Reflect::get(env.as_ref(), &name) {
            Ok(value) if value.is_undefined() || value.is_null() => Self(None),
            Ok(value) => value
                .as_string()
                .map_or_else(|| Self(Some(Vec::new())), |text| Self::parse(&text)),
            Err(_) => Self(Some(Vec::new())),
        }
    }

    /// Whether repositories of `owner` are served.
    pub fn allows(&self, owner: &str) -> bool {
        self.0.as_ref().is_none_or(|owners| {
            owners
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(owner))
        })
    }

    /// Whether a verified delivery goes on to its repository's queue.
    ///
    /// A removal always does. It only starts the deletion of stored data, and
    /// an account taken off the list must still get that.
    pub fn admits(&self, signal: &Signal, hint: &HintEnvelope) -> bool {
        matches!(signal, Signal::Removal { .. }) || self.allows(&hint.repository_owner)
    }
}
