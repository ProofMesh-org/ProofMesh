"""Member-scoped verification, upgraded queues, and reuse of local verifier installations."""

import json
import os
import secrets
import shutil
import stat
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from dataclasses import asdict
from pathlib import Path
from types import SimpleNamespace

import pytest

from suite_helpers import case_context, leased_mock_task

from proofmesh import cli, local_config, server, toolchain
from proofmesh.db import ProofMeshDB
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier
from proofmesh.verifier_pool import RemoteVerifier
from proofmesh.worker import VerifierWorker
from test_mcp_and_merger import http, rpc
from test_v02_ops import team_server
from test_v03_planner_and_flex import call, success
from test_v20a_multi_planner_dispatch import task
from test_v20b_decoupled_verifier_pool import rejected

#: A toolchain spelling that is never the pin, for "some other release" fixtures.
#: Hardcoding e.g. v4.40.0 would change the meaning of the tests once the pin
#: moves past that release.
OTHER_TOOLCHAIN = "leanprover/lean4:v0.0.1"


@pytest.fixture
def service(tmp_path):
    with closing(ProofMeshDB(tmp_path / "board.db")) as db:
        yield ProofMeshService(db, RemoteVerifier(db, "mock", affinity_grace_seconds=.8, l1_timeout=4))


def test_dual_role_http(service, tmp_path, capsys):
    path = tmp_path / "members.json"
    assert cli.main(["init-tokens", "--planner", "alice", "--provers", "bob", "--verifiers", "alice,bob,gpu1",
                     "--out", str(path)]) == 0
    tokens = json.loads(path.read_text())
    keys = {v["member_id"]: k for k, v in tokens.items()}
    assert len(tokens) == 3 and all(k.startswith("pm_") for k in tokens)
    if sys.platform != "win32":
        assert stat.S_IMODE(path.stat().st_mode) == 0o600
    output = capsys.readouterr().out
    assert all(k not in output for k in tokens)
    for member, primary in (("alice", "planner"), ("bob", "prover")):
        assert tokens[keys[member]] == {"role": primary, "roles": [primary, "verifier"], "member_id": member}
        assert primary + "+verifier " + member in output
    assert tokens[keys["gpu1"]] == {"role": "verifier", "member_id": "gpu1"}
    del tokens[keys["bob"]]["role"]  # An explicit primary is optional.
    with team_server(service, tokens) as base, ThreadPoolExecutor(2) as clients:
        for member in ("alice", "bob"):
            token = keys[member]
            health = json.loads(http(base, "/api/health", token=token)[1])
            assert health["roles"] == tokens[token]["roles"] and health["role"] == health["roles"][0]
            tools = json.loads(http(base, "/mcp", rpc("tools/list"), token)[1])["result"]["tools"]
            assert ("create_task" in {t["name"] for t in tools}) == (member == "alice")
            worker = VerifierWorker(base, token=token, worker_id=member + "-local", backend="mock", only_own=True)
            worker._heartbeat()
        assert call(base, keys["bob"], "create_task", **task("blocked"))["error"]["code"] == -32003
        for path in ("/api/tasks", "/api/leaderboard", "/api/dispatch/queue"):
            rejected(403, http, base, path, None, keys["gpu1"])
        rejected(403, http, base, "/mcp", rpc("tools/list"), keys["gpu1"])

        local = VerifierWorker(base, token=keys["alice"], worker_id="alice-local", backend="mock", only_own=True)
        shared = VerifierWorker(base, token=keys["gpu1"], worker_id="shared-1", backend="mock")
        shared._heartbeat()
        create = clients.submit(success, base, keys["alice"], "create_task", **task("example"))
        assert shared.run_once(3) and create.result()["status"] == "ACTIVE"
        # The planner's own leased session uses the planner's draft worker.
        success(base, keys["alice"], "claim_node", node_id="exampleRoot", agent_id="alice:window", model_id="gpt-5.4")
        args = dict(node_id="exampleRoot", agent_id="alice:window", proof_body="by trivial")
        draft = clients.submit(success, base, keys["alice"], "verify_draft", **args)
        wait_queued(service.verifier)
        assert not shared.run_once() and local.run_once()
        assert draft.result()["ok"]
        workers = {w["worker_id"]: w for w in service.verifier.pool_status()["workers"]}
        assert workers["alice-local"]["jobs_completed"] == 1 and workers["shared-1"]["jobs_completed"] == 1
        assert workers["alice-local"]["capabilities"]["only_own"] and not workers["shared-1"]["capabilities"]["only_own"]

        proof = clients.submit(success, base, keys["alice"], "submit_proof", **args)
        wait_queued(service.verifier)
        assert not local.run_once()
        assert shared.run_once(3) and proof.result()["ok"]


