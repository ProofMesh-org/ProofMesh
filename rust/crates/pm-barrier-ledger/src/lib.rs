//! Shared failure ledger, exact barrier matcher, and anti-hollow-reduction
//! promotion gate (#725 / S8).
//!
//! This crate is the single source of truth for the embedded 242 KB
//! `goldbach_frontier_failures.json` snapshot (a compact keyword projection of
//! the external `goldbach-frontier` failure ledger pinned at commit
//! `0a60c0de`, 351 entries / 335 index rows).  Both `pm-service` (MCP tools)
//! and `pm-parity-lab` (research loop) depend on it, so there is exactly one
//! ledger copy, one pinned normalised SHA-256, and one exact-ID / whole-token
//! / parity-shift-scoped matcher.
//!
//! Only `FALSE`/`BARRIER` hits are marked as blocking red flags; every
//! promotion decision is deterministic and offline.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::OnceLock;

pub const PARITY_CLASSES: [&str; 5] = [
    "parity_blind",
    "breaks_fixed_shift",
    "breaks_reflected_hN",
    "level_of_dist_gt_half",
    "harman_type_ii",
];

pub const SHIFT_REGIMES: [&str; 4] = ["fixed_h", "averaged_h", "sparse_N", "reflected_all_even_N"];

pub const REPRESENTATION_KINDS: [&str; 6] = [
    "dirichlet_conv",
    "fourier",
    "ramanujan_sum",
    "bilinear_matrix",
    "divisor_slice",
    "spectral_trace",
];

pub const LEDGER_SNAPSHOT_JSON: &str = include_str!("../snapshot/goldbach_frontier_failures.json");

/// CRLF-normalised SHA-256 of the single embedded ledger snapshot ("Round 2"
/// digest).  Any byte-level drift in the snapshot fails closed.
pub const LEDGER_SNAPSHOT_SHA256: &str =
    "f76f4d8c61116db5c91908e96638cf31bb3052b11461dcf8a200a432b492342c";

/// Normalises Windows checkouts (`\r\n` -> `\n`) so text digests match across platforms.
pub fn normalize_crlf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\r' && index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
            out.push(b'\n');
            index += 2;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    out
}

/// Lowercase hex SHA-256 of `bytes` after CRLF normalisation.
pub fn normalized_sha256_hex(bytes: &[u8]) -> String {
    let normalized = normalize_crlf(bytes);
    let digest = Sha256::digest(&normalized);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(char::from_digit(u32::from(byte >> 4), 16).expect("hex digit"));
        out.push(char::from_digit(u32::from(byte & 0x0f), 16).expect("hex digit"));
    }
    out
}

/// Normalised digest of the embedded ledger snapshot.
pub fn ledger_snapshot_sha256() -> String {
    normalized_sha256_hex(LEDGER_SNAPSHOT_JSON.as_bytes())
}

/// Fail-closed digest check for the embedded ledger snapshot.
pub fn verify_embedded_ledger_digest() -> Result<(), String> {
    let digest = ledger_snapshot_sha256();
    if digest != LEDGER_SNAPSHOT_SHA256 {
        return Err(format!(
            "embedded ledger snapshot digest mismatch: {digest} (expected {LEDGER_SNAPSHOT_SHA256})"
        ));
    }
    Ok(())
}

pub fn is_valid_parity_class(value: &str) -> bool {
    PARITY_CLASSES.contains(&value)
}

pub fn is_valid_shift_regime(value: &str) -> bool {
    SHIFT_REGIMES.contains(&value)
}

pub fn is_valid_representation_kind(value: &str) -> bool {
    REPRESENTATION_KINDS.contains(&value)
}

pub fn is_lowercase_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Reachability tier for promotion decisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReachabilityTier {
    InsufficientEvidence,
    R2OpenOrUnprovedConjecture,
    R1KnownLocalReduction,
    R0ClassicalEstablished,
}

impl ReachabilityTier {
    pub fn as_str(self) -> &'static str {
        match self {
            ReachabilityTier::R0ClassicalEstablished => "R0_classical_established",
            ReachabilityTier::R1KnownLocalReduction => "R1_known_local_reduction",
            ReachabilityTier::R2OpenOrUnprovedConjecture => "R2_open_or_unproved_conjecture",
            ReachabilityTier::InsufficientEvidence => "insufficient_evidence",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "R0_classical_established" | "R0ClassicalEstablished" => {
                Some(ReachabilityTier::R0ClassicalEstablished)
            }
            "R1_known_local_reduction" | "R1KnownLocalReduction" => {
                Some(ReachabilityTier::R1KnownLocalReduction)
            }
            "R2_open_or_unproved_conjecture" | "R2OpenOrUnprovedConjecture" => {
                Some(ReachabilityTier::R2OpenOrUnprovedConjecture)
            }
            "insufficient_evidence" | "InsufficientEvidence" => {
                Some(ReachabilityTier::InsufficientEvidence)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailureLedgerEntry {
    pub id: String,
    pub name: String,
    pub track: String,
    pub status: String,
    pub tags: Vec<String>,
    pub keywords: String,
}

impl FailureLedgerEntry {
    pub fn is_blocking(&self) -> bool {
        let upper = self.status.to_ascii_uppercase();
        upper.contains("FALSE") || upper.contains("BARRIER")
    }

    pub fn status_class(&self) -> &'static str {
        let upper = self.status.to_ascii_uppercase();
        if upper.contains("FALSE") {
            "FALSE"
        } else if upper.contains("BARRIER") {
            "BARRIER"
        } else {
            "ADVISORY"
        }
    }
}

#[derive(Clone, Debug)]
pub struct FailureLedgerSnapshot {
    pub source_repo: String,
    pub pinned_commit: String,
    pub entry_count: usize,
    pub entries: Vec<FailureLedgerEntry>,
}

impl FailureLedgerSnapshot {
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let value: Value = serde_json::from_str(raw)
            .map_err(|error| format!("invalid ledger snapshot JSON: {error}"))?;
        let source_repo = value
            .get("source_repo")
            .and_then(Value::as_str)
            .ok_or_else(|| "ledger snapshot missing source_repo".to_string())?
            .to_string();
        let pinned_commit = value
            .get("pinned_commit")
            .and_then(Value::as_str)
            .ok_or_else(|| "ledger snapshot missing pinned_commit".to_string())?
            .to_string();
        let raw_entries = value
            .get("entries")
            .and_then(Value::as_array)
            .ok_or_else(|| "ledger snapshot missing entries".to_string())?;
        let mut entries = Vec::with_capacity(raw_entries.len());
        let mut seen = BTreeSet::new();
        for raw_entry in raw_entries {
            let id = raw_entry
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "ledger snapshot entry missing id".to_string())?
                .to_string();
            if !seen.insert(id.clone()) {
                return Err(format!("duplicate ledger entry id {id}"));
            }
            let name = raw_entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let track = raw_entry
                .get("track")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let status = raw_entry
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let tags = raw_entry
                .get("tags")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let keywords = raw_entry
                .get("keywords")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            entries.push(FailureLedgerEntry {
                id,
                name,
                track,
                status,
                tags,
                keywords,
            });
        }
        let entry_count = entries.len();
        Ok(Self {
            source_repo,
            pinned_commit,
            entry_count,
            entries,
        })
    }
}

