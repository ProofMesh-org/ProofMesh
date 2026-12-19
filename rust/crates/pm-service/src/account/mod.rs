//! Phase 4 account, Prover instance, invite/token, GitHub session/device, admin control,
//! and schema migration handover services.
//!
//! Strictly free of SQL and HTTP dependencies; orchestrates domain rules exclusively
//! through `pm-data` repository traits. The [`device`] and [`web`] submodules use
//! injected clients to talk to GitHub over HTTP.

mod admin;
pub mod device;
pub mod web;

pub use admin::AdminControlService;

use pm_data::{AccountAdminRepository, DataError, SchemaMigrationRepository};
use pm_domain::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Hashing, base64url, and pluggable secret generation (zero extra crates)
// ---------------------------------------------------------------------------

/// Compute `sha256(secret)` in lowercase hex, matching `proofmesh/invites.py::digest`.
pub fn sha256_hex(input: &str) -> String {
    hex::encode(Sha256::digest(input.as_bytes()))
}

/// Compute `sha256(name + "\0" + sql)` in lowercase hex, matching `proofmesh/migrations.py::checksum_for`.
pub fn migration_checksum(name: &str, sql: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(name.as_bytes());
    hasher.update(b"\0");
    hasher.update(sql.as_bytes());
    hex::encode(hasher.finalize())
}

/// RFC 4648 URL-safe base64 without padding (matches Python `secrets.token_urlsafe` & PKCE S256).
pub fn base64url_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let b1 = if i + 1 < bytes.len() { bytes[i + 1] } else { 0 };
        let b2 = if i + 2 < bytes.len() { bytes[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < bytes.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if i + 2 < bytes.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        }
        i += 3;
    }
    out
}

/// Constant-time byte comparison for state/token equality checks.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub trait SecretGenerator: Send + Sync {
    fn random_bytes(&self, len: usize) -> Result<Vec<u8>, DomainError>;

    fn token_hex(&self, nbytes: usize) -> Result<String, DomainError> {
        Ok(hex::encode(self.random_bytes(nbytes)?))
    }

    fn token_urlsafe(&self, nbytes: usize) -> Result<String, DomainError> {
        Ok(base64url_no_pad(&self.random_bytes(nbytes)?))
    }
}

/// OS CSPRNG-backed secret generator via `getrandom` (cross-platform, fail-closed:
/// never falls back to non-cryptographic randomness).
#[derive(Debug, Default)]
pub struct SystemSecretGenerator;

impl SecretGenerator for SystemSecretGenerator {
    fn random_bytes(&self, len: usize) -> Result<Vec<u8>, DomainError> {
        let mut buf = vec![0u8; len];
        getrandom::getrandom(&mut buf)
            .map_err(|e| DomainError::Internal(format!("OS CSPRNG unavailable: {e}")))?;
        Ok(buf)
    }
}

// ---------------------------------------------------------------------------
// 1. Schema migration handover verification (proofmesh/migrations.py)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct SchemaMigrationService<R> {
    repo: R,
}

impl<R: SchemaMigrationRepository> SchemaMigrationService<R> {
    pub fn new(repo: R) -> Self {
        Self { repo }
    }

