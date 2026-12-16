//! Corpus scanner and Lean 4 declaration parser.
//!
//! Only complete files are indexed: a file containing an unproved `sorry`/`admit`
//! token or a custom `axiom` declaration outside comments and string literals is
//! excluded as a whole.  Every indexed `theorem` / `lemma` yields one case.

use crate::index::{
    sha256_hex, AssumptionStats, BigramEntry, CaseRecord, Cooccurrence, CorpusStats, SourceStats,
    SuccessIndex, TrigramEntry, INDEX_GENERATOR, INDEX_SCHEMA_VERSION,
};
use crate::lexer::{dotted_components, identifiers, strip_comments_and_strings, TokenFeatures};
use crate::techniques::{classify_role, classify_techniques, PROOF_ROLES, TECHNIQUES};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const GOLDBACH_CONJECTURES: &str = "goldbach_conjectures";
pub const GOLDBACH_RESEARCH_SUPPORT: &str = "goldbach_research_support";
pub const TOOLKIT: &str = "toolkit";

/// Directory names that are never descended into (build caches, VCS metadata).
pub const SKIP_DIRS: [&str; 3] = [".lake", ".git", "target"];

const SIG_EXCERPT_CHARS: usize = 160;

#[derive(Debug, Clone)]
struct DraftCase {
    file_path: String,
    corpus_source: String,
    namespace: String,
    decl_name: String,
    qualified_name: String,
    kind: &'static str,
    line_no: u64,
    signature_excerpt: String,
    imports: Vec<String>,
    unconditional: bool,
    assumes_grh: bool,
    assumes_rh: bool,
    assumes_eh: bool,
    techniques: Vec<String>,
    proof_role: &'static str,
}

#[derive(Debug, Clone, Default)]
struct FileAnalysis {
    has_sorry: bool,
    has_axiom: bool,
    cases: Vec<DraftCase>,
}

/// Builder that accumulates case records and corpus statistics.
#[derive(Debug)]
pub struct IndexBuilder {
    cases: Vec<CaseRecord>,
    corpus: CorpusStats,
    skipped_dirs: u64,
}

impl Default for IndexBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl IndexBuilder {
    pub fn new() -> Self {
        let mut corpus = CorpusStats::default();
        for source in [GOLDBACH_CONJECTURES, GOLDBACH_RESEARCH_SUPPORT, TOOLKIT] {
            corpus
                .sources
                .insert(source.to_string(), SourceStats::default());
        }
        Self {
            cases: Vec::new(),
            corpus,
            skipped_dirs: 0,
        }
    }

    pub fn skipped_dirs(&self) -> u64 {
        self.skipped_dirs
    }

    pub fn add_skipped_dir(&mut self) {
        self.skipped_dirs += 1;
    }

    /// Add one source file.  `file_path` must be relative to the corpus root
    /// and `/`-separated; `corpus_source` is one of the three source ids.
    pub fn add_file(&mut self, corpus_source: &str, file_path: &str, content: &str) {
        self.corpus.files_scanned += 1;
        self.corpus.bytes_scanned += content.len() as u64;
        {
            let stats = self
                .corpus
                .sources
                .entry(corpus_source.to_string())
                .or_default();
            stats.files_scanned += 1;
        }
        let analysis = analyze_lean_source(content, file_path, corpus_source);
        if analysis.has_sorry || analysis.has_axiom {
            if analysis.has_sorry {
                self.corpus.files_excluded_sorry += 1;
                self.corpus
                    .sources
                    .entry(corpus_source.to_string())
                    .or_default()
                    .files_excluded_sorry += 1;
            }
            if analysis.has_axiom {
                self.corpus.files_excluded_axiom += 1;
                self.corpus
                    .sources
                    .entry(corpus_source.to_string())
                    .or_default()
                    .files_excluded_axiom += 1;
            }
            return;
        }
        self.corpus.files_indexed += 1;
        self.corpus
            .sources
            .entry(corpus_source.to_string())
            .or_default()
            .files_indexed += 1;
        for draft in analysis.cases {
            let id_material = format!(
                "{}\n{}\n{}\n{}",
                draft.corpus_source, draft.file_path, draft.line_no, draft.decl_name
            );
            let digest = sha256_hex(id_material.as_bytes());
            let id = format!("sc-{}", &digest[..16]);
            self.cases.push(CaseRecord {
                id,
                file_path: draft.file_path,
                corpus_source: draft.corpus_source,
                namespace: draft.namespace,
                decl_name: draft.decl_name,
                qualified_name: draft.qualified_name,
                kind: draft.kind.to_string(),
                line_no: draft.line_no,
                signature_excerpt: draft.signature_excerpt,
                imports: draft.imports,
                unconditional: draft.unconditional,
                assumes_grh: draft.assumes_grh,
                assumes_rh: draft.assumes_rh,
                assumes_eh: draft.assumes_eh,
                techniques: draft.techniques,
                proof_role: draft.proof_role.to_string(),
            });
        }
    }

