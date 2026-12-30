use super::*;
use pm_domain::LeafDependencyStatement;
use serde_json::json;

// Keep the original assembly::tests names in libtest.
include!("leaf.rs");
include!("glue.rs");
include!("guards.rs");
