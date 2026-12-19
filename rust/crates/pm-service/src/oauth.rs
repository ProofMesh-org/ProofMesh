//! OAuth 2.1 orchestration. Persistence and transactional mutations live in pm-data.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use getrandom::getrandom;
use hmac::{Hmac, Mac};
use pm_data::{OAuthCodeRecord, OAuthRepository, OAuthTokenRecord};
use pm_domain::DomainError;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, sync::Arc};

pub const SCOPES: &[&str] = &["mcp", "prover", "planner", "verifier", "trusted_verifier"];
/// Roles that may be stored in an OAuth authorization code / grant.
///
/// `draft_verifier` is stored directly (never collapsed into `"verifier"` or
/// promoted to `"trusted_verifier"`) so `authenticate_mcp` intersects cleanly
/// with `github_members.roles` for default open-registration members.
pub const GRANTABLE_ROLES: &[&str] = &[
    "prover",
    "planner",
    "verifier",
    "draft_verifier",
    "trusted_verifier",
];
const CODE_TTL: f64 = 300.0;
const ACCESS_TTL: f64 = 3600.0;
const REFRESH_TTL: f64 = 30.0 * 86400.0;

pub use pm_data::{OAuthClientRecord as OAuthClient, OAuthGrantRecord as OAuthGrant};
#[derive(Clone, Debug, Serialize)]
pub struct TokenPair {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: u64,
}

