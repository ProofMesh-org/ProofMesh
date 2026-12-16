//! `pm-success-miner`: pure-Rust success-proof-case mining for ProofMesh (#725).
//!
//! The crate has two jobs:
//!
//! 1. **Index** a corpus of complete Lean 4 files (`index` CLI): every
//!    `theorem` / `lemma` becomes a case carrying its corpus source, namespace,
//!    imports, GRH/RH/EH assumption flags, technique fingerprints, proof role,
//!    and the corpus-wide technique inverted index and 2/3-gram co-occurrence
//!    ranking.  Files with an unproved `sorry`/`admit` or a custom `axiom`
//!    outside comments are excluded.
//! 2. **Mine** (`mine` CLI and MCP `search_success_cases`): score cases against
//!    a target obstacle profile, audit the migration gap (reusable components,
//!    missing bridge lemmas, R0/R1/R2 reachability), and propose
//!    special-purpose tool kits ranked by blocked-route coverage and corpus
//!    co-occurrence.
//!
//! The crate is deterministic, network-free, Python-free, and depends only on
//! `serde`, `serde_json` and `sha2`.

pub mod corpus;
pub mod fixture;
pub mod index;
pub mod lexer;
pub mod miner;
pub mod profiles;
pub mod scoring;
pub mod techniques;

pub use corpus::{build_index_from_roots, IndexBuilder, RootScanSummary};
pub use index::{
    AssumptionStats, BigramEntry, CaseRecord, Cooccurrence, CorpusStats, SearchFiltersEcho,
    SearchHit, SearchRequest, SearchResponse, SourceStats, SuccessIndex, TrigramEntry,
    INDEX_GENERATOR, INDEX_SCHEMA_VERSION, SEARCH_LIMIT_DEFAULT, SEARCH_LIMIT_MAX, SEARCH_POLICY,
    SEARCH_QUERY_MAX_BYTES,
};
pub use miner::{
    effective_exclude_grh, mine, CaseMigrationGap, CooccurrenceRanking, IndexSummary,
    MigrationGapAudit, MineOptions, MineReport, MissingBridgeLemma, RankedCase, RequirementAudit,
    ReusableComponent, ScoringSpec, ToolProposal, DEFAULT_TOP, MAX_TOP, REPORT_SCHEMA_VERSION,
};
pub use profiles::{RouteRequirement, TargetProfile, TechniqueWeight, TARGET_PROFILES};
pub use techniques::{PROOF_ROLES, TECHNIQUES};
