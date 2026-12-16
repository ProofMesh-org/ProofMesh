//! Pure-Rust offline toolkit snapshot builder, atomic publisher, and route/extraction
//! review helpers (#674 / #684). Reads committed Git objects only (never touches the
//! working tree or executes repository scripts) and validates snapshots in-process via
//! [`ToolkitCatalog::from_json_str`].

use crate::mcp::toolkit::{attach_usage_preconditions, ToolkitCatalog};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

const KIT_CATALOG: &str = "docs/tool_catalog.json";
const BARRIER_CATALOG: &str = "docs/route_barriers_2026.json";
const SHARD_DIRS: [&str; 3] = [
    "docs/catalog.d/",
    "docs/route_barriers.d/",
    "docs/literature/index.d/",
];
const ENV_PREFIXES: [&str; 2] = ["", ".github/ci-lean-env/"];
const MAX_INPUT_BYTES: u64 = 64 * 1024 * 1024;

/// Returns `true` iff `revision` is a 40-character lowercase hexadecimal Git SHA.
pub fn is_valid_commit_sha(revision: &str) -> bool {
    revision.len() == 40
        && revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validates `source_repo` upfront against the same rule enforced by [`ToolkitCatalog`]:
/// public `https://` URL without credentials, query strings, fragments, or control chars.
pub fn is_valid_source_repo(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty() || rest.len() > 256 {
        return false;
    }
    let bytes = rest.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
}

/// Read toolkit inputs directly from committed Git objects at `revision`.
/// Rejects symlinks/submodules, non-commit objects, and inputs exceeding 64 MiB.
pub fn committed_files(
    root: &Path,
    revision: &str,
    literature: bool,
) -> Result<BTreeMap<String, String>, String> {
    if !is_valid_commit_sha(revision) {
        return Err("expected a full lowercase commit SHA".into());
    }

    let obj_type = Command::new("git")
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(root)
        .args(["cat-file", "-t", revision])
        .output()
        .map_err(|e| format!("failed to run git cat-file -t: {e}"))?;
    if !obj_type.status.success() || String::from_utf8_lossy(&obj_type.stdout).trim() != "commit" {
        return Err("expected a commit object".into());
    }

    let mut exact_names = BTreeSet::from([KIT_CATALOG.to_string(), BARRIER_CATALOG.to_string()]);
    for prefix in ENV_PREFIXES {
        exact_names.insert(format!("{prefix}lean-toolchain"));
        exact_names.insert(format!("{prefix}lake-manifest.json"));
    }
    let dirs: &[&str] = if literature {
        &SHARD_DIRS
    } else {
        &SHARD_DIRS[..2]
    };

    let mut ls_cmd = Command::new("git");
    ls_cmd
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(root)
        .args(["ls-tree", "-rlz", revision, "--"]);
    for name in &exact_names {
        ls_cmd.arg(name);
    }
    for dir in dirs {
        ls_cmd.arg(dir);
    }
    let tree = ls_cmd
        .output()
        .map_err(|e| format!("failed to run git ls-tree: {e}"))?;
    if !tree.status.success() {
        return Err(format!(
            "git ls-tree failed: {}",
            String::from_utf8_lossy(&tree.stderr).trim()
        ));
    }

    let mut blobs: Vec<(String, String)> = Vec::new();
    let mut total_bytes: u64 = 0;
    for record in tree.stdout.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let Some(tab_pos) = record.iter().position(|&b| b == b'\t') else {
            return Err("malformed git ls-tree record".into());
        };
        let meta = std::str::from_utf8(&record[..tab_pos])
            .map_err(|_| "non-UTF-8 git ls-tree metadata".to_string())?;
        let path = std::str::from_utf8(&record[tab_pos + 1..])
            .map_err(|_| "non-UTF-8 path in git ls-tree".to_string())?;
        let wanted = exact_names.contains(path)
            || (dirs.iter().any(|d| path.starts_with(d)) && path.ends_with(".json"));
        if !wanted {
            continue;
        }
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() != 4 {
            return Err(format!("{path}: unexpected ls-tree metadata"));
        }
        let (mode, kind, oid, size_str) = (parts[0], parts[1], parts[2], parts[3]);
        if !matches!(mode, "100644" | "100755") || kind != "blob" {
            return Err(format!("{path}: expected regular file"));
        }
        let size: u64 = size_str
            .parse()
            .map_err(|_| format!("{path}: invalid blob size"))?;
        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > MAX_INPUT_BYTES {
            return Err("toolkit inputs exceed 64 MiB".into());
        }
        blobs.push((path.to_string(), oid.to_string()));
    }

    if blobs.is_empty() {
        return Err("no toolkit files at this commit".into());
    }

    let mut child = Command::new("git")
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn git cat-file --batch: {e}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "missing git cat-file stdin".to_string())?;
    let oids: Vec<String> = blobs.iter().map(|(_, oid)| oid.clone()).collect();
    // Write requests concurrently with draining stdout. Writing every OID before
    // reading can deadlock once both pipe buffers fill up (e.g. thousands of shards).
    let writer = std::thread::spawn(move || -> Result<(), String> {
        for oid in &oids {
            writeln!(stdin, "{oid}").map_err(|e| format!("write git batch stdin: {e}"))?;
        }
        Ok(())
    });
    let output = child
        .wait_with_output()
        .map_err(|e| format!("git cat-file --batch wait failed: {e}"))?;
    let write_res = writer
        .join()
        .map_err(|_| "git cat-file --batch writer thread panicked".to_string())?;
    if !output.status.success() {
        return Err(format!(
            "git cat-file --batch failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    write_res?;

    let data = &output.stdout;
    let mut offset = 0usize;
    let mut out = BTreeMap::new();
    for (path, expected_oid) in blobs {
        let Some(rel_nl) = data[offset..].iter().position(|&b| b == b'\n') else {
            return Err(format!("{path}: truncated git batch header"));
        };
        let header = std::str::from_utf8(&data[offset..offset + rel_nl])
            .map_err(|_| format!("{path}: non-UTF-8 git batch header"))?;
        offset += rel_nl + 1;
        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.len() != 3 || parts[0] != expected_oid || parts[1] != "blob" {
            return Err(format!("{path}: invalid Git batch response"));
        }
        let size: usize = parts[2]
            .parse()
            .map_err(|_| format!("{path}: invalid Git batch size"))?;
        if offset + size >= data.len() || data[offset + size] != b'\n' {
            return Err(format!("{path}: invalid Git batch terminator"));
        }
        let raw_text = std::str::from_utf8(&data[offset..offset + size])
            .map_err(|_| format!("{path}: invalid UTF-8"))?;
        let text = raw_text.strip_prefix('\u{feff}').unwrap_or(raw_text);
        out.insert(path, text.to_string());
        offset += size + 1;
    }

    Ok(out)
}

fn project(row: &Map<String, Value>, fields: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    for &key in fields {
        if let Some(val) = row.get(key) {
            if !val.is_null() {
                out.insert(key.to_string(), val.clone());
            }
        }
    }
    out
}

fn dedup_string_list(val: &Value, field: &str) -> Result<Vec<String>, String> {
    let arr = val
        .as_array()
        .ok_or_else(|| format!("expected a string list for {field}"))?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| format!("expected string elements in {field}"))?;
        if seen.insert(s.to_string()) {
            out.push(s.to_string());
        }
    }
    Ok(out)
}

