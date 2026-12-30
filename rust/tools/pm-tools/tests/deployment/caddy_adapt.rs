fn dials(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if value["handler"] == "reverse_proxy" {
                for upstream in value["upstreams"].as_array().unwrap() {
                    out.push(upstream["dial"].as_str().unwrap().to_string());
                }
            }
            for item in map.values() {
                dials(item, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                dials(item, out);
            }
        }
        _ => {}
    }
}

fn adapt_with(overrides: &[(&str, &str)]) -> Vec<String> {
    let mut cmd = caddy();
    for (key, value) in overrides {
        cmd.env(key, value);
    }
    let output = cmd
        .args(["adapt", "--adapter", "caddyfile", "--config"])
        .arg(root().join("deploy/Caddyfile.example"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut targets = vec![];
    dials(
        &serde_json::from_slice(&output.stdout).unwrap(),
        &mut targets,
    );
    targets
}
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn default_caddy_targets() {
    let targets = adapt_with(&[]);
    let expected = bind();
    assert_eq!(targets.iter().filter(|s| **s == expected).count(), 3);
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:3000").count(), 2);
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:8792").count(), 1);
}
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn caddy_overrides_only_engine() {
    let targets = adapt_with(&[("PROOFMESH_ENGINE_UPSTREAM", "127.0.0.1:9999")]);
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:9999").count(), 3);
    assert!(!targets.contains(&bind()));
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:3000").count(), 2);
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:8792").count(), 1);
}
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn caddy_overrides_only_draft() {
    let targets = adapt_with(&[("PROOFMESH_DRAFT_UPSTREAM", "127.0.0.1:9998")]);
    let expected = bind();
    assert_eq!(targets.iter().filter(|s| **s == expected).count(), 3);
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:3000").count(), 2);
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:9998").count(), 1);
    assert!(!targets.iter().any(|s| s == "127.0.0.1:8792"));
}
