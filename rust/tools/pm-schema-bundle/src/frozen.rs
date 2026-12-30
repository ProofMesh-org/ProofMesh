use pm_domain::SchemaMigrationDefinition;
use std::collections::BTreeMap;

/// Frozen checksums for all migrations already published through `0047`.
/// New migrations (`version > 47`, e.g. `26122801-my-change.sql`) need only a
/// single `.sql` file under `proofmesh/schema/sql/migrations/` — zero JSON edits.
pub(super) const FROZEN_PUBLISHED_MIGRATIONS: &[(i32, &str, &str)] = &[
    (
        1,
        "verifier-hot-partial-indexes",
        "6ea1edd503333d8e8599af50e66f702c3c440377dc35ebd5927cc356e2f2c9d1",
    ),
    (
        2,
        "verifier-admission-tiers",
        "aaa7d883203e7eedccb98d3a3177defa535d5532aec86a8a3a3967aeed38467c",
    ),
    (
        3,
        "verifier-admission-challenges",
        "d3196203fb87b9825133d7c4f0b1a434a80b2fe84400778f13df78bd418959d8",
    ),
    (
        4,
        "runtime-settings",
        "a459d6d7cd83eaf5cc2a8d9a4ccb9ba4c7926925f94276d1bd3b129da8206cad",
    ),
    (
        5,
        "exploration-attribution",
        "aeaba6676f2f246a09ffd077d248e82a6f972f30dde34e975385d2bca45b8322",
    ),
    (
        6,
        "bootstrap-data-repair",
        "859c24958220e9e8ef47e95eaf693913b72077e2220ae9064b7e8a656a810e46",
    ),
    (
        7,
        "verifier-hardware",
        "ca87a649fbec7a96259fe1f92a17f478fd6ffc1d2a60bbef2616cdb01191e6d5",
    ),
    (
        8,
        "event-outbox",
        "bf1c26f485b4bfa1a8678858105453a813d65edd292a5ca3562c94202fa0f307",
    ),
    (
        9,
        "event-results",
        "7ac95a015d08e8822a8f64921d1c2d544c067b0274c3c68774cd0c83f6c2afa3",
    ),
    (
        10,
        "patrol-candidates",
        "d7e4784e8fe205bc6b46ea5245bde0ca8b804c97b59b18db212b5fab278ba37d",
    ),
    (
        11,
        "mcp-oauth",
        "696e32cc8bf383e6e8c66fc52e86e872750019016dfbd9c6ba7276c3360ba3b4",
    ),
    (
        12,
        "internal-score-ledger",
        "72b21f34e31109b1931c7a4e2d41ee7db9b12e39dd524d3bd451bc158adf06f8",
    ),
    (
        16,
        "project-workbenches",
        "c5e7f361037d7b339d2914795dbdfa3a9fe4fcc8c29e01d520e5b026464f653c",
    ),
    (
        17,
        "verifier-replay",
        "5d108cf80a012175e346b7bbc43eb3e785fadb3b8b246ff01c14279d7ae8d44e",
    ),
    (
        18,
        "project-visibility",
        "02e6454ee905eefd29aef59ffa9849628acc8952dd89e02cfee94d078050f83a",
    ),
    (
        19,
        "drop-clear-participant-budget-trigger",
        "405be2cc6f94c884266a8597e224889bf1fa57e8abd689792d2e909e445da33b",
    ),
    (
        20,
        "drop-summary-change-triggers",
        "b11e185f20448ce6c0e7b9ef86731142b84b4a8210bc6b669302ba2d617d9788",
    ),
    (
        21,
        "drop-worker-slot-triggers",
        "6b4acf6ecaa156598546ce36060500ff2c63905eac7183362fca3741330543df",
    ),
    (
        22,
        "drop-oauth-tables",
        "c1d52223a612eaa84b51526982145d966ba95c2a2518186ccf5c69c7e288b1d7",
    ),
    (
        23,
        "project-knowledge-entries",
        "fe69ef632308b912b4969b0719f1421c09b7043927b465ee9a0fb82d57b7fa0c",
    ),
    (
        24,
        "project-work-sources",
        "3aa7685fc65b0ba8d9ef423be702240997927903dc0275fa59f404b4ce9192d1",
    ),
    (
        25,
        "simplify-identity-tables",
        "6669266dbe167717efb890eba305cb1e267a39be83652f3d153edaf5f2d10918",
    ),
    (
        26,
        "drop-verifier-tables",
        "84f7661389d39757f8dfdb347515c1a4f09d9a772d13f1c4572acde5a8ff7c93",
    ),
    (
        27,
        "drop-patrol-tables",
        "bcae274517886207f5cc4198dc6e9f0351f3db0749740ede20b25bf41e880076",
    ),
    (
        28,
        "external-verifier-dispatches",
        "82d6def716065c2e069f2b9e6469ae3cac61a095b31cec2719978cd1e850b321",
    ),
    (
        29,
        "retire-gateway-receipt-capture",
        "98d300360c6a0e5175a97695278c5ffda369ad8b4a29e77626f2d3985a3e3c77",
    ),
    (
        30,
        "external-verifier-decomposition-ops",
        "dfb6d0145f21e9ced2e5c09f343b14342de0d4fa9e7d53b9238cbd1212732813",
    ),
    (
        31,
        "project-dispatch-guards",
        "673bd730256666f271c98cf0fc0d2dae2c2a1b3ef751038a222a08113c1fd683",
    ),
    (
        32,
        "node-contributor-changes",
        "cb54589b6ab7d42317a989b443111911340a0df6d0166c472cdddc773c968a6a",
    ),
    (
        33,
        "dispatch-guard-ttl",
        "50a0dc4d6039cce271056d28f443d62a4f16952ed30098ba5316779b784e5488",
    ),
    (
        34,
        "github-device-flows",
        "662c212abbd2a1fcdad56344169c82a5d9882556df897523bd7ecbd9057e7c10",
    ),
    (
        35,
        "task-merge-retries",
        "a0ecc76918ca2738b65f684d00cf9bbe6c68444bdd6887809da4a94742c16f27",
    ),
    (
        36,
        "drop-node-summary-changes",
        "ee0ce97946778dd144d43e11a887a9ef088df0474d1971ac1511e6d049b744f4",
    ),
    (
        37,
        "drop-retired-legacy-tables",
        "cf14bb687514a6c26c15da3606cec689c2acbbb44f1eff1ee654f518a736d105",
    ),
    (
        38,
        "drop-archived-outbox-and-exploration-tables",
        "bbc8c145acb145fc37133fd19e4a4f6adf1b8a3f4c31993b0d8ed4e0b8bdfe7f",
    ),
    (
        39,
        "task-pause-reason",
        "847fcbfbbef26a7332f8c65318de3f6ab72a37aad099789d00dce02626e80622",
    ),
    (
        40,
        "replan-verification-jobs",
        "c1edcef965e0debd1bdf08f5393dbe1a2e233b018a33e5c134114079db8ed51a",
    ),
    (
        41,
        "leased-nodes-index",
        "555b272ece19f45428b336e64cbe12bdb76fecc32d3a3b560b48c4015e4d0eb8",
    ),
    (
        42,
        "claim-parent-indexes",
        "10af622e889a00b5a7f475b92c858e4e7459a6e74d644cbf20773475b66fc7a4",
    ),
    (
        43,
        "leased-owner-index",
        "7ee883c89716d6db5f2c72086c73fd62538658bd2f9c8c5da0417577efb1e74e",
    ),
    (
        44,
        "hot-read-summary-indexes",
        "eb08d020905199db9e9c490d1a68dc3011b69295aee4156f0c324f41e4b79d21",
    ),
    (
        45,
        "task-multi-file-merge",
        "71c95c730289186cde373f78c8b4a6d294a88b7af527b6eb8138385e82cda715",
    ),
    (
        46,
        "lease-reclaim-cooldown",
        "18fd8bbcb0c3d261efd948bdcb5a497c2ad24cfe913a9b921069c5df4786ef7e",
    ),
    (
        47,
        "verifier-lease-extension",
        "e0d42c4de048b369d9ba7bfcf1479d17340251aca8d2f58e5cb296804d897588",
    ),
];