def test_invalid_roles():
    for identity in [
        {"roles": ["prover", "planner"]}, {"roles": ["prover", "admin"]}, {"roles": ["admin", "planner"]},
        {"roles": []}, {"roles": ["other"]}, {"roles": "prover"}, {"roles": ["admin"], "role": "planner"},
    ]:
        with case_context(identity=identity), pytest.raises(ValueError):
            server.member_roles(identity)


def wait_queued(pool):
    with pool.db.verification_changed:
        assert pool.db.verification_changed.wait_for(lambda: pool.pool_status()["jobs"]["QUEUED"], timeout=2)


def finish(pool, job):
    result = Verifier("mock").verify(job["source"], job["expected_signature"])
    pool.complete_job(job["job_id"], job["worker_id"], job["lease_epoch"], asdict(result), trusted=True,
                      member_id=job["worker_member_id"])


def test_fallback(tmp_path):
    for mode in ["saturated", "stale", "wrong-kind", "wrong-backend", "hung", "disabled"]:
        with closing(ProofMeshDB(tmp_path / f"{mode}.db")) as db:
            pool = RemoteVerifier(db, "mock", affinity_grace_seconds=.8, l1_timeout=4)
            service = ProofMeshService(db, pool)
            if mode == "disabled":
                pool.affinity_grace_seconds = 0
            leased_mock_task(db, task("fallback"), "alice:editor")
            pool.record_heartbeat("alice-local", trusted=True, member_id="alice", backend="lean" if mode == "wrong-backend" else "mock",
                                  capabilities={"kinds": ["L2" if mode == "wrong-kind" else "L1"]})
            if mode == "saturated":
                with db.transaction() as conn:
                    now = time.time()
                    conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,status,source,created_at,worker_id,lease_expires_at)
                                 VALUES('busy','L1','mock','CLAIMED','',?,'alice-local',?)""", (now, now + 30))
            if mode == "stale":
                with pool.db.transaction() as conn:
                    conn.execute("UPDATE verifier_workers SET last_heartbeat_at=0")
            with ThreadPoolExecutor(2) as clients:
                # Long poll can already be asleep before the job arrives.
                shared = clients.submit(pool.claim_job, "shared-1", trusted=True, backend="mock", member_id="gpu1", wait_seconds=3)
                proof = clients.submit(service.verify_draft, "fallbackRoot", "alice:editor", "by trivial")
                job = shared.result(timeout=4)["job"]
                assert job["preferred_member_id"] == "alice"
                delay = job["affinity_until"] - job["created_at"]
                if mode == "hung":
                    assert delay == pytest.approx(.8, abs=.001)
                    assert job["affinity_until"] <= job["started_at"] < job["affinity_until"] + 1
                else:
                    assert delay == 0
                finish(pool, job)
                assert proof.result()["ok"]


def test_available_slot_and_own_priority(service):
    pool = service.verifier
    for member in ("alice", "bob"):
        leased_mock_task(service.db, task(member), member)
    pool.record_heartbeat("local", trusted=True, member_id="alice", backend="mock", capabilities={"kinds": ["L1"]})
    with ThreadPoolExecutor(3) as clients:
        bob = clients.submit(service.verify_draft, "bobRoot", "bob", "by trivial")
        wait_queued(pool)
        assert pool.claim_job("local", trusted=True, backend="mock", member_id="alice", only_own=True)["job"] is None
        alice = clients.submit(service.verify_draft, "aliceRoot", "alice", "by trivial")
        with pool.db.verification_changed:
            assert pool.db.verification_changed.wait_for(lambda: pool.pool_status()["jobs"]["QUEUED"] == 2, 2)
        own = pool.claim_job("local", trusted=True, backend="mock", member_id="alice")["job"]
        assert own["preferred_member_id"] == "alice"
        assert pool.pool_status()["workers"][0]["active_jobs"] == 1
        # Another draft arrives before the next heartbeat. The shared worker can take both jobs.
        more = clients.submit(service.verify_draft, "aliceRoot", "alice", "by trivial")
        with pool.db.verification_changed:
            assert pool.db.verification_changed.wait_for(lambda: pool.pool_status()["jobs"]["QUEUED"] == 2, 2)
        for expected in ("bob", "alice"):
            job = pool.claim_job("shared", trusted=True, backend="mock", member_id="gpu1", wait_seconds=2)["job"]
            assert job["preferred_member_id"] == expected and job["affinity_until"] == job["created_at"]
            finish(pool, job)
        finish(pool, own)
        assert all(f.result()["ok"] for f in (bob, alice, more))
        assert all(w["active_jobs"] == 0 for w in pool.pool_status()["workers"])
    for invalid in (1, None, "yes"):
        with pytest.raises(ValueError, match="boolean"):
            pool.claim_job("shared", trusted=True, backend="mock", only_own=invalid)
    with pytest.raises(ValueError, match="member-scoped"):
        pool.claim_job("shared", trusted=True, backend="mock", only_own=True)
    for invalid in (True, -1, float("inf"), float("nan")):
        with pytest.raises(ValueError, match="affinity"):
            RemoteVerifier(pool.db, affinity_grace_seconds=invalid)


def test_reclaim_releases_slot_and_affinity(service):
    pool = service.verifier
    leased_mock_task(service.db, task("retry"), "alice")
    pool.record_heartbeat("local", trusted=True, member_id="alice", backend="mock", capabilities={"kinds": ["L1"]})
    with ThreadPoolExecutor(1) as clients:
        proof = clients.submit(service.verify_draft, "retryRoot", "alice", "by trivial")
        old = pool.claim_job("local", trusted=True, backend="mock", member_id="alice", only_own=True, wait_seconds=2)["job"]
        assert pool.db.reclaim_expired_verification_jobs(now=old["lease_expires_at"]) == 1
        assert pool.pool_status()["workers"][0]["active_jobs"] == 0
        retry = pool.claim_job("shared", trusted=True, backend="mock")["job"]
        assert retry["job_id"] == old["job_id"] and retry["affinity_until"] is None
        finish(pool, retry)
        assert proof.result()["ok"]


@pytest.fixture
def layout(tmp_path, monkeypatch):
    home = tmp_path / "home"
    cwd = tmp_path / "workspace"
    project = home / "goldbach/lean"
    repo = project.parent
    toolkit = home / "goldbach-grh-circle-toolkit"
    lean_bin = toolchain.pinned_bin_dir(home)
    cache = project / ".lake/packages/mathlib/.lake/build/lib/lean/Mathlib.olean"
    lake_exe = lean_bin / ("lake.cmd" if sys.platform == "win32" else "lake")
    for path in (cwd / "lakefile.toml", project / "lakefile.toml", project / "lean-toolchain", cache,
                 repo / "tools/goldbach.py", repo / ".github/scripts/outside-guard.mjs",
                 toolkit / "scripts/check_guards.py", lake_exe, repo / ".git/goldbach-lease.json"):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.touch()
    (project / "lean-toolchain").write_text(toolchain.TOOLCHAIN + "\n")
    if sys.platform == "win32":
        lake_exe.write_text(f"@echo Lean (version {toolchain.VERSION}, fixture)\r\n")
    else:
        lake_exe.write_text(f"#!/bin/sh\necho 'Lean (version {toolchain.VERSION}, fixture)'\n")
        lake_exe.chmod(0o700)
    monkeypatch.chdir(cwd)
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("USERPROFILE", str(home))
    monkeypatch.setattr(local_config, "DEFAULT_CONFIG_PATHS", [home / ".config/proofmesh/verifier.json"])
    for key in (*local_config.PATH_KEYS, "verifier_config", "l2_image", "image_tier"):
        monkeypatch.delenv("PROOFMESH_" + key.upper(), raising=False)
    monkeypatch.delenv("GOLDBACH_REPO", raising=False)
    return dict(lean_project=project, lean_bin=lean_bin, goldbach_repo=repo, toolkit_dir=toolkit, mathlib_cache=cache)


def test_discovery_and_sources(layout, monkeypatch, tmp_path, capsys):
    opened = []
    original = Path.open
    def track(path, *args, **kwargs):
        opened.append(path)
        return original(path, *args, **kwargs)
    with monkeypatch.context() as patch:
        patch.setattr(Path, "open", track)
        paths = local_config.discover_local_verifier_env()
    assert set(opened) <= {Path.cwd() / "lean-toolchain", layout["lean_project"] / "lean-toolchain"}
    assert paths == {**layout, "sources": dict.fromkeys(local_config.PATH_KEYS, "auto")}
    paths = local_config.discover_local_verifier_env(auto_discover=False)
    assert all(paths[k] is None for k in layout)
    env = local_config.build_lean_env(layout["lean_bin"], base_env={"PATH": "/test"})
    assert env["PATH"].split(os.pathsep)[0] == str(layout["lean_bin"])
    assert "/test" not in env["PATH"].split(os.pathsep) and local_config.CACHE_ENV.items() <= env.items()

    cfg = tmp_path / "settings.json"
    cfg.write_text(json.dumps({"project_dir": str(layout["lean_project"])}))
    monkeypatch.setenv("PROOFMESH_LEAN_PROJECT", str(tmp_path))
    def doctor(*args):
        result = cli.main(["doctor", "--json", *args])
        return result, json.loads(capsys.readouterr().out)["checks"]
    assert doctor()[1]["lean_project"]["source"] == "env"
    status, checks = doctor("--config", str(cfg))
    assert status == 0 and checks["lean_project"]["source"] == "config"
    status, checks = doctor("--config", str(cfg), "--lean-project", str(tmp_path))
    assert status == 1 and checks["lean_project"]["source"] == "cli"


def test_discovery_ranks_projects_by_the_config_pinned_toolchain(tmp_path, monkeypatch, capsys):
    """REF-2, second half: the config pin must decide discovery, not only the doctor.

    The workspace root here is a default-pin project with a warm Mathlib cache and
    ``workspace/lean`` is a cold project pinned to a different release. Ranking
    with the env/default pin picks the root; the doctor then reports the active
    config pin as the expectation and would mark the project it just chose as a
    mismatch. ``resolve_local_paths`` must hand both consumers the same resolved
    toolchain.
    """
    home = tmp_path / "home"
    cwd = tmp_path / "work"
    cwd.mkdir(parents=True)
    (cwd / "lakefile.toml").touch()
    (cwd / "lean-toolchain").write_text(toolchain.TOOLCHAIN + "\n", encoding="utf-8")
    olean = cwd / ".lake/packages/mathlib/.lake/build/lib/lean/Mathlib.olean"
    olean.parent.mkdir(parents=True)
    olean.touch()
    pinned = cwd / "lean"
    pinned.mkdir()
    (pinned / "lakefile.toml").touch()
    (pinned / "lean-toolchain").write_text(OTHER_TOOLCHAIN + "\n", encoding="utf-8")
    monkeypatch.chdir(cwd)
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("USERPROFILE", str(home))
    for key in local_config.PATH_KEYS:
        monkeypatch.delenv("PROOFMESH_" + key.upper(), raising=False)
    monkeypatch.delenv(toolchain.OVERRIDE_ENV, raising=False)
    monkeypatch.delenv("GOLDBACH_REPO", raising=False)
    args = SimpleNamespace(no_auto_discover=False)

    assert local_config.resolve_local_paths(args, {})["lean_project"] == cwd.resolve()
    config = {toolchain.CONFIG_KEY: toolchain.version(OTHER_TOOLCHAIN)}
    assert local_config.resolve_local_paths(args, config)["lean_project"] == pinned.resolve()

    # The doctor resolves the same value: config-sourced expectation, and the
    # project check points at the project discovery just selected.
    config_path = tmp_path / "verifier.json"
    config_path.write_text(json.dumps(config), encoding="utf-8")
    config_path.chmod(0o600)
    monkeypatch.setattr(cli.shutil, "which", lambda *args, **kwargs: None)
    assert cli.main(["doctor", "--json", "--config", str(config_path)]) == 0
    report = json.loads(capsys.readouterr().out)
    assert report["expected"] == {"toolchain": OTHER_TOOLCHAIN, "source": "config"}
    assert report["checks"]["lean_project"]["detail"] == str(pinned.resolve())


def test_doctor_refuses_to_save_discovered_project_without_cache(layout, tmp_path, capsys):
    layout["mathlib_cache"].unlink()
    path = tmp_path / "verifier.json"
    assert cli.main(["doctor", "--write-config", str(path), "--json"]) == 1
    report = json.loads(capsys.readouterr().out)
    assert report["checks"]["lean_project"]["source"] == "auto"
    assert not report["checks"]["mathlib_cache"]["ok"] and not report["ok"]
    assert not path.exists()


def test_doctor_refuses_to_save_missing_toolkit_from_env(layout, tmp_path, monkeypatch, capsys):
    monkeypatch.setenv("PROOFMESH_TOOLKIT_DIR", str(tmp_path / "missing"))
    path = tmp_path / "verifier.json"
    assert cli.main(["doctor"]) == 0
    capsys.readouterr()
    assert cli.main(["doctor", "--write-config", str(path)]) == 1
    assert "FAIL  toolkit_dir" in capsys.readouterr().out
    assert not path.exists()


def test_doctor_config_and_worker_roundtrip(service, layout, tmp_path, capsys, monkeypatch):
    path = tmp_path / "nested/verifier.json"
    secret = "pm_" + secrets.token_urlsafe()
    monkeypatch.setenv("PROOFMESH_TOKEN", secret)
    assert cli.main(["doctor", "--verbose", "--write-config", str(path)]) == 0
    output = capsys.readouterr().out
    # Source tags (including auto-discovery) are part of the verbose contract.
    assert "[auto]" in output and secret not in output
    if sys.platform != "win32":
        assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert secret not in path.read_text()
    config = json.loads(path.read_text())
    assert config == {"token_env": "PROOFMESH_TOKEN", **{k: str(layout[k]) for k in local_config.PATH_KEYS}}
    with team_server(service, {secret: {"roles": ["verifier"], "member_id": "alice"}}) as base:
        config.update(url=base, worker_id="alice-local", backend="mock", only_own=True, max_concurrency=2)
        path.write_text(json.dumps(config))
        assert cli.main(["verifier-worker", "--config", str(path), "--once"]) == 0
        [worker] = service.verifier.pool_status()["workers"]
        assert (worker["worker_id"], worker["member_id"], worker["max_concurrency"]) == ("alice-local", "alice", 2)
        assert worker["capabilities"]["only_own"]
    def inspect(host):
        verifier = host.service.verifier
        assert verifier.project_dir == layout["lean_project"] and verifier.lean_bin == layout["lean_bin"]
        assert verifier.goldbach_repo == layout["goldbach_repo"] and verifier.toolkit_dir == layout["toolkit_dir"]
        assert verifier.backend == "mock" and verifier.l1_timeout == 7 and verifier.l2_timeout == 11
    monkeypatch.setattr(server.ProofMeshHTTPServer, "serve_forever", inspect)
    config.update(l1_timeout=3, l2_timeout=11)
    path.write_text(json.dumps(config))
    cli.main(["serve", "--db", str(tmp_path / "local.db"), "--port", "0", "--config", str(path), "--l1-timeout", "7"])


def test_doctor_stays_usable_with_an_invalid_toolchain_override(layout, tmp_path, capsys, monkeypatch):
    """A typo in the config pin must warn, not abort the whole doctor.

    The environment override with the identical typo only warns, so the config
    field follows the same contract: the bad value is named, ignored, and the
    default pin still decides the check.
    """
    monkeypatch.delenv(toolchain.OVERRIDE_ENV, raising=False)
    path = tmp_path / "verifier.json"
    path.write_text(json.dumps({toolchain.CONFIG_KEY: "lean4 v4.40"}), encoding="utf-8")
    if os.name != "nt":
        path.chmod(0o600)
    assert cli.main(["doctor", "--json", "--config", str(path)]) == 0
    report = json.loads(capsys.readouterr().out)
    assert report["ok"]
    assert report["expected"] == {"toolchain": toolchain.TOOLCHAIN, "source": "default"}
    item = report["checks"]["lean_toolchain"]
    assert item["ok"] and item["actual"] == toolchain.VERSION
    assert "ignoring invalid lean_toolchain='lean4 v4.40'" in item["detail"]

    assert cli.main(["doctor", "--config", str(path)]) == 0
    output = capsys.readouterr().out
    assert "WARN" in output and "lean4 v4.40" in output

    # ``--write-config`` must not launder the ignored typo into a fresh config, and
    # a config pin that was accepted is persisted in canonical form.
    written = tmp_path / "written.json"
    assert cli.main(["doctor", "--write-config", str(written), "--config", str(path)]) == 0
    capsys.readouterr()
    assert toolchain.CONFIG_KEY not in json.loads(written.read_text())
    path.write_text(json.dumps({toolchain.CONFIG_KEY: f"v{toolchain.VERSION}"}), encoding="utf-8")
    written.unlink()
    assert cli.main(["doctor", "--write-config", str(written), "--config", str(path)]) == 0
    capsys.readouterr()
    assert json.loads(written.read_text())[toolchain.CONFIG_KEY] == toolchain.TOOLCHAIN


def test_config_resolution_and_validation(layout, tmp_path, monkeypatch, capsys):
    assert local_config.load_verifier_config() == {}
    first = Path("proofmesh-verifier.json")
    [second] = local_config.DEFAULT_CONFIG_PATHS
    second.parent.mkdir(parents=True)
    second.write_text('{"worker_id":"second"}')
    assert local_config.load_verifier_config()["worker_id"] == "second"
    first.write_text('{"worker_id":"first"}')
    assert local_config.load_verifier_config()["worker_id"] == "second"
    monkeypatch.setenv("PROOFMESH_VERIFIER_CONFIG", str(tmp_path / "absent"))
    with pytest.raises(ValueError):
        local_config.load_verifier_config()
    assert local_config.load_verifier_config(first)["worker_id"] == "first"
    secret = "pm_" + secrets.token_urlsafe()
    first.write_text(json.dumps({"token": secret}))
    if sys.platform != "win32":
        first.chmod(0o644)
        with pytest.raises(ValueError, match="private"):
            local_config.load_verifier_config(first)
        first.chmod(0o600)
    assert local_config.load_verifier_config(first)["token"] == secret
    for raw in ("oops", "[]", '{"unknown":true}', '{"only_own":1}', '{"poll_wait":90}'):
        first.write_text(raw)
        with pytest.raises(ValueError):
            local_config.load_verifier_config(first)

    cfg_path = tmp_path / "verifier.json"
    cfg_path.write_text(
        '{"backend":"lean","l1_sandbox":"bwrap","l1_memory_limit":"6g","tier":"heavy","sandbox_external":true}\n',
        encoding="utf-8",
    )
    if os.name != "nt":
        cfg_path.chmod(0o600)
    loaded = local_config.load_verifier_config(cfg_path, auto_discover=False)
    assert loaded["l1_sandbox"] == "bwrap"
    assert loaded["tier"] == "heavy"
    assert loaded["l1_memory_limit"] == "6g"
    assert loaded["sandbox_external"] is True
    # BRK-14 renamed the sandbox flag and the policy key: a config that still
    # carries those names must fail loudly instead of being half-applied.
    for retired, hint in (
        ('{"unsafe_host_l1":false}', "sandbox_external"),
        ('{"baseline_policy":"policy.json"}', "policy"),
    ):
        cfg_path.write_text(retired, encoding="utf-8")
        with pytest.raises(ValueError, match=None) as exc:
            local_config.load_verifier_config(cfg_path, auto_discover=False)
        assert "removed verifier config fields" in str(exc.value) and hint in str(exc.value)

    # DEP-1: the image digest keys keep loading for one release with a warning.
    for deprecated in ('{"l1_image":"pinned:l1"}', '{"l2_image":"pinned:l2"}'):
        cfg_path.write_text(deprecated, encoding="utf-8")
        loaded = local_config.load_verifier_config(cfg_path, auto_discover=False)
        key = next(iter(json.loads(deprecated)))
        assert loaded[key] == json.loads(deprecated)[key]
        error = capsys.readouterr().err
        assert "deprecation warning" in error and key in error

    for bad_json, match in (
        ('{"l1_sandbox":"invalid"}', "l1_sandbox"),
        ('{"l1_memory_limit":"0g"}', "l1_memory_limit"),
        ('{"unsafe_host_l1":"yes"}', "unsafe_host_l1"),
        # A non-string toolchain is a structural error; an unparseable string is
        # tolerated and reported by toolchain.expected instead (see above).
        ('{"lean_toolchain": 440}', "lean_toolchain"),
        ('{"sandbox_external":"yes"}', "sandbox_external"),
        ('{"tier":"gpu"}', "tier"),
    ):
        cfg_path.write_text(bad_json, encoding="utf-8")
        with pytest.raises(ValueError, match=match):
            local_config.load_verifier_config(cfg_path, auto_discover=False)


def test_config_file_accepts_and_tolerates_the_toolchain_override(tmp_path):
    config = tmp_path / "verifier.json"
    config.write_text(json.dumps({toolchain.CONFIG_KEY: "leanprover/lean4:v4.40.0"}), encoding="utf-8")
    config.chmod(0o600)
    loaded = local_config.load_verifier_config(config)
    assert loaded[toolchain.CONFIG_KEY] == "leanprover/lean4:v4.40.0"

    # An unusable value is kept in the loaded config and reported by
    # ``toolchain.expected``: a single typo must not take the whole doctor down
    # while the identical environment typo only warns.
    config.write_text(json.dumps({toolchain.CONFIG_KEY: "lean4 v4.40"}), encoding="utf-8")
    loaded = local_config.load_verifier_config(config)
    assert loaded[toolchain.CONFIG_KEY] == "lean4 v4.40"
    spelling, source, problem = toolchain.expected(config=loaded, env={})
    assert (spelling, source) == (toolchain.TOOLCHAIN, "default")
    assert problem and toolchain.CONFIG_KEY in problem and "lean4 v4.40" in problem

    # A non-string value is still a structural config error.
    config.write_text(json.dumps({toolchain.CONFIG_KEY: 440}), encoding="utf-8")
    with pytest.raises(ValueError, match="lean_toolchain"):
        local_config.load_verifier_config(config)


def test_config_permissions_cover_sandbox_external_and_parent_ownership(tmp_path, monkeypatch):
    home = tmp_path / "home"
    config = home / ".config/proofmesh/verifier.json"
    config.parent.mkdir(parents=True)
    config.write_text(json.dumps({"sandbox_external": True}))
    monkeypatch.setenv("HOME", str(home))
    if os.name != "posix":
        # Windows carries no POSIX permission bits, so the loader must not reject the file.
        assert local_config.load_verifier_config(config, auto_discover=False)["sandbox_external"] is True
        return
    config.chmod(0o644)
    with pytest.raises(ValueError, match="private"):
        local_config.load_verifier_config(config, auto_discover=False)
    config.chmod(0o600)
    assert local_config.load_verifier_config(config, auto_discover=False)["sandbox_external"] is True
    # A group-writable ~/.config lets an attacker replace the whole proofmesh directory.
    (home / ".config").chmod(0o770)
    with pytest.raises(ValueError, match="group/other writable"):
        local_config.load_verifier_config(config, auto_discover=False)
    (home / ".config").chmod(0o755)
    monkeypatch.setattr(local_config.os, "getuid", lambda: config.stat().st_uid + 1)
    with pytest.raises(ValueError, match="owned by the current user"):
        local_config.load_verifier_config(config, auto_discover=False)


@pytest.mark.skipif(os.name != "posix", reason="POSIX permission bits only")
def test_config_permissions_check_the_symlink_directory_too(tmp_path, monkeypatch):
    """A symlinked config must be checked at the link's own directory as well: that directory
    decides which target the service loads next time."""
    home = tmp_path / "home"
    target_dir = home / ".config/proofmesh"
    target_dir.mkdir(parents=True)
    target = target_dir / "verifier.json"
    target.write_text(json.dumps({"sandbox_external": True}))
    target.chmod(0o600)
    link_dir = tmp_path / "links"
    link_dir.mkdir()
    link = link_dir / "verifier.json"
    link.symlink_to(target)
    for directory in (home, home / ".config", target_dir, link_dir):
        directory.chmod(0o755)
    monkeypatch.setenv("HOME", str(home))
    # Both directories private: the symlinked config still loads, so the check cannot simply
    # reject every symlink.
    assert local_config.load_verifier_config(link, auto_discover=False)["sandbox_external"] is True
    # The link's directory becomes group-writable, so another user can swap the link itself.
    link_dir.chmod(0o770)
    with pytest.raises(ValueError, match="group/other writable"):
        local_config.load_verifier_config(link, auto_discover=False)


def test_upgrade_persisted_workers_and_queue(tmp_path):
    path = tmp_path / "v20.db"
    with closing(ProofMeshDB(path)) as seed, seed.transaction() as conn:
        conn.execute("INSERT INTO verifier_workers(worker_id,backend,last_heartbeat_at) VALUES('original','mock',0)")
        conn.execute("INSERT INTO verification_jobs(job_id,status,backend,kind,source,created_at) VALUES('old','QUEUED','mock','L1','',0)")
    for _ in range(2):
        with closing(ProofMeshDB(path)) as db:
            entry, = RemoteVerifier(db).pool_status()["workers"]
            assert entry["worker_id"] == "original" and entry["worker_version"] == "unknown"
            assert not entry["update_available"]
            assert tuple(db.conn.execute("SELECT preferred_member_id,affinity_until FROM verification_jobs").fetchone()) == (None, None)
    with closing(ProofMeshDB(path)) as db:
        job = RemoteVerifier(db, "mock").claim_job("shared", trusted=True, backend="mock")["job"]
        assert job["job_id"] == "old"
