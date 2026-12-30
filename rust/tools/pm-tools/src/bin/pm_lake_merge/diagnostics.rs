//! Fail-safe Lean / sandbox compilation failure classification and
//! error-prioritizing diagnostic snippet extraction for `pm-lake-merge`.

#[path = "diagnostics/classification.rs"]
mod classification;
#[path = "diagnostics/snippet.rs"]
mod snippet;

pub use classification::classify_compile_failure;
pub use snippet::extract_diagnostic_snippet;

#[cfg(all(test, any(unix, windows)))]
#[path = "diagnostics/tests.rs"]
mod tests;