fn optional_string_list(row: &Map<String, Value>, field: &str) -> Result<Vec<String>, String> {
    match row.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(val) => dedup_string_list(val, field),
    }
}

fn kit_entry(row: &Map<String, Value>) -> Result<Value, String> {
    let mut item = project(
        row,
        &[
            "id",
            "stage",
            "summary",
            "path",
            "import",
            "imports",
            "symbols",
            "references",
            "family_id",
            "parity_class",
            "shift_regime",
            "representation_kind",
            "exponent_region",
            "missing_inputs",
            "source_sha256",
            "config_sha256",
            "report_sha256",
        ],
    );
    let source_kind = row
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "kit entry missing string kind".to_string())?;
    item.insert("kind".into(), json!("kit"));
    item.insert("source_kind".into(), json!(source_kind));
    if source_kind == "document" {
        if let Some(path) = item.remove("path") {
            item.insert("doc_path".into(), path);
        }
    }
    if let Some(val) = item.get("symbols") {
        let deduped = dedup_string_list(val, "symbols")?;
        item.insert("symbols".into(), json!(deduped));
    }
    // #725 R6-1: attach structured usage preconditions at snapshot-build time.
    attach_usage_preconditions(&mut item);
    Ok(Value::Object(item))
}

/// Convert a route barrier or external-route-ledger row into a normalized `barrier` entry.
/// Safely normalizes nullable `tags`/`terms` JSON fields to empty lists.
pub fn barrier_entry(row: &Map<String, Value>, source: Option<&str>) -> Result<Value, String> {
    let mut item = project(
        row,
        &[
            "id",
            "category",
            "status",
            "title",
            "summary",
            "quantitative_barrier",
            "tags",
            "toolkit_symbols",
            "family_id",
            "parity_class",
            "shift_regime",
            "representation_kind",
            "exponent_region",
            "missing_inputs",
            "source_sha256",
            "config_sha256",
            "report_sha256",
        ],
    );
    item.insert("kind".into(), json!("barrier"));
    if let Some(src) = source {
        let category = row
            .get("category")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("external-ledger");
        let claim = row
            .get("claim")
            .and_then(Value::as_str)
            .ok_or_else(|| "external-route-ledger entry missing string claim".to_string())?;
        let mut summary = format!("External ledger ({src}), advisory only. Claim: {claim}");
        if let Some(open) = row
            .get("open")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            summary.push_str(&format!(" Open: {open}"));
        }
        let mut merged_tags = optional_string_list(row, "tags")?;
        for term in optional_string_list(row, "terms")? {
            if !merged_tags.contains(&term) {
                merged_tags.push(term);
            }
        }
        item.insert("category".into(), json!(category));
        item.insert("summary".into(), json!(summary));
        item.insert("tags".into(), json!(merged_tags));
    }
    Ok(Value::Object(item))
}