pub fn default_failure_ledger() -> &'static FailureLedgerSnapshot {
    static LEDGER: OnceLock<FailureLedgerSnapshot> = OnceLock::new();
    LEDGER.get_or_init(|| {
        verify_embedded_ledger_digest()
            .expect("embedded goldbach-frontier ledger snapshot must match its pinned digest");
        FailureLedgerSnapshot::from_json_str(LEDGER_SNAPSHOT_JSON)
            .expect("embedded goldbach-frontier ledger snapshot must be valid")
    })
}

/// Fallible loader used by callers that surface ledger errors instead of
/// panicking (e.g. the `pm-parity-lab` loop runner).  Verifies the pinned
/// normalised SHA-256 before parsing.
pub fn load_failure_ledger() -> Result<&'static FailureLedgerSnapshot, String> {
    verify_embedded_ledger_digest()?;
    Ok(default_failure_ledger())
}

fn is_stopword(token: &str) -> bool {
    matches!(
        token,
        "the"
            | "and"
            | "for"
            | "with"
            | "from"
            | "that"
            | "this"
            | "all"
            | "are"
            | "was"
            | "not"
            | "but"
            | "can"
            | "into"
            | "their"
            | "its"
            | "has"
            | "have"
            | "will"
            | "would"
            | "over"
            | "only"
            | "more"
            | "than"
            | "when"
            | "then"
            | "also"
            | "any"
            | "every"
            | "one"
            | "two"
            | "three"
            | "four"
            | "use"
            | "using"
            | "via"
            | "per"
            | "such"
            | "may"
            | "must"
            | "should"
            | "could"
            | "does"
            | "is"
            | "of"
            | "to"
            | "in"
            | "on"
            | "as"
            | "at"
            | "by"
            | "or"
            | "if"
            | "it"
            | "be"
            | "an"
            | "a"
            | "theorem"
            | "bound"
            | "bounds"
            | "identity"
            | "trivial"
            | "classical"
            | "explicit"
            | "constant"
            | "constants"
            | "family"
            | "candidate"
            | "true"
            | "reduction"
            | "even"
            | "large"
            | "sufficiently"
            | "small"
            | "lemma"
            | "lemmas"
            | "grid"
            | "rectangular"
            | "finite"
            | "combinatorial"
            | "combinatoric"
    )
}

fn tokenize_text(text: &str, filter_stopwords: bool) -> BTreeSet<String> {
    let mut tokens = BTreeSet::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            current.push(ch.to_ascii_lowercase());
        } else if !current.is_empty() {
            if current.len() >= 3 && (!filter_stopwords || !is_stopword(&current)) {
                tokens.insert(current.clone());
            }
            current.clear();
        }
    }
    if current.len() >= 3 && (!filter_stopwords || !is_stopword(&current)) {
        tokens.insert(current);
    }
    tokens
}

fn tokenize_route_text(text: &str) -> BTreeSet<String> {
    tokenize_text(text, true)
}

fn extract_barrier_ids(text: &str) -> BTreeSet<String> {
    let bytes = text.as_bytes();
    let mut ids = BTreeSet::new();
    let mut index = 0usize;
    while index + 4 < bytes.len() {
        if !matches!(bytes[index], b'F' | b'f') || bytes[index + 1] != b'-' {
            index += 1;
            continue;
        }
        let start = index;
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let mut segment_end = start + 2;
        while segment_end < bytes.len() && bytes[segment_end].is_ascii_alphanumeric() {
            segment_end += 1;
        }
        if before_ok
            && segment_end > start + 2
            && segment_end + 1 < bytes.len()
            && bytes[segment_end] == b'-'
            && bytes[segment_end + 1].is_ascii_digit()
        {
            let mut end = segment_end + 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
            if after_ok {
                ids.insert(String::from_utf8_lossy(&bytes[start..end]).to_ascii_uppercase());
            }
            index = end.max(index + 1);
        } else {
            index += 1;
        }
    }
    ids
}

#[derive(Clone, Debug, Default)]
pub struct RouteBarrierQuery {
    pub query: String,
    pub family_id: Option<String>,
    pub parity_class: Option<String>,
    pub shift_regime: Option<String>,
    pub missing_inputs: Vec<String>,
}

impl RouteBarrierQuery {
    pub fn new(query: &str) -> Self {
        Self {
            query: query.to_string(),
            ..Default::default()
        }
    }

    fn needles(&self) -> BTreeSet<String> {
        let mut needles = tokenize_route_text(&self.query);
        if let Some(family_id) = &self.family_id {
            needles.extend(tokenize_route_text(family_id));
        }
        for missing in &self.missing_inputs {
            needles.extend(tokenize_route_text(missing));
        }
        needles
    }

    fn ids(&self) -> BTreeSet<String> {
        let mut ids = extract_barrier_ids(&self.query);
        if let Some(family_id) = &self.family_id {
            ids.extend(extract_barrier_ids(family_id));
        }
        for missing in &self.missing_inputs {
            ids.extend(extract_barrier_ids(missing));
        }
        ids
    }
}

