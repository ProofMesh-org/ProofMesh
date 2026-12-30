use crate::DomainError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Canonical 3-tier role model (`member` / `maintainer` / `admin`).
///
/// Internally normalized onto the existing authorization tokens
/// (`prover` / `planner` / `admin`) so Verifier, Goldbach, and Projects
/// business logic stay untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonicalRole {
    Member,
    Maintainer,
    Admin,
}

impl CanonicalRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Member => "member",
            Self::Maintainer => "maintainer",
            Self::Admin => "admin",
        }
    }

    pub const fn internal_role(self) -> &'static str {
        match self {
            Self::Member => "prover",
            Self::Maintainer => "planner",
            Self::Admin => "admin",
        }
    }

    pub fn from_role_str(role: &str) -> Option<Self> {
        match role {
            "member" | "prover" => Some(Self::Member),
            "maintainer" | "planner" => Some(Self::Maintainer),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    pub fn tier_for_roles(roles: &[String]) -> Self {
        if roles.iter().any(|r| r == "admin") {
            Self::Admin
        } else if roles
            .iter()
            .any(|r| matches!(r.as_str(), "planner" | "maintainer"))
        {
            Self::Maintainer
        } else {
            Self::Member
        }
    }
}

/// Normalize external 3-tier role aliases onto internal authorization tokens.
pub fn normalize_role_token(role: &str) -> &str {
    match role {
        "member" => "prover",
        "maintainer" => "planner",
        other => other,
    }
}

/// Returns true when a member holding `member_roles` (normalized internal
/// tokens, with legacy `"verifier"` normalized to `"draft_verifier"`) is
/// permitted to exercise `requested`.
pub fn member_allows_role(member_roles: &BTreeSet<String>, requested: &str) -> bool {
    match normalize_role_token(requested) {
        "admin" => member_roles.contains("admin"),
        "planner" => member_roles.contains("planner") || member_roles.contains("admin"),
        "prover" => {
            member_roles.contains("prover")
                || member_roles.contains("planner")
                || member_roles.contains("admin")
        }
        "trusted_verifier" => {
            member_roles.contains("trusted_verifier") || member_roles.contains("admin")
        }
        "draft_verifier" | "verifier" => {
            member_roles.contains("draft_verifier")
                || member_roles.contains("trusted_verifier")
                || member_roles.contains("admin")
        }
        _ => false,
    }
}

/// Normalizes a slice of raw role strings into the canonical internal role set.
pub fn normalize_role_set(roles: &[String]) -> BTreeSet<String> {
    roles
        .iter()
        .map(|r| {
            let norm = normalize_role_token(r.as_str());
            if norm == "verifier" {
                "draft_verifier".to_string()
            } else {
                norm.to_string()
            }
        })
        .collect()
}

/// Intersects a dynamic token's recorded roles against the member's current
/// effective roles (#1050). Returns an empty vec when the member was removed or
/// no token role remains authorized.
pub fn effective_token_roles(token_roles: &[String], member_roles: &[String]) -> Vec<String> {
    let member_set = normalize_role_set(member_roles);
    if member_set.is_empty() {
        return Vec::new();
    }
    let mut kept = BTreeSet::new();
    for raw in token_roles {
        let norm = normalize_role_token(raw.as_str());
        let canonical = if norm == "verifier" {
            "draft_verifier"
        } else {
            norm
        };
        if member_allows_role(&member_set, canonical) {
            kept.insert(canonical.to_string());
        }
    }
    kept.into_iter().collect()
}

/// Minimal member grants seeded automatically on first GitHub login.
pub const DEFAULT_NEW_MEMBER_GRANTS: &[&str] = &["draft_verifier", "prover"];

/// True if `role` is one of the verifier roles (`verifier`, `trusted_verifier`, `draft_verifier`).
pub fn is_verifier_role(role: &str) -> bool {
    matches!(role, "verifier" | "trusted_verifier" | "draft_verifier")
}

/// Validate a set of member roles, accepting both the canonical 3-tier names
/// (`member`, `maintainer`, `admin`) and internal/verifier roles (`prover`,
/// `planner`, `admin`, `verifier`, `trusted_verifier`, `draft_verifier`).
/// Returns `(primary_role, sorted_roles)` normalized onto internal tokens.
pub fn validate_member_roles(
    roles: &[String],
    declared_primary: Option<&str>,
) -> Result<(String, Vec<String>), DomainError> {
    if roles.is_empty() {
        return Err(DomainError::BadRequest("invalid member roles".into()));
    }
    let mut unique = BTreeSet::new();
    for r in roles {
        let normalized = normalize_role_token(r.as_str());
        if !matches!(
            normalized,
            "prover" | "planner" | "admin" | "verifier" | "trusted_verifier" | "draft_verifier"
        ) {
            return Err(DomainError::BadRequest("invalid member roles".into()));
        }
        unique.insert(normalized.to_string());
    }
    let verifier_count = unique.iter().filter(|r| is_verifier_role(r)).count();
    let primary_roles: Vec<&String> = unique.iter().filter(|r| !is_verifier_role(r)).collect();
    if verifier_count > 1 {
        return Err(DomainError::BadRequest("conflicting verifier roles".into()));
    }
    if primary_roles.len() > 1 {
        return Err(DomainError::BadRequest("conflicting primary roles".into()));
    }
    let primary = primary_roles
        .first()
        .copied()
        .or_else(|| unique.iter().next())
        .cloned()
        .ok_or_else(|| DomainError::BadRequest("invalid member roles".into()))?;
    if let Some(declared) = declared_primary {
        if normalize_role_token(declared) != primary {
            return Err(DomainError::BadRequest(
                "role must match the primary role".into(),
            ));
        }
    }
    Ok((primary, unique.into_iter().collect()))
}
