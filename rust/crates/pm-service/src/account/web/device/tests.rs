use super::{DeviceGrant, Exchange};
use crate::account::sha256_hex;
use crate::account::web::{GitHubApiError, GitHubProfile, GitHubWebApi, GitHubWebService};
use async_trait::async_trait;
use pm_data::{AccountAdminRepository, DataError};
use pm_domain::*;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct MemDeviceRepo {
    flows: Arc<Mutex<HashMap<String, PendingDeviceFlowRecord>>>,
    issued_batches: Arc<Mutex<Vec<Vec<InsertPatParams>>>>,
}

#[async_trait]
impl AccountAdminRepository for MemDeviceRepo {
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
        _: &str,
        _: &str,
        _: i32,
        _: &str,
        _: &str,
        _: f64,
    ) -> Result<String, DataError> {
        unimplemented!()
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
    async fn prover_pulse(&self, _: &str, _: bool, _: f64) -> Result<ProverPulseResult, DataError> {
        unimplemented!()
    }
    async fn provision_device_member(
        &self,
        _: i64,
        login: &str,
        _: &[String],
        _: bool,
        _: f64,
    ) -> Result<Option<(String, Vec<String>)>, DataError> {
        Ok(Some((
            login.to_string(),
            vec!["prover".into(), "draft_verifier".into()],
        )))
    }
    async fn create_device_tokens(
        &self,
        _: i64,
        _: &[String],
        tokens: &[InsertPatParams],
        _: i64,
    ) -> Result<(), DataError> {
        self.issued_batches.lock().unwrap().push(tokens.to_vec());
        Ok(())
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
    async fn manage_github(&self, _: GitHubManagement, _: f64) -> Result<Value, DataError> {
        unimplemented!()
    }
    async fn github_activity(&self, _: &str, _: f64) -> Result<(Value, Vec<Value>), DataError> {
        unimplemented!()
    }
    async fn create_github_flow(&self, _: &str, _: &str, _: f64, _: f64) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn consume_github_flow(&self, _: &str, _: f64) -> Result<Option<String>, DataError> {
        unimplemented!()
    }
    async fn create_github_device_flow(
        &self,
        handle_hash: &str,
        record: &PendingDeviceFlowRecord,
        now: f64,
    ) -> Result<(), DataError> {
        let mut flows = self.flows.lock().unwrap();
        flows.retain(|_, r| r.expires_at > now);
        if flows.len() >= 1024 {
            return Err(DataError::Unavailable("too many pending devices".into()));
        }
        flows.insert(handle_hash.to_owned(), record.clone());
        Ok(())
    }
    async fn take_github_device_flow(
        &self,
        handle_hash: &str,
        now: f64,
    ) -> Result<Option<PendingDeviceFlowRecord>, DataError> {
        let mut flows = self.flows.lock().unwrap();
        Ok(flows
            .remove(handle_hash)
            .filter(|record| record.expires_at > now))
    }
    async fn restore_github_device_flow(
        &self,
        handle_hash: &str,
        record: &PendingDeviceFlowRecord,
    ) -> Result<(), DataError> {
        self.flows
            .lock()
            .unwrap()
            .insert(handle_hash.to_owned(), record.clone());
        Ok(())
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

struct ScriptedDeviceApi {
    exchanges: Mutex<VecDeque<Result<Exchange, GitHubApiError>>>,
}

#[async_trait]
impl GitHubWebApi for ScriptedDeviceApi {
    async fn device_code(&self) -> Result<DeviceGrant, GitHubApiError> {
        Ok(DeviceGrant {
            device_code: "gh-upstream-code".into(),
            user_code: "ABCD-1234".into(),
            expires_in: 600,
            interval: 5,
        })
    }
    async fn exchange_device(&self, code: &str) -> Result<Exchange, GitHubApiError> {
        assert_eq!(code, "gh-upstream-code");
        self.exchanges
            .lock()
            .unwrap()
            .pop_front()
            .expect("scripted exchange")
    }
    async fn identify(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<GitHubProfile, GitHubApiError> {
        unimplemented!()
    }
}

fn make_service(
    repo: MemDeviceRepo,
    api: Arc<dyn GitHubWebApi>,
) -> GitHubWebService<MemDeviceRepo> {
    GitHubWebService::new(
        repo,
        api,
        "client-id",
        "client-secret",
        "https://proofmesh.goldbach.tech",
    )
    .unwrap()
}

#[tokio::test]
async fn device_flow_survives_replica_switch_transient_errors_and_prevents_replay() {
    let repo = MemDeviceRepo::default();
    let api = Arc::new(ScriptedDeviceApi {
        exchanges: Mutex::new(VecDeque::from([
            Ok(Exchange::Pending),
            Err(GitHubApiError::Unavailable),
            Ok(Exchange::Approved(GitHubProfile {
                id: 42,
                login: "octo".into(),
            })),
            Ok(Exchange::Denied),
        ])),
    });

    let replica_a = make_service(repo.clone(), api.clone());
    let replica_b = make_service(repo.clone(), api.clone());

    // Start on replica A -> stored hashed in shared repo, never raw handle.
    let started = replica_a
        .begin_device(vec!["prover".into()], 1000.0)
        .await
        .unwrap();
    let handle = started["device_code"].as_str().unwrap().to_string();
    assert!(repo
        .flows
        .lock()
        .unwrap()
        .contains_key(&sha256_hex(&handle)));
    assert!(!repo.flows.lock().unwrap().contains_key(&handle));

    // Poll too early on replica B -> slow_down + poll_interval bumped to 10s.
    let early = replica_b.poll_device(handle.clone(), 1002.0).await.unwrap();
    assert_eq!(early["status"], "slow_down");
    assert_eq!(
        repo.flows.lock().unwrap()[&sha256_hex(&handle)].poll_interval,
        10
    );

    // Poll on replica B -> authorization_pending restores row.
    let pending = replica_b.poll_device(handle.clone(), 1015.0).await.unwrap();
    assert_eq!(pending["status"], "authorization_pending");

    // Transient GitHub API error restores row so subsequent poll succeeds.
    assert!(matches!(
        replica_b.poll_device(handle.clone(), 1030.0).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    assert!(repo
        .flows
        .lock()
        .unwrap()
        .contains_key(&sha256_hex(&handle)));

    // Approved consumes row atomically and mints PAT; replay fails with 400.
    let approved = replica_a.poll_device(handle.clone(), 1045.0).await.unwrap();
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["member_id"], "octo");
    assert!(!repo
        .flows
        .lock()
        .unwrap()
        .contains_key(&sha256_hex(&handle)));
    assert!(matches!(
        replica_b.poll_device(handle, 1050.0).await,
        Err(DomainError::BadRequest(_))
    ));

    // Denied consumes row without restoring -> replay returns 400.
    let started2 = replica_a
        .begin_device(vec!["prover".into()], 2000.0)
        .await
        .unwrap();
    let handle2 = started2["device_code"].as_str().unwrap().to_string();
    assert!(matches!(
        replica_b.poll_device(handle2.clone(), 2010.0).await,
        Err(DomainError::Forbidden(_))
    ));
    assert!(matches!(
        replica_b.poll_device(handle2, 2020.0).await,
        Err(DomainError::BadRequest(_))
    ));
}
