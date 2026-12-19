use super::*;
use crate::inventory::local::valid_module;
use pm_executor::guard::MAX_PROOF_BYTES;

#[test]
fn personal_registration_owns_the_batch_and_limits_each_field() {
    let mut registration = crate::Registration::new("personal".into()).unwrap();
    let names: Vec<_> = (0..=crate::MAX_NAMES)
        .map(|i| format!("Toy.M{i:05}"))
        .collect();
    let builds = [format!("Toy.M00000@{}", "0".repeat(64))];
    let mut heartbeat = Heartbeat::for_registration(&registration, "none");
    heartbeat.inventory = Some(LocalInventory {
        modules: Some(&names[..crate::MAX_NAMES]),
        module_builds: Some(&builds),
        ..Default::default()
    });
    // 16,384 module names and a build fit on the same page.
    assert_eq!(heartbeat.pages(BATCH).unwrap().len(), 1);
    heartbeat.inventory.as_mut().unwrap().modules = Some(&names);
    let payload = heartbeat.payload().unwrap();
    let expected_id = payload["capabilities"]["local_environment_id"].clone();
    let instance = payload["capabilities"]["selfcheck_instance"].clone();
    let mut seen = Vec::new();
    registration
        .heartbeat(payload, |page| {
            let caps = &page["capabilities"];
            let batch = &caps["inventory_batch"];
            assert_eq!(caps["kinds"], json!(["L1"]));
            assert_eq!(caps["classes"], json!(["SHORT"]));
            assert_eq!(caps["only_own"], true);
            assert_eq!(caps["selfcheck_instance"], instance);
            assert_eq!(caps["local_environment_id"], expected_id);
            assert_eq!(batch["index"], seen.len());
            assert_eq!(batch["total"], 2);
            seen.push(caps["modules"].as_array().unwrap().len());
            if seen.len() == 1 {
                assert_eq!(caps["module_builds"], json!([]));
                return Ok(json!({"ok":true,"worker_id":"personal","inventory_batch":batch["id"]}));
            }
            assert_eq!(caps["module_builds"], json!(builds));
            Ok(json!({"ok":true,"worker_id":"personal","health_status":"SELFCHECK_PENDING"}))
        })
        .unwrap();
    assert_eq!(seen, [16_384, 1]);
}

#[test]
fn exact_byte_and_part_limits_include_the_widest_active_count() {
    let mut raw = Heartbeat {
        max_concurrency: 1000,
        active_jobs: 1,
        ..Heartbeat::new("limit")
    }
    .payload()
    .unwrap();
    raw["capabilities"]["toolchain"] = json!("test\"α\\🧪");
    raw["capabilities"]["modules"] = json!(["A", "B"]);
    let base = overhead(raw.clone());
    assert_eq!(paginate(raw.clone(), BATCH, base + 7).unwrap().len(), 1);
    assert_eq!(paginate(raw.clone(), BATCH, base + 6).unwrap().len(), 2);
    for limit in [base - 1, base, base + 2] {
        assert!(matches!(
            paginate(raw.clone(), BATCH, limit),
            Err(Error::InvalidInventory)
        ));
    }
    raw["capabilities"]["modules"] = json!(vec!["A"; 256]);
    let last = paginate(raw.clone(), BATCH, base + 3)
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(last["active_jobs"], 1);
    assert_eq!(
        last["capabilities"]["inventory_batch"],
        json!({"id":BATCH,"index":255,"total":256})
    );
    raw["capabilities"]["modules"] = json!(vec!["A"; 257]);
    assert!(matches!(
        paginate(raw, BATCH, base + 3),
        Err(Error::InvalidInventory)
    ));
}

#[test]
fn public_pages_split_at_eight_mib_including_the_envelope() {
    let names: Vec<_> = ('A'..='D')
        .map(|c| c.to_string().repeat(MAX_PROOF_BYTES))
        .collect();
    let heartbeat = Heartbeat {
        inventory: Some(LocalInventory {
            modules: Some(&names),
            ..Default::default()
        }),
        ..Heartbeat::new("large")
    };
    let pages = heartbeat.pages(BATCH).unwrap();
    assert_eq!(pages.len(), 2);
    for (page, count) in pages.zip([3, 1]) {
        assert!(serde_json::to_vec(&page).unwrap().len() <= 8 * 1024 * 1024);
        assert_eq!(
            page["capabilities"]["modules"].as_array().unwrap().len(),
            count
        );
    }
}

#[test]
fn invalid_names_builds_and_batch_ids_fail_before_paging() {
    for name in [
        "",
        "_A",
        "A.2",
        "A..B",
        "A.",
        "α",
        "Toy/A",
        "A@bad",
        &"A".repeat(MAX_PROOF_BYTES + 1),
    ] {
        let names = ["Valid".into(), name.into()];
        let hb = Heartbeat {
            inventory: Some(LocalInventory {
                modules: Some(&names),
                ..Default::default()
            }),
            ..Heartbeat::new("test")
        };
        assert!(matches!(hb.pages(BATCH), Err(Error::InvalidInventory)));
    }
    for build in [
        "Missing".into(),
        "A@f".into(),
        format!("A@{}", "F".repeat(64)),
        format!("A.@{}", "0".repeat(64)),
        format!("A@x@{}", "0".repeat(64)),
    ] {
        let builds = [build];
        let hb = Heartbeat {
            inventory: Some(LocalInventory {
                module_builds: Some(&builds),
                ..Default::default()
            }),
            ..Heartbeat::new("test")
        };
        assert!(matches!(hb.pages(BATCH), Err(Error::InvalidInventory)));
    }
    for bad in ["", "123", &"A".repeat(32), &"g".repeat(32), &"0".repeat(33)] {
        assert!(matches!(
            Heartbeat::new("test").pages(bad),
            Err(Error::InvalidInventory)
        ));
    }
}

#[test]
fn mirrored_inventory_must_fit_the_aggregate_host_limit() {
    // Each name fits alone, but all three copies total 66 MiB before framing.
    let names: Vec<_> = ('A'..='K')
        .map(|c| c.to_string().repeat(MAX_PROOF_BYTES))
        .collect();
    assert!(valid_module(&names[0]));
    let heartbeat = Heartbeat {
        image_tier: "heavy",
        admission: true,
        inventory: Some(LocalInventory {
            modules: Some(&names),
            ..Default::default()
        }),
        ..Heartbeat::new("test")
    };
    assert!(matches!(
        heartbeat.pages(BATCH),
        Err(Error::InvalidInventory)
    ));
}