#[derive(Clone)]
pub struct OAuthManager {
    repo: Arc<dyn OAuthRepository>,
}
impl Default for OAuthManager {
    fn default() -> Self {
        Self::with_repository(Arc::new(pm_data::UnwiredOAuthRepository))
    }
}
impl OAuthManager {
    pub fn new() -> Self {
        Self::default()
    }
    #[cfg(any(test, feature = "test-utils"))]
    pub fn in_memory() -> Self {
        Self::with_repository(Arc::new(pm_data::MockOAuthRepository::new()))
    }
    pub fn with_repository(repo: Arc<dyn OAuthRepository>) -> Self {
        Self { repo }
    }
    pub async fn register(
        &self,
        name: String,
        redirects: Vec<String>,
        now: f64,
    ) -> Result<OAuthClient, DomainError> {
        if redirects.is_empty()
            || redirects.len() > 20
            || name.len() > 200
            || redirects.iter().any(|u| !valid_redirect(u))
        {
            return Err(DomainError::BadRequest(
                "invalid client registration".into(),
            ));
        }
        let c = OAuthClient {
            client_id: format!("pmc_{}", random(24)),
            client_name: if name.is_empty() {
                "MCP client".into()
            } else {
                name
            },
            redirect_uris: redirects,
        };
        self.repo.register(c.clone(), now).await.map_err(map)?;
        Ok(c)
    }
    pub async fn client(&self, id: &str) -> Result<Option<OAuthClient>, DomainError> {
        self.repo.client(id).await.map_err(map)
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn issue_code(
        &self,
        client: &str,
        redirect: &str,
        challenge: &str,
        resource: Option<String>,
        member: &str,
        roles: BTreeSet<String>,
        now: f64,
    ) -> Result<String, DomainError> {
        let Some(c) = self.client(client).await? else {
            return Err(DomainError::BadRequest("unknown client_id".into()));
        };
        if !c.redirect_uris.iter().any(|u| u == redirect) || !valid_challenge(challenge) {
            return Err(DomainError::BadRequest(
                "invalid authorization request".into(),
            ));
        }
        if roles.is_empty() || !roles.iter().all(|r| GRANTABLE_ROLES.contains(&r.as_str())) {
            return Err(DomainError::Forbidden("invalid granted roles".into()));
        }
        let raw = format!("pma_{}", random(32));
        self.repo
            .issue_code(
                hash(&raw),
                OAuthCodeRecord {
                    client_id: client.into(),
                    redirect_uri: redirect.into(),
                    challenge: challenge.into(),
                    resource,
                    member_id: member.into(),
                    roles,
                    expires_at: now + CODE_TTL,
                },
            )
            .await
            .map_err(map)?;
        Ok(raw)
    }
    pub async fn exchange_code(
        &self,
        raw: &str,
        client: &str,
        redirect: &str,
        verifier: &str,
        resource: Option<&str>,
        now: f64,
    ) -> Result<TokenPair, DomainError> {
        if !(43..=128).contains(&verifier.len())
            || !verifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
        {
            return Err(DomainError::Unauthorized("invalid verifier".into()));
        }
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier));
        let family = random(24);
        let at = IssuedToken::new(client, &family, false, now);
        let rt = IssuedToken::new(client, &family, true, now);
        if !self
            .repo
            .exchange_code(
                &hash(raw),
                client,
                redirect,
                resource,
                &challenge,
                now,
                at.record,
                rt.record,
            )
            .await
            .map_err(map)?
        {
            return Err(DomainError::Unauthorized(
                "invalid authorization code".into(),
            ));
        };
        Ok(TokenPair {
            access_token: at.raw,
            refresh_token: rt.raw,
            expires_in: ACCESS_TTL as u64,
        })
    }
    pub async fn refresh(
        &self,
        raw: &str,
        client: &str,
        now: f64,
    ) -> Result<TokenPair, DomainError> {
        let at = IssuedToken::new(client, "", false, now);
        let rt = IssuedToken::new(client, "", true, now);
        match self
            .repo
            .refresh(&hash(raw), client, now, at.record, rt.record)
            .await
            .map_err(map)?
        {
            true => Ok(TokenPair {
                access_token: at.raw,
                refresh_token: rt.raw,
                expires_in: ACCESS_TTL as u64,
            }),
            false => Err(DomainError::Unauthorized("invalid refresh token".into())),
        }
    }
    pub(crate) async fn access(
        &self,
        raw: &str,
        now: f64,
    ) -> Result<(String, BTreeSet<String>), DomainError> {
        self.repo
            .resolve(&hash(raw), now)
            .await
            .map_err(map)?
            .map(|t| (t.member_id, t.roles))
            .ok_or_else(|| DomainError::Unauthorized("invalid access token".into()))
    }
    pub async fn revoke(&self, raw: &str) -> Result<(), DomainError> {
        self.repo.revoke(&hash(raw)).await.map_err(map)
    }
    pub async fn list_member(&self, m: &str) -> Result<Vec<OAuthGrant>, DomainError> {
        self.repo.list_member(m).await.map_err(map)
    }
    pub async fn revoke_member_grant(&self, m: &str, id: &str) -> Result<bool, DomainError> {
        self.repo.revoke_member_grant(m, id).await.map_err(map)
    }
}
#[derive(Clone)]
struct IssuedToken {
    record: OAuthTokenRecord,
    raw: String,
}
impl IssuedToken {
    fn new(client: &str, family: &str, refresh: bool, now: f64) -> Self {
        let raw = format!("{}{}", if refresh { "pmr_" } else { "pmo_" }, random(32));
        Self {
            record: OAuthTokenRecord {
                id: format!("pmt_{}", random(16)),
                token_hash: hash(&raw),
                client_id: client.into(),
                // Only the locked code or refresh record can supply the grant.
                member_id: String::new(),
                roles: BTreeSet::new(),
                family: family.into(),
                expires_at: now + if refresh { REFRESH_TTL } else { ACCESS_TTL },
                refresh,
                used: false,
                revoked: false,
                last_used_at: now,
            },
            raw,
        }
    }
}
fn map(e: pm_data::DataError) -> DomainError {
    e.into_domain()
}
fn random(n: usize) -> String {
    let mut b = vec![0; n];
    getrandom(&mut b).expect("OS randomness");
    URL_SAFE_NO_PAD.encode(b)
}
fn hash(v: &str) -> String {
    hex::encode(Sha256::digest(v.as_bytes()))
}
pub fn valid_redirect(uri: &str) -> bool {
    if uri.len() > 2048
        || !uri.is_ascii()
        || uri.bytes().any(|b| b.is_ascii_control() || b == b' ')
        || uri.contains(['#', '\\'])
    {
        return false;
    }
    let Some((scheme, rest)) = uri.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') || authority.ends_with(':') {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(uri) else {
        return false;
    };
    match scheme {
        "https" => url.host().is_some(),
        "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    }
}
pub fn valid_challenge(value: &str) -> bool {
    value.len() == 43 && URL_SAFE_NO_PAD.decode(value).is_ok()
}