fn paper_entry(row: &Map<String, Value>) -> Result<Value, String> {
    if row.get("schema_version").and_then(Value::as_i64) != Some(1) {
        return Err("unsupported literature schema".into());
    }
    let audit = row
        .get("audit")
        .and_then(Value::as_object)
        .ok_or_else(|| "literature entry missing audit object".to_string())?;
    let taxonomy = row
        .get("taxonomy")
        .and_then(Value::as_object)
        .ok_or_else(|| "literature entry missing taxonomy object".to_string())?;
    let takeaway = row
        .get("one_line_takeaway")
        .and_then(Value::as_str)
        .ok_or_else(|| "literature entry missing one_line_takeaway".to_string())?;

    let mut item = project(
        row,
        &[
            "id",
            "title",
            "track",
            "year",
            "key_results",
            "digest_path",
            "family_id",
            "parity_class",
            "shift_regime",
            "representation_kind",
            "exponent_region",
            "missing_inputs",
            "source_sha256",
            "config_sha256",
            "report_sha256",
        ],
    );
    item.insert("kind".into(), json!("literature"));
    item.insert("summary".into(), json!(takeaway));
    item.insert(
        "audit_status".into(),
        audit
            .get("status")
            .cloned()
            .ok_or_else(|| "literature audit missing status".to_string())?,
    );
    item.insert(
        "provenance_tier".into(),
        audit
            .get("provenance_tier")
            .cloned()
            .ok_or_else(|| "literature audit missing provenance_tier".to_string())?,
    );
    item.insert(
        "unrefereed".into(),
        audit
            .get("unrefereed")
            .cloned()
            .ok_or_else(|| "literature audit missing unrefereed".to_string())?,
    );
    for (k, v) in project(
        taxonomy,
        &[
            "domains",
            "methods",
            "hypotheses",
            "related_barriers",
            "related_toolkit_modules",
        ],
    ) {
        item.insert(k, v);
    }
    Ok(Value::Object(item))
}