pub(super) fn verify_frozen_history(
    migrations: &[SchemaMigrationDefinition],
) -> Result<(), String> {
    let by_version: BTreeMap<i32, &SchemaMigrationDefinition> =
        migrations.iter().map(|m| (m.version, m)).collect();
    let max_frozen = FROZEN_PUBLISHED_MIGRATIONS
        .last()
        .map(|(v, _, _)| *v)
        .unwrap_or(0);
    for &(version, expected_name, expected_checksum) in FROZEN_PUBLISHED_MIGRATIONS {
        let Some(actual) = by_version.get(&version) else {
            return Err(format!(
                "published migration {version} ({expected_name}) is missing"
            ));
        };
        if actual.name != expected_name || actual.checksum != expected_checksum {
            return Err(format!(
                "published migration {version} ({expected_name}) was modified: expected checksum {expected_checksum}, got {} (name={})",
                actual.checksum, actual.name
            ));
        }
    }
    for m in migrations {
        if m.version <= max_frozen
            && !FROZEN_PUBLISHED_MIGRATIONS
                .iter()
                .any(|(v, _, _)| *v == m.version)
        {
            return Err(format!(
                "unexpected historical migration version {} <= {max_frozen}; new migrations must use versions > {max_frozen} (e.g. YYMMDDNN)",
                m.version
            ));
        }
    }
    Ok(())
}