    pub fn add_file_bytes(&mut self, corpus_source: &str, file_path: &str, bytes: &[u8]) {
        let content = String::from_utf8_lossy(bytes);
        self.add_file(corpus_source, file_path, &content);
    }

    /// Record an unreadable file (counted as scanned but not indexed).
    pub fn add_unreadable(&mut self, corpus_source: &str) {
        self.corpus.files_scanned += 1;
        self.corpus.files_unreadable += 1;
        self.corpus
            .sources
            .entry(corpus_source.to_string())
            .or_default()
            .files_unreadable += 1;
    }

    /// Sort cases, compute statistics, inverted index, co-occurrence tables and
    /// the canonical SHA-256.
    pub fn finish(mut self) -> SuccessIndex {
        self.cases.sort_by(|a, b| {
            a.corpus_source
                .cmp(&b.corpus_source)
                .then_with(|| a.file_path.cmp(&b.file_path))
                .then_with(|| a.line_no.cmp(&b.line_no))
                .then_with(|| a.decl_name.cmp(&b.decl_name))
        });

        let declarations = self.cases.len() as u64;
        let unconditional = self.cases.iter().filter(|c| c.unconditional).count() as u64;
        let assumes_grh = self.cases.iter().filter(|c| c.assumes_grh).count() as u64;
        let assumes_rh = self.cases.iter().filter(|c| c.assumes_rh).count() as u64;
        let assumes_eh = self.cases.iter().filter(|c| c.assumes_eh).count() as u64;

        self.corpus.declarations = declarations;
        self.corpus.unconditional_declarations = unconditional;
        self.corpus.conditional_declarations = declarations.saturating_sub(unconditional);
        self.corpus.assumes_grh_declarations = assumes_grh;
        self.corpus.assumes_rh_declarations = assumes_rh;
        self.corpus.assumes_eh_declarations = assumes_eh;

        let mut technique_counts: BTreeMap<String, u64> = BTreeMap::new();
        for technique in TECHNIQUES {
            technique_counts.insert(technique.to_string(), 0);
        }
        let mut role_counts: BTreeMap<String, u64> = BTreeMap::new();
        for role in PROOF_ROLES {
            role_counts.insert(role.to_string(), 0);
        }
        let mut inverted: BTreeMap<String, Vec<u32>> = BTreeMap::new();
        for technique in TECHNIQUES {
            inverted.insert(technique.to_string(), Vec::new());
        }
        let mut pair_counts: BTreeMap<(String, String), u64> = BTreeMap::new();
        let mut triple_counts: BTreeMap<(String, String, String), u64> = BTreeMap::new();
        for (idx, case) in self.cases.iter().enumerate() {
            let idx = idx as u32;
            for technique in &case.techniques {
                *technique_counts.entry(technique.clone()).or_insert(0) += 1;
                inverted.entry(technique.clone()).or_default().push(idx);
            }
            *role_counts.entry(case.proof_role.clone()).or_insert(0) += 1;
            let ts = &case.techniques;
            for a in 0..ts.len() {
                for b in (a + 1)..ts.len() {
                    *pair_counts
                        .entry((ts[a].clone(), ts[b].clone()))
                        .or_insert(0) += 1;
                }
                for b in (a + 1)..ts.len() {
                    for c in (b + 1)..ts.len() {
                        *triple_counts
                            .entry((ts[a].clone(), ts[b].clone(), ts[c].clone()))
                            .or_insert(0) += 1;
                    }
                }
            }
            if let Some(stats) = self.corpus.sources.get_mut(&case.corpus_source) {
                stats.declarations += 1;
            }
        }
        let mut bigrams: Vec<BigramEntry> = pair_counts
            .into_iter()
            .map(|((a, b), count)| BigramEntry {
                techniques: [a, b],
                count,
            })
            .collect();
        bigrams.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.techniques.cmp(&b.techniques))
        });
        let mut trigrams: Vec<TrigramEntry> = triple_counts
            .into_iter()
            .map(|((a, b, c), count)| TrigramEntry {
                techniques: [a, b, c],
                count,
            })
            .collect();
        trigrams.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.techniques.cmp(&b.techniques))
        });

        self.corpus.technique_counts = technique_counts;
        self.corpus.proof_role_counts = role_counts;

        let assumptions = AssumptionStats {
            unconditional,
            conditional: declarations.saturating_sub(unconditional),
            assumes_grh,
            assumes_rh,
            assumes_eh,
        };
        let index = SuccessIndex {
            schema_version: INDEX_SCHEMA_VERSION,
            generator: INDEX_GENERATOR.to_string(),
            generator_version: env!("CARGO_PKG_VERSION").to_string(),
            corpus: self.corpus,
            assumptions,
            cases: self.cases,
            technique_inverted_index: inverted,
            cooccurrence: Cooccurrence { bigrams, trigrams },
            canonical_sha256: String::new(),
        };
        index.finalize()
    }
}

