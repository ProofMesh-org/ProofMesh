//! Canonical success-case index: data model, deterministic SHA-256, loading,
//! and the read-only search used by MCP `search_success_cases`.

use crate::profiles::TargetProfile;
use crate::scoring::{build_pair_map, round6, score_case};
use crate::techniques::{is_proof_role, is_technique, TECHNIQUES};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

pub const INDEX_SCHEMA_VERSION: u32 = 1;
pub const INDEX_GENERATOR: &str = "pm-success-miner";
pub const MAX_INDEX_BYTES: u64 = 256 * 1024 * 1024;

pub const SEARCH_LIMIT_DEFAULT: usize = 10;
pub const SEARCH_LIMIT_MAX: usize = 50;
pub const SEARCH_QUERY_MAX_BYTES: usize = 256;

pub const SEARCH_POLICY: &str = "Read-only success-case search over statically indexed Lean declarations. \
    A hit is a technique-transfer lead, never a proof authority or an importable module; Lean \
    verification in the target task remains the only authority. When exclude_grh=true every \
    returned case is unconditional and has assumes_grh=false, assumes_rh=false and assumes_eh=false.";

#[derive(Debug, Clone)]
pub struct IndexError(pub String);

impl std::fmt::Display for IndexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for IndexError {}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// One successful theorem/lemma declaration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CaseRecord {
    pub id: String,
    /// Path relative to the corpus root, always `/`-separated.
    pub file_path: String,
    /// `goldbach_conjectures` | `goldbach_research_support` | `toolkit`.
    pub corpus_source: String,
    pub namespace: String,
    pub decl_name: String,
    pub qualified_name: String,
    /// `theorem` | `lemma`.
    pub kind: String,
    pub line_no: u64,
    pub signature_excerpt: String,
    pub imports: Vec<String>,
    pub unconditional: bool,
    pub assumes_grh: bool,
    pub assumes_rh: bool,
    pub assumes_eh: bool,
    pub techniques: Vec<String>,
    pub proof_role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SourceStats {
    pub files_scanned: u64,
    pub files_indexed: u64,
    pub files_excluded_sorry: u64,
    pub files_excluded_axiom: u64,
    pub files_unreadable: u64,
    pub declarations: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct CorpusStats {
    pub files_scanned: u64,
    pub files_indexed: u64,
    pub files_excluded_sorry: u64,
    pub files_excluded_axiom: u64,
    pub files_unreadable: u64,
    pub bytes_scanned: u64,
    pub declarations: u64,
    pub unconditional_declarations: u64,
    pub conditional_declarations: u64,
    pub assumes_grh_declarations: u64,
    pub assumes_rh_declarations: u64,
    pub assumes_eh_declarations: u64,
    pub sources: BTreeMap<String, SourceStats>,
    pub technique_counts: BTreeMap<String, u64>,
    pub proof_role_counts: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct AssumptionStats {
    pub unconditional: u64,
    pub conditional: u64,
    pub assumes_grh: u64,
    pub assumes_rh: u64,
    pub assumes_eh: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BigramEntry {
    pub techniques: [String; 2],
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrigramEntry {
    pub techniques: [String; 3],
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Cooccurrence {
    /// All non-zero technique bigrams, ordered by count descending then lexicographically.
    pub bigrams: Vec<BigramEntry>,
    /// All non-zero technique trigrams, ordered by count descending then lexicographically.
    pub trigrams: Vec<TrigramEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuccessIndex {
    pub schema_version: u32,
    pub generator: String,
    pub generator_version: String,
    pub corpus: CorpusStats,
    pub assumptions: AssumptionStats,
    pub cases: Vec<CaseRecord>,
    pub technique_inverted_index: BTreeMap<String, Vec<u32>>,
    pub cooccurrence: Cooccurrence,
    pub canonical_sha256: String,
}

/// Serialization view with the digest blanked; never constructed with data of its own.
#[derive(Serialize)]
struct SuccessIndexDigestView<'a> {
    schema_version: u32,
    generator: &'a str,
    generator_version: &'a str,
    corpus: &'a CorpusStats,
    assumptions: &'a AssumptionStats,
    cases: &'a [CaseRecord],
    technique_inverted_index: &'a BTreeMap<String, Vec<u32>>,
    cooccurrence: &'a Cooccurrence,
    canonical_sha256: &'a str,
}

impl SuccessIndex {
    /// Compact JSON of this index with `canonical_sha256` replaced by the
    /// empty string.
    fn canonical_view_bytes(&self) -> Vec<u8> {
        let view = SuccessIndexDigestView {
            schema_version: self.schema_version,
            generator: &self.generator,
            generator_version: &self.generator_version,
            corpus: &self.corpus,
            assumptions: &self.assumptions,
            cases: &self.cases,
            technique_inverted_index: &self.technique_inverted_index,
            cooccurrence: &self.cooccurrence,
            canonical_sha256: "",
        };
        serde_json::to_vec(&view).expect("success index serializes")
    }

    /// SHA-256 over the compact JSON of this index with `canonical_sha256`
    /// replaced by the empty string.
    pub fn compute_canonical_sha256(&self) -> String {
        sha256_hex(&self.canonical_view_bytes())
    }

    /// Fill in `canonical_sha256` from the current contents.
    pub fn finalize(mut self) -> Self {
        self.canonical_sha256 = self.compute_canonical_sha256();
        self
    }

    pub fn verify(&self) -> Result<(), String> {
        if self.schema_version != INDEX_SCHEMA_VERSION {
            return Err(format!(
                "unsupported success index schema_version {} (expected {})",
                self.schema_version, INDEX_SCHEMA_VERSION
            ));
        }
        let expected = self.compute_canonical_sha256();
        if expected != self.canonical_sha256 {
            return Err(format!(
                "success index canonical_sha256 mismatch: stored {}, recomputed {}",
                self.canonical_sha256, expected
            ));
        }
        Ok(())
    }

    pub fn to_canonical_json(&self) -> String {
        let mut bytes = self.canonical_view_bytes();
        let digest = if self.canonical_sha256.len() == 64 {
            self.canonical_sha256.clone()
        } else {
            sha256_hex(&bytes)
        };
        let needle = b"\"canonical_sha256\":\"\"";
        if let Some(pos) = bytes
            .windows(needle.len())
            .position(|window| window == needle)
        {
            let replacement = format!("\"canonical_sha256\":\"{digest}\"");
            let mut out = Vec::with_capacity(bytes.len() + digest.len());
            out.extend_from_slice(&bytes[..pos]);
            out.extend_from_slice(replacement.as_bytes());
            out.extend_from_slice(&bytes[pos + needle.len()..]);
            bytes = out;
        }
        String::from_utf8(bytes).expect("canonical success index is valid utf-8")
    }

    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let index: SuccessIndex =
            serde_json::from_str(raw).map_err(|e| format!("invalid success index json: {e}"))?;
        index.verify()?;
        Ok(index)
    }

    pub fn from_path(path: &Path) -> Result<Self, String> {
        let metadata = std::fs::metadata(path)
            .map_err(|e| format!("cannot stat success index {}: {e}", path.display()))?;
        if !metadata.is_file() {
            return Err(format!(
                "success index {} is not a regular file",
                path.display()
            ));
        }
        if metadata.len() > MAX_INDEX_BYTES {
            return Err(format!(
                "success index {} is {} bytes (max {MAX_INDEX_BYTES})",
                path.display(),
                metadata.len()
            ));
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read success index {}: {e}", path.display()))?;
        Self::from_json_str(&raw)
    }

    pub fn write_to_path(&self, path: &Path) -> Result<(), String> {
        let bytes = self.to_canonical_json().into_bytes();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create {}: {e}", parent.display()))?;
            }
        }
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let mut name = path
            .file_name()
            .ok_or("missing index file name")?
            .to_owned();
        name.push(format!(".{}.{}.tmp", std::process::id(), seq));
        let tmp = path.with_file_name(name);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("create {}: {e}", tmp.display()))?;
        let result = file.write_all(&bytes).and_then(|_| file.sync_all());
        drop(file);
        result.and_then(|_| fs::rename(&tmp, path)).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("write success index {}: {e}", path.display())
        })
    }

    /// The compact built-in fixture selected when no external index is configured.
    pub fn builtin() -> Self {
        crate::fixture::builtin_index()
    }

    /// Total count of indexed cases carrying `technique`.
    pub fn technique_count(&self, technique: &str) -> u64 {
        self.technique_inverted_index
            .get(technique)
            .map(|ids| ids.len() as u64)
            .unwrap_or(0)
    }

    pub fn search(&self, request: &SearchRequest) -> Result<SearchResponse, String> {
        request.validate()?;
        let query_terms = tokenize_query(&request.query)?;
        let profile = request
            .target_profile
            .as_deref()
            .map(|name| TargetProfile::builtin(name).expect("validated target_profile"));
        let pairs = build_pair_map(&self.cooccurrence);
        let mut hits: Vec<SearchHit> = Vec::new();
        for case in &self.cases {
            if request.exclude_grh && !case.unconditional {
                continue;
            }
            if let Some(role) = &request.proof_role {
                if case.proof_role != *role {
                    continue;
                }
            }
            if !request
                .techniques
                .iter()
                .all(|t| case.techniques.iter().any(|ct| ct == t))
            {
                continue;
            }
            let haystack = search_haystack(case);
            let matched_query_terms: Vec<String> = query_terms
                .iter()
                .filter(|term| haystack.contains(term.as_str()))
                .cloned()
                .collect();
            if matched_query_terms.len() != query_terms.len() {
                continue;
            }
            let (base_score, matched_techniques) = match &profile {
                Some(profile) => match score_case(profile, case, &pairs, request.exclude_grh) {
                    Some(scored) => (scored.score, scored.matched_techniques),
                    None => continue,
                },
                None => {
                    let matched = if request.techniques.is_empty() {
                        case.techniques.clone()
                    } else {
                        request.techniques.clone()
                    };
                    (0.0, matched)
                }
            };
            let lower_name = case.decl_name.to_lowercase();
            let name_matches = query_terms
                .iter()
                .filter(|term| lower_name.contains(term.as_str()))
                .count();
            let score = round6(
                base_score + 0.01 * name_matches as f64 + 0.001 * case.techniques.len() as f64,
            );
            hits.push(SearchHit {
                case: case.clone(),
                rank: 0,
                score,
                matched_techniques,
                matched_query_terms,
            });
        }
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.case.id.cmp(&b.case.id))
        });
        let total_matches = hits.len();
        let start = request.offset.min(total_matches);
        let end = start.saturating_add(request.limit).min(total_matches);
        let mut page: Vec<SearchHit> = hits[start..end].to_vec();
        for (i, hit) in page.iter_mut().enumerate() {
            hit.rank = start + i + 1;
        }
        let next_offset = if end < total_matches { Some(end) } else { None };
        Ok(SearchResponse {
            total_matches,
            returned: page.len(),
            next_offset,
            limit: request.limit,
            offset: request.offset,
            filters: SearchFiltersEcho {
                query: request.query.clone(),
                techniques: request.techniques.clone(),
                exclude_grh: request.exclude_grh,
                proof_role: request.proof_role.clone(),
                target_profile: request.target_profile.clone(),
            },
            target_profile: request.target_profile.clone(),
            cases: page,
        })
    }
}

