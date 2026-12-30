//! Personal Access Tokens (`pmt_`) and credential handling.

use serde::{Deserialize, Serialize};

pub const PAT_PREFIX: &str = "pmt_";
pub const PAT_MAX_ACTIVE_PER_MEMBER: i64 = 20;
pub const PAT_CREATE_NOTICE: &str = "This token is shown only once. Save it in PROOFMESH_TOKEN.";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreatePatInput {
    pub label: String,
    pub roles: Option<Vec<String>>,
    pub expires_hours: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InsertPatParams {
    pub token_id: String,
    pub token_hash: String,
    pub token_hint: String,
    pub member_id: String,
    pub role: String,
    pub roles: Vec<String>,
    pub label: String,
    pub created_by: String,
    pub created_at: f64,
    pub expires_at: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemberPatRecord {
    pub token_id: String,
    pub token_hint: String,
    pub label: String,
    pub member_id: String,
    pub role: String,
    pub roles: Vec<String>,
    pub created_at: f64,
    pub expires_at: Option<f64>,
    pub revoked_at: Option<f64>,
    pub last_used_at: Option<f64>,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreatedPat {
    #[serde(flatten)]
    pub pat: MemberPatRecord,
    pub token: String,
    pub notice: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdminMemberTokenRecord {
    /// Derived participant verifier worker alias (`draft-<12hex>`) for active
    /// verifier PATs. Display/audit correlation only; not an authorization key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub participant_worker_id: Option<String>,
    pub token_id: Option<String>,
    pub token_hint: String,
    pub label: String,
    pub member_id: String,
    pub role: String,
    pub roles: Vec<String>,
    pub created_at: Option<f64>,
    pub expires_at: Option<f64>,
    pub revoked_at: Option<f64>,
    pub last_used_at: Option<f64>,
    pub active: bool,
    pub source: String,
}

/// Format a credential hint as `<first 6 chars>…<last 4 chars>`.
pub fn secret_hint(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 10 {
        return format!("{secret}…");
    }
    let prefix: String = chars[..6].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}…{suffix}")
}

/// Detect whether text contains a ProofMesh credential token pattern.
pub fn contains_proofmesh_secret(text: &str) -> bool {
    const PREFIXES: &[(&str, usize)] = &[
        ("pmi_", 24),
        ("pm_device_", 43),
        ("pm_dev_", 43),
        ("pm_setup_", 43),
        ("pm_recovery_", 43),
        ("pm_web_", 43),
        ("pm_agent_", 43),
        ("pm_inst_", 43),
        ("pmt_", 43),
        ("pmx_", 43),
        ("pm_", 43),
    ];
    let bytes = text.as_bytes();
    for &(prefix, suffix_len) in PREFIXES {
        let pbytes = prefix.as_bytes();
        let total = pbytes.len() + suffix_len;
        if bytes.len() < total {
            continue;
        }
        let mut idx = 0;
        while idx + total <= bytes.len() {
            if &bytes[idx..idx + pbytes.len()] == pbytes {
                let tail = &bytes[idx + pbytes.len()..idx + total];
                if tail
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                {
                    return true;
                }
            }
            idx += 1;
        }
    }
    false
}