/// Derive the corpus source from the root directory name / path.
pub fn classify_root(root: &Path) -> &'static str {
    let name = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let full = root
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if name == "conjectures" {
        GOLDBACH_CONJECTURES
    } else if name == "researchsupport" {
        GOLDBACH_RESEARCH_SUPPORT
    } else if full.contains("toolkit") {
        TOOLKIT
    } else if full.contains("researchsupport") {
        GOLDBACH_RESEARCH_SUPPORT
    } else if full.contains("conjectures")
        || full.contains("goldbach-w")
        || full.contains("/goldbach")
    {
        GOLDBACH_CONJECTURES
    } else {
        TOOLKIT
    }
}

#[derive(Debug, Clone)]
pub struct RootScanSummary {
    pub source: &'static str,
    pub files_scanned: u64,
    pub files_indexed: u64,
    pub skipped_dirs: u64,
}

/// Recursively collect `.lean` files under `root`, skipping build/VCS dirs.
/// Entries are sorted by name so traversal order is deterministic.
fn collect_lean_files(
    dir: &Path,
    rel_prefix: &str,
    out: &mut Vec<(String, PathBuf)>,
    skipped_dirs: &mut u64,
) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("read_dir {}: {e}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    for path in entries {
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(file_type) = std::fs::symlink_metadata(&path).map(|m| m.file_type()) else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let rel = if rel_prefix.is_empty() {
            name.to_string()
        } else {
            format!("{rel_prefix}/{name}")
        };
        if file_type.is_dir() {
            if SKIP_DIRS.contains(&name) {
                *skipped_dirs += 1;
                continue;
            }
            collect_lean_files(&path, &rel, out, skipped_dirs)?;
        } else if file_type.is_file() && name.ends_with(".lean") {
            out.push((rel, path));
        }
    }
    Ok(())
}

/// Scan every corpus root, build the index, and return it with per-root summaries.
pub fn build_index_from_roots(
    roots: &[PathBuf],
) -> Result<(SuccessIndex, Vec<RootScanSummary>), String> {
    if roots.is_empty() {
        return Err("at least one --corpus-root is required".into());
    }
    let mut builder = IndexBuilder::new();
    let mut summaries = Vec::new();
    for root in roots {
        if !root.is_dir() {
            return Err(format!(
                "corpus root is not a directory: {}",
                root.display()
            ));
        }
        let source = classify_root(root);
        let mut files = Vec::new();
        let mut skipped_dirs = 0u64;
        collect_lean_files(root, "", &mut files, &mut skipped_dirs)?;
        let scanned_before = builder.corpus.files_scanned;
        let indexed_before = builder.corpus.files_indexed;
        for (rel, path) in &files {
            match std::fs::read(path) {
                Ok(bytes) => builder.add_file_bytes(source, rel, &bytes),
                Err(_) => builder.add_unreadable(source),
            }
        }
        summaries.push(RootScanSummary {
            source,
            files_scanned: builder.corpus.files_scanned - scanned_before,
            files_indexed: builder.corpus.files_indexed - indexed_before,
            skipped_dirs,
        });
        for _ in 0..skipped_dirs {
            builder.add_skipped_dir();
        }
    }
    let index = builder.finish();
    Ok((index, summaries))
}