/// Build and in-process validate a deterministic toolkit catalog snapshot from `revision`.
pub fn build_snapshot(
    root: &Path,
    revision: &str,
    source_repo: &str,
    literature: bool,
) -> Result<Value, String> {
    if !is_valid_source_repo(source_repo) {
        return Err("source_repo must be a public HTTPS URL without credentials".into());
    }
    let files = committed_files(root, revision, literature)?;
    let prefix = ENV_PREFIXES
        .iter()
        .copied()
        .find(|p| files.contains_key(&format!("{p}lean-toolchain")))
        .ok_or_else(|| "missing pinned lean-toolchain".to_string())?;
    let lean_toolchain = files[&format!("{prefix}lean-toolchain")].trim().to_string();
    let mathlib_rev = files
        .get(&format!("{prefix}lake-manifest.json"))
        .map(|raw| serde_json::from_str::<Value>(raw))
        .transpose()
        .map_err(|e| format!("invalid lake-manifest.json: {e}"))?
        .and_then(|manifest| {
            manifest
                .get("packages")
                .and_then(Value::as_array)
                .and_then(|pkgs| {
                    pkgs.iter().find_map(|p| {
                        let name = p.get("name").and_then(Value::as_str)?;
                        if name.eq_ignore_ascii_case("mathlib") {
                            p.get("rev").and_then(Value::as_str).map(str::to_string)
                        } else {
                            None
                        }
                    })
                })
        });

    let mut entries: BTreeMap<String, Value> = BTreeMap::new();
    for (path, text) in &files {
        if !path.starts_with("docs/") {
            continue;
        }
        let parsed: Value =
            serde_json::from_str(text).map_err(|e| format!("{path}: invalid JSON: {e}"))?;
        let row = parsed
            .as_object()
            .ok_or_else(|| format!("{path}: expected JSON object"))?;
        let items: Vec<Value> = if path.starts_with(SHARD_DIRS[0]) {
            vec![kit_entry(row).map_err(|e| format!("{path}: {e}"))?]
        } else if path.starts_with(SHARD_DIRS[2]) {
            vec![paper_entry(row).map_err(|e| format!("{path}: {e}"))?]
        } else {
            if row.get("schema_version").and_then(Value::as_i64) != Some(1) {
                return Err(format!("{path}: invalid ledger or catalog schema"));
            }
            let raw_entries = row
                .get("entries")
                .and_then(Value::as_array)
                .ok_or_else(|| format!("{path}: invalid ledger or catalog schema"))?;
            if path == KIT_CATALOG {
                raw_entries
                    .iter()
                    .map(|r| {
                        let obj = r
                            .as_object()
                            .ok_or_else(|| format!("{path}: entry must be object"))?;
                        kit_entry(obj).map_err(|e| format!("{path}: {e}"))
                    })
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                let source =
                    if row.get("kind").and_then(Value::as_str) == Some("external-route-ledger") {
                        let id = row
                            .get("source")
                            .and_then(Value::as_object)
                            .and_then(|s| s.get("id"))
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                format!("{path}: missing external-route-ledger source.id")
                            })?;
                        Some(id)
                    } else {
                        None
                    };
                raw_entries
                    .iter()
                    .map(|r| {
                        let obj = r
                            .as_object()
                            .ok_or_else(|| format!("{path}: entry must be object"))?;
                        barrier_entry(obj, source).map_err(|e| format!("{path}: {e}"))
                    })
                    .collect::<Result<Vec<_>, _>>()?
            }
        };

        for item in items {
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{path}: entry missing string id"))?
                .to_string();
            if entries.contains_key(&id) {
                return Err(format!("{path}: duplicate id {id}"));
            }
            entries.insert(id, item);
        }
    }

    let present_kinds: BTreeSet<&str> = entries
        .values()
        .filter_map(|e| e.get("kind").and_then(Value::as_str))
        .collect();
    let expected_kinds: BTreeSet<&str> = if literature {
        BTreeSet::from(["kit", "barrier", "literature"])
    } else {
        BTreeSet::from(["kit", "barrier"])
    };
    if present_kinds != expected_kinds {
        return Err("missing expected catalog kind".into());
    }

    let mut sorted_entries: Vec<Value> = entries.into_values().collect();
    sorted_entries.sort_by(|a, b| {
        let ka = a.get("kind").and_then(Value::as_str).unwrap_or("");
        let kb = b.get("kind").and_then(Value::as_str).unwrap_or("");
        let ia = a.get("id").and_then(Value::as_str).unwrap_or("");
        let ib = b.get("id").and_then(Value::as_str).unwrap_or("");
        (ka, ia).cmp(&(kb, ib))
    });

    let payload = json!({
        "schema_version": 2,
        "revision": revision,
        "source_repo": source_repo,
        "lean_toolchain": lean_toolchain,
        "mathlib_rev": mathlib_rev,
        "entries": sorted_entries,
    });

    // Validate immediately with the exact production Host loader.
    let serialized =
        serde_json::to_string(&payload).map_err(|e| format!("serialize error: {e}"))?;
    ToolkitCatalog::from_json_str(&serialized)?;
    Ok(payload)
}

