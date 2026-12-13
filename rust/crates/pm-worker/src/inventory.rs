//! Protocol 1 heartbeat payloads from a single, caller-supplied inventory snapshot.
//! Use [Heartbeat::for_registration] and [Heartbeat::payload] with the personal
//! [crate::Registration] client. [Heartbeat::pages] also supports the Python
//! Worker's basic, heavy and mock wire formats for independent senders.
//! No discovery, probing, admission or transport runs here.

use crate::{split, Error, PAGE_BYTES};
use pm_domain::{InventoryBatch, MemoryTier, SanitizedHardware, MAX_STAGED_INVENTORY_BYTES};
use pm_executor::guard::MAX_PROOF_BYTES;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write;

/// A completed Lake scan. Supply the scanner's sorted extension lists, with
/// Mathlib reported separately. Keep unmeasured lists absent, even when the
/// other list is present. An empty build list means builds were measured.
#[derive(Clone, Copy, Default)]
pub struct LocalInventory<'a> {
    pub toolchain: Option<&'a str>,
    pub mathlib_rev: Option<&'a str>,
    pub mathlib_available: Option<bool>,
    pub modules: Option<&'a [String]>,
    pub module_builds: Option<&'a [String]>,
}

fn lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn ascii_text(text: &str, max: usize, punctuation: &[u8]) -> bool {
    (1..=max).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || punctuation.contains(&b))
}

fn identifier(text: &str, max: usize, punctuation: &[u8]) -> bool {
    text.bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric())
        && ascii_text(text, max, punctuation)
}

fn valid_module(name: &str) -> bool {
    name.len() <= MAX_PROOF_BYTES
        && name.split('.').all(|part| {
            let mut bytes = part.bytes();
            bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

fn valid_build(reference: &str) -> bool {
    reference
        .split_once('@')
        .is_some_and(|(name, digest)| valid_module(name) && lower_hex(digest, 64))
}

/// Python json.dumps uses ASCII escapes (including UTF-16 surrogate pairs).
/// Only the two metadata strings can contain non-ASCII characters.
fn python_metadata(value: Option<&str>) -> String {
    let mut encoded = String::new();
    for unit in json!(value).to_string().encode_utf16() {
        if unit < 0x7f {
            encoded.push(unit as u8 as char);
        } else {
            write!(encoded, "\\u{unit:04x}").unwrap();
        }
    }
    encoded
}

impl LocalInventory<'_> {
    /// Match verifier_inventory.inventory_environment_id before any mirroring
    /// or paging. The scanner supplies the lists in their original sorted order.
    pub fn environment_id(&self) -> Result<String, Error> {
        for text in [self.toolchain, self.mathlib_rev].into_iter().flatten() {
            if text.chars().count() > 256 || text.chars().any(char::is_control) {
                return Err(Error::InvalidInventory);
            }
        }
        let mut hash = Sha256::new();
        hash.update(format!(
            "[{}, {}",
            python_metadata(self.toolchain),
            python_metadata(self.mathlib_rev)
        ));
        for (items, builds) in [(self.module_builds, true), (self.modules, false)] {
            let Some(items) = items else {
                hash.update(b", null");
                continue;
            };
            hash.update(b", [");
            let valid = if builds { valid_build } else { valid_module };
            for (index, item) in items.iter().enumerate() {
                if !valid(item) {
                    return Err(Error::InvalidInventory);
                }
                // Both grammars are ASCII and need no JSON escaping.
                if index != 0 {
                    hash.update(b", ");
                }
                hash.update(b"\"");
                hash.update(item.as_bytes());
                hash.update(b"\"");
            }
            hash.update(b"]");
        }
        hash.update(b"]");
        Ok(format!("sha256:{:x}", hash.finalize()))
    }

    fn overlay_profile(&self) -> Option<String> {
        let toolchain = self.toolchain?;
        (identifier(toolchain, 128, b"._:/+-")
            && self.mathlib_rev.is_none_or(|rev| lower_hex(rev, 40)))
        .then(|| json!([toolchain, self.mathlib_rev]).to_string())
    }

    fn add_to(&self, caps: &mut Value, copies: usize) -> Result<(), Error> {
        // Reject impossible uploads before allocating up to three copies.
        // split() accounts for the remaining separators and per-page framing.
        let mut remaining = MAX_STAGED_INVENTORY_BYTES / copies;
        for list in [self.modules, self.module_builds].into_iter().flatten() {
            if list.len() > crate::MAX_NAMES * usize::from(pm_domain::MAX_INVENTORY_PARTS) {
                return Err(Error::InvalidInventory);
            }
            for item in list {
                remaining = remaining
                    .checked_sub(item.len() + 2)
                    .ok_or(Error::InvalidInventory)?;
            }
        }
        caps["local_environment_id"] = json!(self.environment_id()?);
        caps["toolchain"] = json!(self.toolchain);
        caps["mathlib_rev"] = json!(self.mathlib_rev);
        if let Some(available) = self.mathlib_available {
            caps["mathlib_available"] = json!(available);
        }
        if let Some(names) = self.modules {
            caps["modules"] = json!(names);
        }
        if let Some(builds) = self.module_builds {
            caps["module_builds"] = json!(builds);
        }
        Ok(())
    }
}

/// A caller-supplied probe report. Keep the same 32-digit lowercase hex
/// instance ID for the process lifetime. The initial result is absent.
pub struct SelfCheck<'a> {
    pub instance: &'a str,
    pub sandbox: &'a str,
    pub interval_seconds: f64,
    pub start: bool,
    pub result: Option<&'a Value>,
}

impl SelfCheck<'_> {
    fn add_to(&self, caps: &mut Value) -> Result<(), Error> {
        if !lower_hex(self.instance, 32)
            || !matches!(self.sandbox, "none" | "bwrap" | "docker")
            || !(self.interval_seconds > 0.0 && self.interval_seconds <= 86_400.0)
        {
            return Err(Error::InvalidInventory);
        }
        if self
            .result
            .is_some_and(|value| !value.is_null() && !valid_result(value))
        {
            return Err(Error::InvalidInventory);
        }
        caps["selfcheck"] =
            json!({"interval_seconds": self.interval_seconds, "result": self.result});
        caps["selfcheck_sandbox"] = json!(self.sandbox);
        caps["selfcheck_instance"] = json!(self.instance);
        if self.start {
            caps["selfcheck_start"] = json!(true);
        }
        Ok(())
    }
}