    /// Verify `schema_migrations` against this build's expected ordered migrations.
    ///
    /// Mirrors `proofmesh/migrations.py`:
    /// - Validates `expected` versions are strictly increasing positive integers;
    /// - Checks `sha256(name + "\0" + sql)` against recorded checksums, failing fast with
    ///   `DomainError::Conflict` on any drift;
    /// - Optionally adopts empty checksums recorded by pre-checksum builds (`adopt_empty`);
    /// - Records versions above this build's highest known migration in `ahead_versions`
    ///   (downgrade-compatible startup, never reverting);
    /// - Reports unapplied versions in `missing_versions`.
    pub async fn verify_startup_migrations(
        &self,
        expected: &[MigrationDefinition],
        adopt_empty: bool,
    ) -> Result<MigrationCheckReport, DomainError> {
        let mut prev_ver = SCHEMA_MIGRATION_BASELINE_VERSION;
        for m in expected {
            if m.version <= prev_ver {
                return Err(DomainError::BadRequest(format!(
                    "migration versions must be strictly increasing after {prev_ver}: got {} ({})",
                    m.version, m.name
                )));
            }
            if m.name.trim().is_empty() {
                return Err(DomainError::BadRequest(format!(
                    "migration {} needs a non-empty name",
                    m.version
                )));
            }
            prev_ver = m.version;
        }

        let recorded = self
            .repo
            .list_recorded_migrations()
            .await
            .map_err(DataError::into_domain)?;

        let mut recorded_map: BTreeMap<i32, RecordedMigrationRecord> = BTreeMap::new();
        for row in &recorded {
            recorded_map.insert(row.version, row.clone());
        }

        let baseline_recorded = recorded_map.contains_key(&SCHEMA_MIGRATION_BASELINE_VERSION);
        let highest_version = recorded_map
            .keys()
            .next_back()
            .copied()
            .unwrap_or(SCHEMA_MIGRATION_BASELINE_VERSION);

        let mut adopted_checksums = Vec::new();
        let mut missing_versions = Vec::new();
        let expected_versions: BTreeSet<i32> = expected.iter().map(|m| m.version).collect();

        for def in expected {
            let current_checksum = migration_checksum(&def.name, &def.sql);
            match recorded_map.get(&def.version) {
                None => missing_versions.push(def.version),
                Some(rec) if rec.checksum.is_empty() && adopt_empty => {
                    if self
                        .repo
                        .adopt_migration_checksum(def.version, &current_checksum)
                        .await
                        .map_err(DataError::into_domain)?
                    {
                        adopted_checksums.push(def.version);
                    }
                }
                Some(rec) if rec.checksum == current_checksum => {}
                Some(rec) => {
                    return Err(DomainError::Conflict(format!(
                        "schema_migrations version {} was applied as '{}' (checksum {}) \
                         but this build defines it as '{}' (checksum {}). \
                         An applied migration must never be edited or renamed.",
                        def.version, rec.name, rec.checksum, def.name, current_checksum
                    )));
                }
            }
        }

        let ahead_versions = recorded_map
            .keys()
            .copied()
            .filter(|&v| v > SCHEMA_MIGRATION_BASELINE_VERSION && !expected_versions.contains(&v))
            .collect();

        Ok(MigrationCheckReport {
            baseline_recorded,
            highest_version,
            recorded,
            adopted_checksums,
            ahead_versions,
            missing_versions,
        })
    }
}

// ---------------------------------------------------------------------------
// 2. Prover instances service (/api/me/agents/*) — proofmesh/instances.py
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct ProverInstanceService<R> {
    repo: R,
    lease_limit: i64,
    secrets: Arc<dyn SecretGenerator>,
}

impl<R: AccountAdminRepository> ProverInstanceService<R> {
    pub fn new(repo: R, lease_limit: i64) -> Self {
        Self {
            repo,
            lease_limit,
            secrets: Arc::new(SystemSecretGenerator),
        }
    }

    pub fn with_secrets(mut self, secrets: Arc<dyn SecretGenerator>) -> Self {
        self.secrets = secrets;
        self
    }

    fn make_agent_id(&self, member_id: &str, slot: i32) -> Result<String, DomainError> {
        Ok(format!(
            "{member_id}:prover-{slot}-{}",
            self.secrets.token_hex(4)?
        ))
    }