fn search_haystack(case: &CaseRecord) -> String {
    let mut haystack = String::new();
    for part in [
        case.qualified_name.as_str(),
        case.decl_name.as_str(),
        case.namespace.as_str(),
        case.file_path.as_str(),
        case.signature_excerpt.as_str(),
        case.proof_role.as_str(),
        case.corpus_source.as_str(),
        case.kind.as_str(),
    ] {
        haystack.push_str(&part.to_lowercase());
        haystack.push(' ');
    }
    for technique in &case.techniques {
        haystack.push_str(technique);
        haystack.push(' ');
    }
    for import in &case.imports {
        haystack.push_str(&import.to_lowercase());
        haystack.push(' ');
    }
    haystack
}

fn tokenize_query(query: &str) -> Result<Vec<String>, String> {
    if query.len() > SEARCH_QUERY_MAX_BYTES {
        return Err(format!(
            "query must be at most {SEARCH_QUERY_MAX_BYTES} UTF-8 bytes"
        ));
    }
    let mut terms: Vec<String> = Vec::new();
    for term in query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
    {
        let lower = term.to_lowercase();
        if !terms.contains(&lower) {
            terms.push(lower);
        }
    }
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    if terms.is_empty() {
        return Err("query must contain at least one alphanumeric search term".into());
    }
    if terms.len() > 16 {
        return Err("query must contain at most 16 search terms".into());
    }
    Ok(terms)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SearchRequest {
    pub query: String,
    pub techniques: Vec<String>,
    pub exclude_grh: bool,
    pub proof_role: Option<String>,
    pub target_profile: Option<String>,
    pub limit: usize,
    pub offset: usize,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: String::new(),
            techniques: Vec::new(),
            exclude_grh: false,
            proof_role: None,
            target_profile: None,
            limit: SEARCH_LIMIT_DEFAULT,
            offset: 0,
        }
    }
}

