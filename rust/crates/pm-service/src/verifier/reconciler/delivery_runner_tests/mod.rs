//! Unit tests for `L1_GLUE` (`C-032`) and domain-agnostic `runner-v1`
//! (`C-024`, `R-T05-11`) delivery reconciliation paths.

use super::*;
use crate::verifier::VerifierRunnerPayload;
use pm_domain::{
    CommitDecompositionRequest, DeliveryVerificationCandidate, LeafVerificationContext,
    ReserveExternalJobOutcome,
};
use std::collections::HashMap;
use std::sync::Mutex;

// Keep the original libtest paths for these cases.
include!("fixtures.rs");
include!("runner.rs");
include!("lean.rs");