/// Validate `payload` with [`ToolkitCatalog::from_json_str`] and atomically publish it to `out`.
pub fn publish_snapshot(payload: &Value, out: &Path) -> Result<(), String> {
    let serialized = serde_json::to_string(payload).map_err(|e| format!("serialize error: {e}"))?;
    ToolkitCatalog::from_json_str(&serialized)?;

    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("create output dir failed: {e}"))?;

    let mut nonce = [0u8; 8];
    let _ = getrandom::getrandom(&mut nonce);
    let tmp_name = format!(
        ".toolkit-{}-{}.json",
        std::process::id(),
        hex::encode(nonce)
    );
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("create temp file failed: {e}"))?;
        file.write_all(serialized.as_bytes())
            .and_then(|_| file.write_all(b"\n"))
            .and_then(|_| file.sync_all())
            .map_err(|e| format!("write temp file failed: {e}"))?;
        drop(file);
        // `fs::rename` replaces an existing destination atomically on Unix and on
        // Windows (MoveFileExW with MOVEFILE_REPLACE_EXISTING). Never unlink the
        // previous snapshot first: if the replace fails, the old snapshot must survive.
        fs::rename(&tmp_path, out).map_err(|e| format!("atomic replace failed: {e}"))?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Produce offline route hints linking a barrier ID to related literature and kits.