fn valid_result(result: &Value) -> bool {
    let Some(checks) = result["checks"].as_object() else {
        return false;
    };
    result.as_object().is_some_and(|obj| obj.len() == 2)
        && result["id"].as_str().is_some_and(|id| lower_hex(id, 32))
        && !checks.is_empty()
        && checks.iter().all(|(path, check)| {
            matches!(path.as_str(), "L1" | "L1_MATHLIB" | "L2" | "CERTIFICATE")
                && valid_measurement(check)
        })
}

// The Host requires exactly these six fields, including explicit nulls.
// Only the Host can evaluate a measurement against its challenge.
fn valid_measurement(check: &Value) -> bool {
    let optional = |key: &str, valid: fn(&str) -> bool| {
        check
            .get(key)
            .is_some_and(|v| v.is_null() || v.as_str().is_some_and(valid))
    };
    check.as_object().is_some_and(|obj| obj.len() == 6)
        && check["duration_ms"].as_i64().is_some_and(|ms| ms >= 0)
        && optional("local_environment_id", |id| {
            id.strip_prefix("sha256:").is_some_and(|s| lower_hex(s, 64))
        })
        && optional("lean_version", |version| ascii_text(version, 80, b".+-"))
        && optional("reported_toolchain", |s| ascii_text(s, 120, b".+/:_-"))
        && match check["ok"].as_bool() {
            Some(true) => check.get("execution_class") == Some(&Value::Null),
            Some(false) => matches!(
                check["execution_class"].as_str(),
                Some("ENV_FAULT" | "RESOURCE_LIMIT" | "TRANSPORT")
            ),
            None => false,
        }
}

/// One heartbeat snapshot, after local discovery.
pub struct Heartbeat<'a> {
    pub worker_id: &'a str,
    pub backend: &'a str,
    pub image_tier: &'a str,
    pub only_own: bool,
    pub classes: &'a [&'a str],
    pub reserve_short_slot: bool,
    /// Lowercase SHA-256 hex of the configured policy baseline and probes.
    pub baseline_id: Option<&'a str>,
    /// Defaults to enabled when a policy is configured.
    pub build: Option<bool>,
    /// Enables certificate inventory for heavy workers. Grants no authority.
    pub admission: bool,
    pub self_update: bool,
    pub max_concurrency: i32,
    pub active_jobs: i32,
    pub memory_tier: MemoryTier,
    /// The status object returned by [crate::Registration::sample_capacity].
    pub memory_pressure: Option<&'a Value>,
    pub hardware: Option<&'a SanitizedHardware>,
    pub selfcheck: Option<SelfCheck<'a>>,
    /// Leave absent if discovery failed. A successful empty scan has an identity.
    pub inventory: Option<LocalInventory<'a>>,
    pub cached_overlays: &'a [String],
}

impl<'a> Heartbeat<'a> {
    /// A basic Lean worker. Self-checks require a caller-supplied instance.
    pub fn new(worker_id: &'a str) -> Self {
        Self {
            worker_id,
            backend: "lean",
            image_tier: "basic",
            only_own: false,
            classes: &["SHORT", "LONG"],
            reserve_short_slot: false,
            baseline_id: None,
            build: None,
            admission: false,
            self_update: false,
            max_concurrency: 1,
            active_jobs: 0,
            memory_tier: MemoryTier::Tier8g,
            memory_pressure: None,
            hardware: None,
            selfcheck: None,
            inventory: None,
            cached_overlays: &[],
        }
    }

    /// Reuse the personal registration's process identity for a Lean self-check.
    /// Supply the current result before passing [Self::payload] to
    /// [crate::Registration::heartbeat].
    pub fn for_registration(reg: &'a crate::Registration, sandbox: &'a str) -> Self {
        Self {
            only_own: true,
            classes: &["SHORT"],
            selfcheck: Some(SelfCheck {
                instance: &reg.instance,
                sandbox,
                interval_seconds: 1800.0,
                start: false,
                result: None,
            }),
            ..Self::new(&reg.worker)
        }
    }

