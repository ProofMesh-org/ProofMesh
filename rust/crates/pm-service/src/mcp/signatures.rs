//! Scoped offline Lean signature index (`get_allowed_import_signatures`, `search_task_imports`)
//! aligned with `proofmesh/signatures.py`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

pub const PAGE_BYTES: usize = 8192;
pub const MAX_QUERY_BYTES: usize = 256;
pub const DEFAULT_RESULTS: i64 = 5;
pub const MAX_RESULTS: i64 = 20;

const HINT_MISSING_INDEX: &str = "No signature index is registered for this module yet. \
Ask the Host operator to prepare and register a signature index for the current dependency \
baseline. Until then use search_task_imports or the module's public Lean sources for names.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureError {
    Permission(String),
    BadRequest(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureDecl {
    pub module: String,
    pub name: String,
    #[serde(rename = "type")]
    pub decl_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docstring: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub axioms: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default)]
pub struct SignatureIndex {
    pub revision: Option<String>,
    pub modules: BTreeMap<String, Vec<SignatureDecl>>,
}

pub fn is_valid_module_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name.split('.').all(|part| {
            let mut bytes = part.bytes();
            bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

pub fn is_grh_base_import(name: &str) -> bool {
    matches!(name, "Main" | "Statements") || name.starts_with("Lib.") || name.starts_with("New.")
}

pub fn is_base_import(name: &str) -> bool {
    name == "Mathlib" || name.starts_with("Mathlib.") || is_grh_base_import(name)
}

pub fn extension_module(name: &str) -> bool {
    is_valid_module_name(name)
        && !is_base_import(name)
        && !matches!(
            name.split('.').next(),
            Some("Init" | "Lean" | "Std" | "Lake")
        )
}

pub fn index_module(name: &str) -> bool {
    extension_module(name) || (is_valid_module_name(name) && is_base_import(name))
}

pub fn in_scope(module: &str, allowed: &[String], target: &str) -> bool {
    if module == target {
        return false;
    }
    let has_mathlib = allowed.iter().any(|a| a == "Mathlib");
    let has_grh = allowed.iter().any(|a| a == "ResearchSupport.GRH");
    allowed.iter().any(|a| a == module)
        || (has_mathlib && (module.starts_with("Mathlib.") || is_grh_base_import(module)))
        || (has_grh && module.starts_with("ResearchSupport.GRHSource."))
}

pub fn signature_index_ready(index: &SignatureIndex, module: &str) -> bool {
    if module == "Mathlib" {
        return index
            .modules
            .keys()
            .any(|name| name == "Mathlib" || name.starts_with("Mathlib."));
    }
    if module == "ResearchSupport.GRH" {
        return index.modules.contains_key(module)
            || index
                .modules
                .keys()
                .any(|name| name.starts_with("ResearchSupport.GRHSource."));
    }
    index.modules.contains_key(module)
}

fn is_valid_revision(rev: &str) -> bool {
    let bytes = rev.as_bytes();
    (1..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Detect embedded local filesystem paths while ignoring mathematical fractions like `/2`.
pub fn contains_local_path(value: &str) -> bool {
    if value.contains("file://") {
        return true;
    }
    let bytes = value.as_bytes();
    let len = bytes.len();
    for i in 0..len {
        let at_boundary = i == 0
            || bytes[i - 1].is_ascii_whitespace()
            || matches!(bytes[i - 1], b'(' | b'"' | b'\'' | b'=');
        if !at_boundary {
            continue;
        }
        // Windows drive path: `C:\...` or `C:/...`
        if i + 2 < len
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && matches!(bytes[i + 2], b'\\' | b'/')
            && i + 3 < len
            && !bytes[i + 3].is_ascii_whitespace()
        {
            return true;
        }
        // UNC path: `\\host\share`
        if i + 2 < len
            && bytes[i] == b'\\'
            && bytes[i + 1] == b'\\'
            && !bytes[i + 2].is_ascii_whitespace()
        {
            let rest = &value[i + 2..];
            let token = rest.split(char::is_whitespace).next().unwrap_or("");
            if token.contains('\\') {
                return true;
            }
        }
        // POSIX absolute path: `/dir/...` (not `//` rational division) or `/file.ext`
        if bytes[i] == b'/'
            && i + 1 < len
            && !bytes[i + 1].is_ascii_whitespace()
            && bytes[i + 1] != b'/'
        {
            let rest = &value[i + 1..];
            let token = rest.split(char::is_whitespace).next().unwrap_or("");
            if let Some((first_seg, _)) = token.split_once('/') {
                if !first_seg.is_empty() {
                    return true;
                }
            }
            if [".lean", ".json", ".md", ".toml", ".txt", ".yaml", ".yml"]
                .iter()
                .any(|ext| token.ends_with(ext))
            {
                return true;
            }
        }
    }
    false
}

fn minimal_signature(row: &SignatureDecl) -> Value {
    json!({
        "module": row.module,
        "name": row.name,
        "type": Value::Null,
        "type_omitted": "byte_limit",
    })
}

/// Byte length matching Python `len(json.dumps(val, ensure_ascii=False).encode("utf-8"))`
/// with default separators `(", ", ": ")`.
pub(crate) fn json_bytes(val: &Value) -> usize {
    match val {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => serde_json::to_string(s).map_or(2, |encoded| encoded.len()),
        Value::Array(arr) => {
            if arr.is_empty() {
                2
            } else {
                2 + arr.iter().map(json_bytes).sum::<usize>() + 2 * (arr.len() - 1)
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                2
            } else {
                2 + map
                    .iter()
                    .map(|(k, v)| {
                        serde_json::to_string(k).map_or(2, |encoded| encoded.len())
                            + 2
                            + json_bytes(v)
                    })
                    .sum::<usize>()
                    + 2 * (map.len() - 1)
            }
        }
    }
}

/// Tokenize aligned with Python `re.findall(r"\w+|[^\w\s]+", needle)`.
pub(crate) fn tokenize_needle(needle: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut current_is_word: Option<bool> = None;

    for ch in needle.chars() {
        if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
                current_is_word = None;
            }
            continue;
        }
        let is_word = ch.is_alphanumeric() || ch == '_';
        if current_is_word == Some(is_word) {
            current.push(ch);
        } else {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            current.push(ch);
            current_is_word = Some(is_word);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn collapse_whitespace_lower(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn match_rank(row: &SignatureDecl, needle: &str, tokens: &[String]) -> Option<u8> {
    let name = row.name.to_lowercase();
    if name == needle || name.ends_with(&format!(".{needle}")) {
        return Some(0);
    }
    if name.contains(needle) {
        return Some(1);
    }
    let typ = collapse_whitespace_lower(&row.decl_type);
    if typ.contains(needle) {
        return Some(2);
    }
    let mut haystack = format!("{name} {typ}");
    if !tokens.is_empty() && tokens.iter().all(|t| haystack.contains(t.as_str())) {
        return Some(3);
    }
    if let Some(ref doc_raw) = row.docstring {
        let doc = collapse_whitespace_lower(doc_raw);
        if !doc.is_empty() {
            if doc.contains(needle) {
                return Some(4);
            }
            haystack.push(' ');
            haystack.push_str(&doc);
            if !tokens.is_empty() && tokens.iter().all(|t| haystack.contains(t.as_str())) {
                return Some(5);
            }
        }
    }
    None
}

impl SignatureIndex {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_path(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read signature index {}: {e}", path.display()))?;
        Self::from_json_str(&raw)
    }

    /// Build a task-scoped signature index by merging `trusted_module_versions`
    /// snapshots onto the base (non-extension) index, matching `TrustedModuleRegistry.signature_index`.
    pub fn for_task(&self, trusted_module_versions_json: &str) -> Result<Self, String> {
        let trimmed = trusted_module_versions_json.trim();
        if trimmed.is_empty() || trimmed == "{}" {
            return Ok(self.clone());
        }
        let snapshot: Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("invalid trusted_module_versions json: {e}"))?;
        let Some(modules_obj) = snapshot.get("modules").and_then(Value::as_object) else {
            return Ok(self.clone());
        };
        if modules_obj.is_empty() {
            return Ok(self.clone());
        }
        let mut index = Self::empty();
        let rev_input = json!([self.revision, snapshot]).to_string();
        index.revision = Some(hex::encode(Sha256::digest(rev_input.as_bytes())));
        for (name, rows) in &self.modules {
            if !extension_module(name) {
                index.modules.insert(name.clone(), rows.clone());
            }
        }
        for (mod_name, entry) in modules_obj {
            if !extension_module(mod_name) {
                return Err(format!(
                    "invalid extension module in trusted_module_versions: {mod_name}"
                ));
            }
            let path_str = entry
                .get("signature_index_path")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("missing signature_index_path for {mod_name}"))?;
            let source = Self::from_path(Path::new(path_str))?;
            if let Some(rows) = source.modules.get(mod_name) {
                index.modules.insert(mod_name.clone(), rows.clone());
            }
        }
        Ok(index)
    }

    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let catalog: Value =
            serde_json::from_str(raw).map_err(|e| format!("invalid signature index json: {e}"))?;
        let Some(obj) = catalog.as_object() else {
            return Err("expected revision and modules in signature index".into());
        };
        if obj.len() != 2 || !obj.contains_key("revision") || !obj.contains_key("modules") {
            return Err("expected revision and modules in signature index".into());
        }
        let revision = obj["revision"]
            .as_str()
            .filter(|r| is_valid_revision(r))
            .ok_or_else(|| "invalid signature index revision".to_string())?
            .to_string();
        let modules_obj = obj["modules"]
            .as_object()
            .ok_or_else(|| "expected signature index modules".to_string())?;

        let mut modules = BTreeMap::new();
        for (module, decls_val) in modules_obj {
            if !index_module(module) {
                return Err("invalid signature index module".into());
            }
            let decls = decls_val
                .as_array()
                .ok_or_else(|| "invalid signature index module".to_string())?;
            let mut rows = Vec::with_capacity(decls.len());
            for decl in decls {
                let d = decl
                    .as_object()
                    .ok_or_else(|| "expected a declaration name and type".to_string())?;
                if !d.contains_key("name")
                    || !d.contains_key("type")
                    || d.keys().any(|k| {
                        !matches!(
                            k.as_str(),
                            "name" | "type" | "axioms" | "channel" | "kind" | "docstring"
                        )
                    })
                {
                    return Err("expected a declaration name and type".into());
                }
                let name = d["name"]
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 1024)
                    .ok_or_else(|| "invalid declaration in signature index".to_string())?;
                let typ = d["type"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "invalid declaration in signature index".to_string())?;
                let mut row = SignatureDecl {
                    module: module.clone(),
                    name: name.to_string(),
                    decl_type: typ.to_string(),
                    channel: None,
                    kind: None,
                    docstring: None,
                    axioms: None,
                };
                if let Some(v) = d.get("channel") {
                    let s = v
                        .as_str()
                        .filter(|s| s.len() <= 2048)
                        .ok_or_else(|| "invalid declaration metadata".to_string())?;
                    if !contains_local_path(s) {
                        row.channel = Some(s.to_string());
                    }
                }
                if let Some(v) = d.get("kind") {
                    let s = v
                        .as_str()
                        .filter(|s| s.len() <= 2048)
                        .ok_or_else(|| "invalid declaration metadata".to_string())?;
                    if !contains_local_path(s) {
                        row.kind = Some(s.to_string());
                    }
                }
                if let Some(v) = d.get("docstring") {
                    let s = v
                        .as_str()
                        .filter(|s| s.len() <= 2048)
                        .ok_or_else(|| "invalid declaration metadata".to_string())?;
                    if !contains_local_path(s) {
                        row.docstring = Some(s.to_string());
                    }
                }
                if let Some(ax_val) = d.get("axioms") {
                    let arr = ax_val
                        .as_array()
                        .filter(|a| a.len() <= 64)
                        .ok_or_else(|| "invalid declaration axioms".to_string())?;
                    let mut axioms = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item
                            .as_str()
                            .filter(|s| s.len() <= 1024)
                            .ok_or_else(|| "invalid declaration axioms".to_string())?;
                        axioms.push(s.to_string());
                    }
                    if !axioms.iter().any(|a| contains_local_path(a)) {
                        row.axioms = Some(axioms);
                    }
                }
                rows.push(row);
            }
            rows.sort_by(|a, b| a.name.cmp(&b.name));
            modules.insert(module.clone(), rows);
        }
        Ok(Self {
            revision: Some(revision),
            modules,
        })
    }

    pub fn page(
        &self,
        allowed: &[String],
        target: &str,
        module_name: Option<&str>,
        offset: i64,
    ) -> Result<Value, SignatureError> {
        if offset < 0 {
            return Err(SignatureError::BadRequest(
                "offset must be a nonnegative 63-bit integer".into(),
            ));
        }
        let module_list: Vec<&str> = if let Some(m) = module_name {
            if !index_module(m) || !in_scope(m, allowed, target) {
                return Err(SignatureError::Permission(
                    "module is outside the task signature scope".into(),
                ));
            }
            if !self.modules.contains_key(m) {
                return Ok(json!({
                    "revision": self.revision,
                    "signatures": [],
                    "next_offset": Value::Null,
                    "hint": HINT_MISSING_INDEX,
                }));
            }
            vec![m]
        } else {
            self.modules
                .keys()
                .filter(|m| in_scope(m, allowed, target))
                .map(String::as_str)
                .collect()
        };

        let mut all_rows: Vec<&SignatureDecl> = Vec::new();
        for m in module_list {
            if let Some(rows) = self.modules.get(m) {
                all_rows.extend(rows.iter());
            }
        }

        let mut result = json!({
            "revision": self.revision,
            "signatures": [],
            "next_offset": Value::Null,
        });
        let total = all_rows.len();
        let offset_usize = usize::try_from(offset).unwrap_or(usize::MAX);
        if offset_usize >= total {
            return Ok(result);
        }

        let mut sigs: Vec<Value> = Vec::new();
        let mut next_cursor: Value = Value::Null;
        for (idx, row) in all_rows.iter().enumerate().skip(offset_usize) {
            let cursor = if idx + 1 < total {
                json!(idx + 1)
            } else {
                Value::Null
            };
            let mut row_val = json!(row);
            let single_probe = json!({
                "revision": self.revision,
                "signatures": [row_val.clone()],
                "next_offset": cursor,
            });
            if json_bytes(&single_probe) > PAGE_BYTES {
                row_val = minimal_signature(row);
            }
            let mut candidate_sigs = sigs.clone();
            candidate_sigs.push(row_val.clone());
            let candidate = json!({
                "revision": self.revision,
                "signatures": candidate_sigs,
                "next_offset": cursor,
            });
            if json_bytes(&candidate) > PAGE_BYTES {
                break;
            }
            sigs.push(row_val);
            next_cursor = cursor;
        }
        result["signatures"] = Value::Array(sigs);
        result["next_offset"] = next_cursor;
        Ok(result)
    }

    pub fn search(
        &self,
        allowed: &[String],
        target: &str,
        query: &str,
        limit: i64,
        module_prefix: Option<&str>,
        offset: i64,
    ) -> Result<Value, SignatureError> {
        if query.trim().is_empty() || query.len() > MAX_QUERY_BYTES {
            return Err(SignatureError::BadRequest(format!(
                "query must be 1 to {MAX_QUERY_BYTES} UTF-8 bytes"
            )));
        }
        if !(1..=MAX_RESULTS).contains(&limit) {
            return Err(SignatureError::BadRequest(format!(
                "limit must be an integer from 1 to {MAX_RESULTS}"
            )));
        }
        if offset < 0 {
            return Err(SignatureError::BadRequest(
                "offset must be a nonnegative 63-bit integer".into(),
            ));
        }
        if let Some(prefix) = module_prefix {
            if !index_module(prefix) || !in_scope(prefix, allowed, target) {
                return Err(SignatureError::Permission(
                    "module is outside the task signature scope".into(),
                ));
            }
        }

        let needle = collapse_whitespace_lower(query);
        let tokens = tokenize_needle(&needle);
        let mut matches: Vec<(u8, &str, &SignatureDecl)> = Vec::new();
        for (module, rows) in &self.modules {
            if !in_scope(module, allowed, target) {
                continue;
            }
            if let Some(prefix) = module_prefix {
                if module != prefix && !module.starts_with(&format!("{prefix}.")) {
                    continue;
                }
            }
            for row in rows {
                if let Some(rank) = match_rank(row, &needle, &tokens) {
                    matches.push((rank, module.as_str(), row));
                }
            }
        }
        matches.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(b.1))
                .then_with(|| a.2.name.cmp(&b.2.name))
        });

        let mut result = json!({
            "revision": self.revision,
            "signatures": [],
            "next_offset": Value::Null,
        });
        let total = matches.len();
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        if start >= total {
            return Ok(result);
        }
        let end = start.saturating_add(limit as usize).min(total);
        let mut sigs: Vec<Value> = Vec::new();
        let mut next_cursor: Value = Value::Null;
        for (idx, (_, _, row)) in matches[..end].iter().enumerate().skip(start) {
            let cursor = if idx + 1 < total {
                json!(idx + 1)
            } else {
                Value::Null
            };
            let mut row_val = json!(row);
            let mut candidate_sigs = sigs.clone();
            candidate_sigs.push(row_val.clone());
            let mut candidate = json!({
                "revision": self.revision,
                "signatures": candidate_sigs,
                "next_offset": cursor,
            });
            if json_bytes(&candidate) > PAGE_BYTES {
                if !sigs.is_empty() {
                    break;
                }
                row_val = minimal_signature(row);
                candidate = json!({
                    "revision": self.revision,
                    "signatures": [row_val.clone()],
                    "next_offset": cursor,
                });
            }
            if json_bytes(&candidate) > PAGE_BYTES {
                break;
            }
            sigs.push(row_val);
            next_cursor = cursor;
        }
        result["signatures"] = Value::Array(sigs);
        result["next_offset"] = next_cursor;
        Ok(result)
    }
}
