//! Unit tests for ambiguous enqueue failure handling (`C-048`).
use super::*;
use pm_domain::{
    ChildNodeSpec, CommitDecompositionOutcome, CommitDecompositionRequest,
    DecompositionVerificationContext, DeliveryVerificationCandidate, LeafVerificationContext,
    ReserveExternalJobOutcome,
};
use std::collections::HashMap;
use std::sync::Mutex;

// Keep the original reconciler::race_tests name in libtest.
include!("repository.rs");
include!("fixtures.rs");
include!("ambiguous_enqueue.rs");