fn entry_scope_text(entry: &FailureLedgerEntry) -> String {
    format!("{} {}", entry.name, entry.keywords).to_ascii_lowercase()
}

fn entry_parity_scope(entry: &FailureLedgerEntry) -> BTreeSet<&'static str> {
    let text = entry_scope_text(entry);
    let mut scope = BTreeSet::new();
    if text.contains("parity-blind") || text.contains("parity blind") {
        scope.insert("parity_blind");
    }
    if text.contains("reflected") || text.contains("mobius") || text.contains("liouville") {
        scope.insert("breaks_reflected_hN");
    }
    if text.contains("bilinear")
        || text.contains("type ii")
        || text.contains("vaughan")
        || text.contains("harman")
        || text.contains("buchstab")
    {
        scope.insert("harman_type_ii");
    }
    if text.contains("level of distribution")
        || text.contains("bombieri")
        || text.contains("large sieve")
    {
        scope.insert("level_of_dist_gt_half");
    }
    if text.contains("fixed-shift") || text.contains("fixed shift") {
        scope.insert("breaks_fixed_shift");
    }
    scope
}

fn entry_shift_scope(entry: &FailureLedgerEntry) -> BTreeSet<&'static str> {
    let text = entry_scope_text(entry);
    let mut scope = BTreeSet::new();
    if text.contains("fixed-shift") || text.contains("fixed shift") {
        scope.insert("fixed_h");
    }
    scope
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BarrierHit {
    pub id: String,
    pub name: String,
    pub track: String,
    pub status: String,
    pub status_class: String,
    pub severity: String,
    pub flagged_red: bool,
    pub blocking: bool,
    pub matched_terms: Vec<String>,
    pub matched_count: usize,
}

impl BarrierHit {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "track": self.track,
            "status": self.status,
            "status_class": self.status_class,
            "severity": self.severity,
            "flagged_red": self.flagged_red,
            "blocking": self.blocking,
            "matched_terms": self.matched_terms,
            "matched_count": self.matched_count,
        })
    }
}

#[derive(Clone, Debug)]
pub struct BarrierRadarReport {
    pub query_terms: Vec<String>,
    pub query_ids: Vec<String>,
    pub scanned_entries: usize,
    pub blocking_entries: usize,
    pub filtered_out_by_scope: usize,
    pub parity_class: Option<String>,
    pub shift_regime: Option<String>,
    pub barrier_hits: Vec<BarrierHit>,
    pub red_flag: bool,
    pub ledger_source: String,
    pub ledger_pinned_commit: String,
    pub ledger_snapshot_sha256: String,
}

impl BarrierRadarReport {
    pub fn to_json(&self) -> Value {
        json!({
            "query_terms": self.query_terms,
            "query_ids": self.query_ids,
            "scanned_entries": self.scanned_entries,
            "blocking_entries": self.blocking_entries,
            "filtered_out_by_scope": self.filtered_out_by_scope,
            "parity_class": self.parity_class,
            "shift_regime": self.shift_regime,
            "barrier_hits": self.barrier_hits.iter().map(BarrierHit::to_json).collect::<Vec<_>>(),
            "red_flag": self.red_flag,
            "ledger_source": self.ledger_source,
            "ledger_pinned_commit": self.ledger_pinned_commit,
            "ledger_snapshot_sha256": self.ledger_snapshot_sha256,
        })
    }
}

const MAX_BARRIER_HITS: usize = 24;

/// Cross-match a route/parity query against the failure ledger.  Only
/// `FALSE`/`BARRIER` entries are emitted as red blocking `barrier_hits`.
pub fn check_route_barriers(
    query: &RouteBarrierQuery,
    ledger: &FailureLedgerSnapshot,
) -> BarrierRadarReport {
    let needles = query.needles();
    let query_ids = query.ids();
    let query_terms: Vec<String> = needles
        .iter()
        .cloned()
        .chain(query_ids.iter().cloned())
        .collect();
    let mut scored: Vec<(usize, BarrierHit)> = Vec::new();
    let mut blocking_entries = 0usize;
    let mut filtered_out_by_scope = 0usize;
    for entry in &ledger.entries {
        if entry.is_blocking() {
            blocking_entries += 1;
        }
        let mut in_scope = true;
        if let Some(parity_class) = &query.parity_class {
            let scope = entry_parity_scope(entry);
            if !scope.is_empty() && !scope.contains(parity_class.as_str()) {
                in_scope = false;
            }
        }
        if in_scope {
            if let Some(shift_regime) = &query.shift_regime {
                let scope = entry_shift_scope(entry);
                if !scope.is_empty() && !scope.contains(shift_regime.as_str()) {
                    in_scope = false;
                }
            }
        }
        if !in_scope {
            filtered_out_by_scope += 1;
            continue;
        }
        let haystack_text = format!(
            "{} {} {} {}",
            entry.id,
            entry.name,
            entry.tags.join(" "),
            entry.keywords
        );
        let haystack_tokens = tokenize_text(&haystack_text, false);
        let matched_terms: Vec<String> = needles
            .iter()
            .filter(|needle| haystack_tokens.contains(*needle))
            .cloned()
            .collect();
        let id_exact = query_ids.contains(&entry.id.to_ascii_uppercase());
        let strong_tokens = tokenize_text(&format!("{} {}", entry.id, entry.name), false);
        let strong_match = matched_terms
            .iter()
            .any(|term| strong_tokens.contains(term));
        if !id_exact && (matched_terms.len() < 2 || !strong_match) {
            continue;
        }
        if !entry.is_blocking() {
            continue;
        }
        let matched_terms = if id_exact {
            let mut with_id = vec![entry.id.clone()];
            with_id.extend(matched_terms);
            with_id
        } else {
            matched_terms
        };
        let blocking = true;
        let hit = BarrierHit {
            id: entry.id.clone(),
            name: entry.name.clone(),
            track: entry.track.clone(),
            status: entry.status.clone(),
            status_class: entry.status_class().to_string(),
            severity: "red_blocking".to_string(),
            flagged_red: true,
            blocking,
            matched_count: matched_terms.len(),
            matched_terms,
        };
        scored.push((hit.matched_count, hit));
    }
    scored.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.id.cmp(&right.1.id))
    });
    let barrier_hits: Vec<BarrierHit> = scored
        .into_iter()
        .take(MAX_BARRIER_HITS)
        .map(|(_, hit)| hit)
        .collect();
    let red_flag = !barrier_hits.is_empty();
    BarrierRadarReport {
        query_terms,
        query_ids: query_ids.into_iter().collect(),
        scanned_entries: ledger.entry_count,
        blocking_entries,
        filtered_out_by_scope,
        parity_class: query.parity_class.clone(),
        shift_regime: query.shift_regime.clone(),
        barrier_hits,
        red_flag,
        ledger_source: ledger.source_repo.clone(),
        ledger_pinned_commit: ledger.pinned_commit.clone(),
        ledger_snapshot_sha256: LEDGER_SNAPSHOT_SHA256.to_string(),
    }
}

