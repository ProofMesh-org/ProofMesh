use super::expect;
use async_trait::async_trait;
use pm_service::account::base64url_no_pad;
use pm_service::account::web::device::{DeviceGrant, Exchange};
use pm_service::account::web::{GitHubApiError, GitHubProfile, GitHubWebApi};
use pm_service::auth::sha256_bearer;
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{json, Value};

pub(super) struct TestGitHubApi {
    pub(super) id: i64,
    pub(super) login: String,
}

#[async_trait]
impl GitHubWebApi for TestGitHubApi {
    async fn device_code(&self) -> Result<DeviceGrant, GitHubApiError> {
        Ok(DeviceGrant {
            device_code: "private-upstream".into(),
            user_code: "ABCD-1234".into(),
            expires_in: 600,
            interval: 1,
        })
    }
    async fn exchange_device(&self, code: &str) -> Result<Exchange, GitHubApiError> {
        assert_eq!(code, "private-upstream");
        Ok(Exchange::Approved(GitHubProfile {
            id: self.id,
            login: self.login.clone(),
        }))
    }

    async fn identify(
        &self,
        _: &str,
        _: &str,
        code: &str,
        verifier: &str,
    ) -> Result<GitHubProfile, GitHubApiError> {
        let digest_hex = sha256_bearer(verifier);
        let digest_bytes: Vec<u8> = (0..digest_hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&digest_hex[i..i + 2], 16).unwrap())
            .collect();
        let expected = base64url_no_pad(&digest_bytes);
        if code != expected {
            return Err(GitHubApiError::Unavailable);
        }
        Ok(GitHubProfile {
            id: self.id,
            login: self.login.clone(),
        })
    }
}

fn extract_cookie(headers: &reqwest::header::HeaderMap, name: &str) -> String {
    let prefix = format!("{name}=");
    for val in headers.get_all("set-cookie") {
        let text = val.to_str().unwrap();
        if let Some(rest) = text.strip_prefix(&prefix) {
            return rest.split(';').next().unwrap().to_string();
        }
    }
    panic!("missing set-cookie {name} in {headers:?}");
}

