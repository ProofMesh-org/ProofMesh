use serde_json::Value;

use super::StaticMemberToken;

/// `PROOFMESH_RUST_MEMBER_TOKENS` format: `member_id:token:role[,role];...`.
pub(crate) fn parse_member_tokens(raw: &str) -> Result<Vec<StaticMemberToken>, String> {
    let mut members = Vec::new();
    for (idx, entry) in raw
        .split(';')
        .filter(|entry| !entry.trim().is_empty())
        .enumerate()
    {
        let pos = idx + 1;
        // `member_id:token:roles`; a token may itself contain ':' so peel the
        // role list off the right and the member id off the left.
        let (left, roles_raw) = entry.trim().rsplit_once(':').ok_or_else(|| {
            format!(
                "invalid PROOFMESH_RUST_MEMBER_TOKENS entry #{pos}; expected member_id:token:roles"
            )
        })?;
        let (member_id, token) = left.split_once(':').ok_or_else(|| {
            format!(
                "invalid PROOFMESH_RUST_MEMBER_TOKENS entry #{pos}; expected member_id:token:roles"
            )
        })?;
        let member_id = member_id.trim();
        let token = token.trim();
        if member_id.is_empty() || token.is_empty() {
            return Err(format!(
                "invalid PROOFMESH_RUST_MEMBER_TOKENS entry #{pos}; member_id and token must not be empty"
            ));
        }
        let roles: Vec<String> = roles_raw
            .split(',')
            .map(str::trim)
            .filter(|role| !role.is_empty())
            .map(str::to_string)
            .collect();
        if roles.is_empty() {
            return Err(format!(
                "invalid PROOFMESH_RUST_MEMBER_TOKENS entry #{pos} (member {member_id:?}); roles must not be empty"
            ));
        }
        if let Some(bad) = roles.iter().find(|role| !valid_role(role)) {
            return Err(format!(
                "invalid PROOFMESH_RUST_MEMBER_TOKENS entry #{pos} (member {member_id:?}); unknown role {bad:?}"
            ));
        }
        members.push(StaticMemberToken {
            member_id: member_id.to_string(),
            token: token.to_string(),
            roles,
        });
    }
    Ok(members)
}

/// Loads the Python Host's static roster from `PROOFMESH_TOKENS` (JSON on the
/// environment) or `PROOFMESH_TOKENS_FILE`, so one roster can serve both hosts.
pub(crate) fn load_python_member_tokens(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Vec<StaticMemberToken>, String> {
    if let Some(raw) = lookup("PROOFMESH_TOKENS") {
        return parse_python_tokens(&raw, "PROOFMESH_TOKENS");
    }
    match lookup("PROOFMESH_TOKENS_FILE") {
        Some(path) => parse_python_tokens(&read_token_file(&path)?, "PROOFMESH_TOKENS_FILE"),
        None => Ok(Vec::new()),
    }
}

/// Roles accepted for a static credential (3-tier + internal/verifier aliases).
pub(crate) fn valid_role(role: &str) -> bool {
    matches!(
        role,
        "member"
            | "maintainer"
            | "prover"
            | "planner"
            | "admin"
            | "verifier"
            | "draft_verifier"
            | "trusted_verifier"
    )
}

/// Reads a roster file, rejecting group/world-readable permissions like Python.
fn read_token_file(path: &str) -> Result<String, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::metadata(path)
            .map_err(|error| format!("cannot stat PROOFMESH_TOKENS_FILE {path:?}: {error}"))?;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "PROOFMESH_TOKENS_FILE {path:?} is group/world accessible; run chmod 600 {path}"
            ));
        }
    }
    std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read PROOFMESH_TOKENS_FILE {path:?}: {error}"))
}

/// Parses the Python Host's `PROOFMESH_TOKENS` JSON map:
/// `{"secret": {"member_id": "...", "role": "prover", "roles": [...]}}`.
pub(crate) fn parse_python_tokens(
    raw: &str,
    source: &str,
) -> Result<Vec<StaticMemberToken>, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|error| format!("invalid {source} JSON: {error}"))?;
    let Some(map) = value.as_object() else {
        return Err(format!(
            "{source} must be a JSON object of secret -> identity"
        ));
    };
    let mut members = Vec::with_capacity(map.len());
    for (idx, (secret, identity)) in map.iter().enumerate() {
        let pos = idx + 1;
        let Some(identity) = identity.as_object() else {
            return Err(format!("{source} entry #{pos} must be an object"));
        };
        let member_id = identity
            .get("member_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("{source} entry #{pos} needs a member_id"))?;
        let mut roles: Vec<String> = match identity.get("roles") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|role| !role.is_empty())
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        };
        if roles.is_empty() {
            if let Some(role) = identity.get("role").and_then(Value::as_str) {
                let role = role.trim();
                if !role.is_empty() {
                    roles.push(role.to_string());
                }
            }
        }
        if roles.is_empty() {
            return Err(format!("{source} entry #{pos} needs role or roles"));
        }
        if !valid_member_id(member_id) {
            return Err(format!("{source} entry #{pos} has an invalid member_id"));
        }
        if let Some(bad) = roles.iter().find(|role| !valid_role(role)) {
            return Err(format!("{source} entry #{pos} has an unknown role {bad:?}"));
        }
        members.push(StaticMemberToken {
            member_id: member_id.to_string(),
            token: secret.clone(),
            roles,
        });
    }
    Ok(members)
}

/// `[A-Za-z0-9][A-Za-z0-9._-]{0,31}`.
pub(crate) fn valid_member_id(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() || value.chars().count() > 32 {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}
