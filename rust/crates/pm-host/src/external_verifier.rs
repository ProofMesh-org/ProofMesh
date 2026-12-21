//! Bridge to pm-verifier-server. The secret-bearing Host never executes Lean.
//! Worker executable paths and baseline come exclusively from operator config.
use pm_data::PgRepositories;
use pm_domain::{
    verifier::{self, Settlement},
    ExternalProof,
};
use reqwest::{Client, Url};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, io::Write, path::PathBuf, time::Duration};
use tokio::sync::watch;

type Result<T> = std::result::Result<T, &'static str>;

pub struct Bridge {
    client: Client,
    base: String,
    submit: String,
    key: String,
    worker: String,
    pub environment: String,
    plans: PathBuf,
    template: Value,
}

impl Bridge {
    pub fn configured() -> Result<Option<Self>> {
        match std::env::var("PROOFMESH_EXTERNAL_VERIFIER").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("0") => return Ok(None),
            Ok("1") => {}
            _ => return Err("PROOFMESH_EXTERNAL_VERIFIER must be 0 or 1"),
        }
        let env =
            |name| std::env::var(name).map_err(|_| "incomplete external verifier configuration");
        let url = Url::parse(&env("PM_VERIFY_URL")?).map_err(|_| "invalid PM_VERIFY_URL")?;
        let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]"));
        if !(url.scheme() == "https" || (local && url.scheme() == "http"))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("expected HTTPS or loopback HTTP verifier origin");
        }
        let submit = env("PM_VERIFY_SUBMIT_TOKEN")?;
        let key = env("PM_VERIFY_RECEIPT_KEY")?;
        let worker = env("PM_VERIFY_WORKER_ID")?;
        verifier::validate_credentials(&submit, &key, &worker)?;
        let environment = env("PM_VERIFY_ENVIRONMENT")?;
        if !verifier::id(&environment) {
            return Err("invalid PM_VERIFY_ENVIRONMENT");
        }
        let plans = PathBuf::from(env("PM_VERIFY_PLANS")?);
        if !plans.is_absolute() || !plans.is_dir() || plans.is_symlink() {
            return Err("expected private absolute PM_VERIFY_PLANS directory");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if fs::metadata(&plans)
                .map_err(|_| "cannot stat plans")?
                .permissions()
                .mode()
                & 0o027
                != 0
            {
                return Err("PM_VERIFY_PLANS requires a private directory (0700 or 2750)");
            }
        }
        // Check inside the running service's mount namespace (ProtectSystem=strict).
        tempfile::NamedTempFile::new_in(&plans).map_err(|_| "PM_VERIFY_PLANS is not writable")?;
        let template: Value = serde_json::from_slice(
            &fs::read(env("PM_VERIFY_LEAN_TEMPLATE")?)
                .map_err(|_| "cannot read Lean plan template")?,
        )
        .map_err(|_| "invalid Lean plan template")?;
        if !template.as_object().is_some_and(|m| {
            m.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "lean"
                        | "lake"
                        | "directory"
                        | "revision"
                        | "toolchain"
                        | "manifest_sha256"
                        | "timeout_secs"
                )
            })
        }) || ![
            "lean",
            "directory",
            "revision",
            "toolchain",
            "manifest_sha256",
        ]
        .iter()
        .all(|k| template[k].as_str().is_some_and(|s| !s.is_empty()))
        {
            return Err("invalid Lean plan template fields");
        }
        for name in ["lean", "directory", "lake"] {
            if let Some(field) = template.get(name) {
                let path = std::path::Path::new(field.as_str().ok_or("invalid worker path")?);
                if !path.is_absolute()
                    || path
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                {
                    return Err("expected absolute worker paths without ..");
                }
            }
        }
        if template
            .get("timeout_secs")
            .is_some_and(|t| !matches!(t.as_u64(), Some(1..=600)))
        {
            return Err("invalid Lean timeout");
        }
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| "cannot initialize verifier client")?;
        Ok(Some(Self {
            client,
            base: url.origin().ascii_serialization(),
            submit,
            key,
            worker,
            environment,
            plans,
            template,
        }))
    }

    async fn post(&self, op: &str, body: &Value) -> Result<Option<Value>> {
        let mut reply = self
            .client
            .post(format!("{}/v1/{op}", self.base))
            .bearer_auth(&self.submit)
            .json(body)
            .send()
            .await
            .map_err(|_| "verifier unreachable")?;
        if op == "status" && reply.status() == 404 {
            return Ok(None);
        }
        if !reply.status().is_success() {
            return Err("verifier refused request");
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = reply.chunk().await.map_err(|_| "read verifier response")? {
            if bytes.len() + chunk.len() > 262144 {
                return Err("oversized verifier response");
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| "invalid verifier response")
    }

    fn publish(
        &self,
        proof: &ExternalProof,
        request: &Value,
        path: &std::path::Path,
    ) -> Result<()> {
        let mut plan = self.template.clone();
        plan["request"] = request.clone();
        plan["source"] = json!(proof.source);
        plan["signatures"] = json!([proof.signature]);
        plan["allowed_imports"] = json!(proof.commit.imports);
        let bytes = serde_json::to_vec(&plan).map_err(|_| "encode Lean plan")?;
        if bytes.len() > 2 * 1024 * 1024 {
            return Err("Lean plan exceeds worker limit");
        }
        let mut file =
            tempfile::NamedTempFile::new_in(&self.plans).map_err(|_| "create Lean plan")?;
        file.write_all(&bytes).map_err(|_| "write Lean plan")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // A setgid directory shares read access with the dedicated Worker group.
            if fs::metadata(&self.plans)
                .map_err(|_| "stat plans")?
                .permissions()
                .mode()
                & 0o2000
                != 0
            {
                file.as_file()
                    .set_permissions(fs::Permissions::from_mode(0o640))
                    .map_err(|_| "grant worker plan access")?;
            }
        }
        file.as_file().sync_all().map_err(|_| "sync Lean plan")?;
        file.persist(path).map_err(|_| "publish Lean plan")?;
        Ok(())
    }

    async fn poll(
        &self,
        proof: &ExternalProof,
        path: &std::path::Path,
    ) -> Result<Option<Settlement>> {
        let job = &proof.job;
        if proof.environment != self.environment {
            return Err("verification environment changed");
        }
        let request = proof.request();
        let status = self
            .post("status", &json!({"request_id":job.job_id}))
            .await?;
        let Some(view) = status else {
            self.publish(proof, &request, path)?;
            self.post("enqueue", &request).await?;
            return Ok(None);
        };
        let outcome = Settlement::from_status(&view, request, self.key.as_bytes(), &self.worker)?;
        if outcome.is_none() && !path.exists() {
            self.publish(proof, &proof.request(), path)?;
        }
        Ok(outcome)
    }

    async fn step(&self, repo: &PgRepositories, proof: ExternalProof, active: bool) -> Result<()> {
        let name = hex::encode(Sha256::digest(proof.job.job_id.as_bytes()));
        let path = self.plans.join(format!("{name}.json"));
        let now = pm_router::now_seconds();
        let result = if !active {
            Settlement::LeaseLost
        } else if now - proof.commit.now >= 1800.0 {
            Settlement::TimedOut
        } else {
            let Some(result) = self.poll(&proof, &path).await? else {
                return Ok(());
            };
            result
        };
        repo.settle_external_proof(&proof, result)
            .await
            .map_err(|_| "cannot settle proof")?;
        if let Err(err) = fs::remove_file(path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("cannot retire completed Lean plan")
            }
        }
        Ok(())
    }

    pub async fn run(self, repo: PgRepositories, mut stop: watch::Receiver<bool>) {
        let mut after = 0;
        loop {
            tokio::select! {
                _ = stop.changed() => return,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            let Ok(batch) = repo.pending_proofs(after).await else {
                tracing::warn!("cannot read pending proofs");
                continue;
            };
            let more = batch.len() == 16;
            for (seq, proof, active) in batch {
                after = seq;
                tokio::select! {
                    _ = stop.changed() => return,
                    status = self.step(&repo, proof, active) => {
                        if let Err(reason) = status {
                            tracing::warn!(reason, "proof delivery deferred");
                        }
                    }
                }
            }
            if !more {
                after = 0;
            }
        }
    }
}
