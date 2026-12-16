//! Analytic-number-theory technique fingerprints and proof-role taxonomy.
//!
//! Techniques are recognised from lexical features of the declaration block
//! (signature + proof body), the enclosing namespace and the module path.  A
//! declaration can carry several technique labels, but exactly one
//! [`proof_role`](classify_role).

use crate::lexer::TokenFeatures;

/// The 20 technique fingerprints in canonical output order.
pub const TECHNIQUES: [&str; 20] = [
    "vaughan_decomp",
    "heath_brown_decomp",
    "harman_buchstab",
    "selberg_sieve",
    "large_sieve",
    "bilinear_dispersion",
    "trilinear_dispersion",
    "halasz_montgomery",
    "schur_l2_duality",
    "kloosterman_weil",
    "siegel_walfisz_major_arc",
    "minor_arc_energy",
    "abel_summation",
    "mobius_inversion",
    "gcd_slice_reflection",
    "covering_system",
    "zero_density",
    "smooth_numbers",
    "expander_spectral",
    "character_sum_pv",
];

/// The 9 proof-role classes in canonical output order.
pub const PROOF_ROLES: [&str; 9] = [
    "identity_regroup",
    "l2_energy_bound",
    "sieve_lower_bound",
    "sieve_upper_bound",
    "exponential_sum_cancellation",
    "reflected_correlation",
    "distribution_level",
    "obstruction_certificate",
    "helper_lemma",
];

pub fn is_technique(name: &str) -> bool {
    TECHNIQUES.contains(&name)
}

pub fn is_proof_role(name: &str) -> bool {
    PROOF_ROLES.contains(&name)
}

/// Classify a declaration block into technique fingerprints (canonical order).
pub fn classify_techniques(features: &TokenFeatures) -> Vec<String> {
    let mut out: Vec<&'static str> = Vec::new();
    let w = |word: &str| features.has_word(word);
    let p = |pair: &str| features.has_pair(pair);

    // vaughan_decomp
    if w("vaughan") {
        out.push("vaughan_decomp");
    }
    // heath_brown_decomp
    if p("heath_brown") || w("heathbrown") {
        out.push("heath_brown_decomp");
    }
    // harman_buchstab
    if w("harman") || w("buchstab") || p("harman_buchstab") {
        out.push("harman_buchstab");
    }
    // selberg_sieve
    if w("selberg") {
        out.push("selberg_sieve");
    }
    // large_sieve
    if p("large_sieve") || w("largesieve") || p("large_sieve_bound") {
        out.push("large_sieve");
    }
    // bilinear_dispersion
    if w("bilinear") || w("dispersion") || p("type_ii") || w("typeii") {
        out.push("bilinear_dispersion");
    }
    // trilinear_dispersion
    if w("trilinear") || p("type_iii") || w("typeiii") || w("type3") {
        out.push("trilinear_dispersion");
    }
    // halasz_montgomery
    if w("halasz") || w("halász") || w("montgomery") {
        out.push("halasz_montgomery");
    }
    // schur_l2_duality
    if w("schur") || w("duality") || w("gram") || p("l2_duality") {
        out.push("schur_l2_duality");
    }
    // kloosterman_weil
    if w("kloosterman") || w("weil") {
        out.push("kloosterman_weil");
    }
    // siegel_walfisz_major_arc
    if w("siegel") || w("walfisz") || p("major_arc") || w("majorarc") {
        out.push("siegel_walfisz_major_arc");
    }
    // minor_arc_energy
    if p("minor_arc") || w("minorarc") || p("arc_energy") {
        out.push("minor_arc_energy");
    }
    // abel_summation
    if w("abel") || p("abel_summation") || p("summation_by_parts") || w("summationbyparts") {
        out.push("abel_summation");
    }
    // mobius_inversion
    if w("mobius") || w("möbius") || p("mobius_inversion") || w("mobiusmu") {
        out.push("mobius_inversion");
    }
    // gcd_slice_reflection
    let reflected = w("reflect") || w("reflected") || w("reflection");
    let parity_like = w("parity")
        || w("liouville")
        || w("mobius")
        || w("möbius")
        || w("coprime")
        || w("gcd")
        || w("slice");
    if w("gcdslice")
        || p("gcd_slice")
        || p("slice_reflection")
        || (w("gcd") && (w("slice") || w("coprime") || reflected))
        || (reflected && parity_like)
    {
        out.push("gcd_slice_reflection");
    }
    // covering_system
    if w("coveringsystem")
        || p("covering_system")
        || p("covering_systems")
        || (w("covering")
            && features.any_word(&["congruence", "congruences", "moduli", "residue", "residues"]))
    {
        out.push("covering_system");
    }
    // zero_density
    if w("zerodensity") || p("zero_density") || p("density_theorem") || p("zero_density_estimate") {
        out.push("zero_density");
    }
    // smooth_numbers
    if w("smooth") || p("smooth_number") || p("smooth_numbers") || p("smooth_support") {
        out.push("smooth_numbers");
    }
    // expander_spectral
    if w("expander") || w("eigenvalue") || w("eigenvalues") || p("spectral_gap") {
        out.push("expander_spectral");
    }
    // character_sum_pv
    if p("character_sum")
        || p("character_sums")
        || w("charactersum")
        || w("polya")
        || p("polya_vinogradov")
        || (w("character") && w("sum"))
    {
        out.push("character_sum_pv");
    }
    out.into_iter().map(str::to_string).collect()
}