// The high-entropy HttpOnly session secret stays in the cookie. Length-prefix
// each field so no other client, redirect, state or PKCE challenge can reuse it.
fn consent_mac(session: &str, fields: &[&str], expiry: u64) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(session.as_bytes()).expect("HMAC accepts any key");
    mac.update(b"proofmesh-mcp-consent-v1");
    mac.update(&expiry.to_be_bytes());
    for field in fields {
        mac.update(&(field.len() as u64).to_be_bytes());
        mac.update(field.as_bytes());
    }
    mac
}
pub fn consent_token(session: &str, fields: &[&str], now: f64) -> String {
    let expiry = now as u64 + 600;
    let tag = consent_mac(session, fields, expiry).finalize().into_bytes();
    format!("{expiry}.{}", URL_SAFE_NO_PAD.encode(tag))
}
pub fn verify_consent(session: &str, fields: &[&str], now: f64, token: &str) -> bool {
    let Some((expiry, tag)) = token.split_once('.') else {
        return false;
    };
    let (Ok(expiry), Ok(tag)) = (expiry.parse::<u64>(), URL_SAFE_NO_PAD.decode(tag)) else {
        return false;
    };
    expiry > now as u64
        && consent_mac(session, fields, expiry)
            .verify_slice(&tag)
            .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csrf_binds_session_fields_and_expiration() {
        let fields = ["member", "client", "callback"];
        let tag = consent_token("session", &fields, 10.);
        assert!(verify_consent("session", &fields, 609., &tag));
        assert!(!verify_consent("session", &fields, 610., &tag));
        assert!(!verify_consent("other", &fields, 11., &tag));
        assert!(!verify_consent(
            "session",
            &["member", "clientc", "allback"],
            11.,
            &tag
        ));
    }

    #[tokio::test]
    async fn mock_pkce_resource_and_rotation() {
        let manager = OAuthManager::in_memory();
        let redirect = "https://example.org/callback";
        let id = manager
            .register("test".into(), vec![redirect.into()], 0.)
            .await
            .unwrap()
            .client_id;
        let verifier = random(32);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
        let code = manager
            .issue_code(
                &id,
                redirect,
                &challenge,
                Some("resource".into()),
                "Ada",
                ["prover".into()].into(),
                1.,
            )
            .await
            .unwrap();
        assert!(manager
            .exchange_code(&code, &id, redirect, &verifier, None, 2.)
            .await
            .is_err());
        let pair = manager
            .exchange_code(&code, &id, redirect, &verifier, Some("resource"), 2.)
            .await
            .unwrap();
        let next = manager.refresh(&pair.refresh_token, &id, 3.).await.unwrap();
        assert_eq!(
            manager.access(&next.access_token, 4.).await.unwrap(),
            ("Ada".into(), ["prover".into()].into())
        );
        assert!(manager.refresh(&pair.refresh_token, &id, 5.).await.is_err());
        assert!(manager.access(&next.access_token, 6.).await.is_err());
    }

    #[tokio::test]
    async fn issue_code_accepts_draft_verifier_and_rejects_non_grantable_roles() {
        let manager = OAuthManager::with_repository(Arc::new(pm_data::MockOAuthRepository::new()));
        let redirect = "https://example.org/callback";
        let id = manager
            .register("test".into(), vec![redirect.into()], 0.)
            .await
            .unwrap()
            .client_id;
        let verifier = random(32);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));

        for granted in [
            BTreeSet::from(["prover".to_string(), "draft_verifier".to_string()]),
            BTreeSet::from(["draft_verifier".to_string()]),
        ] {
            let code = manager
                .issue_code(&id, redirect, &challenge, None, "Ada", granted.clone(), 1.)
                .await
                .unwrap();
            let pair = manager
                .exchange_code(&code, &id, redirect, &verifier, None, 2.)
                .await
                .unwrap();
            let (member, roles) = manager.access(&pair.access_token, 3.).await.unwrap();
            assert_eq!(member, "Ada");
            assert_eq!(roles, granted);
            assert!(!roles.contains("trusted_verifier"));
        }

        for rejected in [
            BTreeSet::new(),
            BTreeSet::from(["mcp".to_string()]),
            BTreeSet::from(["admin".to_string()]),
            BTreeSet::from(["prover".to_string(), "unknown".to_string()]),
        ] {
            let err = manager
                .issue_code(&id, redirect, &challenge, None, "Ada", rejected, 4.)
                .await
                .unwrap_err();
            assert!(matches!(err, DomainError::Forbidden(_)), "{err:?}");
        }
    }
}