    fn capabilities(&self) -> Result<Value, Error> {
        let heavy = self.image_tier == "heavy";
        let lean = self.backend == "lean";
        let build = self.build.unwrap_or(self.baseline_id.is_some());
        if !matches!(self.backend, "lean" | "mock")
            || !matches!(self.image_tier, "basic" | "heavy")
            || (self.admission && (!lean || self.only_own))
            || (build && self.baseline_id.is_none())
            || self.baseline_id.is_some_and(|id| !lower_hex(id, 64))
            || self.classes.is_empty()
        {
            return Err(Error::InvalidInventory);
        }
        let mut classes = Vec::new();
        for &class in self.classes {
            if !matches!(class, "SHORT" | "LONG") {
                return Err(Error::InvalidInventory);
            }
            if !classes.contains(&class) {
                classes.push(class);
            }
        }
        let kinds: &[&str] = if heavy {
            &["L1", "AXIOMS", "L2"]
        } else {
            &["L1", "AXIOMS"]
        };
        let mut caps = json!({
            "kinds": kinds, "image_tier": self.image_tier, "only_own": self.only_own,
            "classes": classes, "reserve_short_slot": self.reserve_short_slot, "build": build,
            "protocol_version": 1, "worker_build_version": env!("CARGO_PKG_VERSION"),
            "self_update": self.self_update, "overlay_profiles": {}
        });
        if let Some(sample) = self.hardware {
            caps["hardware"] = sample.value.clone();
        }
        if let Some(id) = self.baseline_id {
            caps["modules_baseline_id"] = json!(id);
            if heavy {
                caps["l2_modules_baseline_id"] = json!(id);
            }
        }
        if !lean {
            caps["mock_static_imports"] = json!(true);
            return Ok(caps);
        }
        if let Some(status) = self.memory_pressure {
            let available = &status["available_bytes"];
            if !status["paused"].is_boolean()
                || (!available.is_null() && available.as_i64().is_none_or(|bytes| bytes < 0))
            {
                return Err(Error::InvalidInventory);
            }
            caps["memory_pressure"] = status.clone();
        }
        if let Some(check) = &self.selfcheck {
            check.add_to(&mut caps)?;
        }
        self.add_inventory(&mut caps, kinds)?;
        Ok(caps)
    }

    fn add_inventory(&self, caps: &mut Value, kinds: &[&str]) -> Result<(), Error> {
        let heavy = self.image_tier == "heavy";
        let certificate = heavy && self.admission;
        if let Some(inventory) = self.inventory {
            let copies = 1 + usize::from(heavy) + usize::from(certificate);
            inventory.add_to(caps, copies)?;
            if heavy {
                caps["l2_modules"] = json!(inventory.modules.unwrap_or_default());
                caps["l2_module_builds"] = json!(inventory.module_builds.unwrap_or_default());
                if self.selfcheck.is_some() {
                    caps["selfcheck_l2_toolchain"] = json!(inventory.toolchain);
                    caps["selfcheck_l2_mathlib_rev"] = json!(inventory.mathlib_rev);
                    caps["selfcheck_l2_mathlib_available"] =
                        json!(inventory.mathlib_available.unwrap_or(false));
                }
            }
            if let Some(profile) = inventory.overlay_profile() {
                for &kind in kinds {
                    caps["overlay_profiles"][kind] = json!(profile);
                }
                let mut cached: Vec<_> = self
                    .cached_overlays
                    .iter()
                    .filter(|s| valid_build(s))
                    .collect();
                cached.sort_unstable();
                cached.dedup();
                cached.truncate(256);
                caps["cached_overlays"] = json!(cached);
            }
        }
        if certificate {
            let inventory = self.inventory.unwrap_or_default();
            caps["certificate_modules"] = json!(inventory.modules.unwrap_or_default());
            caps["certificate_module_builds"] = json!(inventory.module_builds.unwrap_or_default());
            if self.selfcheck.is_some() {
                caps["selfcheck_certificate"] = json!(true);
            }
            if caps["overlay_profiles"]["L1"].is_string() {
                caps["certificate_overlays"] = json!(true);
            }
        }
        Ok(())
    }

    /// Build an unpaged heartbeat. [crate::Registration::heartbeat] requires
    /// Lean with a self-check and enforces its own L1/SHORT personal lane.
    pub fn payload(&self) -> Result<Value, Error> {
        if !identifier(self.worker_id, 80, b"_.-")
            || self.max_concurrency < 1
            || !(0..=self.max_concurrency).contains(&self.active_jobs)
        {
            return Err(Error::InvalidInventory);
        }
        let caps = self.capabilities()?;
        let mut payload = json!({
            "worker_id": self.worker_id, "backend": self.backend, "worker_version": env!("CARGO_PKG_VERSION"),
            "max_concurrency": self.max_concurrency, "active_jobs": self.active_jobs,
            "memory_tier": self.memory_tier, "available_memory_bytes": caps["memory_pressure"]["available_bytes"]
        });
        payload["capabilities"] = caps;
        Ok(payload)
    }

