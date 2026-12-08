import json
from urllib.parse import parse_qs, urlsplit

import pytest

from proofmesh.github_auth import App
from proofmesh.demo_task import seed_demo, TASK
from suite_helpers import mock_service
from test_mcp_and_merger import rpc
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster
from test_v23_invites_and_hot_tokens import request


@pytest.fixture
def app(monkeypatch):
    monkeypatch.setenv("PROOFMESH_GITHUB_CLIENT_ID", "fixture")
    monkeypatch.setenv("PROOFMESH_GITHUB_CLIENT_SECRET", "private-fixture")
    monkeypatch.setenv("PROOFMESH_ORIGIN", "https://host.example")
    return App.configured()


def login(app, db, monkeypatch, uid, name):
    state, url = app.begin(db)
    query = parse_qs(urlsplit(url).query)
    assert query["code_challenge_method"] == ["S256"]
    monkeypatch.setattr(App, "identify", lambda *a: (uid, name))
    with pytest.raises(PermissionError):
        app.finish(db, state, "wrong", "code")
    token = app.finish(db, state, state, "code")
    with pytest.raises(PermissionError):
        app.finish(db, state, state, "code")
    return token


@pytest.mark.parametrize("static", [False, True])
def test_bind_old_token_and_finish_existing_lease(tmp_path, app, monkeypatch, static):
    keys, tokens = roster(lead="admin", worker="prover")
    if not static:
        del tokens[keys["worker"]]
    with mock_service(tmp_path/"team.db") as svc, team_server(svc, tokens) as base:
        seed_demo(svc)
        key = keys["worker"] if static else svc.redeem_invite(svc.create_invite()["code"], "worker")["token"]
        def tool(name, args, bearer):
            status, result = request(base, "/mcp", rpc("tools/call", dict(name=name, arguments=args)), bearer)
            assert status == 200 and not result["result"]["isError"], result
            return json.loads(result["result"]["content"][0]["text"])
        tool("claim_node", dict(node_id="sub_1", agent_id="worker", model_id="gpt-5.4"), key)
        session = login(app, svc.db, monkeypatch, 123, "original")
        assert request(base, "/api/health", token=session)[0] == 401
        assert request(base, "/auth/github/account", {"token":keys["lead"]}, session)[0] == 403
        assert request(base, "/auth/github/account", {"token":key}, session)[1]["pending"] == "worker"
        report = request(base, "/api/admin/github", {}, keys["lead"])[1]
        choice = dict(github_id=123, action="approve", request_id=report["requests"][0]["request_id"])
        assert request(base, "/api/admin/github", choice, key)[0] == 403
        assert request(base, "/api/admin/github", choice, keys["lead"])[0] == 200
        renamed = login(app, svc.db, monkeypatch, 123, "renamed")
        assert request(base, "/api/health", token=renamed)[1]["member_id"] == "worker"
        node = dict(task_id=TASK, node_id="sub_1")
        work = request(base, "/auth/github/account", {}, renamed)[1]["work"]
        assert work["active"] == dict(total=1, nodes=[node])
        assert work["solved"]["total"] == 0
        assert tool("submit_proof", dict(node_id="sub_1",agent_id="worker",proof_body="by decide"), renamed)["ok"]
        work = request(base, "/auth/github/account", {}, renamed)[1]["work"]
        assert work["solved"] == dict(total=1, nodes=[node])
        assert work["active"]["total"] == 0
        assert svc.get_task_credits(TASK)["contributors"][0]["contributor"] == "worker"
        assert request(base, "/api/health", token=key)[0] == 200


def test_invite_and_persistent_auth_gate(tmp_path, app, monkeypatch):
    with mock_service(tmp_path/"team.db") as svc:
        with team_server(svc, public_dashboard=False) as base:
            assert request(base, "/api/health")[0] == 401
            bearer = login(app, svc.db, monkeypatch, 456, "newcomer")
            data = dict(member_id="new", code=svc.create_invite()["code"], roles=["admin"])
            assert request(base,"/auth/github/account",data,bearer)[0] == 403
            data["roles"] = ["prover"]
            assert request(base,"/auth/github/account",data,bearer)[1]["member_id"] == "new"
            assert request(base,"/api/health",token=bearer)[1]["role"] == "prover"
            request(base,"/auth/github/logout",{},bearer)
            assert request(base,"/api/health",token=bearer)[0] == 401
        monkeypatch.delenv("PROOFMESH_GITHUB_CLIENT_ID")
        monkeypatch.delenv("PROOFMESH_GITHUB_CLIENT_SECRET")
        with team_server(svc, public_dashboard=False) as base:
            assert request(base,"/api/health")[0] == 401


