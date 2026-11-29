// SPDX-License-Identifier: AGPL-3.0-only
//! Repository permissions and access policy.
//!
//! Permissions are resolved per request from GitHub and never inferred from
//! the repository name or the installation. The mapping is:
//!
//! * `read` — all GET endpoints, including diagnostics.
//! * `write` — read plus dequeue, urgent, reconcile and `state.json`.
//! * `admin` — everything, including resume.
//!
//! A repository the App is not installed on, or where the user is not a
//! collaborator, is reported as `NotFound`; the caller must not disclose
//! whether the repository exists.

/// GitHub collaborator permission, restricted to the three dashboard levels.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    Read,
    Write,
    Admin,
}

impl Permission {
    /// Parse GitHub's collaborator-permission value.
    ///
    /// GitHub may return `admin`, `write`, `read`, `none` or, for
    /// organization members, `maintain`/`triage`. `maintain` maps to admin
    /// and `triage` to write because both can perform the corresponding
    /// dashboard actions; anything else is `none`.
    pub fn from_github(value: &str) -> Option<Self> {
        match value {
            "admin" | "maintain" => Some(Self::Admin),
            "write" | "triage" => Some(Self::Write),
            "read" => Some(Self::Read),
            _ => None,
        }
    }

    /// Whether this level allows the required level.
    pub fn allows(self, required: Self) -> bool {
        self >= required
    }

    /// Stable lowercase name used in JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Admin => "admin",
        }
    }
}

/// The permission required by an endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Required {
    /// Any authenticated collaborator.
    Read,
    /// Collaborators who can change labels or comments.
    Write,
    /// Repository administrators only.
    Admin,
}

impl Required {
    /// The concrete level needed.
    pub fn level(self) -> Permission {
        match self {
            Self::Read => Permission::Read,
            Self::Write => Permission::Write,
            Self::Admin => Permission::Admin,
        }
    }
}

impl From<Permission> for crate::panel::Permission {
    fn from(permission: Permission) -> Self {
        match permission {
            Permission::Read => Self::Read,
            Permission::Write => Self::Write,
            Permission::Admin => Self::Admin,
        }
    }
}

impl From<crate::panel::Permission> for Permission {
    fn from(permission: crate::panel::Permission) -> Self {
        match permission {
            crate::panel::Permission::Read => Self::Read,
            crate::panel::Permission::Write => Self::Write,
            crate::panel::Permission::Admin => Self::Admin,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_levels_map_to_dashboard_levels() {
        assert_eq!(Permission::from_github("admin"), Some(Permission::Admin));
        assert_eq!(Permission::from_github("maintain"), Some(Permission::Admin));
        assert_eq!(Permission::from_github("write"), Some(Permission::Write));
        assert_eq!(Permission::from_github("triage"), Some(Permission::Write));
        assert_eq!(Permission::from_github("read"), Some(Permission::Read));
        assert_eq!(Permission::from_github("none"), None);
        assert_eq!(Permission::from_github("bogus"), None);
    }

    #[test]
    fn hierarchy_is_monotonic() {
        assert!(Permission::Admin.allows(Permission::Read));
        assert!(Permission::Write.allows(Permission::Read));
        assert!(Permission::Read.allows(Permission::Read));
        assert!(!Permission::Read.allows(Permission::Write));
        assert!(!Permission::Write.allows(Permission::Admin));
    }
}