const COMMAND_KEYWORDS: [&str; 47] = [
    "theorem",
    "lemma",
    "def",
    "abbrev",
    "instance",
    "example",
    "structure",
    "class",
    "inductive",
    "coinductive",
    "axiom",
    "opaque",
    "constant",
    "namespace",
    "section",
    "end",
    "import",
    "open",
    "variable",
    "universe",
    "universes",
    "set_option",
    "attribute",
    "export",
    "omit",
    "include",
    "mutual",
    "deriving",
    "notation",
    "macro",
    "syntax",
    "elab",
    "macro_rules",
    "initialize",
    "builtin_initialize",
    "declare_aesop_rule_sets",
    "add_decl_doc",
    "irreducible_def",
    "alias",
    "register_option",
    "run_cmd",
    "#check",
    "#print",
    "#eval",
    "#reduce",
    "#synth",
    "#exit",
];

const DECL_MODIFIERS: [&str; 7] = [
    "private",
    "protected",
    "noncomputable",
    "scoped",
    "local",
    "unsafe",
    "partial",
];

fn first_word(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    match text.find(|c: char| c.is_whitespace()) {
        Some(idx) => (&text[..idx], text[idx..].trim_start()),
        None => (text, ""),
    }
}

/// Skip a leading balanced `@[ ... ]` attribute block, if present.
fn skip_attribute(text: &str) -> Option<&str> {
    let rest = text.trim_start();
    if !rest.starts_with("@[") {
        return Some(rest);
    }
    let mut depth = 0usize;
    for (idx, ch) in rest.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(rest[idx + 1..].trim_start());
                }
            }
            _ => {}
        }
    }
    None
}

fn strip_modifiers(mut rest: &str) -> &str {
    loop {
        let Some(after_attr) = skip_attribute(rest) else {
            return rest;
        };
        rest = after_attr;
        let (word, tail) = first_word(rest);
        if DECL_MODIFIERS.contains(&word) {
            rest = tail;
        } else {
            return rest;
        }
    }
}

/// Parse a line that starts a `theorem` / `lemma` declaration.
fn parse_decl_header(line: &str) -> Option<(&'static str, String)> {
    let rest = strip_modifiers(line.trim_start());
    let (word, after) = first_word(rest);
    let kind = match word {
        "theorem" => "theorem",
        "lemma" => "lemma",
        _ => return None,
    };
    let name_end = after
        .find(|c: char| c.is_whitespace() || matches!(c, '(' | '{' | '[' | ':' | '⦃'))
        .unwrap_or(after.len());
    let name = &after[..name_end];
    if name.is_empty() {
        return None;
    }
    Some((kind, name.to_string()))
}

fn is_command_start(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with("#") {
        return true;
    }
    if trimmed.starts_with("@[") {
        return true;
    }
    let rest = strip_modifiers(trimmed);
    let (word, _) = first_word(rest);
    if DECL_MODIFIERS.contains(&word) {
        // A bare modifier line precedes the command on the next line.
        return true;
    }
    COMMAND_KEYWORDS.contains(&word)
}

fn parse_imports(stripped: &str) -> Vec<String> {
    let mut imports = Vec::new();
    for line in stripped.lines() {
        let mut t = line.trim();
        for modifier in ["public ", "private ", "meta "] {
            if let Some(rest) = t.strip_prefix(modifier) {
                t = rest.trim_start();
            }
        }
        if let Some(rest) = t.strip_prefix("import ") {
            if let Some(module) = rest.split_whitespace().next() {
                if !module.is_empty() {
                    imports.push(module.to_string());
                }
            }
        }
    }
    imports.sort();
    imports.dedup();
    imports
}