pub fn check_route_barriers_default(query: &RouteBarrierQuery) -> BarrierRadarReport {
    check_route_barriers(query, default_failure_ledger())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingInputSpec {
    pub text: String,
    pub tier: ReachabilityTier,
    pub isolated: bool,
}

#[derive(Clone, Debug, Default)]
pub struct PromotionCandidate {
    pub candidate_id: String,
    pub family_id: String,
    pub parity_class: String,
    pub shift_regime: Option<String>,
    pub representation_kind: Option<String>,
    pub source_sha256: Option<String>,
    pub config_sha256: Option<String>,
    pub report_sha256: Option<String>,
    pub lean_reduction_skeleton: Option<String>,
    pub route_description: Option<String>,
    pub missing_inputs: Vec<MissingInputSpec>,
}

fn read_required_string(
    object: &Map<String, Value>,
    field: &str,
    reason_prefix: &str,
    reasons: &mut Vec<String>,
) -> Option<String> {
    match object.get(field) {
        None => {
            reasons.push(format!("missing_{reason_prefix}{field}"));
            None
        }
        Some(Value::Null) => {
            reasons.push(format!("null_{reason_prefix}{field}"));
            None
        }
        Some(Value::String(text)) if text.trim().is_empty() => {
            reasons.push(format!("empty_{reason_prefix}{field}"));
            None
        }
        Some(Value::String(text)) => Some(text.trim().to_string()),
        Some(_) => {
            reasons.push(format!("invalid_{reason_prefix}{field}"));
            None
        }
    }
}

fn read_optional_string(
    object: &Map<String, Value>,
    field: &str,
    reason_prefix: &str,
    reasons: &mut Vec<String>,
) -> Option<String> {
    match object.get(field) {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.trim().is_empty() => {
            reasons.push(format!("empty_{reason_prefix}{field}"));
            None
        }
        Some(Value::String(text)) => Some(text.trim().to_string()),
        Some(_) => {
            reasons.push(format!("invalid_{reason_prefix}{field}"));
            None
        }
    }
}

fn read_required_bool(
    object: &Map<String, Value>,
    field: &str,
    reason_prefix: &str,
    reasons: &mut Vec<String>,
) -> Option<bool> {
    match object.get(field) {
        None => {
            reasons.push(format!("missing_{reason_prefix}{field}"));
            None
        }
        Some(Value::Null) => {
            reasons.push(format!("null_{reason_prefix}{field}"));
            None
        }
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => {
            reasons.push(format!("invalid_{reason_prefix}{field}"));
            None
        }
    }
}

/// Parse a promotion candidate JSON object into the typed gate input.  Missing
/// fields, empty/null strings, unknown tiers and contradictory isolation flags
/// are returned as stable machine-readable reason codes instead of being
/// guessed or silently defaulted.
pub fn parse_promotion_candidate(raw: &str) -> Result<PromotionCandidate, Vec<String>> {
    let value: Value =
        serde_json::from_str(raw).map_err(|error| vec![format!("invalid_json: {error}")])?;
    let object = value
        .as_object()
        .ok_or_else(|| vec!["candidate_must_be_object".to_string()])?;
    let mut reasons: Vec<String> = Vec::new();
    let candidate_id = read_required_string(object, "candidate_id", "", &mut reasons);
    let family_id = read_required_string(object, "family_id", "", &mut reasons);
    let parity_class = read_required_string(object, "parity_class", "", &mut reasons);
    let shift_regime = read_optional_string(object, "shift_regime", "", &mut reasons);
    let representation_kind = read_optional_string(object, "representation_kind", "", &mut reasons);
    let source_sha256 = read_required_string(object, "source_sha256", "", &mut reasons);
    let config_sha256 = read_required_string(object, "config_sha256", "", &mut reasons);
    let report_sha256 = read_required_string(object, "report_sha256", "", &mut reasons);
    let lean_reduction_skeleton =
        read_optional_string(object, "lean_reduction_skeleton", "", &mut reasons);
    let route_description = read_optional_string(object, "route_description", "", &mut reasons);

    let mut missing_inputs = Vec::new();
    match object.get("missing_inputs") {
        None => reasons.push("missing_missing_inputs".to_string()),
        Some(Value::Null) => reasons.push("null_missing_inputs".to_string()),
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                let prefix = format!("missing_inputs[{index}].");
                let Some(item) = item.as_object() else {
                    reasons.push(format!("invalid_{prefix}item"));
                    continue;
                };
                let text = read_required_string(item, "text", &prefix, &mut reasons);
                let tier_raw = read_required_string(item, "tier", &prefix, &mut reasons);
                let isolated = read_required_bool(item, "isolated", &prefix, &mut reasons);
                let tier = tier_raw.as_deref().and_then(ReachabilityTier::parse);
                if tier_raw.is_some() && tier.is_none() {
                    reasons.push(format!("unknown_{prefix}tier"));
                }
                if let (Some(tier), Some(isolated)) = (tier, isolated) {
                    if isolated && tier != ReachabilityTier::R2OpenOrUnprovedConjecture {
                        reasons.push(format!("contradictory_{prefix}isolation"));
                    }
                }
                missing_inputs.push(MissingInputSpec {
                    text: text.unwrap_or_default(),
                    tier: tier.unwrap_or(ReachabilityTier::InsufficientEvidence),
                    isolated: isolated.unwrap_or(false),
                });
            }
        }
        Some(_) => reasons.push("invalid_missing_inputs".to_string()),
    }
    if !reasons.is_empty() {
        reasons.sort();
        reasons.dedup();
        return Err(reasons);
    }
    Ok(PromotionCandidate {
        candidate_id: candidate_id.unwrap_or_default(),
        family_id: family_id.unwrap_or_default(),
        parity_class: parity_class.unwrap_or_default(),
        shift_regime,
        representation_kind,
        source_sha256,
        config_sha256,
        report_sha256,
        lean_reduction_skeleton,
        route_description,
        missing_inputs,
    })
}

