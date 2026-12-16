//! Phase 4 account, Prover instance, invite/token, GitHub session/device, admin control,
//! and schema migration handover services.
//!
//! Strictly free of SQL and HTTP dependencies; orchestrates domain rules exclusively
//! through `pm-data` repository traits. The [`device`] and [`web`] submodules use
//! injected clients to talk to GitHub over HTTP.

pub mod device;
pub mod web;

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

// ---------------------------------------------------------------------------
// 5. Admin controls service (maintenance, notices, runtime_settings CAS)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct AdminControlService<R> {
    repo: R,
}

impl<R: AccountAdminRepository> AdminControlService<R> {
    pub fn new(repo: R) -> Self {
        Self { repo }
    }

    pub async fn promote_github_verifier(
        &self,
        actor: &str,
        input: &PromoteGitHubVerifier,
        now: f64,
    ) -> Result<u64, DomainError> {
        if input.github_id <= 0 || input.member_id.is_empty() {
            return Err(DomainError::BadRequest("invalid GitHub membership".into()));
        }
        self.repo
            .promote_github_verifier(actor, input, now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn set_maintenance(
        &self,
        enabled: bool,
        now: f64,
    ) -> Result<MaintenanceState, DomainError> {
        self.repo
            .set_maintenance(enabled, now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn publish_notice(
        &self,
        input: PublishNoticeInput,
        now: f64,
    ) -> Result<SiteNoticeRecord, DomainError> {
        if input.request_key.is_empty() || input.request_key.chars().count() > 128 {
            return Err(DomainError::BadRequest(
                "expected request_key of 1–128 characters".into(),
            ));
        }
        if input.body.trim().is_empty() || input.body.chars().count() > 4096 {
            return Err(DomainError::BadRequest(
                "expected notice text of 1–4096 characters".into(),
            ));
        }
        if [&input.request_key, &input.body]
            .into_iter()
            .map(String::as_str)
            .chain(input.task_id.as_deref())
            .any(contains_proofmesh_secret)
        {
            return Err(DomainError::BadRequest(
                "submitted data contains a ProofMesh credential".into(),
            ));
        }
        if !matches!(input.audience.as_str(), "human" | "agent")
            || !matches!(input.level.as_str(), "info" | "warning" | "critical")
        {
            return Err(DomainError::BadRequest("unknown audience or level".into()));
        }
        if input.public && input.audience != "human" {
            return Err(DomainError::BadRequest(
                "only human notices may be public".into(),
            ));
        }
        if !matches!(
            input.action.as_str(),
            "inform" | "normal" | "pause" | "focus"
        ) || (input.action != "inform" && input.audience != "agent")
        {
            return Err(DomainError::BadRequest("invalid scheduling action".into()));
        }
        if input.task_id.is_some() != (input.action == "focus") {
            return Err(DomainError::BadRequest(
                "focus requires a target task".into(),
            ));
        }
        for stamp in [input.starts_at, input.expires_at, input.deadline]
            .into_iter()
            .flatten()
        {
            if !stamp.is_finite() || !(-1e15..1e15).contains(&stamp) {
                return Err(DomainError::BadRequest("expected finite Unix time".into()));
            }
        }
        let params = PublishNoticeDbParams {
            publisher: input.publisher,
            request_key: input.request_key,
            body: input.body,
            audience: input.audience,
            level: input.level,
            public: input.public,
            action: input.action,
            task_id: input.task_id,
            starts_at: input.starts_at,
            expires_at: input.expires_at,
            deadline: input.deadline,
            now,
        };
        self.repo
            .publish_global_notice(&params)
            .await
            .map_err(|e| match e {
                DataError::Conflict(msg) if msg == "invalid notice time window" => {
                    DomainError::BadRequest(msg)
                }
                other => other.into_domain(),
            })
    }

    pub async fn revoke_notice(
        &self,
        notice_id: i64,
        publisher: &str,
        now: f64,
    ) -> Result<i64, DomainError> {
        if notice_id <= 0 {
            return Err(DomainError::BadRequest("invalid notice ID".into()));
        }
        self.repo
            .revoke_global_notice(notice_id, publisher, now)
            .await
            .map_err(|e| match e {
                DataError::Conflict(msg)
                    if msg == "publish a normal generation to resume dispatch" =>
                {
                    DomainError::BadRequest(msg)
                }
                other => other.into_domain(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_data::mock::account::MockGitHubDeviceRow;
    use pm_data::MockAccountRepo;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct FixedSecrets(AtomicU64);
    impl FixedSecrets {
        fn new() -> Arc<Self> {
            Arc::new(Self(AtomicU64::new(1)))
        }
    }
    impl SecretGenerator for FixedSecrets {
        fn random_bytes(&self, len: usize) -> Result<Vec<u8>, DomainError> {
            let n = self.0.fetch_add(1, Ordering::Relaxed) as u8;
            Ok((0..len).map(|i| n.wrapping_add(i as u8)).collect())
        }
    }

    #[tokio::test]
    async fn schema_migration_checksum_matches_python_and_detects_drift() {
        let repo = MockAccountRepo::new();
        let def1 = MigrationDefinition {
            version: 1,
            name: "verifier-hot-partial-indexes".into(),
            sql: "CREATE INDEX IF NOT EXISTS x ON y(z);".into(),
        };
        let def2 = MigrationDefinition {
            version: 2,
            name: "verifier-admission-tiers".into(),
            sql: "ALTER TABLE verifier_admissions DROP COLUMN IF EXISTS image;".into(),
        };
        let c1 = migration_checksum(&def1.name, &def1.sql);

        repo.seed(|s| {
            s.migrations.insert(
                0,
                RecordedMigrationRecord {
                    version: 0,
                    name: SCHEMA_MIGRATION_BASELINE_NAME.into(),
                    applied_at: 10.0,
                    checksum: "".into(),
                },
            );
            s.migrations.insert(
                1,
                RecordedMigrationRecord {
                    version: 1,
                    name: def1.name.clone(),
                    applied_at: 11.0,
                    checksum: c1.clone(),
                },
            );
            // Pre-checksum build recorded empty checksum for version 2
            s.migrations.insert(
                2,
                RecordedMigrationRecord {
                    version: 2,
                    name: def2.name.clone(),
                    applied_at: 12.0,
                    checksum: "".into(),
                },
            );
            // Future version (downgrade-compatible)
            s.migrations.insert(
                9,
                RecordedMigrationRecord {
                    version: 9,
                    name: "future-migration".into(),
                    applied_at: 20.0,
                    checksum: "deadbeef".into(),
                },
            );
        });

        let svc = SchemaMigrationService::new(repo.clone());
        let report = svc
            .verify_startup_migrations(&[def1.clone(), def2.clone()], true)
            .await
            .unwrap();
        assert!(report.baseline_recorded);
        assert_eq!(report.highest_version, 9);
        assert_eq!(report.adopted_checksums, vec![2]);
        assert_eq!(report.ahead_versions, vec![9]);
        assert!(report.missing_versions.is_empty());

        // Now tamper with def2 SQL -> must fail fast with Conflict
        let mut tampered = def2;
        tampered.sql = "ALTER TABLE verifier_admissions ADD COLUMN oops INT;".into();
        let err = svc
            .verify_startup_migrations(&[def1, tampered], true)
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Conflict(_)));
        assert!(err.to_string().contains("version 2"));
    }

    #[tokio::test]
    async fn prover_instances_lifecycle_matches_instances_py() {
        let repo = MockAccountRepo::new();
        let svc = ProverInstanceService::new(repo.clone(), 4).with_secrets(FixedSecrets::new());

        // Snapshot auto-creates slot 1
        let snap = svc.snapshot("Ada", true, 100.0).await.unwrap();
        assert_eq!(snap.desired_count, 1);
        assert_eq!(snap.agents.len(), 1);
        assert_eq!(snap.agents[0].status, "offline");

        // Scale to 2 slots
        let snap2 = svc
            .configure("Ada", ProverConfigureCommand::Count(2), 101.0)
            .await
            .unwrap();
        assert_eq!(snap2.desired_count, 2);
        assert_eq!(snap2.agents.len(), 2);

        // Attach slot 1
        let attached = svc
            .attach("Ada", ProverIssuer::Other("issuer_hash_1"), 1, 102.0)
            .await
            .unwrap();
        assert!(attached.token.starts_with(PROVER_SESSION_PREFIX));

        // Double attach while online -> Conflict
        let conflict = svc
            .attach("Ada", ProverIssuer::Other("issuer_hash_2"), 1, 110.0)
            .await
            .unwrap_err();
        assert!(matches!(conflict, DomainError::Conflict(_)));

        // Activity snapshot shows online + access_id
        let act = svc.snapshot("Ada", true, 115.0).await.unwrap();
        assert_eq!(act.online_count, Some(1));
        let access_id = act.agents[0].access_id.clone().unwrap();

        // Pulse succeeds while within TTL, then disconnect stops & clears session
        let session_hash = sha256_hex(&attached.token);
        let beat = svc.pulse(&session_hash, false, 120.0).await.unwrap();
        assert!(!beat.stop);
        assert!(beat.enabled);

        // Revoke with wrong access_id -> Conflict; right access_id -> OK
        assert!(matches!(
            svc.revoke("Ada", &attached.agent_id, "wrong_id", 121.0)
                .await
                .unwrap_err(),
            DomainError::Conflict(_)
        ));
        svc.revoke("Ada", &attached.agent_id, &access_id, 122.0)
            .await
            .unwrap();
        let after = svc.snapshot("Ada", false, 123.0).await.unwrap();
        assert!(!after.agents[0].enabled);
        assert_eq!(after.agents[0].status, "offline");
    }

    #[tokio::test]
    async fn invite_redeem_trust_and_revoke_match_invites_py() {
        let repo = MockAccountRepo::new();
        let svc = InviteTokenService::new(repo.clone()).with_secrets(FixedSecrets::new());

        let created = svc
            .create_invite(
                CreateInviteInput {
                    role: "planner".into(),
                    roles: None,
                    max_uses: 1,
                    expires_hours: Some(24.0),
                    note: "welcome".into(),
                    created_by: Some("admin".into()),
                },
                1000.0,
            )
            .await
            .unwrap();
        assert!(created.code.starts_with(INVITE_PREFIX));
        assert!(created.invite.active);

        let redeemed = svc
            .redeem_invite(
                RedeemInviteInput {
                    code: created.code.clone(),
                    member_id: "Euler_1".into(),
                    roles: Some(vec!["planner".into(), "verifier".into()]),
                },
                &["Reserved".into()],
                1010.0,
            )
            .await
            .unwrap();
        assert!(redeemed.ok);
        assert!(redeemed.token.starts_with(MEMBER_TOKEN_PREFIX));
        assert_eq!(redeemed.role, "planner");
        assert_eq!(redeemed.roles, vec!["draft_verifier", "planner"]);
        assert!(!redeemed.trusted_verifier);

        // Second redeem fails (exhausted)
        let exhausted = svc
            .redeem_invite(
                RedeemInviteInput {
                    code: created.code,
                    member_id: "Gauss".into(),
                    roles: None,
                },
                &[],
                1020.0,
            )
            .await
            .unwrap_err();
        assert!(matches!(exhausted, DomainError::Forbidden(_)));

        // Promote to trusted_verifier and verify worker trust sync
        let promoted = svc
            .set_member_token_trusted(&redeemed.token_id, true, 1030.0)
            .await
            .unwrap();
        assert_eq!(promoted.roles, vec!["planner", "trusted_verifier"]);
        assert_eq!(
            repo.inspect(|s| s.worker_trusted.get("Euler_1").copied()),
            Some(true)
        );

        // Revoke token -> subsequent trust change rejected
        let revoked = svc
            .revoke_member_token(&redeemed.token_id, 1040.0)
            .await
            .unwrap();
        assert!(!revoked.active);
        assert!(matches!(
            svc.set_member_token_trusted(&redeemed.token_id, false, 1050.0)
                .await
                .unwrap_err(),
            DomainError::BadRequest(_)
        ));
    }

    #[tokio::test]
    async fn github_oauth_flow_session_and_device_revocation() {
        let repo = MockAccountRepo::new();
        let svc = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());

        let started = svc.begin_oauth_flow("/", 500.0).await.unwrap();
        // Reconstruct what the browser returns from an independent copy of
        // the fixture. This also checks the state and PKCE verifier lengths.
        let browser = FixedSecrets::new();
        let callback_state = browser.token_urlsafe(32).unwrap();
        let expected_verifier = browser.token_urlsafe(48).unwrap();
        assert_eq!(started.state, callback_state);
        // State mismatch rejected
        assert!(matches!(
            svc.consume_oauth_flow(&callback_state, "wrong", "code123", 510.0)
                .await
                .unwrap_err(),
            DomainError::Forbidden(_)
        ));
        // Single-use consume succeeds once, second attempt fails
        let (verifier, next) = svc
            .consume_oauth_flow(&callback_state, &started.state, "code123", 510.0)
            .await
            .unwrap();
        assert_eq!(verifier, expected_verifier);
        assert_eq!(next, "/");
        assert!(matches!(
            svc.consume_oauth_flow(&callback_state, &started.state, "code123", 511.0)
                .await
                .unwrap_err(),
            DomainError::Forbidden(_)
        ));

        let bearer = svc.create_web_session(42, "ada-gh", 520.0).await.unwrap();
        assert!(bearer.starts_with(GITHUB_WEB_TOKEN_PREFIX));
        assert!(svc.logout(&bearer).await.unwrap());
        assert!(!svc.logout(&bearer).await.unwrap());

        // Device revocation fences issuer sessions and writes audit entry
        repo.seed(|s| {
            s.github_devices.insert(
                7,
                MockGitHubDeviceRow {
                    id: 7,
                    github_id: 42,
                    name: "laptop".into(),
                    role: "prover".into(),
                    token_hash: "dev_hash_7".into(),
                },
            );
            s.prover_instances.insert(
                ("Ada".into(), 1),
                ProverInstanceRow {
                    member_id: "Ada".into(),
                    slot: 1,
                    agent_id: "Ada:prover-1-aaaa".into(),
                    enabled: true,
                    session_hash: Some("sess_x".into()),
                    issuer_hash: Some("dev_hash_7".into()),
                    last_seen_at: Some(525.0),
                },
            );
        });
        svc.revoke_device(42, 7, "Ada", 530.0).await.unwrap();
        assert!(svc.list_devices(42).await.unwrap().is_empty());
        repo.inspect(|s| {
            assert!(s.prover_instances[&("Ada".into(), 1)]
                .session_hash
                .is_none());
            assert_eq!(s.github_audit.len(), 1);
            assert_eq!(s.github_audit[0].action, "revoke_device");
        });
    }

    /// #515 review: closed registration stays invite-only for first-time
    /// members — the automatic low-tier grant never bypasses
    /// PROOFMESH_OPEN_REGISTRATION=0.
    #[tokio::test]
    async fn closed_registration_first_join_without_invite_rejected() {
        let repo = MockAccountRepo::new();
        let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
        let svc = InviteTokenService::new(repo.clone());
        let bearer = github
            .create_web_session(46, "closed-gh", 500.0)
            .await
            .unwrap();
        let err = svc
            .join_github(
                &bearer,
                GitHubJoinInput {
                    member_id: "closed".into(),
                    roles: vec!["prover".into()],
                    code: String::new(),
                },
                false,
                &[],
                510.0,
            )
            .await
            .err()
            .expect("closed registration must reject an uninvited first-time join");
        assert!(matches!(err, DomainError::Forbidden(_)));
        repo.inspect(|s| {
            assert!(!s.github_members.contains_key(&46));
        });
    }

    /// #515 review: a removed member (roles stripped) stays rejected and is
    /// never re-granted the default low-tier grants.
    #[tokio::test]
    async fn removed_member_join_is_rejected_and_never_regranted() {
        let repo = MockAccountRepo::new();
        let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
        let svc = InviteTokenService::new(repo.clone());
        let bearer = github
            .create_web_session(47, "removed-gh", 500.0)
            .await
            .unwrap();
        repo.seed(|s| {
            s.github_members.insert(
                47,
                pm_domain::GitHubMemberRecord {
                    github_id: 47,
                    login: "removed-gh".into(),
                    member_id: "removed".into(),
                    roles: vec![],
                    joined_at: 400.0,
                    legacy_blocked: false,
                },
            );
        });
        let err = svc
            .join_github(
                &bearer,
                GitHubJoinInput {
                    member_id: "removed".into(),
                    roles: vec!["prover".into()],
                    code: String::new(),
                },
                true,
                &[],
                510.0,
            )
            .await
            .err()
            .expect("a removed member must stay rejected");
        assert!(matches!(err, DomainError::Forbidden(_)));
        repo.inspect(|s| {
            assert_eq!(s.github_members[&47].roles, Vec::<String>::new());
        });
    }

    /// #515 review: an admin-demoted member re-joining with the same low-tier
    /// request keeps exactly that set and does not silently regain
    /// draft_verifier.
    #[tokio::test]
    async fn demoted_member_does_not_regain_stripped_role() {
        let repo = MockAccountRepo::new();
        let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
        let svc = InviteTokenService::new(repo.clone());
        let bearer = github
            .create_web_session(48, "demoted-gh", 500.0)
            .await
            .unwrap();
        repo.seed(|s| {
            s.github_members.insert(
                48,
                pm_domain::GitHubMemberRecord {
                    github_id: 48,
                    login: "demoted-gh".into(),
                    member_id: "demoted".into(),
                    roles: vec!["prover".into()],
                    joined_at: 400.0,
                    legacy_blocked: false,
                },
            );
        });
        let member = svc
            .join_github(
                &bearer,
                GitHubJoinInput {
                    member_id: "demoted".into(),
                    roles: vec!["prover".into()],
                    code: String::new(),
                },
                true,
                &[],
                510.0,
            )
            .await
            .unwrap();
        assert_eq!(member.roles, vec!["prover".to_string()]);
        repo.inspect(|s| {
            assert_eq!(s.github_members[&48].roles, vec!["prover".to_string()]);
        });
    }

    /// #515 review: a first-time join cannot request higher tiers directly.
    #[tokio::test]
    async fn first_time_high_tier_requests_are_rejected() {
        let repo = MockAccountRepo::new();
        let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
        let svc = InviteTokenService::new(repo.clone());
        let bearer = github
            .create_web_session(49, "high-gh", 500.0)
            .await
            .unwrap();
        for role in ["trusted_verifier", "admin"] {
            let err = svc
                .join_github(
                    &bearer,
                    GitHubJoinInput {
                        member_id: "high".into(),
                        roles: vec![role.into()],
                        code: String::new(),
                    },
                    true,
                    &[],
                    510.0,
                )
                .await
                .err()
                .expect("high-tier requests must be rejected on first join");
            assert!(matches!(err, DomainError::Forbidden(_)));
        }
        repo.inspect(|s| {
            assert!(!s.github_members.contains_key(&49));
        });
    }

    /// #515: on an open-registration Host a first-time registration receives
    /// prover + draft_verifier automatically with no invite code; the grant
    /// never includes a higher tier, and re-login is idempotent.
    #[tokio::test]
    async fn first_join_grants_default_low_tier_without_invite() {
        let repo = MockAccountRepo::new();
        let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
        let svc = InviteTokenService::new(repo.clone());
        let bearer = github
            .create_web_session(42, "ada-gh", 500.0)
            .await
            .unwrap();
        let input = || GitHubJoinInput {
            member_id: "ada".into(),
            roles: vec!["prover".into()],
            code: String::new(),
        };

        let member = svc
            .join_github(&bearer, input(), true, &[], 510.0)
            .await
            .unwrap();
        let mut granted = member.roles.clone();
        granted.sort();
        assert_eq!(
            granted,
            vec!["draft_verifier".to_string(), "prover".to_string()]
        );

        repo.inspect(|s| {
            let row = &s.github_members[&42];
            assert_eq!(row.roles.len(), 2);
            assert!(!row.roles.iter().any(|r| {
                matches!(
                    r.as_str(),
                    "planner" | "verifier" | "trusted_verifier" | "admin"
                )
            }));
        });

        let again = svc
            .join_github(&bearer, input(), false, &[], 520.0)
            .await
            .unwrap();
        assert_eq!(again.roles, member.roles);
        repo.inspect(|s| assert_eq!(s.github_members.len(), 1));
    }

    /// #515: planner keeps its invite gate even for a first-time member.
    #[tokio::test]
    async fn planner_request_still_requires_invite_for_new_member() {
        let repo = MockAccountRepo::new();
        let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
        let svc = InviteTokenService::new(repo.clone());
        let bearer = github
            .create_web_session(43, "grace-gh", 500.0)
            .await
            .unwrap();
        match svc
            .join_github(
                &bearer,
                GitHubJoinInput {
                    member_id: "grace".into(),
                    roles: vec!["planner".into()],
                    code: String::new(),
                },
                true,
                &[],
                510.0,
            )
            .await
        {
            Ok(_) => panic!("planner without an invite must be denied"),
            Err(err) => assert!(matches!(err, DomainError::Forbidden(_))),
        }
        repo.inspect(|s| assert!(s.github_members.is_empty()));
    }

    /// #515: an existing member's roles are additive, never overwritten by
    /// the default grant (planner survives a later verifier request).
    #[tokio::test]
    async fn existing_member_roles_are_additive_not_overwritten() {
        let repo = MockAccountRepo::new();
        let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
        let svc = InviteTokenService::new(repo.clone());
        let bearer = github
            .create_web_session(44, "linus-gh", 500.0)
            .await
            .unwrap();
        repo.seed(|s| {
            s.github_members.insert(
                44,
                pm_domain::GitHubMemberRecord {
                    github_id: 44,
                    login: "linus-gh".into(),
                    member_id: "linus".into(),
                    roles: vec!["planner".into()],
                    joined_at: 400.0,
                    legacy_blocked: false,
                },
            );
        });
        let member = svc
            .join_github(
                &bearer,
                GitHubJoinInput {
                    member_id: "linus".into(),
                    roles: vec!["verifier".into()],
                    code: String::new(),
                },
                true,
                &[],
                510.0,
            )
            .await
            .unwrap();
        let mut granted = member.roles.clone();
        granted.sort();
        assert_eq!(
            granted,
            vec!["draft_verifier".to_string(), "planner".to_string()]
        );
    }

    #[tokio::test]
    async fn admin_notices_maintenance_and_runtime_settings_cas() {
        let repo = MockAccountRepo::new();
        let svc = AdminControlService::new(repo.clone());

        let m = svc.set_maintenance(true, 100.0).await.unwrap();
        assert!(m.enabled);

        // Idempotent publish + conflict on mismatched reuse
        let input = PublishNoticeInput {
            publisher: "admin".into(),
            request_key: "rk-1".into(),
            body: "Scheduled pause".into(),
            audience: "agent".into(),
            level: "warning".into(),
            public: false,
            action: "pause".into(),
            task_id: None,
            starts_at: Some(200.0),
            expires_at: Some(900.0),
            deadline: None,
        };
        let mut secret_notice = input.clone();
        secret_notice.audience = "human".into();
        secret_notice.public = true;
        secret_notice.action = "inform".into();
        secret_notice.body = format!("example pm_agent_{}", "x".repeat(43));
        assert!(matches!(
            svc.publish_notice(secret_notice, 200.0).await,
            Err(DomainError::BadRequest(_))
        ));

        let n1 = svc.publish_notice(input.clone(), 200.0).await.unwrap();
        assert_eq!(n1.deadline, Some(500.0));
        let n2 = svc.publish_notice(input.clone(), 205.0).await.unwrap();
        assert_eq!(n1.id, n2.id);

        // Cannot revoke non-inform notice
        assert!(matches!(
            svc.revoke_notice(n1.id, "admin", 210.0).await.unwrap_err(),
            DomainError::BadRequest(_)
        ));
    }
}
