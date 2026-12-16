//! `pm-parity-lab`: dependency-free offline parity-obstruction research engine (#725).
//!
//! The crate provides a fixed-block segmented sieve, the three #712 parity
//! probes, calibration/split controls, and strict provenance digests.  It has
//! no Python, network, database, or Host coupling.

pub mod anti_cheat;
pub mod benchmarks_v11;
pub mod calibration;
pub mod cegis_v12;
pub mod dual_rep;
pub mod harman_opt;
pub mod ineq_tracker;
pub mod json;
pub mod loop_runner;
pub mod operator_grammar;
pub mod probe_bridge;
pub mod probes;
pub mod provenance;
pub mod reflected_peak;
pub mod sha256;
pub mod sieve;
pub mod symbolic_dict;

use std::fmt;

/// Errors surfaced by the offline engine.  CLI callers map every variant to a
/// non-zero exit code; batch mode records per-file errors into `index.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LabError {
    Invalid(String),
    Timeout(String),
    Io(String),
}

impl fmt::Display for LabError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LabError::Invalid(message) => write!(formatter, "{message}"),
            LabError::Timeout(message) => write!(formatter, "{message}"),
            LabError::Io(message) => write!(formatter, "{message}"),
        }
    }
}

impl std::error::Error for LabError {}

impl From<std::io::Error> for LabError {
    fn from(error: std::io::Error) -> Self {
        LabError::Io(error.to_string())
    }
}

pub type LabResult<T> = Result<T, LabError>;

/// Train/test split used to keep holdout configurations frozen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataSplit {
    Explore,
    Holdout,
}

impl DataSplit {
    pub fn as_str(self) -> &'static str {
        match self {
            DataSplit::Explore => "explore",
            DataSplit::Holdout => "holdout",
        }
    }

    pub fn parse(value: &str) -> LabResult<Self> {
        match value {
            "explore" => Ok(DataSplit::Explore),
            "holdout" => Ok(DataSplit::Holdout),
            other => Err(LabError::Invalid(format!(
                "split must be 'explore' or 'holdout', got '{other}'"
            ))),
        }
    }
}