def test_migration_deadline_and_local_recovery(tmp_path, app, monkeypatch):
    import subprocess
    import sys
    import time

    path = tmp_path/"host.db"
    keys, tokens = roster(lead="admin", peer="prover")
    command = [sys.executable, "-m", "proofmesh.github_auth", "--db", str(path),
               "--github-id", "42", "--member", "lead", "--confirm"]
    subprocess.run(command, check=True)
    with mock_service(path) as svc, team_server(svc, tokens) as base:
        admin = login(app, svc.db, monkeypatch, 42, "lead-user")
        start = {"action": "start_migration"}
        assert request(base, "/api/admin/github", start, keys["lead"])[0] == 403
        status, report = request(base, "/api/admin/github", start, admin)
        assert status == 200 and 29 < (report["deadline"]-time.time())/86400 <= 30
        code = svc.create_invite()["code"]
        assert request(base, "/api/invites/redeem", dict(code=code, member_id="other"))[0] == 403
        assert request(base, "/api/health", token=keys["peer"])[0] == 200
        with svc.db.transaction() as conn:
            conn.execute("UPDATE github_policy SET legacy_deadline=0")
        assert request(base, "/api/health", token=keys["lead"])[0] == 401
        assert request(base, "/api/health", token=keys["peer"])[0] == 401
        assert request(base, "/api/admin/github", {}, admin)[0] == 200
        subprocess.run(command, check=True)
        assert request(base, "/api/health", token=admin)[0] == 401
        admin = login(app, svc.db, monkeypatch, 42, "lead-renamed")
        assert request(base, "/api/admin/github", {}, admin)[0] == 200


def test_pending_approval_revalidates_proof(tmp_path, app, monkeypatch):
    keys, tokens = roster(lead="admin")
    with mock_service(tmp_path/"team.db") as svc, team_server(svc,tokens) as base:
        issued = svc.redeem_invite(svc.create_invite()["code"], "legacy")
        web = login(app,svc.db,monkeypatch,101,"octocat")
        assert request(base,"/auth/github/account",{"token":issued["token"]},web)[0] == 200
        report = request(base,"/api/admin/github",{},keys["lead"])[1]
        approve = dict(action="approve",github_id=101,request_id=report["requests"][0]["request_id"])
        svc.revoke_member_token(issued["token_id"])
        assert request(base,"/api/admin/github",approve,keys["lead"])[0] == 403
        assert request(base,"/api/health",token=web)[0] == 401