#[derive(Clone, Debug)]
pub struct PromotionDecision {
    pub allowed: bool,
    pub candidate_id: String,
    pub family_id: String,
    pub tier: ReachabilityTier,
    pub blocked_reasons: Vec<String>,
    pub barrier_hits: Vec<BarrierHit>,
    pub uniformity_warning: Option<String>,
}

impl PromotionDecision {
    pub fn to_json(&self) -> Value {
        json!({
            "allowed": self.allowed,
            "candidate_id": self.candidate_id,
            "family_id": self.family_id,
            "tier": self.tier.as_str(),
            "blocked_reasons": self.blocked_reasons,
            "barrier_hits": self.barrier_hits.iter().map(BarrierHit::to_json).collect::<Vec<_>>(),
            "uniformity_warning": self.uniformity_warning,
        })
    }
}

/// Route / family identifier rule shared with the toolkit catalog:
/// 1..=128 bytes, first byte alphanumeric, rest alphanumeric or `_ . -`.
pub fn is_valid_identifier(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

fn valid_family_id(value: &str) -> bool {
    is_valid_identifier(value)
}

fn check_digest(field: &str, value: Option<&str>, reasons: &mut Vec<String>) -> Option<String> {
    match value {
        None | Some("") => {
            reasons.push(format!("missing_{field}"));
            None
        }
        Some(digest) if !is_lowercase_sha256(digest) => {
            reasons.push(format!("invalid_{field}"));
            None
        }
        Some(digest) => Some(digest.to_string()),
    }
}

/// Evaluates the anti-hollow-reduction promotion gate and returns full details.
pub fn evaluate_promotion_candidate(
    candidate: &PromotionCandidate,
    active_task_family_ids: &BTreeSet<String>,
    ledger: &FailureLedgerSnapshot,
) -> PromotionDecision {
    let mut reasons: Vec<String> = Vec::new();
    if candidate.candidate_id.trim().is_empty() {
        reasons.push("missing_candidate_id".to_string());
    }
    if contains_local_path(&candidate.candidate_id)
        || candidate
            .route_description
            .as_deref()
            .is_some_and(contains_local_path)
        || candidate
            .lean_reduction_skeleton
            .as_deref()
            .is_some_and(contains_local_path)
        || candidate
            .missing_inputs
            .iter()
            .any(|missing| contains_local_path(&missing.text))
    {
        reasons.push("local_path_in_candidate".to_string());
    }
    if !valid_family_id(&candidate.family_id) {
        reasons.push("invalid_family_id".to_string());
    } else if active_task_family_ids.contains(&candidate.family_id) {
        reasons.push("duplicate_active_family_id".to_string());
    }
    if !is_valid_parity_class(&candidate.parity_class) {
        reasons.push("invalid_parity_class".to_string());
    } else if candidate.parity_class == "parity_blind" {
        reasons.push("parity_blind_candidate".to_string());
    }
    if let Some(shift_regime) = &candidate.shift_regime {
        if !is_valid_shift_regime(shift_regime) {
            reasons.push("invalid_shift_regime".to_string());
        }
    }
    if let Some(representation_kind) = &candidate.representation_kind {
        if !is_valid_representation_kind(representation_kind) {
            reasons.push("invalid_representation_kind".to_string());
        }
    }
    let source = check_digest(
        "source_sha256",
        candidate.source_sha256.as_deref(),
        &mut reasons,
    );
    let config = check_digest(
        "config_sha256",
        candidate.config_sha256.as_deref(),
        &mut reasons,
    );
    let report = check_digest(
        "report_sha256",
        candidate.report_sha256.as_deref(),
        &mut reasons,
    );
    if let (Some(source), Some(config), Some(report)) = (&source, &config, &report) {
        if source == config || config == report || source == report {
            reasons.push("digests_not_separated".to_string());
        }
    }
    let mut has_r2 = false;
    let mut has_r1 = false;
    for missing in &candidate.missing_inputs {
        if missing.text.trim().is_empty() {
            reasons.push("empty_missing_input_text".to_string());
        }
        if missing.isolated && missing.tier != ReachabilityTier::R2OpenOrUnprovedConjecture {
            reasons.push("contradictory_isolated_non_r2_missing_input".to_string());
        }
        match missing.tier {
            ReachabilityTier::R2OpenOrUnprovedConjecture => {
                has_r2 = true;
                if !missing.isolated {
                    reasons.push("unisolated_r2_missing_input".to_string());
                }
            }
            ReachabilityTier::R1KnownLocalReduction => has_r1 = true,
            ReachabilityTier::R0ClassicalEstablished => {}
            ReachabilityTier::InsufficientEvidence => {
                reasons.push("insufficient_evidence_missing_input".to_string());
            }
        }
    }
    let mut query = RouteBarrierQuery {
        query: format!(
            "{} {} {}",
            candidate.candidate_id,
            candidate.route_description.as_deref().unwrap_or(""),
            candidate.lean_reduction_skeleton.as_deref().unwrap_or("")
        ),
        family_id: if candidate.family_id.is_empty() {
            None
        } else {
            Some(candidate.family_id.clone())
        },
        parity_class: Some(candidate.parity_class.clone()),
        shift_regime: candidate.shift_regime.clone(),
        missing_inputs: candidate
            .missing_inputs
            .iter()
            .map(|missing| missing.text.clone())
            .collect(),
    };
    if query.query.trim().is_empty() {
        query.query = candidate.parity_class.clone();
    }
    let radar = check_route_barriers(&query, ledger);
    if radar.red_flag {
        reasons.push("blocking_barrier_hits".to_string());
    }
    let uniformity_warning = if candidate.shift_regime.as_deref() == Some("fixed_h") {
        Some(
            "fixed_h evidence does not establish uniformity over reflected_all_even_N targets"
                .to_string(),
        )
    } else {
        None
    };
    reasons.sort();
    reasons.dedup();
    let tier = if !reasons.is_empty() {
        ReachabilityTier::InsufficientEvidence
    } else if has_r2 {
        ReachabilityTier::R2OpenOrUnprovedConjecture
    } else if has_r1 {
        ReachabilityTier::R1KnownLocalReduction
    } else {
        ReachabilityTier::R0ClassicalEstablished
    };
    PromotionDecision {
        allowed: reasons.is_empty(),
        candidate_id: candidate.candidate_id.clone(),
        family_id: candidate.family_id.clone(),
        tier,
        blocked_reasons: reasons,
        barrier_hits: radar.barrier_hits,
        uniformity_warning,
    }
}

/// Public promotion gate: `Ok(decision)` only when every hard check passes.
pub fn validate_promotion_candidate(
    candidate: &PromotionCandidate,
    active_task_family_ids: &BTreeSet<String>,
    ledger: &FailureLedgerSnapshot,
) -> Result<PromotionDecision, Vec<String>> {
    let decision = evaluate_promotion_candidate(candidate, active_task_family_ids, ledger);
    if decision.allowed {
        Ok(decision)
    } else {
        Err(decision.blocked_reasons)
    }
}

/// Canonical local-path detector shared by the promotion gate and both
/// `pm-service` and `pm-parity-lab`.  Accepts only `&str`; every slice
/// boundary is derived from ASCII bytes.
pub fn contains_local_path(value: &str) -> bool {
    if value.contains("file://") {
        return true;
    }
    let bytes = value.as_bytes();
    let len = bytes.len();
    for index in 0..len {
        let at_boundary = index == 0
            || bytes[index - 1].is_ascii_whitespace()
            || matches!(bytes[index - 1], b'(' | b'"' | b'\'' | b'=');
        if !at_boundary {
            continue;
        }
        // Windows drive path: `C:\...` or `C:/...`
        if index + 3 < len
            && bytes[index].is_ascii_alphabetic()
            && bytes[index + 1] == b':'
            && matches!(bytes[index + 2], b'\\' | b'/')
            && !bytes[index + 3].is_ascii_whitespace()
        {
            return true;
        }
        // UNC path: `\\host\share`
        if index + 2 < len
            && bytes[index] == b'\\'
            && bytes[index + 1] == b'\\'
            && !bytes[index + 2].is_ascii_whitespace()
        {
            let rest = &value[index + 2..];
            let token = rest.split(char::is_whitespace).next().unwrap_or("");
            if token.contains('\\') {
                return true;
            }
        }
        // POSIX absolute path: `/dir/...` (not `//`) or `/file.ext`
        if bytes[index] == b'/'
            && index + 1 < len
            && !bytes[index + 1].is_ascii_whitespace()
            && bytes[index + 1] != b'/'
        {
            let rest = &value[index + 1..];
            let token = rest.split(char::is_whitespace).next().unwrap_or("");
            if let Some((first_segment, _)) = token.split_once('/') {
                if !first_segment.is_empty() {
                    return true;
                }
            }
            if [".lean", ".json", ".md", ".toml", ".txt", ".yaml", ".yml"]
                .iter()
                .any(|extension| token.ends_with(extension))
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_candidate() -> PromotionCandidate {
        PromotionCandidate {
            candidate_id: "parity-candidate-1".to_string(),
            family_id: "parity725-family-a".to_string(),
            parity_class: "harman_type_ii".to_string(),
            shift_regime: Some("reflected_all_even_N".to_string()),
            representation_kind: Some("dirichlet_conv".to_string()),
            source_sha256: Some("1".repeat(64)),
            config_sha256: Some("2".repeat(64)),
            report_sha256: Some("3".repeat(64)),
            lean_reduction_skeleton: Some("theorem reduction : True := trivial".to_string()),
            route_description: Some(
                "finite combinatorial parallelogram identity for a rectangular grid".to_string(),
            ),
            missing_inputs: vec![MissingInputSpec {
                text: "Classical Finset cardinality lemma".to_string(),
                tier: ReachabilityTier::R0ClassicalEstablished,
                isolated: false,
            }],
        }
    }

    #[test]
    fn embedded_ledger_matches_the_pinned_normalised_sha256() {
        // Raw byte length depends on the checkout's line endings; the pinned
        // contract is the CRLF-normalised length and digest.
        assert_eq!(
            normalize_crlf(LEDGER_SNAPSHOT_JSON.as_bytes()).len(),
            242_028
        );
        assert_eq!(ledger_snapshot_sha256(), LEDGER_SNAPSHOT_SHA256);
        verify_embedded_ledger_digest().expect("pinned digest");
        assert_eq!(
            load_failure_ledger().expect("ledger").entry_count,
            default_failure_ledger().entry_count
        );
        assert_eq!(
            default_failure_ledger().entries.len(),
            default_failure_ledger().entry_count
        );
    }

    #[test]
    fn embedded_ledger_loads_and_marks_false_barrier_red() {
        let ledger = default_failure_ledger();
        assert!(ledger.entry_count >= 335);
        assert_eq!(
            ledger.pinned_commit,
            "0a60c0de104087cd91536a95aa969d9b747a2ae6"
        );
        let mut query = RouteBarrierQuery::new("reflected Mobius Liouville parity");
        query.parity_class = Some("breaks_reflected_hN".to_string());
        query.shift_regime = Some("reflected_all_even_N".to_string());
        let radar = check_route_barriers(&query, ledger);
        assert!(radar.red_flag);
        assert!(!radar.barrier_hits.is_empty());
        for hit in &radar.barrier_hits {
            assert!(hit.blocking);
            assert!(hit.flagged_red);
            assert_eq!(hit.severity, "red_blocking");
            assert!(hit.status_class == "FALSE" || hit.status_class == "BARRIER");
        }
        assert!(radar.barrier_hits.iter().any(|hit| hit.id == "F-SN-010"));
    }

    #[test]
    fn hollow_reduction_with_unisolated_r2_is_blocked_one_hundred_percent() {
        let mut candidate = valid_candidate();
        candidate.route_description =
            Some("numerical parity control through 1e8 plus Lean skeleton".to_string());
        candidate.missing_inputs = vec![MissingInputSpec {
            text: "Uniform reflected estimate for fixed shifts and all sufficiently large even N"
                .to_string(),
            tier: ReachabilityTier::R2OpenOrUnprovedConjecture,
            isolated: false,
        }];
        let ledger = default_failure_ledger();
        let result = validate_promotion_candidate(&candidate, &BTreeSet::new(), ledger);
        let reasons = result.expect_err("hollow R2 reduction must be rejected");
        assert!(reasons.contains(&"unisolated_r2_missing_input".to_string()));
    }

    #[test]
    fn gate_blocks_missing_digests_duplicate_family_parity_blind_and_barriers() {
        let ledger = default_failure_ledger();
        let active = BTreeSet::from(["parity725-family-a".to_string()]);

        let mut candidate = valid_candidate();
        candidate.family_id = "parity725-family-a".to_string();
        let reasons = validate_promotion_candidate(&candidate, &active, ledger).unwrap_err();
        assert!(reasons.contains(&"duplicate_active_family_id".to_string()));

        let mut candidate = valid_candidate();
        candidate.parity_class = "parity_blind".to_string();
        let reasons =
            validate_promotion_candidate(&candidate, &BTreeSet::new(), ledger).unwrap_err();
        assert!(reasons.contains(&"parity_blind_candidate".to_string()));

        let mut candidate = valid_candidate();
        candidate.report_sha256 = None;
        let reasons =
            validate_promotion_candidate(&candidate, &BTreeSet::new(), ledger).unwrap_err();
        assert!(reasons.contains(&"missing_report_sha256".to_string()));

        let mut candidate = valid_candidate();
        candidate.source_sha256 = Some("4".repeat(64));
        candidate.config_sha256 = Some("4".repeat(64));
        let reasons =
            validate_promotion_candidate(&candidate, &BTreeSet::new(), ledger).unwrap_err();
        assert!(reasons.contains(&"digests_not_separated".to_string()));

        let mut candidate = valid_candidate();
        candidate.parity_class = "breaks_reflected_hN".to_string();
        candidate.shift_regime = Some("reflected_all_even_N".to_string());
        candidate.route_description =
            Some("reflected Mobius Liouville fixed-shift parity".to_string());
        let decision = evaluate_promotion_candidate(&candidate, &BTreeSet::new(), ledger);
        assert!(decision
            .blocked_reasons
            .contains(&"blocking_barrier_hits".to_string()));
        assert!(!decision.barrier_hits.is_empty());
    }

    #[test]
    fn clean_r0_candidate_passes_and_reports_tier_and_uniformity_warning() {
        let ledger = default_failure_ledger();
        let candidate = valid_candidate();
        let decision = validate_promotion_candidate(&candidate, &BTreeSet::new(), ledger)
            .expect("clean R0 candidate");
        assert_eq!(decision.tier, ReachabilityTier::R0ClassicalEstablished);
        assert!(decision.uniformity_warning.is_none());
        assert!(decision.allowed);

        let mut fixed = valid_candidate();
        fixed.family_id = "parity725-family-b".to_string();
        fixed.shift_regime = Some("fixed_h".to_string());
        let decision = validate_promotion_candidate(&fixed, &BTreeSet::new(), ledger).unwrap();
        assert!(decision.uniformity_warning.is_some());

        let mut isolated = valid_candidate();
        isolated.family_id = "parity725-family-c".to_string();
        isolated.missing_inputs.push(MissingInputSpec {
            text: "R2".to_string(),
            tier: ReachabilityTier::R2OpenOrUnprovedConjecture,
            isolated: true,
        });
        let decision = validate_promotion_candidate(&isolated, &BTreeSet::new(), ledger).unwrap();
        assert_eq!(decision.tier, ReachabilityTier::R2OpenOrUnprovedConjecture);
    }

    #[test]
    fn reachability_tier_round_trips() {
        for tier in [
            ReachabilityTier::R0ClassicalEstablished,
            ReachabilityTier::R1KnownLocalReduction,
            ReachabilityTier::R2OpenOrUnprovedConjecture,
            ReachabilityTier::InsufficientEvidence,
        ] {
            assert_eq!(ReachabilityTier::parse(tier.as_str()), Some(tier));
        }
        assert!(ReachabilityTier::parse("R9").is_none());
    }

    fn custom_entry(id: &str, name: &str, keywords: &str, status: &str) -> FailureLedgerEntry {
        FailureLedgerEntry {
            id: id.to_string(),
            name: name.to_string(),
            track: "single-n".to_string(),
            status: status.to_string(),
            tags: Vec::new(),
            keywords: keywords.to_string(),
        }
    }

    #[test]
    fn barrier_radar_uses_exact_ids_whole_tokens_and_applicability_scope() {
        let ledger = default_failure_ledger();
        let direct = check_route_barriers(&RouteBarrierQuery::new("F-SN-010"), ledger);
        assert!(direct.red_flag);
        assert!(direct.barrier_hits.iter().any(|hit| hit.id == "F-SN-010"));
        assert!(direct.barrier_hits.iter().all(|hit| hit.id == "F-SN-010"));
        assert!(direct.query_ids.iter().any(|id| id == "F-SN-010"));

        let custom = FailureLedgerSnapshot {
            source_repo: "test".to_string(),
            pinned_commit: "0".repeat(40),
            entry_count: 3,
            entries: vec![
                custom_entry("F-SN-010", "Exact target", "routing", "BARRIER"),
                custom_entry("F-SN-0100", "Exact target extended", "routing", "BARRIER"),
                custom_entry(
                    "F-SUB-001",
                    "Sumset exponent model growth row subset",
                    "sumset exponent model growth row",
                    "FALSE",
                ),
            ],
        };
        let short = check_route_barriers(&RouteBarrierQuery::new("F-SN-010"), &custom);
        assert_eq!(short.barrier_hits.len(), 1);
        assert_eq!(short.barrier_hits[0].id, "F-SN-010");
        let long = check_route_barriers(&RouteBarrierQuery::new("F-SN-0100"), &custom);
        assert_eq!(long.barrier_hits.len(), 1);
        assert_eq!(long.barrier_hits[0].id, "F-SN-0100");
        let whole_tokens =
            check_route_barriers(&RouteBarrierQuery::new("exp sum mod row set"), &custom);
        assert!(
            whole_tokens.barrier_hits.is_empty(),
            "substring fragments must not satisfy whole-token matching"
        );

        let mut query = RouteBarrierQuery::new("reflected Mobius Liouville parity");
        query.parity_class = Some("breaks_reflected_hN".to_string());
        query.shift_regime = Some("fixed_h".to_string());
        let reflected = check_route_barriers(&query, ledger);
        assert!(reflected
            .barrier_hits
            .iter()
            .any(|hit| hit.id == "F-SN-010"));

        let mut off_class = query.clone();
        off_class.parity_class = Some("harman_type_ii".to_string());
        let harman = check_route_barriers(&off_class, ledger);
        assert!(!harman.barrier_hits.iter().any(|hit| hit.id == "F-SN-010"));
        assert!(harman.filtered_out_by_scope > 0);

        let mut fixed_query =
            RouteBarrierQuery::new("S6 smooth rough classification Walsh at shift N");
        fixed_query.parity_class = Some("breaks_fixed_shift".to_string());
        fixed_query.shift_regime = Some("fixed_h".to_string());
        let fixed_hits = check_route_barriers(&fixed_query, ledger);
        assert!(fixed_hits
            .barrier_hits
            .iter()
            .any(|hit| hit.id == "F-SN-002"));
        fixed_query.shift_regime = Some("reflected_all_even_N".to_string());
        let all_even_hits = check_route_barriers(&fixed_query, ledger);
        assert!(!all_even_hits
            .barrier_hits
            .iter()
            .any(|hit| hit.id == "F-SN-002"));
    }

    #[test]
    fn insufficient_evidence_empty_text_and_contradictory_isolation_block() {
        let ledger = default_failure_ledger();
        let mut candidate = valid_candidate();
        candidate.missing_inputs = vec![MissingInputSpec {
            text: "Uniform reflected estimate".to_string(),
            tier: ReachabilityTier::InsufficientEvidence,
            isolated: false,
        }];
        let decision = evaluate_promotion_candidate(&candidate, &BTreeSet::new(), ledger);
        assert!(!decision.allowed);
        assert_eq!(decision.tier, ReachabilityTier::InsufficientEvidence);
        assert!(decision
            .blocked_reasons
            .contains(&"insufficient_evidence_missing_input".to_string()));

        let mut candidate = valid_candidate();
        candidate.missing_inputs[0].text = "   ".to_string();
        let decision = evaluate_promotion_candidate(&candidate, &BTreeSet::new(), ledger);
        assert!(decision
            .blocked_reasons
            .contains(&"empty_missing_input_text".to_string()));

        let mut candidate = valid_candidate();
        candidate.missing_inputs[0].isolated = true;
        let decision = evaluate_promotion_candidate(&candidate, &BTreeSet::new(), ledger);
        assert!(decision
            .blocked_reasons
            .contains(&"contradictory_isolated_non_r2_missing_input".to_string()));
    }

    #[test]
    fn parser_rejects_missing_empty_unknown_and_contradictory_fields() {
        let mut value = json!({
            "candidate_id": "parity-candidate-json",
            "family_id": "parity725-family-json",
            "parity_class": "harman_type_ii",
            "shift_regime": "reflected_all_even_N",
            "representation_kind": "dirichlet_conv",
            "source_sha256": "1".repeat(64),
            "config_sha256": "2".repeat(64),
            "report_sha256": "3".repeat(64),
            "lean_reduction_skeleton": "theorem reduction : True := trivial",
            "route_description": "finite combinatorial parallelogram identity for a rectangular grid",
            "missing_inputs": [{
                "text": "Classical Finset cardinality lemma",
                "tier": "R0_classical_established",
                "isolated": false
            }]
        });
        let parsed = parse_promotion_candidate(&value.to_string()).unwrap();
        assert_eq!(parsed.family_id, "parity725-family-json");
        assert!(
            validate_promotion_candidate(&parsed, &BTreeSet::new(), default_failure_ledger())
                .is_ok()
        );

        value.as_object_mut().unwrap().remove("source_sha256");
        let reasons = parse_promotion_candidate(&value.to_string()).unwrap_err();
        assert!(reasons.contains(&"missing_source_sha256".to_string()));

        value["source_sha256"] = json!("1".repeat(64));
        value["missing_inputs"][0]["text"] = json!("");
        let reasons = parse_promotion_candidate(&value.to_string()).unwrap_err();
        assert!(reasons
            .iter()
            .any(|reason| reason.contains("empty_missing_inputs[0].text")));

        value["missing_inputs"][0]["text"] = json!("Classical Finset cardinality lemma");
        value["missing_inputs"][0]["tier"] = json!("R9");
        let reasons = parse_promotion_candidate(&value.to_string()).unwrap_err();
        assert!(reasons
            .iter()
            .any(|reason| reason.contains("unknown_missing_inputs[0].tier")));

        value["missing_inputs"][0]["tier"] = json!("R1_known_local_reduction");
        value["missing_inputs"][0]["isolated"] = json!(true);
        let reasons = parse_promotion_candidate(&value.to_string()).unwrap_err();
        assert!(reasons
            .iter()
            .any(|reason| reason.contains("contradictory_missing_inputs[0].isolation")));
    }
}
