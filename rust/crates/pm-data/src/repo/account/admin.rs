use super::*;

#[async_trait]
impl AccountAdminRepository for PgRepositories {
    async fn admin_node(&self, node_id: &str) -> Result<AdminNodeDetail, DataError> {
        attribution::detail(self, node_id).await
    }

    async fn correct_contributor(
        &self,
        node_id: &str,
        actor: &str,
        input: ContributorCorrection,
    ) -> Result<ContributorCorrectionResult, DataError> {
        attribution::correct(self, node_id, actor, input).await
    }

    async fn set_maintenance(
        &self,
        enabled: bool,
        now: f64,
    ) -> Result<MaintenanceState, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let flag = if enabled { 1_i32 } else { 0_i32 };
        sqlx::query(
            "INSERT INTO host_maintenance(singleton, enabled, updated_at) VALUES(1, $1, $2) \
             ON CONFLICT(singleton) DO UPDATE SET enabled = EXCLUDED.enabled, updated_at = EXCLUDED.updated_at",
        )
        .bind(flag)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(MaintenanceState {
            enabled,
            updated_at: now,
        })
    }

    async fn maintenance_enabled(&self) -> Result<bool, DataError> {
        let enabled: Option<i32> =
            sqlx::query_scalar("SELECT enabled FROM host_maintenance WHERE singleton = 1")
                .fetch_optional(self.pool.pool())
                .await?;
        Ok(enabled.unwrap_or(0) != 0)
    }

    async fn prover_snapshot_raw(
        &self,
        member_id: &str,
        default_agent_id: &str,
        activity: bool,
        now: f64,
    ) -> Result<ProverSnapshotRaw, DataError> {
        prover::prover_snapshot_raw(self, member_id, default_agent_id, activity, now).await
    }

    async fn prover_configure(
        &self,
        member_id: &str,
        cmd: &ProverConfigureCommand,
        default_agent_id: &str,
        new_agent_ids: &[String],
    ) -> Result<(), DataError> {
        prover::prover_configure(self, member_id, cmd, default_agent_id, new_agent_ids).await
    }

    async fn prover_attach(
        &self,
        member_id: &str,
        issuer_hash: &str,
        slot: i32,
        default_agent_id: &str,
        new_session_hash: &str,
        now: f64,
    ) -> Result<String, DataError> {
        prover::prover_attach(
            self,
            member_id,
            issuer_hash,
            slot,
            default_agent_id,
            new_session_hash,
            now,
        )
        .await
    }

    async fn prover_session_hash(
        &self,
        member_id: &str,
        agent_id: &str,
    ) -> Result<Option<Option<String>>, DataError> {
        prover::prover_session_hash(self, member_id, agent_id).await
    }

    async fn prover_revoke(
        &self,
        member_id: &str,
        agent_id: &str,
        expected_session_hash: &str,
        now: f64,
    ) -> Result<(), DataError> {
        prover::prover_revoke(self, member_id, agent_id, expected_session_hash, now).await
    }

    async fn prover_pulse(
        &self,
        session_hash: &str,
        disconnect: bool,
        now: f64,
    ) -> Result<ProverPulseResult, DataError> {
        prover::prover_pulse(self, session_hash, disconnect, now).await
    }

    async fn provision_device_member(
        &self,
        github_id: i64,
        login: &str,
        reserved: &[String],
        open_registration: bool,
        now: f64,
    ) -> Result<Option<(String, Vec<String>)>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        auth::provision_github_member(&mut tx, github_id, login, reserved, open_registration, now)
            .await?;
        let Some((member, raw)): Option<(String, String)> =
            sqlx::query_as("SELECT member_id, roles FROM github_members WHERE github_id=$1")
                .bind(github_id)
                .fetch_optional(&mut *tx)
                .await?
        else {
            tx.commit().await?;
            return Ok(None);
        };
        let grants = serde_json::from_str(&raw).map_err(|e| DataError::Decode(e.to_string()))?;
        tx.commit().await?;
        Ok(Some((member, grants)))
    }
    async fn create_device_tokens(
        &self,
        github_id: i64,
        grants: &[String],
        tokens: &[InsertPatParams],
        max_active: i64,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        // A role change or removal between profile lookup and issuance invalidates the batch.
        let (member, raw): (String, String) = sqlx::query_as(
            "SELECT member_id, roles FROM github_members WHERE github_id=$1 FOR SHARE",
        )
        .bind(github_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(DataError::InvalidGitHubSession)?;
        let current: Vec<String> =
            serde_json::from_str(&raw).map_err(|e| DataError::Decode(e.to_string()))?;
        if current.is_empty() || current != grants || tokens.iter().any(|p| p.member_id != member) {
            return Err(DataError::InvalidGitHubSession);
        }
        for params in tokens {
            members::insert_pat(&mut tx, params, max_active).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    async fn create_member_token(
        &self,
        params: &InsertPatParams,
        max_active: i64,
    ) -> Result<MemberPatRecord, DataError> {
        members::create_member_token(self, params, max_active).await
    }

    async fn list_member_tokens_for_member(
        &self,
        member_id: &str,
        now: f64,
    ) -> Result<Vec<MemberPatRecord>, DataError> {
        members::list_member_tokens_for_member(self, member_id, now).await
    }

    async fn revoke_own_member_token(
        &self,
        member_id: &str,
        token_id: &str,
        now: f64,
    ) -> Result<MemberPatRecord, DataError> {
        members::revoke_own_member_token(self, member_id, token_id, now).await
    }

    async fn list_member_tokens(&self, now: f64) -> Result<Vec<AdminMemberTokenRecord>, DataError> {
        members::list_member_tokens(self, now).await
    }

    async fn get_member_token(
        &self,
        token_id: &str,
        now: f64,
    ) -> Result<Option<AdminMemberTokenRecord>, DataError> {
        members::get_member_token(self, token_id, now).await
    }

    async fn revoke_member_token(
        &self,
        token_id: &str,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DataError> {
        members::revoke_member_token(self, token_id, now).await
    }

    async fn set_member_token_trusted(
        &self,
        token_id: &str,
        trusted: bool,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DataError> {
        members::set_member_token_trusted(self, token_id, trusted, now).await
    }

    async fn demote_tokens_for_quarantined_worker(
        &self,
        worker_id: &str,
        member_id_hint: Option<&str>,
        now: f64,
    ) -> Result<usize, DataError> {
        members::demote_tokens_for_quarantined_worker(self, worker_id, member_id_hint, now).await
    }

    async fn demote_tokens_by_participant_worker_id(
        &self,
        worker_id: &str,
        now: f64,
    ) -> Result<usize, DataError> {
        members::demote_tokens_for_quarantined_worker(self, worker_id, None, now).await
    }

    async fn github_activity(
        &self,
        member: &str,
        now: f64,
    ) -> Result<(serde_json::Value, Vec<serde_json::Value>), DataError> {
        auth::github_activity(self, member, now).await
    }

    async fn member_internal_credits(
        &self,
        member: &str,
    ) -> Result<Option<serde_json::Value>, DataError> {
        auth::member_internal_credits(self, member).await
    }

    async fn manage_github(
        &self,
        action: GitHubManagement,
        now: f64,
    ) -> Result<serde_json::Value, DataError> {
        auth::manage_github(self, action, now).await
    }

    async fn create_github_flow(
        &self,
        state_hash: &str,
        verifier: &str,
        now: f64,
        expires_at: f64,
    ) -> Result<(), DataError> {
        auth::create_github_flow(self, state_hash, verifier, now, expires_at).await
    }

    async fn consume_github_flow(
        &self,
        state_hash: &str,
        now: f64,
    ) -> Result<Option<String>, DataError> {
        auth::consume_github_flow(self, state_hash, now).await
    }

    async fn create_github_device_flow(
        &self,
        handle_hash: &str,
        record: &PendingDeviceFlowRecord,
        now: f64,
    ) -> Result<(), DataError> {
        auth::create_github_device_flow(self, handle_hash, record, now).await
    }

    async fn take_github_device_flow(
        &self,
        handle_hash: &str,
        now: f64,
    ) -> Result<Option<PendingDeviceFlowRecord>, DataError> {
        auth::take_github_device_flow(self, handle_hash, now).await
    }

    async fn restore_github_device_flow(
        &self,
        handle_hash: &str,
        record: &PendingDeviceFlowRecord,
    ) -> Result<(), DataError> {
        auth::restore_github_device_flow(self, handle_hash, record).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_github_session(
        &self,
        session_hash: &str,
        github_id: i64,
        login: &str,
        reserved_members: &[String],
        open_registration: bool,
        now: f64,
        expires_at: f64,
    ) -> Result<(), DataError> {
        auth::create_github_session(
            self,
            session_hash,
            github_id,
            login,
            reserved_members,
            open_registration,
            now,
            expires_at,
        )
        .await
    }

    async fn delete_github_session(&self, session_hash: &str) -> Result<bool, DataError> {
        auth::delete_github_session(self, session_hash).await
    }

    async fn publish_global_notice(
        &self,
        params: &PublishNoticeDbParams,
    ) -> Result<SiteNoticeRecord, DataError> {
        notices::publish_global_notice(self, params).await
    }

    async fn revoke_global_notice(
        &self,
        notice_id: i64,
        publisher: &str,
        now: f64,
    ) -> Result<i64, DataError> {
        notices::revoke_global_notice(self, notice_id, publisher, now).await
    }
}
