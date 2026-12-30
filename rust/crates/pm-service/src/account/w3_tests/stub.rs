#[derive(Default)]
struct StubAccountRepo {
    session: Option<GitHubSessionRecord>,
    last_action: Arc<Mutex<Option<GitHubManagement>>>,
    active_prover_sessions: Arc<Mutex<HashSet<String>>>,
    prover_pulse_calls: Arc<AtomicUsize>,
    fail_prover_pulse_db: Arc<Mutex<bool>>,
}

#[async_trait]
impl AuthRepository for StubAccountRepo {
    async fn member_token(&self, _: &str, _: f64) -> Result<Option<MemberTokenRecord>, DataError> {
        Ok(None)
    }
    async fn github_member(&self, _: &str) -> Result<Option<GitHubMemberRecord>, DataError> {
        Ok(None)
    }
    async fn github_session(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Option<GitHubSessionRecord>, DataError> {
        Ok(self.session.clone())
    }
    async fn prover_instance(&self, _: &str) -> Result<Option<ProverInstanceRecord>, DataError> {
        Ok(None)
    }
}

#[async_trait]
impl AccountAdminRepository for StubAccountRepo {
    async fn admin_node(&self, _: &str) -> Result<AdminNodeDetail, DataError> {
        unimplemented!()
    }
    async fn correct_contributor(
        &self,
        _: &str,
        _: &str,
        _: ContributorCorrection,
    ) -> Result<ContributorCorrectionResult, DataError> {
        unimplemented!()
    }
    async fn set_maintenance(&self, _: bool, _: f64) -> Result<MaintenanceState, DataError> {
        unimplemented!()
    }
    async fn prover_snapshot_raw(
        &self,
        _: &str,
        _: &str,
        _: bool,
        _: f64,
    ) -> Result<ProverSnapshotRaw, DataError> {
        unimplemented!()
    }
    async fn prover_configure(
        &self,
        _: &str,
        _: &ProverConfigureCommand,
        _: &str,
        _: &[String],
    ) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn prover_attach(
        &self,
        member_id: &str,
        _: &str,
        slot: i32,
        default_agent_id: &str,
        session_hash: &str,
        _: f64,
    ) -> Result<String, DataError> {
        self.active_prover_sessions
            .lock()
            .unwrap()
            .insert(session_hash.to_owned());
        Ok(if slot == 1 {
            default_agent_id.to_owned()
        } else {
            format!("{member_id}:prover-{slot}")
        })
    }
    async fn prover_session_hash(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<Option<String>>, DataError> {
        unimplemented!()
    }
    async fn prover_revoke(&self, _: &str, _: &str, _: &str, _: f64) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn prover_pulse(
        &self,
        session_hash: &str,
        disconnect: bool,
        _: f64,
    ) -> Result<ProverPulseResult, DataError> {
        self.prover_pulse_calls.fetch_add(1, Ordering::SeqCst);
        if *self.fail_prover_pulse_db.lock().unwrap() {
            return Err(DataError::Unavailable("pg unavailable".into()));
        }
        let mut sessions = self.active_prover_sessions.lock().unwrap();
        if !sessions.contains(session_hash) {
            return Err(DataError::NotFound("Prover session expired".into()));
        }
        if disconnect {
            sessions.remove(session_hash);
        }
        Ok(ProverPulseResult {
            agent_id: "ada:prover-1".into(),
            broadcasts: None,
            stop: disconnect,
            enabled: true,
            node_id: None,
        })
    }
    async fn provision_device_member(
        &self,
        _: i64,
        _: &str,
        _: &[String],
        _: bool,
        _: f64,
    ) -> Result<Option<(String, Vec<String>)>, DataError> {
        unimplemented!()
    }
    async fn create_device_tokens(
        &self,
        _: i64,
        _: &[String],
        _: &[InsertPatParams],
        _: i64,
    ) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn create_member_token(
        &self,
        _: &InsertPatParams,
        _: i64,
    ) -> Result<MemberPatRecord, DataError> {
        unimplemented!()
    }
    async fn list_member_tokens_for_member(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Vec<MemberPatRecord>, DataError> {
        unimplemented!()
    }
    async fn revoke_own_member_token(
        &self,
        _: &str,
        _: &str,
        _: f64,
    ) -> Result<MemberPatRecord, DataError> {
        unimplemented!()
    }
    async fn list_member_tokens(&self, _: f64) -> Result<Vec<AdminMemberTokenRecord>, DataError> {
        unimplemented!()
    }
    async fn revoke_member_token(
        &self,
        _: &str,
        _: f64,
    ) -> Result<AdminMemberTokenRecord, DataError> {
        unimplemented!()
    }
    async fn get_member_token(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Option<AdminMemberTokenRecord>, DataError> {
        unimplemented!()
    }
    async fn set_member_token_trusted(
        &self,
        _: &str,
        _: bool,
        _: f64,
    ) -> Result<AdminMemberTokenRecord, DataError> {
        unimplemented!()
    }
    async fn manage_github(&self, action: GitHubManagement, _: f64) -> Result<Value, DataError> {
        *self.last_action.lock().unwrap() = Some(action);
        Ok(json!({"members": [], "requests": [], "audit": [], "legacy": [], "deadline": null}))
    }
    async fn github_activity(&self, _: &str, _: f64) -> Result<(Value, Vec<Value>), DataError> {
        Ok((empty_github_work(), vec![]))
    }
    async fn create_github_flow(&self, _: &str, _: &str, _: f64, _: f64) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn consume_github_flow(&self, _: &str, _: f64) -> Result<Option<String>, DataError> {
        unimplemented!()
    }
    async fn create_github_device_flow(
        &self,
        _: &str,
        _: &PendingDeviceFlowRecord,
        _: f64,
    ) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn take_github_device_flow(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Option<PendingDeviceFlowRecord>, DataError> {
        unimplemented!()
    }
    async fn restore_github_device_flow(
        &self,
        _: &str,
        _: &PendingDeviceFlowRecord,
    ) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn create_github_session(
        &self,
        _: &str,
        _: i64,
        _: &str,
        _: &[String],
        _: bool,
        _: f64,
        _: f64,
    ) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn delete_github_session(&self, _: &str) -> Result<bool, DataError> {
        unimplemented!()
    }
    async fn publish_global_notice(
        &self,
        _: &PublishNoticeDbParams,
    ) -> Result<SiteNoticeRecord, DataError> {
        unimplemented!()
    }
    async fn revoke_global_notice(&self, _: i64, _: &str, _: f64) -> Result<i64, DataError> {
        unimplemented!()
    }
}
