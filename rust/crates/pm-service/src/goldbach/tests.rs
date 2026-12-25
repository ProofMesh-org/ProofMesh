use super::*;
use pm_data::{GoldbachCandidate, GoldbachCreditRow, GoldbachTaskSnapshot};
use std::sync::{Arc, Mutex};

fn valid_job() -> Value {
    json!({
        "task": "L-1-2",
        "account": "goldbach-bot",
        "state": "submitted",
        "version": 3,
        "submission_id": "sub_1",
        "published_sha": "",
        "diagnostic": "",
    })
}

#[derive(Clone, Default)]
struct MemGoldbachRepo {
    settings: Arc<Mutex<BTreeMap<String, RuntimeSettingRecord>>>,
    fail_cas_once: Arc<Mutex<bool>>,
}

#[async_trait]
impl GoldbachReadRepository for MemGoldbachRepo {
    async fn goldbach_candidates(&self) -> Result<Vec<GoldbachCandidate>, DataError> {
        Ok(Vec::new())
    }
    async fn goldbach_task_snapshot(
        &self,
        _task_id: &str,
    ) -> Result<Option<GoldbachTaskSnapshot>, DataError> {
        Ok(None)
    }
}

#[async_trait]
impl GoldbachEvidenceRepository for MemGoldbachRepo {
    async fn goldbach_certificate_row(
        &self,
        _task_id: &str,
    ) -> Result<Option<GoldbachCertificateRow>, DataError> {
        Ok(None)
    }
    async fn goldbach_certificate_artifact(
        &self,
        _row: &GoldbachCertificateRow,
    ) -> Result<Option<Vec<u8>>, DataError> {
        Ok(None)
    }
    async fn goldbach_module_manifest(
        &self,
        _module_name: &str,
        _version_sha256: &str,
    ) -> Result<Option<GoldbachModuleManifest>, DataError> {
        Ok(None)
    }
    async fn goldbach_task_exists(&self, _task_id: &str) -> Result<bool, DataError> {
        Ok(false)
    }
    async fn goldbach_credit_rows(&self, _task_id: &str) -> Result<Vec<GoldbachCreditRow>, DataError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl RuntimeSettingsRepository for MemGoldbachRepo {
    async fn read_runtime_setting(
        &self,
        name: &str,
    ) -> Result<Option<RuntimeSettingRecord>, DataError> {
        Ok(self.settings.lock().unwrap().get(name).cloned())
    }

    async fn read_runtime_settings(
        &self,
        names: &[&str],
    ) -> Result<BTreeMap<String, RuntimeSettingRecord>, DataError> {
        let guard = self.settings.lock().unwrap();
        Ok(names
            .iter()
            .filter_map(|n| guard.get(*n).cloned().map(|v| ((*n).to_string(), v)))
            .collect())
    }

    async fn save_runtime_setting_cas(
        &self,
        name: &str,
        expected_version: i64,
        value_json: &str,
    ) -> Result<RuntimeSettingRecord, DataError> {
        if std::mem::take(&mut *self.fail_cas_once.lock().unwrap()) {
            return Err(DataError::Conflict("simulated concurrent write".into()));
        }
        let mut guard = self.settings.lock().unwrap();
        let current_ver = guard.get(name).map_or(0, |r| r.version);
        if current_ver != expected_version {
            return Err(DataError::Conflict("version mismatch".into()));
        }
        let rec = RuntimeSettingRecord {
            name: name.to_string(),
            value_json: value_json.to_string(),
            version: expected_version + 1,
        };
        guard.insert(name.to_string(), rec.clone());
        Ok(rec)
    }
}

#[test]
fn report_accepts_minimal_payload() {
    let body = json!({"jobs": [valid_job()]});
    let normalized = validate_gateway_report(&body).expect("valid report");
    assert_eq!(
        normalized["jobs"].as_array().map_or(0, |jobs| jobs.len()),
        1
    );
    assert!(normalized["at"].as_f64().unwrap_or_default() > 0.0);
}

#[test]
fn report_rejects_unknown_top_level_keys() {
    let body = json!({"jobs": [], "extra": 1});
    assert!(matches!(
        validate_gateway_report(&body),
        Err(DomainError::BadRequest(_))
    ));
}

#[test]
fn report_rejects_job_over_limit() {
    let jobs: Vec<Value> = (0..101).map(|_| valid_job()).collect();
    assert!(matches!(
        validate_gateway_report(&json!({"jobs": jobs})),
        Err(DomainError::BadRequest(_))
    ));
}

#[test]
fn report_rejects_bad_state_and_login() {
    let mut job = valid_job();
    job["state"] = json!("bogus");
    assert!(validate_gateway_report(&json!({"jobs": [job]})).is_err());
    let mut job = valid_job();
    job["account"] = json!("-bad");
    assert!(validate_gateway_report(&json!({"jobs": [job]})).is_err());
}

#[test]
fn report_rejects_extra_job_keys() {
    let mut job = valid_job();
    job["extra"] = json!(1);
    assert!(validate_gateway_report(&json!({"jobs": [job]})).is_err());
}

#[test]
fn report_rejects_float_version() {
    let mut job = valid_job();
    job["version"] = json!(3.0);
    assert!(validate_gateway_report(&json!({"jobs": [job]})).is_err());
}

#[test]
fn summary_blocks_enforce_bounds() {
    let ok = json!({
        "jobs": [],
        "outbox": {"k1": 1, "k2": "text", "k3": true, "k4": {"n": 2}},
    });
    assert!(validate_gateway_report(&ok).is_ok());
    let too_many: BTreeMap<String, Value> = (0..33)
        .map(|index| (format!("k{index}"), json!(1)))
        .collect();
    assert!(matches!(
        validate_gateway_report(&json!({"jobs": [], "outbox": too_many})),
        Err(DomainError::BadRequest(_))
    ));
    // Nested values are strictly numeric: bools are rejected.
    let nested = json!({"jobs": [], "outbox": {"k": {"n": true}}});
    assert!(validate_gateway_report(&nested).is_err());
}

#[test]
fn github_login_shape() {
    assert!(is_github_login("a"));
    assert!(is_github_login("Goldbach-Bot"));
    assert!(!is_github_login(""));
    assert!(!is_github_login("-abc"));
    assert!(!is_github_login("abc-"));
    assert!(!is_github_login(&"a".repeat(40)));
}

#[test]
fn primary_picks_largest_count_then_name() {
    let mut counts: BTreeMap<&str, i64> = BTreeMap::new();
    counts.insert("zeta", 3);
    counts.insert("alpha", 3);
    counts.insert("beta", 1);
    assert_eq!(primary_of(&counts), "alpha");
    let empty: BTreeMap<&str, i64> = BTreeMap::new();
    assert_eq!(primary_of(&empty), "unknown");
}

#[test]
fn module_ref_shape() {
    let sha = "a".repeat(64);
    assert_eq!(
        split_module_ref(&format!("Mod@{sha}")),
        Some(("Mod", sha.as_str()))
    );
    assert_eq!(split_module_ref("Mod"), None);
    assert_eq!(split_module_ref(&format!("Mod@{}", "A".repeat(64))), None);
}

#[test]
fn setting_text_prefers_individual_row_and_falls_back_to_admin_blob() {
    let mut map = BTreeMap::new();
    assert_eq!(setting_text(&map, SETTING_ACCOUNT, ""), "");
    assert_eq!(setting_text(&map, SETTING_MODE, "disabled"), "disabled");

    map.insert(
        SETTING_ADMIN.to_string(),
        RuntimeSettingRecord {
            name: SETTING_ADMIN.to_string(),
            value_json: json!({
                "goldbach_account": "legacy-acct",
                "goldbach_claim_mode": "before_submit",
                "goldbach_submit_format": 123,
            })
            .to_string(),
            version: 1,
        },
    );
    assert_eq!(setting_text(&map, SETTING_ACCOUNT, ""), "legacy-acct");
    assert_eq!(
        setting_text(&map, SETTING_MODE, "disabled"),
        "before_submit"
    );
    assert_eq!(setting_text(&map, SETTING_FORMAT, "source"), "source");

    map.insert(
        SETTING_ACCOUNT.to_string(),
        RuntimeSettingRecord {
            name: SETTING_ACCOUNT.to_string(),
            value_json: json!("explicit-acct").to_string(),
            version: 2,
        },
    );
    assert_eq!(setting_text(&map, SETTING_ACCOUNT, ""), "explicit-acct");
    assert_eq!(
        setting_text(&map, SETTING_MODE, "disabled"),
        "before_submit"
    );
}

#[tokio::test]
async fn gateway_report_persists_in_runtime_settings_across_replicas_and_retries_cas() {
    let shared = MemGoldbachRepo::default();
    *shared.fail_cas_once.lock().unwrap() = true;

    let replica_a = GoldbachGatewayService::new(shared.clone(), shared.clone(), false);
    let replica_b = GoldbachGatewayService::new(shared.clone(), shared.clone(), false);

    assert!(replica_b.latest_gateway_report().is_none());
    assert!(replica_b.load_latest_gateway_report().await.is_none());

    // First write retries past a transient CAS conflict and persists into runtime_settings.
    let res = replica_a
        .goldbach_report(json!({"jobs": [valid_job()], "outbox": {"queued": 2}}))
        .await
        .expect("gateway report succeeds after CAS retry");
    assert_eq!(res["ok"], true);
    assert!(shared
        .settings
        .lock()
        .unwrap()
        .contains_key(SETTING_GATEWAY_REPORT));
    assert!(replica_a.latest_gateway_report().is_some());

    // Cold-started sibling replica loads persisted report and warms its local cache.
    let loaded = replica_b
        .load_latest_gateway_report()
        .await
        .expect("replica B observes persisted report");
    assert_eq!(loaded["jobs"][0]["task"], "L-1-2");
    assert_eq!(loaded["outbox"]["queued"], 2);
    assert_eq!(replica_b.latest_gateway_report(), Some(loaded));
}
