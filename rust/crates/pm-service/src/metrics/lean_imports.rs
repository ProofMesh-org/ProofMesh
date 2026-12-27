//! Per-Host counters. Only closed enums cross the telemetry boundary.
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImportProfile {
    None,
    StdlibOnly,
    MathlibSubmoduleOnly,
    MathlibRoot,
    CustomOther,
}

impl ImportProfile {
    pub(crate) const ALL: [(Self, &'static str); 5] = [
        (Self::None, "none"),
        (Self::StdlibOnly, "stdlib_only"),
        (Self::MathlibSubmoduleOnly, "mathlib_submodule_only"),
        (Self::MathlibRoot, "mathlib_root"),
        (Self::CustomOther, "custom_other"),
    ];

    /// Classify validated, direct imports. A root import always loads all of
    /// Mathlib. A custom package could itself load Mathlib, so keep mixtures
    /// out of the submodule-only bucket.
    pub(crate) fn classify(effective_imports: &BTreeSet<String>) -> Self {
        if effective_imports.is_empty() {
            return Self::None;
        }
        if effective_imports.contains("Mathlib") {
            return Self::MathlibRoot;
        }
        let mut profile = Self::StdlibOnly;
        for module in effective_imports {
            match module.split('.').next() {
                Some("Init" | "Std" | "Lean") => {}
                Some("Mathlib") => profile = Self::MathlibSubmoduleOnly,
                _ => return Self::CustomOther,
            }
        }
        profile
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ImportPath {
    SingleNode,
    Draft,
    Decompose,
    Replan,
    SingleFile,
    MultiFile,
    Delivery,
}

impl ImportPath {
    const ALL: [(Self, &'static str); 7] = [
        (Self::SingleNode, "single_node"),
        (Self::Draft, "draft"),
        (Self::Decompose, "decompose"),
        (Self::Replan, "replan"),
        (Self::SingleFile, "single_file"),
        (Self::MultiFile, "multi_file"),
        (Self::Delivery, "delivery"),
    ];
}

#[derive(Debug, Default)]
pub struct LeanImportMetrics {
    counts: [[AtomicU64; ImportProfile::ALL.len()]; ImportPath::ALL.len()],
}

impl LeanImportMetrics {
    pub(crate) fn record(&self, path: ImportPath, profile: ImportProfile) {
        self.counts[path as usize][profile as usize].fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_multi_file(&self, counts: [u64; ImportProfile::ALL.len()]) {
        for (counter, n) in self.counts[ImportPath::MultiFile as usize]
            .iter()
            .zip(counts)
        {
            counter.fetch_add(n, Ordering::Relaxed);
        }
    }

    pub(crate) fn count(&self, path: ImportPath, profile: ImportProfile) -> u64 {
        self.counts[path as usize][profile as usize].load(Ordering::Relaxed)
    }

    pub fn append_metrics(&self, out: &mut String) {
        const NAME: &str = "proofmesh_rust_lean_imports_total";
        let _ = writeln!(out, "# HELP {NAME} Lean enqueue attempts or settled multi-file nodes by effective direct imports.");
        let _ = writeln!(out, "# TYPE {NAME} counter");
        for (path, path_label) in ImportPath::ALL {
            for (profile, profile_label) in ImportProfile::ALL {
                let value = self.count(path, profile);
                let _ = writeln!(
                    out,
                    "{NAME}{{path=\"{path_label}\",profile=\"{profile_label}\"}} {value}"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_direct_imports_with_exact_namespace_boundaries() {
        use ImportProfile::*;
        let cases: &[(&[&str], ImportProfile)] = &[
            (&[], None),
            (
                &[
                    "Init",
                    "Std",
                    "Lean",
                    "Init.Data",
                    "Std.Tactic",
                    "Lean.Meta",
                ],
                StdlibOnly,
            ),
            (&["Mathlib.Data.Nat.Prime.Basic"], MathlibSubmoduleOnly),
            (&["Std", "Mathlib.Tactic"], MathlibSubmoduleOnly),
            (&["Mathlib"], MathlibRoot),
            (&["Mathlib.Tactic", "Mathlib", "Custom.Task"], MathlibRoot),
            (&["Custom.Task"], CustomOther),
            (&["Mathlib.Tactic", "Private.Task"], CustomOther),
            (&["MathlibExtra.Data"], CustomOther),
            (&["LeanExtra", "Std"], CustomOther),
            (&["StdExtra"], CustomOther),
            (&["Initial"], CustomOther),
        ];
        for &(names, expected) in cases {
            let imports = names.iter().map(|s| s.to_string()).collect();
            assert_eq!(ImportProfile::classify(&imports), expected, "{names:?}");
        }
    }

    #[test]
    fn many_private_modules_share_one_series_and_no_names_escape() {
        let metrics = LeanImportMetrics::default();
        for i in 0..1024 {
            let imports = BTreeSet::from([format!("Private.Task{i}")]);
            metrics.record(ImportPath::SingleNode, ImportProfile::classify(&imports));
        }
        let mut out = String::new();
        metrics.append_metrics(&mut out);
        let mut lines = out.lines();
        assert!(lines
            .next()
            .unwrap()
            .starts_with("# HELP proofmesh_rust_lean_imports_total "));
        assert_eq!(
            lines.next(),
            Some("# TYPE proofmesh_rust_lean_imports_total counter")
        );
        let mut expected = BTreeSet::new();
        for path in [
            "single_node",
            "draft",
            "decompose",
            "replan",
            "single_file",
            "multi_file",
            "delivery",
        ] {
            for profile in [
                "none",
                "stdlib_only",
                "mathlib_submodule_only",
                "mathlib_root",
                "custom_other",
            ] {
                let n = if (path, profile) == ("single_node", "custom_other") {
                    1024
                } else {
                    0
                };
                expected.insert(format!(
                    r#"proofmesh_rust_lean_imports_total{{path="{path}",profile="{profile}"}} {n}"#
                ));
            }
        }
        assert_eq!(lines.clone().count(), 35);
        assert_eq!(
            lines.collect::<BTreeSet<_>>(),
            expected.iter().map(String::as_str).collect()
        );
        assert!(out.ends_with('\n') && !out.contains("Private"));
    }
}