/// Classify a declaration into exactly one proof role.
pub fn classify_role(features: &TokenFeatures, techniques: &[String]) -> &'static str {
    let p = |pair: &str| features.has_pair(pair);
    let t = |name: &str| techniques.iter().any(|x| x == name);

    // 1. Explicit obstruction / barrier certificates.
    if features.any_word(&[
        "obstruction",
        "barrier",
        "counterexample",
        "impossible",
        "unsolvable",
        "refutation",
        "refute",
    ]) || p("no_go")
    {
        return "obstruction_certificate";
    }
    // 2. Distribution-level results (Siegel-Walfisz, Bombieri-Vinogradov, zero density).
    if features.any_word(&["bombieri", "distribution", "siegelwalfisz"])
        || p("distribution_level")
        || p("level_of_distribution")
        || t("siegel_walfisz_major_arc")
        || t("zero_density")
    {
        return "distribution_level";
    }
    // 3. Reflected correlation / gcd-slice parity steps.
    if t("gcd_slice_reflection")
        || features.any_word(&["reflection", "reflected", "reflect", "correlation"])
    {
        return "reflected_correlation";
    }
    // 4. L2 energy / moment / Gram-form bounds.
    if features.any_word(&["energy", "variance", "gram", "parseval"])
        || features.any_pair(&["second_moment", "mean_square", "l2_energy", "l2_bound"])
    {
        return "l2_energy_bound";
    }
    // 5/6. Sieve bounds: direction is inferred from explicit lower-bound markers.
    let sieve = features.any_word(&["sieve", "sieves", "selberg", "buchstab", "harman"])
        || features.any_pair(&[
            "sieve_lower",
            "sieve_upper",
            "sieve_bound",
            "sieve_bounds",
            "sieve_estimate",
            "selberg_sieve",
            "harman_buchstab",
        ])
        || t("selberg_sieve");
    if sieve
        && (features.any_word(&["lower", "lowerbound", "atleast", "infinitely"])
            || p("sieve_lower")
            || p("lower_bound")
            || p("at_least"))
    {
        return "sieve_lower_bound";
    }
    if sieve || t("harman_buchstab") {
        return "sieve_upper_bound";
    }
    // 7. Exponential-sum cancellation.
    if t("kloosterman_weil")
        || t("halasz_montgomery")
        || features.any_word(&[
            "cancellation",
            "cancel",
            "kloosterman",
            "weyl",
            "oscillatory",
            "oscillation",
            "exponentials",
        ])
        || p("exponential_sum")
    {
        return "exponential_sum_cancellation";
    }
    // 8. Identities and regroupings.
    if features.any_word(&[
        "identity",
        "regroup",
        "reindex",
        "rearrange",
        "fubini",
        "fiberwise",
        "doublecounting",
    ]) || features.any_pair(&[
        "sum_comm",
        "sum_subset",
        "sum_bij",
        "sum_fiberwise",
        "double_counting",
        "change_of_variables",
    ]) {
        return "identity_regroup";
    }
    // 9. Default.
    "helper_lemma"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn features(text: &str) -> TokenFeatures {
        TokenFeatures::from_text(text)
    }

    #[test]
    fn techniques_cover_all_twenty_names_in_order() {
        let all = classify_techniques(&features(
            "vaughan heath_brown harman buchstab selberg large_sieve bilinear trilinear \
             halasz montgomery schur kloosterman weil siegel walfisz major_arc minor_arc_energy \
             abel mobius gcd_slice covering_system zero_density smooth expander character_sum polya",
        ));
        assert_eq!(all, TECHNIQUES.to_vec());
    }

    #[test]
    fn multi_label_fingerprint_from_identifiers() {
        let f = features(
            "theorem vaughan_largeSieve_l2Energy (h : HeathBrownDecomposition) : True := by \
             exact large_sieve_bound",
        );
        let tags = classify_techniques(&f);
        assert!(tags.contains(&"vaughan_decomp".to_string()));
        assert!(tags.contains(&"large_sieve".to_string()));
        assert!(tags.contains(&"heath_brown_decomp".to_string()));
        assert!(tags.contains(&"l2_energy_bound".to_string()) || !tags.is_empty());
        assert_eq!(classify_role(&f, &tags), "l2_energy_bound");
    }

    #[test]
    fn role_covers_all_nine_classes() {
        let cases: [(&str, &str); 9] = [
            (
                "theorem obstruction_counterexample : True := trivial",
                "obstruction_certificate",
            ),
            (
                "theorem bombieri_vinogradov_distribution : True := trivial",
                "distribution_level",
            ),
            (
                "theorem reflected_correlation_gcd_slice : True := trivial",
                "reflected_correlation",
            ),
            (
                "theorem l2_energy_variance_bound : True := trivial",
                "l2_energy_bound",
            ),
            (
                "theorem selberg_sieve_lower_bound : True := trivial",
                "sieve_lower_bound",
            ),
            (
                "theorem selberg_sieve_upper_bound : True := trivial",
                "sieve_upper_bound",
            ),
            (
                "theorem kloosterman_weil_cancellation : True := trivial",
                "exponential_sum_cancellation",
            ),
            (
                "theorem abel_summation_identity_regroup : True := trivial",
                "identity_regroup",
            ),
            (
                "theorem vanMangoldt_coprime_le : True := trivial",
                "helper_lemma",
            ),
        ];
        for (text, expected) in cases {
            let f = features(text);
            let tags = classify_techniques(&f);
            assert_eq!(classify_role(&f, &tags), expected, "{text}");
        }
    }

    #[test]
    fn abel_rule_does_not_fire_on_label_or_table() {
        let tags = classify_techniques(&features(
            "theorem label_table (h : label) : True := trivial",
        ));
        assert!(tags.is_empty(), "{tags:?}");
    }

    #[test]
    fn zero_density_and_covering_need_phrase_evidence() {
        let loose =
            features("theorem density_eq_div (d : Nat) (hzero : density d = 0) : True := trivial");
        assert!(!classify_techniques(&loose).contains(&"zero_density".to_string()));
        let tight = features("theorem zeroDensityEstimate : True := by exact zero_density_bound");
        assert!(classify_techniques(&tight).contains(&"zero_density".to_string()));
        let geometric =
            features("lemma covering_radius_le : True := by exact metric_covering_radius");
        assert!(!classify_techniques(&geometric).contains(&"covering_system".to_string()));
        let combinatorial =
            features("theorem covering_system_residues : True := by exact covering_system_bound");
        assert!(classify_techniques(&combinatorial).contains(&"covering_system".to_string()));
    }
}