def test_callback_uses_browser_cookie_and_single_use_state(tmp_path, app, monkeypatch):
    from http.cookiejar import CookieJar
    from urllib.error import HTTPError
    from urllib.request import build_opener, HTTPCookieProcessor
    from proofmesh.import_gap import NoRedirect

    browser = build_opener(NoRedirect(), HTTPCookieProcessor(CookieJar()))
    with mock_service(tmp_path/"team.db") as svc, team_server(svc) as base:
        monkeypatch.setattr(App, "identify", lambda *args: (123, "fixture"))
        with pytest.raises(HTTPError) as redirect:
            browser.open(base+"/auth/github/start")
        with redirect.value as response:
            assert response.code == 303
            state = parse_qs(urlsplit(response.headers["Location"]).query)["state"][0]
            cookie = response.headers["Set-Cookie"].split(";")[0]
        from urllib.request import Request
        callback = base+"/auth/github/callback?code=fixture&state="+state
        with pytest.raises(HTTPError) as no_cookie:
            build_opener().open(callback)
        assert no_cookie.value.code == 403
        with pytest.raises(HTTPError) as completed:
            browser.open(Request(callback, headers={"Cookie": cookie}))
        with completed.value as response:
            assert response.code == 303 and response.headers["Location"] == "/auth/github/account#welcome"
            assert response.headers["Cache-Control"] == "no-store"
            assert b"pm_web_" not in response.read()
            session_cookie, *attrs = response.headers["Set-Cookie"].split("; ")
            assert {"Secure", "HttpOnly", "SameSite=Lax", "Path=/", "Max-Age=28800"} <= set(attrs)
            assert session_cookie.startswith("__Host-" + "proofmesh_session=pm_web_")
        headers = {"Cookie": session_cookie, "Content-Type": "application/json"}
        with browser.open(Request(base+"/auth/github/session", headers=headers)) as res:
            assert json.load(res) == {"login": "fixture", "bound": False}
        with browser.open(Request(base+"/", headers=headers)) as res:
            page = res.read().decode()
            assert "const githubBound = false" in page
            assert 'id="github-join" href="/auth/github/account"' in page
            assert "请输入有效的访问令牌" not in page
        for origin in (None, "https://unrelated.example"):
            unsafe = headers if origin is None else {**headers, "Origin": origin}
            with pytest.raises(HTTPError) as denied:
                browser.open(Request(base+"/auth/github/logout", b"{}", unsafe))
            assert denied.value.code == 403
        headers["Origin"] = app.origin
        invite = svc.create_invite()["code"]
        join = json.dumps(dict(code=invite, roles=["prover"], member_id="member")).encode()
        with browser.open(Request(base+"/auth/github/account", join, headers)) as res:
            assert json.load(res)["member_id"] == "member"
        with browser.open(Request(base+"/auth/github/session", headers=headers)) as res:
            assert json.load(res) == {"login": "fixture", "bound": True}
        with browser.open(Request(base+"/api/health", headers=headers)) as res:
            assert json.load(res)["member_id"] == "member"
        with browser.open(Request(base+"/", headers=headers)) as res:
            page = res.read().decode()
            assert "const githubBound = true" in page
            assert 'id="github-username">fixture<' in page and 'id="github-logout"' in page
            assert "pm_web_" + session_cookie.split("pm_web_", 1)[1] not in page
        with browser.open(Request(base+"/auth/github/logout", b"{}", headers)) as res:
            assert "Max-Age=0" in res.headers["Set-Cookie"]
        with browser.open(Request(base+"/auth/github/session", headers=headers)) as res:
            assert json.load(res)["login"] is None
        with pytest.raises(HTTPError) as expired:
            browser.open(Request(base+"/api/health", headers=headers))
        assert expired.value.code == 401
        with pytest.raises(HTTPError) as replay:
            browser.open(Request(callback,headers={"Cookie":cookie}))
        assert replay.value.code == 403


def test_role_change_and_removal_disable_old_authority(tmp_path, app, monkeypatch):
    keys, tokens = roster(lead="admin", peer="planner")
    with mock_service(tmp_path/"team.db") as svc, team_server(svc,tokens) as base:
        web = login(app,svc.db,monkeypatch,17,"peer")
        request(base,"/auth/github/account",{"token":keys["peer"]},web)
        req = request(base,"/api/admin/github",{},keys["lead"])[1]["requests"][0]
        def manage(action, **data):
            return request(base, "/api/admin/github", dict(action=action,github_id=17,**data), keys["lead"])
        assert manage("approve",request_id=req["request_id"])[0] == 200
        assert manage("roles",roles=["prover"])[0] == 200
        assert request(base,"/api/health",token=web)[1]["role"] == "prover"
        assert request(base,"/api/health",token=keys["peer"])[0] == 401
        assert manage("remove")[0] == 200
        assert request(base,"/api/health",token=web)[0] == 401
        new_session = login(app,svc.db,monkeypatch,17,"peer")
        assert request(base,"/auth/github/account",{},new_session)[0] == 403