impl SearchRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.query.len() > SEARCH_QUERY_MAX_BYTES {
            return Err(format!(
                "query must be at most {SEARCH_QUERY_MAX_BYTES} UTF-8 bytes"
            ));
        }
        if self.techniques.len() > TECHNIQUES.len() {
            return Err(format!(
                "techniques accepts at most {} entries",
                TECHNIQUES.len()
            ));
        }
        for technique in &self.techniques {
            if !is_technique(technique) {
                return Err(format!(
                    "unknown technique {technique}; expected one of: {}",
                    TECHNIQUES.join(", ")
                ));
            }
        }
        if let Some(role) = &self.proof_role {
            if !is_proof_role(role) {
                return Err(format!(
                    "unknown proof_role {role}; expected one of: {}",
                    crate::techniques::PROOF_ROLES.join(", ")
                ));
            }
        }
        if let Some(profile) = &self.target_profile {
            if TargetProfile::builtin(profile).is_none() {
                return Err(format!(
                    "unknown target_profile {profile}; expected one of: {}",
                    crate::profiles::TARGET_PROFILES.join(", ")
                ));
            }
        }
        if !(1..=SEARCH_LIMIT_MAX).contains(&self.limit) {
            return Err(format!(
                "limit must be an integer from 1 to {SEARCH_LIMIT_MAX}"
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchFiltersEcho {
    pub query: String,
    pub techniques: Vec<String>,
    pub exclude_grh: bool,
    pub proof_role: Option<String>,
    pub target_profile: Option<String>,
}

/// One ranked search hit: the indexed case flattened with its rank metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SearchHit {
    #[serde(flatten)]
    pub case: CaseRecord,
    pub rank: usize,
    /// Ranking heuristic only; never a proof-quality or truth score.
    pub score: f64,
    pub matched_techniques: Vec<String>,
    pub matched_query_terms: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SearchResponse {
    pub total_matches: usize,
    pub returned: usize,
    pub next_offset: Option<usize>,
    pub limit: usize,
    pub offset: usize,
    pub filters: SearchFiltersEcho,
    pub target_profile: Option<String>,
    pub cases: Vec<SearchHit>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_to_path_replaces_atomically_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!("pm-index-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("index.json");
        let previous = dir.join("previous.json");
        let old = SuccessIndex::builtin();
        old.write_to_path(&path).unwrap();
        // An in-place write would also change this hard link.
        fs::hard_link(&path, &previous).unwrap();
        let mut new = old.clone();
        new.generator_version.push_str("-updated");
        let new = new.finalize();
        new.write_to_path(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), new.to_canonical_json());
        assert_eq!(
            fs::read_to_string(&previous).unwrap(),
            old.to_canonical_json()
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);

        // A trailing separator forces rename to require a directory at the target.
        assert!(old.write_to_path(&path.join("")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), new.to_canonical_json());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn builtin_index_is_self_verifying_and_deterministic() {
        let a = SuccessIndex::builtin();
        let b = SuccessIndex::builtin();
        assert_eq!(a.canonical_sha256, b.canonical_sha256);
        assert_eq!(a.to_canonical_json(), b.to_canonical_json());
        assert!(a.verify().is_ok());
        assert_eq!(a.canonical_sha256.len(), 64);
        let raw = a.to_canonical_json();
        let reparsed = SuccessIndex::from_json_str(&raw).expect("round trip");
        assert_eq!(reparsed.canonical_sha256, a.canonical_sha256);
        assert_eq!(reparsed.cases.len(), a.cases.len());
    }

    #[test]
    fn tampered_index_fails_verification() {
        let mut index = SuccessIndex::builtin();
        index.corpus.declarations += 1;
        assert!(index.verify().is_err());
    }

    #[test]
    fn search_masks_grh_and_paginates() {
        let index = SuccessIndex::builtin();
        let request = SearchRequest {
            exclude_grh: true,
            limit: 50,
            ..Default::default()
        };
        let response = index.search(&request).expect("search");
        assert!(!response.cases.is_empty());
        for hit in &response.cases {
            assert!(hit.case.unconditional);
            assert!(!hit.case.assumes_grh);
            assert!(!hit.case.assumes_rh);
            assert!(!hit.case.assumes_eh);
        }
        let all_unconditional = index.cases.iter().filter(|c| c.unconditional).count();
        assert_eq!(response.total_matches, all_unconditional);

        let page = index
            .search(&SearchRequest {
                exclude_grh: true,
                limit: 3,
                offset: 1,
                ..Default::default()
            })
            .expect("page");
        assert_eq!(page.returned, 3);
        assert_eq!(
            page.cases.iter().map(|h| h.rank).collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
        assert_eq!(page.next_offset, Some(4));
        let last = index
            .search(&SearchRequest {
                exclude_grh: true,
                limit: 50,
                offset: 0,
                ..Default::default()
            })
            .expect("all");
        assert_eq!(last.next_offset, None);
        assert_eq!(last.returned, all_unconditional);
    }

    #[test]
    fn search_validates_unknown_filters() {
        let index = SuccessIndex::builtin();
        let bad = SearchRequest {
            techniques: vec!["not_a_technique".into()],
            ..Default::default()
        };
        assert!(index.search(&bad).is_err());
        let bad_role = SearchRequest {
            proof_role: Some("not_a_role".into()),
            ..Default::default()
        };
        assert!(index.search(&bad_role).is_err());
        let bad_profile = SearchRequest {
            target_profile: Some("nope".into()),
            ..Default::default()
        };
        assert!(index.search(&bad_profile).is_err());
        let bad_limit = SearchRequest {
            limit: 51,
            ..Default::default()
        };
        assert!(index.search(&bad_limit).is_err());
    }
}
