//! Small curated fixture index used when no `PM_SUCCESS_CORPUS_INDEX` file is configured.
//!
//! The fixture goes through the real parser and index builder, so its statistics,
//! inverted index, co-occurrence tables and canonical SHA-256 are genuine for the
//! embedded sources.  It deliberately contains GRH/RH/EH conditional cases, one
//! `sorry` file and one custom-`axiom` file so search masking and exclusion are
//! exercised even without the 4,350-file corpus.

use crate::corpus::{IndexBuilder, GOLDBACH_CONJECTURES, GOLDBACH_RESEARCH_SUPPORT, TOOLKIT};
use crate::index::SuccessIndex;

const FIXTURE_SOURCES: [(&str, &str, &str); 12] = [
    (
        TOOLKIT,
        "fixture/vaughan_bilinear_dispersion.lean",
        r#"import Mathlib
namespace FixtureCase.VaughanBilinear

/-- Vaughan Type II bilinear dispersion with the large sieve. -/
theorem vaughan_bilinear_large_sieve_energy (h : TypeII) : True := by
  exact vaughan_bilinear_dispersion_large_sieve

end FixtureCase.VaughanBilinear
"#,
    ),
    (
        GOLDBACH_CONJECTURES,
        "fixture/heath_brown_reflection.lean",
        r#"import Mathlib
namespace FixtureCase.ReflectedGcdSlice

theorem heathBrown_gcdSlice_reflected_correlation : True := by
  exact heath_brown_decomp_reflected_gcd_slice

end FixtureCase.ReflectedGcdSlice
"#,
    ),
    (
        GOLDBACH_CONJECTURES,
        "fixture/mobius_parity.lean",
        r#"import Mathlib

theorem mobius_inversion_gcd_slice_parity : True := by
  exact mobius_inversion_gcd_slice
"#,
    ),
    (
        TOOLKIT,
        "fixture/selberg_sieve.lean",
        r#"import Mathlib

theorem selberg_sieve_upper_bound : True := by
  exact selberg_sieve_bound

theorem selberg_sieve_lower_bound_witness : True := by
  exact selberg_sieve_lower
"#,
    ),
    (
        TOOLKIT,
        "fixture/harman_buchstab.lean",
        r#"import Mathlib

theorem harman_buchstab_sieve_upper : True := by
  exact harman_buchstab_selberg_sieve
"#,
    ),
    (
        TOOLKIT,
        "fixture/kloosterman_weil.lean",
        r#"import Mathlib

theorem kloosterman_weil_cancellation : True := by
  exact kloosterman_weil_bound
"#,
    ),
    (
        GOLDBACH_CONJECTURES,
        "fixture/minor_arc_energy.lean",
        r#"import Mathlib

theorem halasz_montgomery_minor_arc_l2_energy : True := by
  exact halasz_montgomery_minor_arc_energy_bound
"#,
    ),
    (
        GOLDBACH_RESEARCH_SUPPORT,
        "fixture/conditional_major_arc.lean",
        r#"import Mathlib

theorem siegel_walfisz_major_arc_distribution (hGRH : GRH) : True := by
  exact siegel_walfisz_major_arc

theorem goldston_montgomery_rh_distribution (hRH : RiemannHypothesis) : True := by
  exact major_arc_rh

theorem elliott_halberstam_sieve_upper (hEH : EH) : True := by
  exact selberg_sieve_upper
"#,
    ),
    (
        TOOLKIT,
        "fixture/abel_covering.lean",
        r#"import Mathlib

theorem abel_summation_identity_regroup : True := by
  exact abel_summation_by_parts_identity

theorem covering_system_expander_spectral_obstruction : True := by
  exact covering_system_counterexample

theorem covering_system_spectral_schur : True := by
  exact covering_system_expander_spectral_schur_test
"#,
    ),
    (
        TOOLKIT,
        "fixture/smooth_character.lean",
        r#"import Mathlib

theorem character_sum_polya_vinogradov_bound : True := by
  exact character_sum_polya_vinogradov

theorem smooth_numbers_schur_gram_energy : True := by
  exact smooth_numbers_gram_matrix_energy
"#,
    ),
    (
        TOOLKIT,
        "fixture/unfinished_sorry.lean",
        r#"import Mathlib

theorem unfinished_case : True := by
  sorry
"#,
    ),
    (
        TOOLKIT,
        "fixture/custom_axiom.lean",
        r#"import Mathlib

axiom customFixtureAxiom : False

theorem depends_on_custom_axiom : False := customFixtureAxiom
"#,
    ),
];

/// Build the curated built-in success-case index.
pub fn builtin_index() -> SuccessIndex {
    let mut builder = IndexBuilder::new();
    for (source, path, content) in FIXTURE_SOURCES {
        builder.add_file(source, path, content);
    }
    builder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_has_expected_shape_and_exclusions() {
        let index = builtin_index();
        assert_eq!(index.corpus.files_scanned, 12);
        assert_eq!(index.corpus.files_indexed, 10);
        assert_eq!(index.corpus.files_excluded_sorry, 1);
        assert_eq!(index.corpus.files_excluded_axiom, 1);
        assert_eq!(index.cases.len(), 16);
        assert_eq!(index.assumptions.unconditional, 13);
        assert_eq!(index.assumptions.conditional, 3);
        assert_eq!(index.assumptions.assumes_grh, 1);
        assert_eq!(index.assumptions.assumes_rh, 1);
        assert_eq!(index.assumptions.assumes_eh, 1);
        for role in crate::techniques::PROOF_ROLES {
            assert!(
                index
                    .corpus
                    .proof_role_counts
                    .get(role)
                    .copied()
                    .unwrap_or(0)
                    > 0,
                "fixture should exercise proof role {role}"
            );
        }
        assert_eq!(index.corpus.files_indexed, 10);
        assert!(index.verify().is_ok());
    }
}