pub fn route_hints(snapshot: &Value, barrier_id: &str) -> Result<Value, String> {
    let entries = snapshot
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| "snapshot missing entries array".to_string())?;
    let barrier = entries
        .iter()
        .find(|e| {
            e.get("kind").and_then(Value::as_str) == Some("barrier")
                && e.get("id").and_then(Value::as_str) == Some(barrier_id)
        })
        .ok_or_else(|| format!("unknown barrier: {barrier_id}"))?;

    let papers: Vec<&Value> = entries
        .iter()
        .filter(|p| {
            p.get("kind").and_then(Value::as_str) == Some("literature")
                && p.get("related_barriers")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(barrier_id)))
        })
        .collect();

    let mut modules = BTreeSet::new();
    for p in &papers {
        if let Some(arr) = p.get("related_toolkit_modules").and_then(Value::as_array) {
            for m in arr.iter().filter_map(Value::as_str) {
                modules.insert(m);
            }
        }
    }
    let mut symbols = BTreeSet::new();
    if let Some(arr) = barrier.get("toolkit_symbols").and_then(Value::as_array) {
        for s in arr.iter().filter_map(Value::as_str) {
            symbols.insert(s);
        }
    }

    let kit_ids: Vec<String> = entries
        .iter()
        .filter_map(|k| {
            if k.get("kind").and_then(Value::as_str) != Some("kit") {
                return None;
            }
            let kid = k.get("id").and_then(Value::as_str)?;
            let imp = k.get("import").and_then(Value::as_str);
            let sym_hit = k
                .get("symbols")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .any(|s| symbols.contains(s))
                });
            if modules.contains(kid) || imp.is_some_and(|m| modules.contains(m)) || sym_hit {
                Some(kid.to_string())
            } else {
                None
            }
        })
        .collect();

    let lit_rows: Vec<Value> = papers
        .into_iter()
        .map(|p| {
            let mut out = Map::new();
            if let Some(obj) = p.as_object() {
                for key in [
                    "id",
                    "title",
                    "digest_path",
                    "audit_status",
                    "provenance_tier",
                    "unrefereed",
                    "related_toolkit_modules",
                ] {
                    if let Some(val) = obj.get(key) {
                        out.insert(key.into(), val.clone());
                    }
                }
            }
            Value::Object(out)
        })
        .collect();

    Ok(json!({
        "revision": snapshot.get("revision").cloned().unwrap_or(Value::Null),
        "barrier": barrier,
        "literature": lit_rows,
        "kit_ids": kit_ids,
        "policy": "Advisory only. Check hypotheses and search each kit in the target task scope.",
    }))
}

fn extract_lean_decl_name(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("private").map_or(trimmed, |after| {
        if after.starts_with(char::is_whitespace) {
            after.trim_start()
        } else {
            trimmed
        }
    });
    let after_kw = rest
        .strip_prefix("lemma")
        .or_else(|| rest.strip_prefix("theorem"))?;
    if !after_kw.starts_with(char::is_whitespace) {
        return None;
    }
    let name_start = after_kw.trim_start();
    let end = name_start
        .find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '.' | '\'')))
        .unwrap_or(name_start.len());
    if end == 0 {
        None
    } else {
        Some(&name_start[..end])
    }
}

/// Generate a low-priority Tool-Maker review draft from a `get_merged_proof` JSON object.
/// Never dispatches or executes external code.
pub fn extraction_draft(proof: &Value, threshold: usize) -> Result<Option<Value>, String> {
    let obj = proof
        .as_object()
        .ok_or_else(|| "merged proof must be a JSON object".to_string())?;
    if obj.get("status").and_then(Value::as_str) != Some("MERGED")
        || obj.get("backend").and_then(Value::as_str) != Some("lean")
        || obj.get("compiler_checked").and_then(Value::as_bool) != Some(true)
    {
        return Ok(None);
    }
    let Some(source) = obj.get("merged_source").and_then(Value::as_str) else {
        return Err("merged_source must be a string".into());
    };
    let Some(module_name) = obj.get("module_name").and_then(Value::as_str) else {
        return Err("module_name must be a string".into());
    };

    let lines: Vec<&str> = source.lines().collect();
    if lines.len() <= threshold {
        return Ok(None);
    }

    let mut candidates = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(name) = extract_lean_decl_name(line) {
            if name != "goal" && name != "main_goal" && name != module_name {
                candidates.push(json!({ "name": name, "line": idx + 1 }));
            }
        }
    }

    let sha256 = hex::encode(Sha256::digest(source.as_bytes()));
    Ok(Some(json!({
        "kind": "tool-maker",
        "priority": "low",
        "status": "draft",
        "module": module_name,
        "source_lines": lines.len(),
        "source_sha256": sha256,
        "candidates": candidates,
        "checks_required": [
            "Check for existing toolkit and search_verified_lemmas matches.",
            "Generalize in isolation with Mathlib only. Remove Main and task dependencies.",
            "Run audit_statements.py file --fail-on high on the candidate.",
            "Recompile and check #print axioms against propext, Classical.choice, Quot.sound.",
            "Require human review of scope and attribution before upstream submission.",
        ],
    })))
}
