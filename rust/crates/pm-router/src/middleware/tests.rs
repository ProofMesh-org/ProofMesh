use super::headers::REQUEST_ID_MAX_LEN;
use super::*;

#[test]
fn request_ids_allow_common_proxy_formats() {
    assert!(is_safe_request_id("abc-123_def.4"));
    assert!(!is_safe_request_id(""));
    assert!(!is_safe_request_id("bad value"));
    assert!(!is_safe_request_id("crlf\r\ninjection"));
    assert!(!is_safe_request_id(&"x".repeat(REQUEST_ID_MAX_LEN + 1)));
}

#[test]
fn generated_request_ids_are_unique_and_safe() {
    let first = generate_request_id();
    let second = generate_request_id();
    assert_ne!(first, second);
    assert!(is_safe_request_id(&first));
}

#[test]
fn maintenance_exempt_matches_only_the_three_recovery_routes() {
    assert!(maintenance_exempt("POST", "/api/admin/maintenance"));
    assert!(maintenance_exempt("POST", "/internal/verifiers/quarantine"));
    assert!(maintenance_exempt(
        "POST",
        "/api/v4/projects/alpha/work/w1/dispatch-guard/force-release"
    ));

    for (method, path) in [
        ("GET", "/api/admin/maintenance"),
        ("GET", "/internal/verifiers/quarantine"),
        (
            "GET",
            "/api/v4/projects/alpha/work/w1/dispatch-guard/force-release",
        ),
        (
            "POST",
            "/api/v4/projects/alpha/work/w1/dispatch-guard/release",
        ),
        (
            "POST",
            "/api/v4/projects//work/w1/dispatch-guard/force-release",
        ),
        (
            "POST",
            "/api/v4/projects/../work/w1/dispatch-guard/force-release",
        ),
        (
            "POST",
            "/api/v4/projects/a/b/work/w1/dispatch-guard/force-release",
        ),
        (
            "POST",
            "/api/v4/projects/alpha/work/w1/dispatch-guard/force-release/",
        ),
        ("POST", "/api/tasks"),
    ] {
        assert!(
            !maintenance_exempt(method, path),
            "unexpected maintenance exemption for {method} {path}"
        );
    }
}