    pub async fn snapshot(
        &self,
        member_id: &str,
        activity: bool,
        now: f64,
    ) -> Result<ProverInstancesSnapshot, DomainError> {
        let default_agent = self.make_agent_id(member_id, 1)?;
        let raw = self
            .repo
            .prover_snapshot_raw(member_id, &default_agent, activity, now)
            .await
            .map_err(DataError::into_domain)?;

        let mut lease_by_agent: BTreeMap<&str, &str> = BTreeMap::new();
        for l in &raw.active_leases {
            lease_by_agent.insert(l.claimed_by.as_str(), l.node_id.as_str());
        }

        let mut agents = Vec::with_capacity(raw.instances.len());
        let mut desired_count = 0usize;
        let mut online_count = 0usize;
        let mut solved_total = 0i64;

        for row in &raw.instances {
            if row.enabled {
                desired_count += 1;
            }
            let node_id = lease_by_agent
                .get(row.agent_id.as_str())
                .map(|s| (*s).to_string());
            let online = row.session_hash.is_some()
                && row
                    .last_seen_at
                    .is_some_and(|seen| seen > now - PROVER_HEARTBEAT_TTL_SECS);
            let status = if online {
                online_count += 1;
                if node_id.is_some() {
                    "working"
                } else {
                    "idle"
                }
            } else {
                "offline"
            };
            let (solved_hour, access_id) = if activity {
                let solved = raw
                    .solved_last_hour
                    .get(&row.agent_id)
                    .copied()
                    .unwrap_or(0);
                solved_total += solved;
                let aid = row.session_hash.as_deref().map(sha256_hex);
                (Some(solved), aid)
            } else {
                (None, None)
            };
            agents.push(ProverAgentView {
                slot: row.slot,
                agent_id: row.agent_id.clone(),
                enabled: row.enabled,
                status: status.to_string(),
                node_id,
                last_seen_at: row.last_seen_at,
                solved_hour,
                access_id,
            });
        }

        Ok(ProverInstancesSnapshot {
            goldbach_points: raw.goldbach_points,
            desired_count,
            max_instances: PROVER_MAX_INSTANCES,
            lease_limit: self.lease_limit,
            active_leases: raw.active_leases.len(),
            agents,
            online_count: activity.then_some(online_count),
            solved_hour: activity.then_some(solved_total),
        })
    }

    pub async fn configure(
        &self,
        member_id: &str,
        cmd: ProverConfigureCommand,
        now: f64,
    ) -> Result<ProverInstancesSnapshot, DomainError> {
        let mut pre_generated = Vec::new();
        match &cmd {
            ProverConfigureCommand::Count(count) => {
                if !(0..=PROVER_MAX_INSTANCES).contains(count) {
                    return Err(DomainError::BadRequest(format!(
                        "count must be an integer from 0 to {PROVER_MAX_INSTANCES}"
                    )));
                }
                for slot in 1..=(*count) {
                    pre_generated.push(self.make_agent_id(member_id, slot)?);
                }
            }
            ProverConfigureCommand::Stop(slots) => {
                if slots.is_empty() || slots.len() > PROVER_MAX_INSTANCES as usize {
                    return Err(DomainError::BadRequest(
                        "expected count or a list of slots to stop".into(),
                    ));
                }
                for &s in slots {
                    validate_prover_slot(s)?;
                }
            }
        }
        let default_agent = self.make_agent_id(member_id, 1)?;
        self.repo
            .prover_configure(member_id, &cmd, &default_agent, &pre_generated)
            .await
            .map_err(|e| match e {
                DataError::NotFound(msg) => DomainError::BadRequest(msg),
                other => other.into_domain(),
            })?;
        self.snapshot(member_id, false, now).await
    }

