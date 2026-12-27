//! PostgreSQL-backed GitHub Device Flow (`C-021`, migration 0034). GitHub's
//! upstream device code never leaves the Host; the CLI receives a random handle
//! whose SHA-256 digest keys `github_device_flows` across restarts and replicas.
use super::*;
use crate::account::{
    caller_allows_role, sha256_hex, PatTokenService, SecretGenerator, SystemSecretGenerator,
};
use pm_domain::{CreatePatInput, PendingDeviceFlowRecord, PAT_MAX_ACTIVE_PER_MEMBER};
use serde_json::json;
use std::collections::BTreeSet;

pub struct DeviceGrant {
    pub device_code: String,
    pub user_code: String,
    pub expires_in: u64,
    pub interval: u64,
}

pub enum Exchange {
    Pending,
    SlowDown,
    Approved(GitHubProfile),
    Denied,
}

impl GitHubOAuthClient {
    async fn device_form(
        &self,
        url: &str,
        fields: &[(&str, &str)],
    ) -> Result<Value, GitHubApiError> {
        let response = self
            .http
            .post(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, "ProofMesh")
            .form(fields)
            .send()
            .await
            .map_err(|_| GitHubApiError::Unavailable)?;
        Self::read_json(response).await
    }

    pub(super) async fn request_device_code(&self) -> Result<DeviceGrant, GitHubApiError> {
        let value = self
            .device_form(
                "https://github.com/login/device/code",
                &[("client_id", &self.client_id)],
            )
            .await?;
        if value["error"] == "device_flow_disabled" {
            return Err(GitHubApiError::DeviceFlowDisabled);
        }
        let code = |key: &str| {
            value[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or(GitHubApiError::Unavailable)
        };
        let seconds = |key: &str| {
            value[key]
                .as_u64()
                .filter(|v| (1..=3600).contains(v))
                .ok_or(GitHubApiError::Unavailable)
        };
        Ok(DeviceGrant {
            device_code: code("device_code")?,
            user_code: code("user_code")?,
            expires_in: seconds("expires_in")?,
            interval: seconds("interval")?,
        })
    }

    pub(super) async fn exchange_device_code(
        &self,
        code: &str,
    ) -> Result<Exchange, GitHubApiError> {
        let value = self
            .device_form(
                "https://github.com/login/oauth/access_token",
                &[
                    ("client_id", &self.client_id),
                    ("device_code", code),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ],
            )
            .await?;
        match value["error"].as_str() {
            Some("authorization_pending") => Ok(Exchange::Pending),
            Some("slow_down") => Ok(Exchange::SlowDown),
            Some(_) => Ok(Exchange::Denied),
            None => {
                let token = value["access_token"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or(GitHubApiError::Unavailable)?;
                Ok(Exchange::Approved(self.profile(token).await?))
            }
        }
    }
}

fn unavailable(error: GitHubApiError) -> DomainError {
    DomainError::ServiceUnavailable(error.to_string())
}

impl<R: AccountAdminRepository> GitHubWebService<R> {
    pub(super) async fn begin_device(
        &self,
        roles: Vec<String>,
        now: f64,
    ) -> Result<Value, DomainError> {
        if roles.is_empty()
            || roles.len() > 3
            || roles.iter().collect::<BTreeSet<_>>().len() != roles.len()
            || roles.iter().any(|r| {
                !matches!(
                    r.as_str(),
                    "prover" | "planner" | "draft_verifier" | "trusted_verifier"
                )
            })
            || roles.iter().filter(|r| r.ends_with("_verifier")).count() > 1
        {
            return Err(DomainError::BadRequest(
                "invalid device roles; update the installer from /join".into(),
            ));
        }
        let handle = SystemSecretGenerator.token_urlsafe(32)?;
        let grant = self.api.device_code().await.map_err(unavailable)?;
        let handle_hash = sha256_hex(&handle);
        let record = PendingDeviceFlowRecord {
            device_code: grant.device_code,
            roles,
            expires_at: now + grant.expires_in as f64,
            next_poll_at: now + grant.interval as f64,
            poll_interval: grant.interval,
        };
        self.account
            .repo
            .create_github_device_flow(&handle_hash, &record, now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(
            json!({"device_code":handle,"user_code":grant.user_code,"interval":grant.interval,"expires_in":grant.expires_in}),
        )
    }

    pub(super) async fn poll_device(&self, key: String, now: f64) -> Result<Value, DomainError> {
        // Atomically consume before awaiting GitHub so concurrent or replayed
        // polls across replicas cannot mint PATs twice.
        let handle_hash = sha256_hex(&key);
        let mut entry = self
            .account
            .repo
            .take_github_device_flow(&handle_hash, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::BadRequest("expired or unknown device code".into()))?;
        let exchange = if entry.next_poll_at > now {
            Exchange::SlowDown
        } else {
            match self.api.exchange_device(&entry.device_code).await {
                Ok(exchange) => exchange,
                Err(err) => {
                    // Restore on transient GitHub API blips so a network error
                    // never destroys an in-flight device login.
                    let _ = self
                        .account
                        .repo
                        .restore_github_device_flow(&handle_hash, &entry)
                        .await;
                    return Err(unavailable(err));
                }
            }
        };
        match exchange {
            Exchange::Pending | Exchange::SlowDown => {
                let status = if matches!(exchange, Exchange::SlowDown) {
                    entry.poll_interval += 5;
                    "slow_down"
                } else {
                    "authorization_pending"
                };
                entry.next_poll_at = now + entry.poll_interval as f64;
                self.account
                    .repo
                    .restore_github_device_flow(&handle_hash, &entry)
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(json!({"status":status}))
            }
            Exchange::Denied => Err(DomainError::Forbidden(
                "GitHub authorization denied or expired".into(),
            )),
            Exchange::Approved(profile) => self.issue_device_pats(profile, entry.roles, now).await,
        }
    }

    async fn issue_device_pats(
        &self,
        profile: GitHubProfile,
        roles: Vec<String>,
        now: f64,
    ) -> Result<Value, DomainError> {
        let repo = &self.account.repo;
        let Some((member, grants)) = repo
            .provision_device_member(
                profile.id,
                &profile.login,
                &self.reserved_members,
                self.open_registration,
                now,
            )
            .await
            .map_err(DataError::into_domain)?
        else {
            return Err(DomainError::Forbidden(
                if self.open_registration {
                    "GitHub account is not bound"
                } else {
                    "open registration is disabled"
                }
                .into(),
            ));
        };
        let allowed = grants.iter().cloned().collect();
        let mut issued = serde_json::Map::new();
        let mut batch = Vec::new();
        for role in roles {
            if !caller_allows_role(&allowed, &role) {
                continue;
            }
            let input = CreatePatInput {
                label: format!("ProofMesh CLI · {role}"),
                roles: Some(vec![role.clone()]),
                expires_hours: None,
            };
            let (params, token) = PatTokenService::<R>::prepare_pat(
                &*self.account.secrets,
                &member,
                &allowed,
                input,
                now,
            )?;
            issued.insert(
                role.clone(),
                json!({"role":role,"member_id":member,"token_id":params.token_id,"token":token}),
            );
            batch.push(params);
        }
        if batch.is_empty() {
            return Err(DomainError::Forbidden("no requested role granted".into()));
        }
        repo.create_device_tokens(profile.id, &grants, &batch, PAT_MAX_ACTIVE_PER_MEMBER)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"status":"approved","member_id":member,"issued":issued}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_domain::*;
    use std::collections::{HashMap, VecDeque};
    use std::sync::Mutex;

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
        async fn prover_pulse(
            &self,
            _: &str,
            _: bool,
            _: f64,
        ) -> Result<ProverPulseResult, DataError> {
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
        async fn list_member_tokens(
            &self,
            _: f64,
        ) -> Result<Vec<AdminMemberTokenRecord>, DataError> {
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
        async fn create_github_flow(
            &self,
            _: &str,
            _: &str,
            _: f64,
            _: f64,
        ) -> Result<(), DataError> {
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
}
