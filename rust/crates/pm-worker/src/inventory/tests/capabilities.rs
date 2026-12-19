use super::*;

#[test]
fn discovery_failure_and_mock_never_invent_a_local_environment() {
    let mut hb = Heartbeat {
        image_tier: "heavy",
        admission: true,
        selfcheck: Some(check()),
        ..Heartbeat::new("test")
    };
    let page = hb.pages(BATCH).unwrap().next().unwrap();
    let caps = &page["capabilities"];
    assert_eq!(caps["certificate_modules"], json!([]));
    assert_eq!(caps["certificate_module_builds"], json!([]));
    assert_eq!(caps["overlay_profiles"], json!({}));
    for field in [
        "modules",
        "local_environment_id",
        "l2_modules",
        "cached_overlays",
        "certificate_overlays",
        "selfcheck_l2_toolchain",
        "inventory_batch",
    ] {
        assert!(caps.get(field).is_none(), "{field}");
    }
    hb.admission = false;
    hb.backend = "mock";
    hb.inventory = Some(LocalInventory {
        modules: Some(&[]),
        ..Default::default()
    });
    let page = hb.pages(BATCH).unwrap().next().unwrap();
    let caps = &page["capabilities"];
    assert_eq!(caps["mock_static_imports"], true);
    assert!(page["available_memory_bytes"].is_null());
    for field in [
        "selfcheck",
        "selfcheck_instance",
        "memory_pressure",
        "modules",
        "local_environment_id",
        "l2_modules",
        "certificate_modules",
        "inventory_batch",
    ] {
        assert!(caps.get(field).is_none(), "{field}");
    }
}

#[test]
fn cached_overlays_are_filtered_sorted_and_bounded_by_profile() {
    let mut cached: Vec<_> = (0..260)
        .rev()
        .map(|i| format!("Test.M{i:03}@{}", "f".repeat(64)))
        .collect();
    cached.extend(["A@bad".into(), cached[259].clone()]);
    let mut heartbeat = Heartbeat {
        image_tier: "heavy",
        cached_overlays: &cached,
        inventory: Some(LocalInventory {
            toolchain: Some(TOOLCHAIN),
            ..Default::default()
        }),
        ..Heartbeat::new("test")
    };
    let caps = &heartbeat.payload().unwrap()["capabilities"];
    assert_eq!(caps["cached_overlays"].as_array().unwrap().len(), 256);
    assert_eq!(caps["cached_overlays"][0], cached[259]);
    assert_eq!(caps["cached_overlays"][255], cached[4]);
    assert_eq!(caps["l2_modules"], json!([]));
    assert_eq!(caps["l2_module_builds"], json!([]));
    assert!(caps.get("modules").is_none());
    assert!(caps.get("certificate_modules").is_none());
    assert!(caps.get("selfcheck_l2_toolchain").is_none());
    heartbeat.inventory.as_mut().unwrap().mathlib_rev = Some("unresolved");
    let caps = &heartbeat.payload().unwrap()["capabilities"];
    assert_eq!(caps["overlay_profiles"], json!({}));
    assert!(caps.get("cached_overlays").is_none());
}

#[test]
fn selfcheck_results_keep_only_the_host_wire_shape() {
    let result = json!({
        "id": "11".repeat(16),
        "checks": {
            "L1": {"ok": true, "execution_class": null, "duration_ms": 2,
                "local_environment_id": ENVIRONMENT, "lean_version": "4.36.0", "reported_toolchain": TOOLCHAIN},
            "L1_MATHLIB": {"ok": false, "execution_class": "RESOURCE_LIMIT", "duration_ms": 3,
                "local_environment_id": null, "lean_version": null, "reported_toolchain": null}
        }
    });
    let report = |value: &Value| {
        Heartbeat {
            selfcheck: Some(SelfCheck {
                start: false,
                result: Some(value),
                ..check()
            }),
            ..Heartbeat::new("report")
        }
        .payload()
    };
    let caps = &report(&result).unwrap()["capabilities"];
    assert_eq!(caps["selfcheck"]["result"], result);
    assert!(caps.get("selfcheck_start").is_none());
    for (key, value) in [
        ("ok", json!(false)),
        ("duration_ms", json!(-1)),
        ("local_environment_id", json!("bad")),
        ("execution_class", json!("ENV_FAULT")),
        ("unexpected", Value::Null),
    ] {
        let mut bad = result.clone();
        bad["checks"]["L1"][key] = value;
        assert_eq!(report(&bad), Err(Error::InvalidInventory));
    }
    assert_eq!(
        report(&json!({"id": INSTANCE, "checks": {}})),
        Err(Error::InvalidInventory)
    );
}