/// Byte offset of the first top-level `:=` in `block`.
fn top_level_assign_pos(block: &str) -> Option<usize> {
    let chars: Vec<(usize, char)> = block.char_indices().collect();
    let mut depth = 0i32;
    for (i, &(idx, ch)) in chars.iter().enumerate() {
        match ch {
            '(' | '[' | '{' | '⟨' => depth += 1,
            ')' | ']' | '}' | '⟩' => depth -= 1,
            ':' if depth == 0 => {
                if matches!(chars.get(i + 1), Some(&(_, '='))) {
                    return Some(idx);
                }
            }
            _ => {}
        }
        if depth < 0 {
            depth = 0;
        }
    }
    None
}

/// Detect GRH / RH / EH assumptions from the declaration signature.
///
/// Components are matched exactly for the short uppercase aliases (`GRH`, `RH`,
/// `EH`) and case-insensitively for long names (`RiemannHypothesis`, ...), so
/// identifiers like `GoldbachGRHWindow` or binder names like `eh` never trigger.
fn detect_assumptions(signature: &str) -> (bool, bool, bool) {
    let mut grh = false;
    let mut rh = false;
    let mut eh = false;
    for component in dotted_components(signature) {
        let lower = component.to_lowercase();
        if component == "GRH"
            || matches!(
                lower.as_str(),
                "generalizedriemannhypothesis"
                    | "grandriemannhypothesis"
                    | "grhaxiom"
                    | "grhhypothesis"
            )
        {
            grh = true;
        } else if component == "RH"
            || matches!(
                lower.as_str(),
                "riemannhypothesis" | "rhypothesis" | "riemannhypothesisaxiom"
            )
        {
            rh = true;
        } else if component == "EH"
            || matches!(
                lower.as_str(),
                "elliotthalberstam"
                    | "elliotthalberstamconjecture"
                    | "ehconjecture"
                    | "ehaxiom"
                    | "ehhypothesis"
            )
        {
            eh = true;
        }
    }
    (grh, rh, eh)
}

