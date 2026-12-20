use super::*;

// -------------------------------------------------------------------------
// Golden vectors. The first two are verbatim from the cross-repo contract
// ProofMesh-client/contract/device-token-vectors.json (computed by Python
// json.dumps + hmac). The remaining four pin the serialization corners the
// contract file does not cover: non-BMP surrogate pairs, quote/backslash/
// tab/é escaping, C0 control escaping, and the empty name.
// -------------------------------------------------------------------------

#[test]
fn enrollment_token_matches_python_golden_vectors() {
    // contract/device-token-vectors.json vectors[0]
    assert_eq!(
        enrollment_token("pm_setup_test", "prover", "laptop"),
        "pm_device_-eIdfUYPEaP5PVKkAuXeY-kPdo0EGNhRDxKDn6Z8gF8"
    );
    // contract/device-token-vectors.json vectors[1]
    assert_eq!(
        enrollment_token("pm_setup_test", "draft_verifier", "gpu-box"),
        "pm_device_DVKYNsgvmUlSV-QggTQIg-Ap16xxLmFYMsjh4h-n2Bc"
    );
    // Non-BMP device name: Python escapes it as a UTF-16 surrogate pair.
    assert_eq!(
        enrollment_token("pm_setup_测试密钥abc", "prover", "中文设备🐟"),
        "pm_device_EcBVWAQNoaIvw8rYnF_Yfs157BXs2gIjldPPE2qJHhA"
    );
    // Quote/backslash/tab/latin-1 escaping (lowercase \u00e9).
    assert_eq!(
        enrollment_token("pm_setup_test", "prover", "a\"b\\c\tdé"),
        "pm_device_AjkhTRIE628UHRtUEqxzM24ahnUdXiwQv1uIiQdSnME"
    );
    // C0 control escaping (\n short form, \u0000 for NUL).
    assert_eq!(
        enrollment_token("pm_setup_test", "planner", "x\ny\u{0}z"),
        "pm_device_KeFR8GkC8zUPIb3lCPL8e9hvTF5AnWZ1FEcNJn3izGY"
    );
    // Empty name.
    assert_eq!(
        enrollment_token("pm_setup_test", "prover", ""),
        "pm_device_bv_e0WpeNsn8IWEkfxeQGKwwDFGpCujC9TBmu5QIQP4"
    );
}

#[test]
fn py_dumps_matches_python_json_dumps_contexts() {
    assert_eq!(
        py_dumps_string_list(&["proofmesh-device-v1", "prover", "中文设备🐟"]),
        "[\"proofmesh-device-v1\", \"prover\", \"\\u4e2d\\u6587\\u8bbe\\u5907\\ud83d\\udc1f\"]"
    );
    assert_eq!(
        py_dumps_string_list(&["proofmesh-device-v1", "prover", "a\"b\\c\tdé"]),
        "[\"proofmesh-device-v1\", \"prover\", \"a\\\"b\\\\c\\td\\u00e9\"]"
    );
    assert_eq!(
        py_dumps_string_list(&["proofmesh-device-v1", "planner", "x\ny\u{0}z"]),
        "[\"proofmesh-device-v1\", \"planner\", \"x\\ny\\u0000z\"]"
    );
    assert_eq!(
        py_dumps_string_list(&["proofmesh-device-v1", "prover", ""]),
        "[\"proofmesh-device-v1\", \"prover\", \"\"]"
    );
}

#[test]
fn device_unicode_matches_python_boundaries() {
    assert_eq!(
        py_dumps_string_list(&["\u{ffff}\u{10000}"]),
        r#"["\uffff\ud800\udc00"]"#
    );
    assert!(printable_name("设备 📦"));
    for name in [
        "x\u{7f}",
        "x\u{ffff}",
        "x\u{200b}",
        "x\u{a0}",
        "x\n",
        "x\u{e000}",
    ] {
        assert!(!printable_name(name));
    }
}

#[test]
fn client_rejects_redirects_and_oversized_responses() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = GitHubDeviceHttpClient::new("test").unwrap();
    for redirect in [true, false] {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        let target = url.clone();
        let worker = std::thread::spawn(move || {
            let (mut conn, _) = server.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut buf = [0; 4096];
            let n = conn.read(&mut buf).unwrap();
            assert!(n > 0);
            if redirect {
                write!(conn,"HTTP/1.1 307 Temporary Redirect\r\nLocation: {target}next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                drop(conn);
                server.set_nonblocking(true).unwrap();
                std::thread::sleep(Duration::from_millis(200));
                assert!(server.accept().is_err());
            } else {
                // Valid JSON without a declared length, beyond the streaming limit.
                let body = serde_json::to_string(&"X".repeat(65536)).unwrap();
                write!(conn, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}").unwrap();
            }
        });
        let result = runtime.block_on(client.post_form(&url, &[("client_id", "test")]));
        worker.join().unwrap();
        assert_eq!(result, Err(GitHubApiError::Unavailable));
    }
}

#[test]
fn available_roles_mirrors_python_set_algebra() {
    let roles = |grants: &[&str]| -> Vec<String> {
        available_roles(&grants.iter().map(|g| g.to_string()).collect::<Vec<_>>())
    };
    assert_eq!(roles(&[]), Vec::<String>::new());
    assert_eq!(roles(&["prover"]), vec!["prover"]);
    assert_eq!(roles(&["planner"]), vec!["planner", "prover"]);
    // admin triggers every branch: planner+prover, draft_verifier, trusted_verifier.
    assert_eq!(
        roles(&["admin"]),
        vec!["draft_verifier", "planner", "prover", "trusted_verifier"]
    );
    // verifier alone grants only draft_verifier; a trusted_verifier grant
    // passes through the intersection untouched (only admin *adds* it).
    assert_eq!(roles(&["verifier"]), vec!["draft_verifier"]);
    assert_eq!(
        roles(&["trusted_verifier"]),
        vec!["draft_verifier", "trusted_verifier"]
    );
    assert_eq!(
        roles(&["admin", "verifier"]),
        vec!["draft_verifier", "planner", "prover", "trusted_verifier"]
    );
    assert_eq!(
        roles(&["prover", "draft_verifier"]),
        vec!["draft_verifier", "prover"]
    );
    // Unknown grants never leak into the output.
    assert_eq!(roles(&["bogus"]), Vec::<String>::new());
}