def test_recovery_without_provider_or_legacy_token(tmp_path, monkeypatch):
    import os
    import subprocess
    import sys
    if os.name != "posix":
        pytest.skip("private recovery file requires POSIX permissions")
    path, out = tmp_path/"board.db", tmp_path/"recovery"
    subprocess.run([sys.executable,"-m","proofmesh.github_auth","--db",str(path),"--github-id","42",
                    "--member","operator","--confirm","--session-file",str(out)],check=True)
    assert out.stat().st_mode & 0o777 == 0o600
    key = out.read_text().strip()
    with mock_service(path) as svc, team_server(svc,public_dashboard=False) as base:
        assert request(base,"/api/admin/settings")[0] == 401
        assert request(base,"/api/admin/settings",token=key)[0] == 200
        with svc.db.transaction() as conn:
            conn.execute("UPDATE github_sessions SET expires_at=0")
        assert request(base,"/api/admin/settings",token=key)[0] == 401


def test_exchange_uses_pkce_and_keeps_github_token_at_provider(tmp_path, app, monkeypatch):
    import base64
    import hashlib
    from io import BytesIO

    with mock_service(tmp_path / "host.db") as svc:
        state, authorize = app.begin(svc.db)
        challenge = parse_qs(urlsplit(authorize).query)["code_challenge"][0]
        calls = []

        class Provider:
            def open(self, req, *, timeout):
                calls.append(req.full_url)
                if len(calls) == 1:
                    payload = parse_qs(req.data.decode())
                    verifier = payload["code_verifier"][0]
                    encoded = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest())
                    assert encoded.decode().rstrip("=") == challenge
                    assert payload["redirect_uri"] == [app.callback]
                    assert payload["code"] == ["fixture-code"]
                    return BytesIO(b'{"access_token":"fixture-github-access"}')
                assert req.get_header("Authorization") == "Bearer fixture-github-access"
                return BytesIO(b'{"id":123,"login":"fixture-user"}')

        monkeypatch.setattr("proofmesh.github_auth.build_opener", lambda *handlers: Provider())
        bearer = app.finish(svc.db, state, state, "fixture-code")
        assert calls == ["https://github.com/login/oauth/access_token", "https://api.github.com/user"]
        assert bearer.startswith("pm_web_")
        with svc.db.transaction(write=False) as conn:
            dump = "\n".join(conn.iterdump())
        assert bearer not in dump and "fixture-github-access" not in dump


def test_account_profile_keeps_the_avatar_square():
    from proofmesh import github_view

    css = github_view.ACCOUNT
    # The text column may flex, but the avatar must keep its square box. A plain
    # `#profile > div` rule outranks `.avatar{flex:none}` and stretches it wide.
    assert "#profile > div:not(.avatar){min-width:0;flex:1}" in css
    assert "#profile > div{min-width:0;flex:1}" not in css
    avatar = css.split(".avatar{", 1)[1].split("}", 1)[0]
    assert "flex:none" in avatar and "width:5rem" in avatar and "height:5rem" in avatar


def test_non_canonical_host_redirects_oauth_and_join_without_setting_state_cookie(tmp_path, app, monkeypatch):
    """复现 #204：IP 或别名 Host 入口应 302 跳至规范 PROOFMESH_ORIGIN，不种错源 __Host- Cookie。"""
    from urllib.error import HTTPError
    from urllib.request import Request, build_opener
    from proofmesh.import_gap import NoRedirect

    opener = build_opener(NoRedirect())
    with mock_service(tmp_path / "team.db") as svc, team_server(svc) as base:
        # 1) 非规范 IP Host 访问 /auth/github/start、/auth/github/account、/join、/join/form -> 302 到规范域名
        for path in ("/auth/github/start", "/auth/github/account", "/join", "/join/form", "/join/form?next=1"):
            for host in ("8.130.165.51", "8.130.165.51:443", "alias.example"):
                with pytest.raises(HTTPError) as redirected:
                    opener.open(Request(base + path, headers={"Host": host}))
                with redirected.value as res:
                    assert res.code == 302
                    assert res.headers["Location"] == app.origin + path
                    assert res.headers["Cache-Control"] == "no-store"
                    assert res.headers["Referrer-Policy"] == "no-referrer"
                    assert res.headers.get("Set-Cookie") is None
        # 跳转阶段不得创建未使用的 github_flows 记录
        with svc.db.transaction(write=False) as conn:
            assert conn.execute("SELECT count(*) FROM github_flows").fetchone()[0] == 0

        # 2) 规范域名（大小写与默认 :443 端口归一化）正常发起 GitHub OAuth 并种 __Host-proofmesh_state
        for canonical_host in ("host.example", "HOST.EXAMPLE:443"):
            with pytest.raises(HTTPError) as oauth:
                opener.open(Request(base + "/auth/github/start", headers={"Host": canonical_host}))
            with oauth.value as res:
                assert res.code == 303
                assert res.headers["Location"].startswith("https://github.com/login/oauth/authorize?")
                assert "__Host-proofmesh_state=" in res.headers["Set-Cookie"]

        # 3) /auth/github/callback 绝不重定向，缺少同源 state cookie 仍严格返回 403
        with pytest.raises(HTTPError) as cb_denied:
            opener.open(Request(base + "/auth/github/callback?code=fake&state=fake",
                                headers={"Host": "8.130.165.51"}))
        assert cb_denied.value.code == 403

        # 4) 未启用 trust_proxy_hops 时忽略伪造的 X-Forwarded-Host（直连回环仍放行本地测试）
        with pytest.raises(HTTPError) as ignored_xfh:
            opener.open(Request(base + "/auth/github/start", headers={"X-Forwarded-Host": "8.130.165.51"}))
        assert ignored_xfh.value.code == 303