fn signature_excerpt(orig_lines: &[&str], start: usize, end: usize) -> String {
    let mut excerpt = String::new();
    let last = end.min(start + 4);
    for line in &orig_lines[start..last] {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !excerpt.is_empty() {
            excerpt.push(' ');
        }
        excerpt.push_str(trimmed);
        if excerpt.contains(":=") || excerpt.chars().count() >= SIG_EXCERPT_CHARS {
            break;
        }
    }
    let mut out: String = excerpt
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(SIG_EXCERPT_CHARS)
        .collect();
    if excerpt
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .count()
        > SIG_EXCERPT_CHARS
    {
        out.push_str("...");
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Namespace,
    Section,
}

fn analyze_lean_source(source: &str, file_path: &str, corpus_source: &str) -> FileAnalysis {
    let stripped = strip_comments_and_strings(source);
    let code_tokens = identifiers(&stripped);
    let has_sorry = code_tokens.iter().any(|t| *t == "sorry" || *t == "admit");
    let has_axiom = code_tokens.contains(&"axiom");
    let imports = parse_imports(&stripped);
    if has_sorry || has_axiom {
        return FileAnalysis {
            has_sorry,
            has_axiom,
            cases: Vec::new(),
        };
    }

    let code_lines: Vec<&str> = stripped.lines().collect();
    let orig_lines: Vec<&str> = source.lines().collect();
    let n = code_lines.len();
    let mut scopes: Vec<(ScopeKind, String)> = Vec::new();
    let mut cases = Vec::new();
    let mut i = 0usize;
    while i < n {
        let trimmed = code_lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("namespace ") {
            let name = rest.split_whitespace().next().unwrap_or("").to_string();
            if !name.is_empty() {
                scopes.push((ScopeKind::Namespace, name));
            }
            i += 1;
            continue;
        }
        if trimmed == "section" || trimmed.starts_with("section ") {
            let name = trimmed
                .strip_prefix("section")
                .unwrap_or("")
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string();
            scopes.push((ScopeKind::Section, name));
            i += 1;
            continue;
        }
        if trimmed == "end" || trimmed.starts_with("end ") {
            let name = trimmed
                .strip_prefix("end")
                .unwrap_or("")
                .split_whitespace()
                .next()
                .unwrap_or("");
            if name.is_empty() {
                scopes.pop();
            } else if let Some(pos) = scopes.iter().rposition(|(_, n)| n == name) {
                scopes.truncate(pos);
            } else {
                scopes.pop();
            }
            i += 1;
            continue;
        }
        let Some((kind, decl_name)) = parse_decl_header(trimmed) else {
            i += 1;
            continue;
        };
        let start = i;
        let mut end = i + 1;
        while end < n && !is_command_start(code_lines[end]) {
            end += 1;
        }
        let block = code_lines[start..end].join("\n");
        let signature = match top_level_assign_pos(&block) {
            Some(pos) => &block[..pos],
            None => block.as_str(),
        };
        let (assumes_grh, assumes_rh, assumes_eh) = detect_assumptions(signature);
        let unconditional = !(assumes_grh || assumes_rh || assumes_eh);
        let namespace = scopes
            .iter()
            .filter(|(scope_kind, _)| *scope_kind == ScopeKind::Namespace)
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        let qualified_name = if namespace.is_empty() {
            decl_name.clone()
        } else {
            format!("{namespace}.{decl_name}")
        };
        let feature_text = format!("{block}\n{namespace}\n{file_path}");
        let features = TokenFeatures::from_text(&feature_text);
        let techniques = classify_techniques(&features);
        let proof_role = classify_role(&features, &techniques);
        cases.push(DraftCase {
            file_path: file_path.to_string(),
            corpus_source: corpus_source.to_string(),
            namespace,
            decl_name,
            qualified_name,
            kind,
            line_no: start as u64 + 1,
            signature_excerpt: signature_excerpt(&orig_lines, start, end),
            imports: imports.clone(),
            unconditional,
            assumes_grh,
            assumes_rh,
            assumes_eh,
            techniques,
            proof_role,
        });
        i = end;
    }
    FileAnalysis {
        has_sorry,
        has_axiom,
        cases,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
import Mathlib
import Mathlib.NumberTheory.LSeries

/-! module docs may mention sorry and axiom without effect -/

namespace Demo

/-- `sorry` inside a doc comment or `axiom` inside a comment must be ignored. -/
theorem vaughan_large_sieve_energy (h : HeathBrownDecomposition) :
    True := by
  -- sorry in a line comment
  exact large_sieve_bound

private lemma selberg_sieve_upper :
    True := by
  trivial

section Inner
theorem conditional_siegel (hGRH : GRH) : True := by
  trivial
end Inner

theorem riemann_main : RiemannHypothesis := by
  trivial

end Demo
"#;

    #[test]
    fn parses_imports_namespaces_and_assumptions() {
        let mut builder = IndexBuilder::new();
        builder.add_file(GOLDBACH_CONJECTURES, "Goldbach/Sample.lean", SAMPLE);
        let index = builder.finish();
        assert_eq!(index.corpus.files_indexed, 1);
        assert_eq!(index.cases.len(), 4);
        let first = index
            .cases
            .iter()
            .find(|c| c.decl_name == "selberg_sieve_upper")
            .unwrap();
        assert_eq!(first.kind, "lemma");
        assert_eq!(first.namespace, "Demo");
        assert_eq!(first.qualified_name, "Demo.selberg_sieve_upper");
        assert_eq!(
            first.imports,
            vec![
                "Mathlib".to_string(),
                "Mathlib.NumberTheory.LSeries".to_string()
            ]
        );
        assert!(first.unconditional);
        assert!(first
            .signature_excerpt
            .starts_with("private lemma selberg_sieve_upper"));
        let conditional = index
            .cases
            .iter()
            .find(|c| c.decl_name == "conditional_siegel")
            .unwrap();
        assert!(conditional.assumes_grh);
        assert!(!conditional.unconditional);
        let rh = index
            .cases
            .iter()
            .find(|c| c.decl_name == "riemann_main")
            .unwrap();
        assert!(rh.assumes_rh);
        assert!(!rh.unconditional);
        let vaughan = index
            .cases
            .iter()
            .find(|c| c.decl_name == "vaughan_large_sieve_energy")
            .unwrap();
        assert!(vaughan.techniques.contains(&"vaughan_decomp".to_string()));
        assert!(vaughan.techniques.contains(&"large_sieve".to_string()));
        assert!(vaughan
            .techniques
            .contains(&"heath_brown_decomp".to_string()));
        assert_eq!(vaughan.proof_role, "l2_energy_bound");
        assert!(vaughan.unconditional);
        assert_eq!(index.corpus.assumes_grh_declarations, 1);
        assert_eq!(index.corpus.assumes_rh_declarations, 1);
        assert_eq!(index.corpus.unconditional_declarations, 2);
        assert!(index.verify().is_ok());
    }

    #[test]
    fn excludes_files_with_unproved_sorry_or_custom_axiom() {
        let mut builder = IndexBuilder::new();
        builder.add_file(
            TOOLKIT,
            "GoldbachCircleToolkit/SorryCase.lean",
            "theorem a : True := by\n  sorry\n",
        );
        builder.add_file(
            TOOLKIT,
            "GoldbachCircleToolkit/AxiomCase.lean",
            "axiom myAxiom : False\ntheorem a : True := by\n  trivial\n",
        );
        builder.add_file(
            TOOLKIT,
            "GoldbachCircleToolkit/CommentsOnly.lean",
            "/- sorry axiom -/\n-- sorry\ntheorem ok : True := by\n  trivial\n",
        );
        let index = builder.finish();
        assert_eq!(index.corpus.files_scanned, 3);
        assert_eq!(index.corpus.files_indexed, 1);
        assert_eq!(index.corpus.files_excluded_sorry, 1);
        assert_eq!(index.corpus.files_excluded_axiom, 1);
        assert_eq!(index.cases.len(), 1);
        assert_eq!(index.cases[0].decl_name, "ok");
    }

    #[test]
    fn cooccurrence_and_inverted_index_are_consistent() {
        let mut builder = IndexBuilder::new();
        builder.add_file(
            TOOLKIT,
            "a.lean",
            "theorem vaughan_bilinear_large_sieve : True := by\n  exact vaughan_type_ii\n",
        );
        builder.add_file(
            TOOLKIT,
            "b.lean",
            "theorem vaughan_large_sieve : True := by\n  exact vaughan_large_sieve_bound\n",
        );
        let index = builder.finish();
        let total: u64 = index
            .corpus
            .technique_counts
            .get("vaughan_decomp")
            .copied()
            .unwrap_or(0);
        assert_eq!(total, 2);
        assert_eq!(index.technique_inverted_index["vaughan_decomp"].len(), 2);
        let bigram = index
            .cooccurrence
            .bigrams
            .iter()
            .find(|b| b.techniques == ["vaughan_decomp".to_string(), "large_sieve".to_string()])
            .expect("vaughan/large_sieve bigram");
        assert!(bigram.count >= 1);
        assert!(!index.cooccurrence.trigrams.is_empty());
    }

    #[test]
    fn corpus_index_is_deterministic_across_runs() {
        let build = || {
            let mut builder = IndexBuilder::new();
            builder.add_file(GOLDBACH_CONJECTURES, "Goldbach/Sample.lean", SAMPLE);
            builder.add_file(
                TOOLKIT,
                "a.lean",
                "theorem vaughan_large_sieve : True := by\n  trivial\n",
            );
            builder.finish()
        };
        let a = build();
        let b = build();
        assert_eq!(a.to_canonical_json(), b.to_canonical_json());
        assert_eq!(a.canonical_sha256, b.canonical_sha256);
        assert_eq!(a.canonical_sha256.len(), 64);
    }

    #[test]
    fn classifies_roots_by_name() {
        assert_eq!(
            classify_root(Path::new("D:/x/goldbach-w2/lean/Conjectures")),
            GOLDBACH_CONJECTURES
        );
        assert_eq!(
            classify_root(Path::new("D:/x/goldbach-w2/lean/ResearchSupport")),
            GOLDBACH_RESEARCH_SUPPORT
        );
        assert_eq!(classify_root(Path::new("D:/x/toolkit-fork/lean")), TOOLKIT);
    }
}
