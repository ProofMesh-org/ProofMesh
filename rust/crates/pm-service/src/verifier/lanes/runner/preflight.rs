//! Admission checks for explicit automatic Runner work. Only the existing
//! reconciler can enqueue a request or record a verification outcome.

use super::{content_param, frozen_runner, DomainError, Value};
use crate::verifier::ExternalVerifierConfig;
use pm_data::ProjectRunnerPreflight;

/// Only routing metadata is needed while the project transaction is open.
#[derive(Debug)]
pub struct RunnerRoutes {
    background_tasks: bool,
    primary: Option<String>,
    scoped: Vec<(String, String)>,
}

impl RunnerRoutes {
    pub fn from_config(
        background_tasks: bool,
        primary: Option<&ExternalVerifierConfig>,
        scoped: &[(String, ExternalVerifierConfig)],
    ) -> Self {
        let capability =
            |config: &ExternalVerifierConfig| config.trusted.as_ref().map(|t| t.capability.clone());
        Self {
            background_tasks,
            primary: primary.and_then(capability),
            scoped: scoped
                .iter()
                .filter_map(|(project, config)| {
                    capability(config).map(|cap| (project.clone(), cap))
                })
                .collect(),
        }
    }

    fn check_route<'a>(
        &self,
        project: &str,
        capabilities: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), DomainError> {
        let mut runner_caps = capabilities
            .into_iter()
            .filter(|cap| !cap.is_empty() && !cap.starts_with("lean4:"))
            .peekable();
        if runner_caps.peek().is_none() {
            return Err(DomainError::Conflict(
                "runner_auto_capability_missing".into(),
            ));
        }
        if !self.background_tasks {
            return Err(DomainError::Conflict(
                "runner_background_tasks_disabled".into(),
            ));
        }
        if runner_caps.any(|cap| {
            self.primary.as_deref() == Some(cap)
                || self.scoped.iter().any(|(p, c)| p == project && c == cap)
        }) {
            return Ok(());
        }
        Err(DomainError::Conflict("runner_route_missing".into()))
    }
}

impl ProjectRunnerPreflight for RunnerRoutes {
    fn check_work(
        &self,
        project: &str,
        spec: &Value,
        delivery_kinds: &Value,
    ) -> Result<(), DomainError> {
        frozen_runner(spec)?.ok_or_else(|| DomainError::BadRequest("runner_v1_required".into()))?;
        // A work kind does not determine the future delivery kind. Require at
        // least one routable primary here and the exact primary at submission.
        let capabilities = delivery_kinds
            .as_object()
            .into_iter()
            .flat_map(|kinds| kinds.values())
            .filter_map(|kind| kind.get("auto_verify_capability")?.as_str());
        self.check_route(project, capabilities)
    }

    fn check_delivery(
        &self,
        project: &str,
        spec: &Value,
        capability: Option<&str>,
        content: &str,
    ) -> Result<(), DomainError> {
        let runner = frozen_runner(spec)?
            .ok_or_else(|| DomainError::BadRequest("runner_v1_required".into()))?;
        self.check_route(project, capability)?;
        if let Some(key) = runner.content_param_key {
            if content_param(content, key)?.is_none() {
                return Err(DomainError::BadRequest(format!(
                    "runner_content_param_missing.{key}"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CAP: &str = "sample:holdout-check";

    fn spec() -> Value {
        json!({
            "runner_verification": "automatic",
            "runner_v1": {
                "runner_kind": "lab_probe",
                "timeout_secs": 30,
                "resource_limits": {"max_memory_mb": 256, "max_cpus": 1, "max_output_bytes": 65536},
                "params": {"split": "example"},
                "content_param_key": "candidate"
            }
        })
    }

    #[test]
    fn requires_an_active_project_or_global_route_for_the_selected_primary() {
        let mut routes = RunnerRoutes {
            background_tasks: true,
            primary: Some("lean4:l1".into()),
            scoped: vec![("alpha".into(), CAP.into())],
        };
        let kinds = json!({
            "first": {"auto_verify_capability": "sample:other", "capabilities": [CAP]},
            "second": {"auto_verify_capability": CAP}
        });
        routes.check_work("alpha", &spec(), &kinds).unwrap();
        assert!(matches!(routes.check_work("beta", &spec(), &kinds),
            Err(DomainError::Conflict(code)) if code == "runner_route_missing"));
        assert!(
            matches!(routes.check_delivery("alpha", &spec(), Some("sample:other"), "{}"),
            Err(DomainError::Conflict(code)) if code == "runner_route_missing")
        );
        assert!(
            matches!(routes.check_work("alpha", &spec(), &json!({"first":{"capabilities":[CAP]}})),
            Err(DomainError::Conflict(code)) if code == "runner_auto_capability_missing")
        );
        for cap in [None, Some("lean4:l1")] {
            assert!(matches!(routes.check_delivery("alpha", &spec(), cap, "{}"),
                Err(DomainError::Conflict(code)) if code == "runner_auto_capability_missing"));
        }
        routes.primary = Some(CAP.into());
        routes.check_work("beta", &spec(), &kinds).unwrap();
        routes.background_tasks = false;
        assert!(matches!(routes.check_work("alpha", &spec(), &kinds),
            Err(DomainError::Conflict(code)) if code == "runner_background_tasks_disabled"));
    }

    #[test]
    fn requires_valid_frozen_settings_and_only_the_declared_content_key() {
        let routes = RunnerRoutes {
            background_tasks: true,
            primary: Some(CAP.into()),
            scoped: vec![],
        };
        let kinds = json!({"report": {"auto_verify_capability": CAP}});
        assert!(matches!(routes.check_work("alpha", &json!({}), &kinds),
            Err(DomainError::BadRequest(code)) if code == "runner_v1_required"));
        let mut spec = spec();
        for content in [
            "{}",
            r#"{"candidate":null}"#,
            r#"{"candidate_path":"other.json"}"#,
        ] {
            assert!(
                matches!(routes.check_delivery("alpha", &spec, Some(CAP), content),
                Err(DomainError::BadRequest(code)) if code == "runner_content_param_missing.candidate")
            );
        }
        assert!(routes
            .check_delivery("alpha", &spec, Some(CAP), "[]")
            .is_err());
        routes
            .check_delivery("alpha", &spec, Some(CAP), r#"{"candidate":{"n":2}}"#)
            .unwrap();
        spec["runner_v1"]["params"]["candidate"] = json!(1);
        assert!(matches!(routes.check_work("alpha", &spec, &kinds),
            Err(DomainError::BadRequest(code)) if code.contains("must not overlap")));
        spec["runner_v1"]["params"] = json!({"candidate_path":"fixtures/sample.json"});
        spec["runner_v1"]
            .as_object_mut()
            .unwrap()
            .remove("content_param_key");
        routes
            .check_delivery("alpha", &spec, Some(CAP), "excerpt")
            .unwrap();
    }
}