def test_trusted_proxy_forwarded_host_and_loopback_origin_mismatch_redirect(tmp_path, monkeypatch):
    """验证可信代理 X-Forwarded-Host 与回环规范来源（localhost vs 127.0.0.1）均正确跳转。"""
    from urllib.error import HTTPError
    from urllib.request import Request, build_opener
    from proofmesh.import_gap import NoRedirect

    opener = build_opener(NoRedirect())
    monkeypatch.setenv("PROOFMESH_GITHUB_CLIENT_ID", "fixture")
    monkeypatch.setenv("PROOFMESH_GITHUB_CLIENT_SECRET", "private-fixture")
    monkeypatch.setenv("PROOFMESH_ORIGIN", "https://host.example")

    # 可信代理跳数=1：代理转发的 X-Forwarded-Host=8.130.165.51 触发 302 跳转至规范域名
    with mock_service(tmp_path / "proxy.db") as svc, team_server(svc, trust_proxy_hops=1) as base:
        with pytest.raises(HTTPError) as redirected:
            opener.open(Request(base + "/auth/github/start", headers={"X-Forwarded-Host": "8.130.165.51"}))
        with redirected.value as res:
            assert res.code == 302
            assert res.headers["Location"] == "https://host.example/auth/github/start"
            assert res.headers.get("Set-Cookie") is None

    # X-Forwarded-For may contain two IPs while Caddy sends one X-Forwarded-Host.
    # The proxy hop count must not be applied to the independent host header.
    with mock_service(tmp_path / "two-proxies.db") as svc, team_server(svc, trust_proxy_hops=2) as base:
        for path in ("/join/form", "/auth/github/start"):
            with pytest.raises(HTTPError) as redirected:
                opener.open(Request(base + path, headers={
                    "Host": "host.example",
                    "X-Forwarded-Host": "alias.example",
                    "X-Forwarded-For": "203.0.113.4, 127.0.0.1",
                }))
            with redirected.value as res:
                assert res.code == 302
                assert res.headers["Location"] == "https://host.example" + path
                assert res.headers.get("Set-Cookie") is None
        with svc.db.transaction(write=False) as conn:
            assert conn.execute("SELECT count(*) FROM github_flows").fetchone()[0] == 0

    # 规范来源为 localhost 时，通过 127.0.0.1 访问同样跳转至 localhost，避免 __Host- cookie 跨主机丢失
    monkeypatch.setenv("PROOFMESH_ORIGIN", "http://localhost:8765")
    with mock_service(tmp_path / "local.db") as svc, team_server(svc) as base:
        with pytest.raises(HTTPError) as redirected:
            opener.open(Request(base + "/auth/github/start", headers={"Host": "127.0.0.1:8765"}))
        with redirected.value as res:
            assert res.code == 302
            assert res.headers["Location"] == "http://localhost:8765/auth/github/start"
            assert res.headers.get("Set-Cookie") is None