pub(super) async fn check_login(
    c: &Client,
    endpoint: &impl Fn(&str) -> Url,
    post: &impl Fn(&str, Value) -> RequestBuilder,
    origin: &str,
    build_commit: &str,
    deployed_at: &str,
) -> (String, String) {
    // 1. Anonymous public read works; anonymous write & retired endpoints are rejected.
    expect(c.get(endpoint("/api/v4/projects")), 200).await;
    expect(post("/api/v4/projects", json!({"title": "anon"})), 401).await;
    for retired in [
        "/api/github/join",
        "/api/invites/redeem",
        "/api/admin/invites",
        "/api/admin/github/promote-verifier",
        "/auth/github/device/activate",
    ] {
        expect(post(retired, json!({})), 404).await;
    }

    // 2. Runtime & anonymous web bootstrap metadata.
    let runtime_json = expect(c.get(endpoint("/api/runtime")), 200).await;
    assert_eq!(runtime_json["commit"], build_commit);
    assert_eq!(runtime_json["deployed_at"], deployed_at);
    assert_eq!(runtime_json["endpoints"]["me_tokens"], "/api/me/tokens");
    assert!(runtime_json["endpoints"]
        .get("auth_github_device_activate")
        .is_none());

    let anon_boot_res = c.get(endpoint("/api/web/bootstrap")).send().await.unwrap();
    assert_eq!(anon_boot_res.status(), 200);
    assert_eq!(
        anon_boot_res
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let anon_boot: Value = serde_json::from_str(&anon_boot_res.text().await.unwrap()).unwrap();
    assert_eq!(anon_boot["github_enabled"], true);
    assert_eq!(anon_boot["github_username"], Value::Null);
    assert_eq!(anon_boot["github_bound"], false);
    assert_eq!(anon_boot["project_api"], "v4");

    // 3. First GitHub Web OAuth login atomically provisions minimal `member` row.
    let mut start_url = endpoint("/auth/github/start");
    start_url.set_query(Some("next=/projects"));
    let start_res = c.get(start_url).send().await.unwrap();
    assert_eq!(start_res.status(), 302);
    let state_cookie = extract_cookie(start_res.headers(), "__Host-proofmesh_state");
    let location = Url::parse(
        start_res
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap(),
    )
    .unwrap();
    let state = location
        .query_pairs()
        .find_map(|(k, v)| (k == "state").then(|| v.into_owned()))
        .unwrap();
    let challenge = location
        .query_pairs()
        .find_map(|(k, v)| (k == "code_challenge").then(|| v.into_owned()))
        .unwrap();
    assert_eq!(state, state_cookie);

    let mut cb_url = endpoint("/auth/github/callback");
    cb_url.set_query(Some(&format!("state={state}&code={challenge}")));
    let cb_res = c
        .get(cb_url)
        .header("cookie", format!("__Host-proofmesh_state={state_cookie}"))
        .send()
        .await
        .unwrap();
    assert_eq!(cb_res.status(), 302);
    assert_eq!(
        cb_res.headers().get("location").unwrap().to_str().unwrap(),
        "/projects"
    );
    let web = extract_cookie(cb_res.headers(), "__Host-proofmesh_session");
    assert!(web.starts_with("pm_web_"));
    let cookie = format!("__Host-proofmesh_session={web}");

    // Session, bootstrap, and account snapshot all reflect immediate binding.
    assert_eq!(
        expect(
            c.get(endpoint("/auth/github/session"))
                .header("cookie", &cookie),
            200,
        )
        .await,
        json!({"login": "octo", "bound": true})
    );
    // GET /auth/github/account negotiates Accept (JSON -> 200, HTML -> 406, both Vary: Accept).
    let acct_json_res = c
        .get(endpoint("/auth/github/account"))
        .header("cookie", &cookie)
        .header("accept", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(acct_json_res.status(), 200);
    assert_eq!(
        acct_json_res
            .headers()
            .get("vary")
            .and_then(|v| v.to_str().ok()),
        Some("Accept")
    );
    let acct_json: Value = serde_json::from_str(&acct_json_res.text().await.unwrap()).unwrap();
    assert_eq!(acct_json, json!({"login": "octo", "bound": true}));

    let acct_html_res = c
        .get(endpoint("/auth/github/account"))
        .header("cookie", &cookie)
        .header("accept", "text/html,application/xhtml+xml")
        .send()
        .await
        .unwrap();
    assert_eq!(acct_html_res.status(), 406);
    assert_eq!(
        acct_html_res
            .headers()
            .get("vary")
            .and_then(|v| v.to_str().ok()),
        Some("Accept")
    );
    let acct_html: Value = serde_json::from_str(&acct_html_res.text().await.unwrap()).unwrap();
    assert_eq!(acct_html["error"], "not_acceptable");

    // Bare GET /auth/github/start (no ?next=) redirects callback to /auth/github/account#welcome.
    let bare_start_res = c.get(endpoint("/auth/github/start")).send().await.unwrap();
    assert_eq!(bare_start_res.status(), 302);
    let bare_cookie = extract_cookie(bare_start_res.headers(), "__Host-proofmesh_state");
    let bare_loc = Url::parse(
        bare_start_res
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap(),
    )
    .unwrap();
    let bare_state = bare_loc
        .query_pairs()
        .find_map(|(k, v)| (k == "state").then(|| v.into_owned()))
        .unwrap();
    let bare_challenge = bare_loc
        .query_pairs()
        .find_map(|(k, v)| (k == "code_challenge").then(|| v.into_owned()))
        .unwrap();
    let mut bare_cb_url = endpoint("/auth/github/callback");
    bare_cb_url.set_query(Some(&format!("state={bare_state}&code={bare_challenge}")));
    let bare_cb_res = c
        .get(bare_cb_url)
        .header("cookie", format!("__Host-proofmesh_state={bare_cookie}"))
        .send()
        .await
        .unwrap();
    assert_eq!(bare_cb_res.status(), 302);
    assert_eq!(
        bare_cb_res
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap(),
        "/auth/github/account#welcome"
    );
    let bound_boot = expect(
        c.get(endpoint("/api/web/bootstrap"))
            .header("cookie", &cookie),
        200,
    )
    .await;
    assert_eq!(bound_boot["github_username"], "octo");
    assert_eq!(bound_boot["github_bound"], true);

    let account = expect(
        post("/auth/github/account", json!({}))
            .header("cookie", &cookie)
            .header("origin", origin),
        200,
    )
    .await;
    assert_eq!(account["member_id"], "octo");
    assert_eq!(account["tier"], "member");
    assert_eq!(account["roles"], json!(["draft_verifier", "prover"]));
    assert_eq!(account["pending"], Value::Null);
    assert_eq!(account["devices"], json!([]));
    assert_eq!(account["work"], pm_domain::empty_github_work());

    (web, cookie)
}