    /// Build wire requests sized for compact serde_json encoding. Use a fresh
    /// 32-digit lowercase hex ID for each upload. All parts are checked before
    /// yielding page zero. The sender must check the Host's matching batch
    /// acknowledgement before advancing to the next page.
    pub fn pages(&self, batch_id: &str) -> Result<impl ExactSizeIterator<Item = Value>, Error> {
        paginate(self.payload()?, batch_id, PAGE_BYTES)
    }
}

fn paginate(
    mut payload: Value,
    batch_id: &str,
    limit: usize,
) -> Result<impl ExactSizeIterator<Item = Value>, Error> {
    let mut batch = InventoryBatch {
        id: batch_id.to_owned(),
        index: 0,
        total: 1,
    };
    if !batch.is_valid() {
        return Err(Error::InvalidInventory);
    }
    // Budget the widest permitted active count and the largest descriptor.
    let active = payload["active_jobs"].take();
    payload["active_jobs"] = payload["max_concurrency"].clone();
    let parts = split(&mut payload, batch_id, limit)?;
    payload["active_jobs"] = active;
    payload["capabilities"]
        .as_object_mut()
        .unwrap()
        .remove("inventory_batch");
    batch.total = parts.len() as u16;
    // Keep one copy of the fixed envelope even for a 256-part upload.
    Ok(parts.into_iter().enumerate().map(move |(index, part)| {
        let mut page = payload.clone();
        let caps = page["capabilities"].as_object_mut().unwrap();
        caps.extend(part);
        if batch.total > 1 {
            batch.index = index as u16;
            caps.insert("inventory_batch".into(), json!(batch));
        }
        page
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_domain::{INVENTORY_FIELDS, MAX_INVENTORY_PARTS};

    const BATCH: &str = "0123456789abcdef0123456789abcdef";
    const INSTANCE: &str = "ffeeddccbbaa99887766554433221100";
    const TOOLCHAIN: &str = "leanprover/lean4:v4.36.0";
    const REV: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ENVIRONMENT: &str =
        "sha256:f896c99c9215f7d2143cca7242385e07d4bf42236db38c02f4e7868e33070bc7";

    fn check() -> SelfCheck<'static> {
        SelfCheck {
            instance: INSTANCE,
            sandbox: "bwrap",
            interval_seconds: 1800.0,
            start: true,
            result: None,
        }
    }

    #[test]
    fn python_environment_ids_distinguish_unknown_from_empty_builds() {
        // hashlib.sha256(json.dumps([toolchain, rev, builds, modules], sort_keys=True).encode())
        let names = ["Lean".into(), "Toy.Base".into(), "Toy.Other".into()];
        let builds = [
            format!("Lean@{}", "0".repeat(64)),
            format!("Toy.Base@{}", "b".repeat(64)),
        ];
        let mut inventory = LocalInventory {
            toolchain: Some(TOOLCHAIN),
            mathlib_rev: Some(REV),
            mathlib_available: Some(true),
            modules: Some(&names),
            module_builds: Some(&builds),
        };
        assert_eq!(inventory.environment_id().unwrap(), ENVIRONMENT);
        inventory.module_builds = None;
        assert_eq!(
            inventory.environment_id().unwrap(),
            "sha256:b49d04945aa3f4f078e96728a9e24b40da92130b07323335f6eb29f310870831"
        );
        inventory.module_builds = Some(&[]);
        assert_eq!(
            inventory.environment_id().unwrap(),
            "sha256:a4bd2225c6186ff4f4954bec5010fcdd3a95eaba1a3528efa1029176b1664cb5"
        );
        let names = ["Test".into()];
        let unicode = LocalInventory {
            toolchain: Some("custom\"α\\🧪"),
            modules: Some(&names),
            ..Default::default()
        };
        assert_eq!(
            unicode.environment_id().unwrap(),
            "sha256:6519c7dc046e667a0d37e206fab023746c3999c9eefa7ee79053dc0c03ebacd9"
        );
        assert!(unicode.overlay_profile().is_none());
    }

    #[test]
    fn changed_build_refreshes_identity_and_all_admitted_lanes() {
        // Golden snapshots from test_verifier_inventory.py before and after
        // replacing Toy.Other.olean. Only the scanner supplies artifact hashes.
        let names = ["Lean".into(), "Toy.Base".into(), "Toy.Other".into()];
        let mut builds = [
            "Lean@688a15b8a78dd5a95e50a2918ed19871cfe9acfc498b93d160a6a4763e13fb6b".to_owned(),
            "Toy.Base@e6c7be0ee6896b6bcd4bfdcbb9ff2ea2baa6bd960fcd8dd26c038ae98d9a9d4b".to_owned(),
            "Toy.Other@e9e741a21b962820c75d87cac642006eb70e2682d2ae544046ce3ec58f700c40".to_owned(),
        ];
        for (other, identity) in [
            (
                "Toy.Other@e9e741a21b962820c75d87cac642006eb70e2682d2ae544046ce3ec58f700c40",
                "sha256:669311b3ec9bc52630442d1452a2a4e62631b17e713baf10592ddefc0c97ee5f",
            ),
            (
                "Toy.Other@9b7d5efe822edd61ed23cd20b078061d634681e6a8f6969cc31582bb6124ac6a",
                "sha256:98826b36d006664a9bf2a0c09c90f438c7f878dc1271ce1e13ca333c76ade8b5",
            ),
        ] {
            builds[2] = other.into();
            let hb = Heartbeat {
                image_tier: "heavy",
                admission: true,
                inventory: Some(LocalInventory {
                    toolchain: Some(TOOLCHAIN),
                    mathlib_rev: Some(REV),
                    mathlib_available: Some(true),
                    modules: Some(&names),
                    module_builds: Some(&builds),
                }),
                ..Heartbeat::new("fixture")
            };
            let caps = &hb.pages(BATCH).unwrap().next().unwrap()["capabilities"];
            assert_eq!(caps["local_environment_id"], identity);
            assert_eq!(caps["mathlib_available"], true);
            assert_eq!(caps["modules"], json!(names));
            for key in [
                "module_builds",
                "l2_module_builds",
                "certificate_module_builds",
            ] {
                assert_eq!(caps[key], json!(builds), "{key}");
            }
        }
    }

    #[test]
    fn single_page_preserves_name_only_inventory_and_capacity() {
        let status = json!({"paused":true,"available_bytes":42,"recovery_samples":1});
        let hardware = pm_domain::sanitize_hardware(
            &json!({
                "collected_at":1, "cpu":{"model":"Test", "arch":"test", "logical_cores":1},
                "memory":{"total_bytes":100}, "disk":{"total_bytes":1000,"free_bytes":500},
                "system":{"kernel":"synthetic","os":"fixture"}
            }),
            1.0,
        )
        .unwrap();
        let names = ["Lean".into()];
        let heartbeat = Heartbeat {
            classes: &["LONG", "SHORT", "LONG"],
            reserve_short_slot: true,
            only_own: true,
            max_concurrency: 4,
            active_jobs: 2,
            memory_tier: MemoryTier::Tier16g,
            memory_pressure: Some(&status),
            hardware: Some(&hardware),
            selfcheck: Some(check()),
            inventory: Some(LocalInventory {
                toolchain: Some(TOOLCHAIN),
                modules: Some(&names),
                ..Default::default()
            }),
            ..Heartbeat::new("worker-1")
        };
        let mut pages = heartbeat.pages(BATCH).unwrap();
        assert_eq!(pages.len(), 1);
        let profile = r#"["leanprover/lean4:v4.36.0",null]"#;
        let version = env!("CARGO_PKG_VERSION");
        let expected = json!({
            "worker_id": "worker-1", "backend": "lean", "worker_version": version,
            "memory_tier": "16g", "available_memory_bytes": 42, "max_concurrency": 4, "active_jobs": 2,
            "capabilities": {
                "protocol_version": 1, "worker_build_version": version, "self_update": false,
                "image_tier": "basic", "kinds": ["L1", "AXIOMS"], "classes": ["LONG", "SHORT"],
                "only_own": true, "reserve_short_slot": true, "build": false,
                "hardware": hardware.value, "memory_pressure": status,
                "selfcheck": {"interval_seconds": 1800.0, "result": null},
                "selfcheck_start": true, "selfcheck_instance": INSTANCE, "selfcheck_sandbox": "bwrap",
                "toolchain": TOOLCHAIN, "mathlib_rev": null, "modules": ["Lean"],
                "local_environment_id": "sha256:404c97f2218c15a70c460ae2b6efd97cc730462d08e68fe91197b182e9d80870",
                "overlay_profiles": {"L1": profile, "AXIOMS": profile}, "cached_overlays": []
            }
        });
        assert_eq!(pages.next().unwrap(), expected);
    }

    // Independently calculate the fixed cost, including the widest active count.
    fn overhead(mut payload: Value) -> usize {
        payload["active_jobs"] = payload["max_concurrency"].clone();
        let caps = &mut payload["capabilities"];
        for field in INVENTORY_FIELDS {
            if caps.get(field).is_some() {
                caps[field] = json!([]);
            }
        }
        caps["inventory_batch"] =
            json!({"id":BATCH,"index":MAX_INVENTORY_PARTS,"total":MAX_INVENTORY_PARTS});
        serde_json::to_vec(&payload).unwrap().len()
    }

    #[test]
    fn admitted_heavy_pages_reassemble_all_six_fields_with_one_identity() {
        let names = ["Lean".into(), "Toy.Base".into(), "Toy.Other".into()];
        let builds = [
            format!("Lean@{}", "0".repeat(64)),
            format!("Toy.Base@{}", "b".repeat(64)),
        ];
        let baseline = "c".repeat(64);
        let heartbeat = Heartbeat {
            image_tier: "heavy",
            admission: true,
            baseline_id: Some(&baseline),
            self_update: true,
            selfcheck: Some(check()),
            cached_overlays: &builds,
            inventory: Some(LocalInventory {
                modules: Some(&names),
                module_builds: Some(&builds),
                toolchain: Some(TOOLCHAIN),
                mathlib_rev: Some(REV),
                mathlib_available: Some(true),
            }),
            ..Heartbeat::new("heavy")
        };
        let payload = heartbeat.payload().unwrap();
        let caps = &payload["capabilities"];
        assert_eq!(caps["local_environment_id"], ENVIRONMENT);
        assert_eq!(caps["kinds"], json!(["L1", "AXIOMS", "L2"]));
        assert_eq!(caps["modules_baseline_id"], baseline);
        assert_eq!(caps["l2_modules_baseline_id"], baseline);
        assert_eq!(caps["build"], true);
        assert_eq!(caps["self_update"], true);
        assert_eq!(caps["selfcheck_l2_toolchain"], TOOLCHAIN);
        assert_eq!(caps["selfcheck_l2_mathlib_rev"], REV);
        assert_eq!(caps["selfcheck_l2_mathlib_available"], true);
        assert_eq!(caps["selfcheck_certificate"], true);
        assert_eq!(caps["certificate_overlays"], true);
        assert_eq!(caps["cached_overlays"], json!(builds));
        assert_eq!(
            caps["overlay_profiles"]["L2"],
            caps["overlay_profiles"]["L1"]
        );

        let limit = overhead(payload.clone()) + builds[1].len() + 2;
        let pages = paginate(payload.clone(), BATCH, limit).unwrap();
        let total = pages.len();
        assert!(total > 2);
        let mut joined = json!({});
        for (index, mut page) in pages.enumerate() {
            assert!(serde_json::to_vec(&page).unwrap().len() <= limit);
            let fields = page["capabilities"].as_object_mut().unwrap();
            let batch: InventoryBatch =
                serde_json::from_value(fields.remove("inventory_batch").unwrap()).unwrap();
            assert!(batch.is_valid());
            assert_eq!(batch.id, BATCH);
            assert_eq!(batch.index as usize, index);
            assert_eq!(batch.total as usize, total);
            for key in INVENTORY_FIELDS {
                let entries = fields[key].as_array().unwrap();
                if index == 0 {
                    joined[key] = json!([]);
                }
                joined[key]
                    .as_array_mut()
                    .unwrap()
                    .extend(entries.iter().cloned());
                fields.insert(key.into(), caps[key].clone());
            }
            assert_eq!(page, payload);
        }
        for key in INVENTORY_FIELDS {
            let expected = if key.ends_with("_builds") {
                json!(builds)
            } else {
                json!(names)
            };
            assert_eq!(joined[key], expected, "{key}");
        }
    }

    #[test]
    fn personal_registration_owns_the_batch_and_limits_each_field() {
        let mut registration = crate::Registration::new("personal".into()).unwrap();
        let names: Vec<_> = (0..=crate::MAX_NAMES)
            .map(|i| format!("Toy.M{i:05}"))
            .collect();
        let builds = [format!("Toy.M00000@{}", "0".repeat(64))];
        let mut heartbeat = Heartbeat::for_registration(&registration, "none");
        heartbeat.inventory = Some(LocalInventory {
            modules: Some(&names[..crate::MAX_NAMES]),
            module_builds: Some(&builds),
            ..Default::default()
        });
        // 16,384 module names and a build fit on the same page.
        assert_eq!(heartbeat.pages(BATCH).unwrap().len(), 1);
        heartbeat.inventory.as_mut().unwrap().modules = Some(&names);
        let payload = heartbeat.payload().unwrap();
        let expected_id = payload["capabilities"]["local_environment_id"].clone();
        let instance = payload["capabilities"]["selfcheck_instance"].clone();
        let mut seen = Vec::new();
        registration
            .heartbeat(payload, |page| {
                let caps = &page["capabilities"];
                let batch = &caps["inventory_batch"];
                assert_eq!(caps["kinds"], json!(["L1"]));
                assert_eq!(caps["classes"], json!(["SHORT"]));
                assert_eq!(caps["only_own"], true);
                assert_eq!(caps["selfcheck_instance"], instance);
                assert_eq!(caps["local_environment_id"], expected_id);
                assert_eq!(batch["index"], seen.len());
                assert_eq!(batch["total"], 2);
                seen.push(caps["modules"].as_array().unwrap().len());
                if seen.len() == 1 {
                    assert_eq!(caps["module_builds"], json!([]));
                    return Ok(
                        json!({"ok":true,"worker_id":"personal","inventory_batch":batch["id"]}),
                    );
                }
                assert_eq!(caps["module_builds"], json!(builds));
                Ok(json!({"ok":true,"worker_id":"personal","health_status":"SELFCHECK_PENDING"}))
            })
            .unwrap();
        assert_eq!(seen, [16_384, 1]);
    }

    #[test]
    fn exact_byte_and_part_limits_include_the_widest_active_count() {
        let mut raw = Heartbeat {
            max_concurrency: 1000,
            active_jobs: 1,
            ..Heartbeat::new("limit")
        }
        .payload()
        .unwrap();
        raw["capabilities"]["toolchain"] = json!("test\"α\\🧪");
        raw["capabilities"]["modules"] = json!(["A", "B"]);
        let base = overhead(raw.clone());
        assert_eq!(paginate(raw.clone(), BATCH, base + 7).unwrap().len(), 1);
        assert_eq!(paginate(raw.clone(), BATCH, base + 6).unwrap().len(), 2);
        for limit in [base - 1, base, base + 2] {
            assert!(matches!(
                paginate(raw.clone(), BATCH, limit),
                Err(Error::InvalidInventory)
            ));
        }
        raw["capabilities"]["modules"] = json!(vec!["A"; 256]);
        let last = paginate(raw.clone(), BATCH, base + 3)
            .unwrap()
            .last()
            .unwrap();
        assert_eq!(last["active_jobs"], 1);
        assert_eq!(
            last["capabilities"]["inventory_batch"],
            json!({"id":BATCH,"index":255,"total":256})
        );
        raw["capabilities"]["modules"] = json!(vec!["A"; 257]);
        assert!(matches!(
            paginate(raw, BATCH, base + 3),
            Err(Error::InvalidInventory)
        ));
    }

    #[test]
    fn public_pages_split_at_eight_mib_including_the_envelope() {
        let names: Vec<_> = ('A'..='D')
            .map(|c| c.to_string().repeat(MAX_PROOF_BYTES))
            .collect();
        let heartbeat = Heartbeat {
            inventory: Some(LocalInventory {
                modules: Some(&names),
                ..Default::default()
            }),
            ..Heartbeat::new("large")
        };
        let pages = heartbeat.pages(BATCH).unwrap();
        assert_eq!(pages.len(), 2);
        for (page, count) in pages.zip([3, 1]) {
            assert!(serde_json::to_vec(&page).unwrap().len() <= 8 * 1024 * 1024);
            assert_eq!(
                page["capabilities"]["modules"].as_array().unwrap().len(),
                count
            );
        }
    }

    #[test]
    fn discovery_failure_and_mock_never_invent_a_local_environment() {
        let mut hb = Heartbeat {
            image_tier: "heavy",
            admission: true,
            selfcheck: Some(check()),
            ..Heartbeat::new("test")
        };
        let page = hb.pages(BATCH).unwrap().next().unwrap();
        let caps = &page["capabilities"];
        assert_eq!(caps["certificate_modules"], json!([]));
        assert_eq!(caps["certificate_module_builds"], json!([]));
        assert_eq!(caps["overlay_profiles"], json!({}));
        for field in [
            "modules",
            "local_environment_id",
            "l2_modules",
            "cached_overlays",
            "certificate_overlays",
            "selfcheck_l2_toolchain",
            "inventory_batch",
        ] {
            assert!(caps.get(field).is_none(), "{field}");
        }
        hb.admission = false;
        hb.backend = "mock";
        hb.inventory = Some(LocalInventory {
            modules: Some(&[]),
            ..Default::default()
        });
        let page = hb.pages(BATCH).unwrap().next().unwrap();
        let caps = &page["capabilities"];
        assert_eq!(caps["mock_static_imports"], true);
        assert!(page["available_memory_bytes"].is_null());
        for field in [
            "selfcheck",
            "selfcheck_instance",
            "memory_pressure",
            "modules",
            "local_environment_id",
            "l2_modules",
            "certificate_modules",
            "inventory_batch",
        ] {
            assert!(caps.get(field).is_none(), "{field}");
        }
    }

    #[test]
    fn invalid_names_builds_and_batch_ids_fail_before_paging() {
        for name in [
            "",
            "_A",
            "A.2",
            "A..B",
            "A.",
            "α",
            "Toy/A",
            "A@bad",
            &"A".repeat(MAX_PROOF_BYTES + 1),
        ] {
            let names = ["Valid".into(), name.into()];
            let hb = Heartbeat {
                inventory: Some(LocalInventory {
                    modules: Some(&names),
                    ..Default::default()
                }),
                ..Heartbeat::new("test")
            };
            assert!(matches!(hb.pages(BATCH), Err(Error::InvalidInventory)));
        }
        for build in [
            "Missing".into(),
            "A@f".into(),
            format!("A@{}", "F".repeat(64)),
            format!("A.@{}", "0".repeat(64)),
            format!("A@x@{}", "0".repeat(64)),
        ] {
            let builds = [build];
            let hb = Heartbeat {
                inventory: Some(LocalInventory {
                    module_builds: Some(&builds),
                    ..Default::default()
                }),
                ..Heartbeat::new("test")
            };
            assert!(matches!(hb.pages(BATCH), Err(Error::InvalidInventory)));
        }
        for bad in ["", "123", &"A".repeat(32), &"g".repeat(32), &"0".repeat(33)] {
            assert!(matches!(
                Heartbeat::new("test").pages(bad),
                Err(Error::InvalidInventory)
            ));
        }
    }

    #[test]
    fn mirrored_inventory_must_fit_the_aggregate_host_limit() {
        // Each name fits alone, but all three copies total 66 MiB before framing.
        let names: Vec<_> = ('A'..='K')
            .map(|c| c.to_string().repeat(MAX_PROOF_BYTES))
            .collect();
        assert!(valid_module(&names[0]));
        let heartbeat = Heartbeat {
            image_tier: "heavy",
            admission: true,
            inventory: Some(LocalInventory {
                modules: Some(&names),
                ..Default::default()
            }),
            ..Heartbeat::new("test")
        };
        assert!(matches!(
            heartbeat.pages(BATCH),
            Err(Error::InvalidInventory)
        ));
    }

    #[test]
    fn cached_overlays_are_filtered_sorted_and_bounded_by_profile() {
        let mut cached: Vec<_> = (0..260)
            .rev()
            .map(|i| format!("Test.M{i:03}@{}", "f".repeat(64)))
            .collect();
        cached.extend(["A@bad".into(), cached[259].clone()]);
        let mut heartbeat = Heartbeat {
            image_tier: "heavy",
            cached_overlays: &cached,
            inventory: Some(LocalInventory {
                toolchain: Some(TOOLCHAIN),
                ..Default::default()
            }),
            ..Heartbeat::new("test")
        };
        let caps = &heartbeat.payload().unwrap()["capabilities"];
        assert_eq!(caps["cached_overlays"].as_array().unwrap().len(), 256);
        assert_eq!(caps["cached_overlays"][0], cached[259]);
        assert_eq!(caps["cached_overlays"][255], cached[4]);
        assert_eq!(caps["l2_modules"], json!([]));
        assert_eq!(caps["l2_module_builds"], json!([]));
        assert!(caps.get("modules").is_none());
        assert!(caps.get("certificate_modules").is_none());
        assert!(caps.get("selfcheck_l2_toolchain").is_none());
        heartbeat.inventory.as_mut().unwrap().mathlib_rev = Some("unresolved");
        let caps = &heartbeat.payload().unwrap()["capabilities"];
        assert_eq!(caps["overlay_profiles"], json!({}));
        assert!(caps.get("cached_overlays").is_none());
    }

    #[test]
    fn selfcheck_results_keep_only_the_host_wire_shape() {
        let result = json!({
            "id": "11".repeat(16),
            "checks": {
                "L1": {"ok": true, "execution_class": null, "duration_ms": 2,
                    "local_environment_id": ENVIRONMENT, "lean_version": "4.36.0", "reported_toolchain": TOOLCHAIN},
                "L1_MATHLIB": {"ok": false, "execution_class": "RESOURCE_LIMIT", "duration_ms": 3,
                    "local_environment_id": null, "lean_version": null, "reported_toolchain": null}
            }
        });
        let report = |value: &Value| {
            Heartbeat {
                selfcheck: Some(SelfCheck {
                    start: false,
                    result: Some(value),
                    ..check()
                }),
                ..Heartbeat::new("report")
            }
            .payload()
        };
        let caps = &report(&result).unwrap()["capabilities"];
        assert_eq!(caps["selfcheck"]["result"], result);
        assert!(caps.get("selfcheck_start").is_none());
        for (key, value) in [
            ("ok", json!(false)),
            ("duration_ms", json!(-1)),
            ("local_environment_id", json!("bad")),
            ("execution_class", json!("ENV_FAULT")),
            ("unexpected", Value::Null),
        ] {
            let mut bad = result.clone();
            bad["checks"]["L1"][key] = value;
            assert_eq!(report(&bad), Err(Error::InvalidInventory));
        }
        assert_eq!(
            report(&json!({"id": INSTANCE, "checks": {}})),
            Err(Error::InvalidInventory)
        );
    }

    #[test]
    fn invalid_capability_and_capacity_inputs_never_form_a_payload() {
        fn rejects(change: impl FnOnce(&mut Heartbeat<'static>)) {
            let mut hb = Heartbeat::new("test");
            change(&mut hb);
            assert_eq!(hb.payload(), Err(Error::InvalidInventory));
        }

        for id in ["", "_wrong", "bad id", &"a".repeat(81)] {
            assert_eq!(Heartbeat::new(id).payload(), Err(Error::InvalidInventory));
        }
        for (max, active) in [(0, 0), (1, -1), (1, 2)] {
            rejects(|hb| (hb.max_concurrency, hb.active_jobs) = (max, active));
        }
        for status in [
            json!({"paused": 1}),
            json!({"paused": false, "available_bytes": -1}),
            json!({"paused": true, "available_bytes": u64::MAX}),
        ] {
            let mut hb = Heartbeat::new("test");
            hb.memory_pressure = Some(&status);
            assert_eq!(hb.payload(), Err(Error::InvalidInventory));
        }
        for toolchain in ["non\nprintable", &"a".repeat(257)] {
            let inventory = LocalInventory {
                toolchain: Some(toolchain),
                ..Default::default()
            };
            assert_eq!(inventory.environment_id(), Err(Error::InvalidInventory));
        }
        rejects(|hb| hb.backend = "other");
        rejects(|hb| hb.image_tier = "other");
        rejects(|hb| hb.classes = &[]);
        rejects(|hb| hb.classes = &["long"]);
        rejects(|hb| hb.build = Some(true));
        rejects(|hb| hb.baseline_id = Some("bad"));
        rejects(|hb| (hb.admission, hb.only_own) = (true, true));
        rejects(|hb| {
            hb.selfcheck = Some(SelfCheck {
                sandbox: "other",
                ..check()
            })
        });
        for interval_seconds in [f64::NAN, 0.0, 86_401.0] {
            rejects(|hb| {
                hb.selfcheck = Some(SelfCheck {
                    interval_seconds,
                    ..check()
                })
            });
        }
    }
}