    pub async fn attach(
        &self,
        member_id: &str,
        issuer: ProverIssuer<'_>,
        slot: i32,
        now: f64,
    ) -> Result<ProverAttachResult, DomainError> {
        let slot = validate_prover_slot(slot)?;
        let token = format!("{PROVER_SESSION_PREFIX}{}", self.secrets.token_urlsafe(32)?);
        let session_hash = sha256_hex(&token);
        let default_agent = self.make_agent_id(member_id, 1)?;
        let agent_id = self
            .repo
            .prover_attach(member_id, issuer, slot, &default_agent, &session_hash, now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(ProverAttachResult { agent_id, token })
    }

    pub async fn revoke(
        &self,
        member_id: &str,
        agent_id: &str,
        access_id: &str,
        now: f64,
    ) -> Result<(), DomainError> {
        if agent_id.is_empty() || access_id.is_empty() {
            return Err(DomainError::BadRequest(
                "expected agent_id and access_id".into(),
            ));
        }
        let current = self
            .repo
            .prover_session_hash(member_id, agent_id)
            .await
            .map_err(DataError::into_domain)?;
        let Some(maybe_hash) = current else {
            return Err(DomainError::NotFound(agent_id.to_string()));
        };
        let Some(session_hash) = maybe_hash else {
            return Err(DomainError::Conflict("节点会话已变化，请刷新后重试".into()));
        };
        if !constant_time_eq(&sha256_hex(&session_hash), access_id) {
            return Err(DomainError::Conflict("节点会话已变化，请刷新后重试".into()));
        }
        self.repo
            .prover_revoke(member_id, agent_id, &session_hash, now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn pulse(
        &self,
        session_hash: &str,
        disconnect: bool,
        now: f64,
    ) -> Result<ProverPulseResult, DomainError> {
        self.repo
            .prover_pulse(session_hash, disconnect, now)
            .await
            .map_err(|e| match e {
                DataError::NotFound(msg) => DomainError::Forbidden(msg),
                other => other.into_domain(),
            })
    }
}

// ---------------------------------------------------------------------------
// 3. Invite & member token service — proofmesh/invites.py
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct InviteTokenService<R> {
    repo: R,
    secrets: Arc<dyn SecretGenerator>,
}

impl<R: AccountAdminRepository> InviteTokenService<R> {
    pub fn new(repo: R) -> Self {
        Self {
            repo,
            secrets: Arc::new(SystemSecretGenerator),
        }
    }

    pub fn with_secrets(mut self, secrets: Arc<dyn SecretGenerator>) -> Self {
        self.secrets = secrets;
        self
    }

    pub async fn create_invite(
        &self,
        input: CreateInviteInput,
        now: f64,
    ) -> Result<CreatedInvite, DomainError> {
        let requested_roles = input
            .roles
            .clone()
            .unwrap_or_else(|| vec![input.role.clone()]);
        let (role, roles) = validate_member_roles(&requested_roles, Some(&input.role))?;
        if !matches!(role.as_str(), "prover" | "planner")
            || roles.len() != 1
            || requested_roles.len() != 1
        {
            return Err(DomainError::BadRequest(
                "invites require a single prover or planner role".into(),
            ));
        }
        if !(1..=1000).contains(&input.max_uses) {
            return Err(DomainError::BadRequest(
                "max_uses must be an integer from 1 to 1000".into(),
            ));
        }
        if let Some(hours) = input.expires_hours {
            if !hours.is_finite() || !(0.01..=720.0).contains(&hours) {
                return Err(DomainError::BadRequest(
                    "expires_hours must be between 0.01 and 720".into(),
                ));
            }
        }
        if input.note.len() > 240 {
            return Err(DomainError::BadRequest(
                "invalid note (maximum 240 bytes)".into(),
            ));
        }
        let note = clean_peer_text(&input.note);
        if contains_proofmesh_secret(&note)
            || input
                .created_by
                .as_deref()
                .is_some_and(contains_proofmesh_secret)
        {
            return Err(DomainError::BadRequest(
                "invite metadata cannot contain credentials".into(),
            ));
        }
        let code = format!("{INVITE_PREFIX}{}", self.secrets.token_urlsafe(18)?);
        let invite_id = format!("inv_{}", self.secrets.token_hex(6)?);
        let expires_at = input.expires_hours.map(|h| now + h * 3600.0);
        let params = InsertInviteParams {
            invite_id,
            code_hash: sha256_hex(&code),
            code_hint: secret_hint(&code),
            role,
            roles,
            max_uses: input.max_uses,
            expires_at,
            created_by: input.created_by,
            created_at: now,
            note,
        };
        let invite = self
            .repo
            .create_invite(&params)
            .await
            .map_err(DataError::into_domain)?;
        Ok(CreatedInvite { invite, code })
    }

    pub async fn list_invites(&self, now: f64) -> Result<Vec<InviteRecord>, DomainError> {
        self.repo
            .list_invites(now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn revoke_invite(
        &self,
        invite_id: &str,
        now: f64,
    ) -> Result<InviteRecord, DomainError> {
        self.repo
            .revoke_invite(invite_id, now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn join_github(
        &self,
        secret: &str,
        input: GitHubJoinInput,
        open_registration: bool,
        reserved_members: &[String],
        now: f64,
    ) -> Result<GitHubMembership, DomainError> {
        self.join(
            secret,
            input,
            open_registration,
            reserved_members,
            now,
            false,
        )
        .await
    }

    async fn join(
        &self,
        secret: &str,
        input: GitHubJoinInput,
        open_registration: bool,
        reserved_members: &[String],
        now: f64,
        bind_only: bool,
    ) -> Result<GitHubMembership, DomainError> {
        if !secret.starts_with(GITHUB_WEB_TOKEN_PREFIX) && !secret.starts_with("pm_setup_") {
            return Err(DomainError::Unauthorized("GitHub login required".into()));
        }
        let member_id = validate_member_id(&input.member_id)?;
        if contains_proofmesh_secret(&member_id) {
            return Err(DomainError::BadRequest(
                "member_id cannot contain credentials".into(),
            ));
        }
        // Normalize the requested subset only. The repository checks the grant
        // against the existing membership and invitation in a single transaction.
        let roles = if bind_only {
            // Account requests are resolved against the actual invitation under lock.
            input.roles
        } else {
            resolve_redeemed_roles("planner", Some(&input.roles))?.1
        };
        let code = input.code.trim();
        let params = GitHubJoinParams {
            bind_only,
            session_hash: sha256_hex(secret),
            code_hash: (!code.is_empty()).then(|| sha256_hex(code)),
            open_registration,
            member_id,
            roles,
            now,
        };
        self.repo
            .join_github(&params, reserved_members)
            .await
            .map_err(|e| match e {
                DataError::NotFound(msg) => DomainError::Forbidden(msg),
                e => e.into_domain(),
            })
    }

    pub async fn redeem_invite(
        &self,
        input: RedeemInviteInput,
        reserved_members: &[String],
        now: f64,
    ) -> Result<RedeemedToken, DomainError> {
        let code = input.code.trim();
        if code.is_empty() {
            return Err(DomainError::BadRequest(
                "a non-empty invite code is required".into(),
            ));
        }
        let member_id = validate_member_id(&input.member_id)?;
        if contains_proofmesh_secret(&member_id) {
            return Err(DomainError::BadRequest(
                "member_id cannot contain credentials".into(),
            ));
        }
        let token_id = format!("tok_{}", self.secrets.token_hex(6)?);
        let token = format!("{MEMBER_TOKEN_PREFIX}{}", self.secrets.token_urlsafe(32)?);
        let token_hint = secret_hint(&token);
        let params = RedeemInviteDbParams {
            code_hash: sha256_hex(code),
            member_id,
            requested_roles: input.roles,
            reserved_members: reserved_members.to_vec(),
            token_id,
            token_hash: sha256_hex(&token),
            token_hint,
            now,
        };
        let res = self
            .repo
            .redeem_invite(&params)
            .await
            .map_err(|e| match e {
                DataError::NotFound(msg) => DomainError::Forbidden(msg),
                DataError::Conflict(msg) if msg.contains("use GitHub login") => {
                    DomainError::Forbidden(msg)
                }
                DataError::Conflict(msg) if msg.contains("invite does not grant") => {
                    DomainError::Forbidden(msg)
                }
                other => other.into_domain(),
            })?;
        let trusted_verifier = res.roles.iter().any(|r| r == "trusted_verifier");
        Ok(RedeemedToken {
            ok: true,
            token,
            token_id: res.token_id,
            token_hint: res.token_hint,
            member_id: res.member_id,
            role: res.role,
            roles: res.roles,
            invite_id: res.invite_id,
            trusted_verifier,
            notice: INVITE_REDEEM_NOTICE.to_string(),
        })
    }

    pub async fn list_member_tokens(
        &self,
        static_identities: &[(String, Vec<String>, String)],
        now: f64,
    ) -> Result<Vec<AdminMemberTokenRecord>, DomainError> {
        let mut items = self
            .repo
            .list_member_tokens(now)
            .await
            .map_err(DataError::into_domain)?;
        for (role, roles, member_id) in static_identities {
            let mut sorted_roles = roles.clone();
            sorted_roles.sort();
            items.push(AdminMemberTokenRecord {
                token_id: None,
                token_hint: "static".into(),
                member_id: member_id.clone(),
                role: role.clone(),
                roles: sorted_roles,
                invite_id: None,
                created_at: None,
                revoked_at: None,
                last_used_at: None,
                active: true,
                source: "static".into(),
            });
        }
        Ok(items)
    }

    pub async fn revoke_member_token(
        &self,
        token_id: &str,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DomainError> {
        self.repo
            .revoke_member_token(token_id, now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn set_member_token_trusted(
        &self,
        token_id: &str,
        trusted: bool,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DomainError> {
        self.repo
            .set_member_token_trusted(token_id, trusted, now)
            .await
            .map_err(|e| match e {
                DataError::Conflict(msg) => DomainError::BadRequest(msg),
                other => other.into_domain(),
            })
    }
}

// ---------------------------------------------------------------------------
// 4. GitHub OAuth flow, session & device service — proofmesh/github_auth.py
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedGitHubFlow {
    pub state: String,
    pub code_challenge: String,
}

#[derive(Clone)]
pub struct GitHubAccountService<R> {
    repo: R,
    secrets: Arc<dyn SecretGenerator>,
}

impl<R: AccountAdminRepository> GitHubAccountService<R> {
    pub fn new(repo: R) -> Self {
        Self {
            repo,
            secrets: Arc::new(SystemSecretGenerator),
        }
    }

    pub fn with_secrets(mut self, secrets: Arc<dyn SecretGenerator>) -> Self {
        self.secrets = secrets;
        self
    }

    pub async fn begin_oauth_flow(
        &self,
        next: &str,
        now: f64,
    ) -> Result<StartedGitHubFlow, DomainError> {
        web::validate_next(next)?;
        let state = self.secrets.token_urlsafe(32)?;
        let verifier = self.secrets.token_urlsafe(48)?;
        let state_hash = sha256_hex(&state);
        self.repo
            // The verifier alphabet excludes newlines. Keep the return path
            // in the same single-use TEXT record, never in GitHub's URL.
            .create_github_flow(
                &state_hash,
                &format!("{verifier}\n{next}"),
                now,
                now + GITHUB_FLOW_TTL_SECS,
            )
            .await
            .map_err(DataError::into_domain)?;
        let code_challenge = base64url_no_pad(&Sha256::digest(verifier.as_bytes()));
        Ok(StartedGitHubFlow {
            state,
            code_challenge,
        })
    }

    pub async fn consume_oauth_flow(
        &self,
        state: &str,
        cookie_state: &str,
        code: &str,
        now: f64,
    ) -> Result<(String, String), DomainError> {
        if state.is_empty()
            || cookie_state.is_empty()
            || !constant_time_eq(state, cookie_state)
            || code.is_empty()
        {
            return Err(DomainError::Forbidden("GitHub login state mismatch".into()));
        }
        let verifier = self
            .repo
            .consume_github_flow(&sha256_hex(state), now)
            .await
            .map_err(DataError::into_domain)?;
        let record = verifier
            .ok_or_else(|| DomainError::Forbidden("GitHub login expired or already used".into()))?;
        // Legacy flows stored only a verifier.
        let (verifier, next) = record.split_once('\n').unwrap_or((&record, "/"));
        web::validate_next(next)?;
        Ok((verifier.into(), next.into()))
    }

    pub async fn create_web_session(
        &self,
        github_id: i64,
        login: &str,
        now: f64,
    ) -> Result<String, DomainError> {
        if github_id <= 0 || login.is_empty() {
            return Err(DomainError::BadRequest("invalid GitHub profile".into()));
        }
        let bearer = format!(
            "{GITHUB_WEB_TOKEN_PREFIX}{}",
            self.secrets.token_urlsafe(32)?
        );
        self.repo
            .create_github_session(
                &sha256_hex(&bearer),
                github_id,
                login,
                now,
                now + GITHUB_SESSION_TTL_SECS,
            )
            .await
            .map_err(DataError::into_domain)?;
        Ok(bearer)
    }

    pub async fn logout(&self, bearer: &str) -> Result<bool, DomainError> {
        if bearer.is_empty() {
            return Ok(false);
        }
        self.repo
            .delete_github_session(&sha256_hex(bearer))
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn list_devices(
        &self,
        github_id: i64,
    ) -> Result<Vec<GitHubDeviceSummary>, DomainError> {
        self.repo
            .list_github_devices(github_id)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn revoke_device(
        &self,
        github_id: i64,
        device_id: i64,
        member_id: &str,
        now: f64,
    ) -> Result<(), DomainError> {
        self.repo
            .revoke_github_device(None, github_id, device_id, member_id, member_id, now)
            .await
            .map_err(DataError::into_domain)
    }
}

#[cfg(test)]
mod tests;
