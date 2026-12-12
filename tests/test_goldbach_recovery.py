"""关键故障注入与恢复用例：从 #286 P2 历史用例中按当前接口重写（#387 收口后保留）。

来源文件（均已随 #387 删除，只从 git 历史取逻辑，不整份复活）：

* ``tests/test_v286_goldbach_sync_outbox.py``（19 例）
* ``tests/test_goldbach_gateway.py``（47 例，只取对账相关）

覆盖 issue #286 P2 的八个关键场景：远端已接受但本地超时、派发中途崩溃、
重复意图抑制、退避预算耗尽、terminal 4xx、PG 重开持久化、两级调度、
PG 模式 zero-sidecar。外部网络一律 mock，PG 用例走 ``tests/conftest.py``
的 ``pg_db`` 临时 schema harness。
"""

from __future__ import annotations

import copy
import json
import random
import re
import subprocess
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from io import BytesIO
from types import SimpleNamespace
from urllib.error import HTTPError
from urllib.parse import parse_qs, urlsplit

import pytest

from proofmesh import goldbach_policy
from proofmesh import goldbach_gateway as gw
from proofmesh import goldbach_host as host
from proofmesh import goldbach_sync as sync
from proofmesh.db import ProofMeshDB
from proofmesh.goldbach_runtime import GoldbachSyncRuntime
from proofmesh.verifier import Verifier

_GAP = {
    "id": "L-v286-demo",
    "module": "Conjectures.Demo.OutboxGap",
    "file": "lean/Conjectures/Demo/OutboxGap.lean",
    "imports": [],
    "statement": "True",
    "depth": 2,
}
_SOURCE = "theorem demo : True := by trivial\n"


class _MemorySettingsCursor:
    def __init__(self, rows=None, rowcount=0):
        self._rows = list(rows or [])
        self.rowcount = rowcount

    def fetchone(self):
        return self._rows[0] if self._rows else None

    def fetchall(self):
        return list(self._rows)


class _MemorySettingsConn:
    """只实现 ``runtime_settings`` 的乐观锁 CAS 语义，与 PG 后端保持一致。"""

    def __init__(self, db: "_MemorySettingsDB", *, write: bool):
        self.db = db
        self.write = write

    def execute(self, sql, params=None):
        args = tuple(params or ())
        normalized = " ".join(sql.split()).lower()
        if normalized.startswith("select value,version from runtime_settings where name="):
            row = self.db.store.get(args[0])
            return _MemorySettingsCursor([row] if row is not None else [], 1 if row else 0)
        if normalized.startswith("update runtime_settings set value="):
            self._require_write(normalized)
            value, name, expected_version = args
            if self._stale_once(name):
                return _MemorySettingsCursor([], 0)
            current = self.db.store.get(name)
            if current is None or current[1] != expected_version:
                return _MemorySettingsCursor([], 0)
            self.db.store[name] = (value, expected_version + 1)
            return _MemorySettingsCursor([], 1)
        if normalized.startswith("insert into runtime_settings"):
            self._require_write(normalized)
            name, value = args
            if self._stale_once(name):
                return _MemorySettingsCursor([], 0)
            if name in self.db.store:
                return _MemorySettingsCursor([], 0)
            self.db.store[name] = (value, 1)
            return _MemorySettingsCursor([], 1)
        raise AssertionError(f"unexpected SQL in _MemorySettingsDB: {' '.join(sql.split())}")

    def _require_write(self, sql):
        if not self.write:
            raise PermissionError(f"read-only transaction: {sql}")

    def _stale_once(self, name):
        if name in self.db.stale_once:
            self.db.stale_once.discard(name)
            return True
        return False


class _MemorySettingsDB:
    """线程安全的 ``runtime_settings`` CAS 内存替身（不落任何磁盘状态文件）。"""

    def __init__(self):
        self._lock = threading.RLock()
        self.store: dict[str, tuple[str, int]] = {}
        self.stale_once: set[str] = set()

    def inject_stale_once(self, name: str) -> None:
        """让第一次写入返回 rowcount=0，强制走一遍 CAS 重试路径。"""
        self.stale_once.add(name)

    @contextmanager
    def transaction(self, write: bool = True):
        with self._lock:
            snapshot = copy.deepcopy(self.store) if write else None
            try:
                yield _MemorySettingsConn(self, write=write)
            except BaseException:
                if write and snapshot is not None:
                    self.store = snapshot
                raise


def _git(repo, *args):
    return subprocess.check_output(["git", *args], cwd=repo, text=True).strip()


def _http_error(url: str, code: int, reason: str) -> HTTPError:
    return HTTPError(url, code, reason, {}, None)


# ---------------------------------------------------------------------------
# 1. 远端已接受、本地超时：对账确认 accepted，且不重复提交（幂等键复用）
# ---------------------------------------------------------------------------


def _oversized_merged_source():
    # Each closed node fits on its own. Only the assembled proof exceeds 2 MiB.
    padding = "    -- " + "x" * (64 * 1024) + "\n"
    sections = ["import Mathlib\n", "section\nprivate abbrev proofMeshRootFrozenContract : Prop :=\n  (True)\nend\n"]
    hypotheses = []
    for index in range(33):
        namespace = f"ProofMesh.Node_n{index}"
        sections.append(
            f"section\nnamespace {namespace}\ntheorem goal : True :=\n  by\n{padding}    trivial\n"
            f"end {namespace}\nend\n"
        )
        hypotheses.append(f"    have n{index} : (True) := {namespace}.goal\n")
    module = _GAP["module"]
    sections.append(
        f"section\ntheorem {module} : True :=\n  by\n" + "".join(hypotheses)
        + "    exact\n      n32\nend\n"
    )
    sections.append(f"example : proofMeshRootFrozenContract := @{module}\n")
    return "\n".join(sections)


@pytest.fixture
def multi_file_host_settings(pg_db):
    task = gw.contract(_GAP)
    settings = SimpleNamespace(
        lock=threading.Lock(), refresh=lambda: None, service=SimpleNamespace(db=pg_db),
        goldbach_account="Team", goldbach_claim_mode="before_submit", goldbach_submit_format="lean",
        certificates_enabled=False,
    )
    with pg_db.transaction() as conn:
        conn.execute(
            """INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,merged_source,merge_version)
               VALUES (?,?,?,?,'lean','PREFLIGHT_PASSED',?,1)""",
            (task["task_id"], task["module_name"], task["frozen_statement"],
             json.dumps(task["imports"]), _oversized_merged_source()),
        )
        conn.execute(
            """INSERT INTO nodes(task_id,node_id,statement,imports,status)
               VALUES (?,'root','True','[]','DECOMPOSED')""", (task["task_id"],),
        )
        for index in range(33):
            conn.execute(
                """INSERT INTO nodes(task_id,node_id,parent_node_id,statement,imports,status)
                   VALUES (?,?,'root','True','[]','VERIFIED')""", (task["task_id"], f"n{index}"),
            )
        verification = """INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,duration_ms,
                             lean_error_digest,verifiable_fact,compiler_checked)
                          VALUES (?,0,?,?,?,1,1,'','',1)"""
        conn.execute(verification, ("n0", "L1", "lean", 1))
        conn.execute(verification, ("root", "L2", "docker", 1))
        conn.execute(verification, ("root", "L2", "docker", 0))
    snapshot = host.gateway_snapshot(settings, task["task_id"])
    assert snapshot["progress"] and snapshot["source"] is None
    with pg_db.transaction() as conn:
        conn.execute(verification, ("root", "L2", "docker", 1))
    return settings


def test_standalone_cli_rejects_kproof_before_claim_and_on_policy_refresh(tmp_path, monkeypatch):
    args = SimpleNamespace(state=tmp_path, db=_MemorySettingsDB())
    backend = gw.PgGatewayStateBackend(args.db)
    ident = _GAP["id"]
    entry = {"gap": _GAP, "root": "root", "problem": "goldbach", "inactive": False}
    backend.save_catalogue({ident: entry})
    gateway = gw.Gateway(args)
    task = {
        **gw.contract(_GAP),
        "account": "Team",
        "mode": "before_submit",
        "root": "root",
        "backend": "lean",
        "submit_format": "kproof",
        "certificate_ready": True,
        "source": _SOURCE,
    }
    monkeypatch.setenv("PROOFMESH_GOLDBACH_CLI", str(tmp_path / "goldbach_cli.py"))
    monkeypatch.setattr(gateway, "policy", lambda _: task)
    monkeypatch.setattr(gw, "account_env", lambda *_: pytest.fail("unexpected account lookup"))
    monkeypatch.setattr(gw, "official", lambda *_: pytest.fail("unexpected claim"))
    with pytest.raises(gw.GatewayError, match="requires source submission"):
        gateway.step(ident)
    assert ident not in backend.read_jobs()

    # The Host can switch formats while the checkout is being prepared.
    with pytest.raises(gw.GatewayError, match="requires source submission"):
        gateway.ensure_lease(ident, {"state": "claiming", "account": "Team"}, entry, tmp_path, {})


def test_unsplittable_legacy_merge_does_not_claim(pg_db, tmp_path, monkeypatch):
    ident = _GAP["id"]
    backend = gw.PgGatewayStateBackend(pg_db)
    backend.save_catalogue({ident: {"gap": _GAP, "root": "root", "problem": "goldbach", "inactive": False}})
    gateway = gw.Gateway(SimpleNamespace(state=tmp_path, db=pg_db))
    task = {
        **gw.contract(_GAP),
        "account": "Team",
        "mode": "before_submit",
        "root": "root",
        "source": _oversized_merged_source().replace("x" * 65536, "x" * 131072, 1),
        "backend": "lean",
        "merge_version": 1,
    }
    monkeypatch.setattr(gateway, "policy", lambda _: task)
    monkeypatch.setattr(gw, "account_env", lambda *_: pytest.fail("unexpected account lookup"))
    with pytest.raises(gw.GatewayError, match="individual proof node"):
        gateway.step(ident)
    assert ident not in backend.read_jobs()


@pytest.mark.parametrize("retry_case", ["automatic", "multi-file", "dead-claim", "dead-submit", "saved-receipt"])
def test_gateway_submit_timeout_after_remote_accept_reconciles_to_accepted(pg_db, tmp_path, monkeypatch, retry_case, request):
    """远端接受上传后网络超时，重启后按官方状态对账成 accepted，全程只 claim/submit 一次。

    来源：``tests/test_v286_goldbach_sync_outbox.py::
    test_pg_gateway_submit_timeout_after_remote_accept_reconciles_zero_json_sidecars``；
    对账/重启流程同时参考 ``tests/test_goldbach_gateway.py::
    test_sync_claim_commit_submit_and_restart``（``interruption="after"``）。
    走 PG16（``pg_db``），并断言网关 state 目录全程零 JSON sidecar。
    """
    official_repo = tmp_path / "official"
    official_repo.mkdir()
    _git(official_repo, "init", "-q", "-b", "main")
    _git(official_repo, "config", "user.name", "Test")
    _git(official_repo, "config", "user.email", "test@example.invalid")
    (official_repo / "tools").mkdir()
    (official_repo / "tools/goldbach.py").write_text("# fixture\n", encoding="utf-8")
    _git(official_repo, "add", "tools")
    _git(official_repo, "commit", "-qm", "init")
    monkeypatch.setattr(gw, "UPSTREAM", official_repo.as_uri())

    state_dir = tmp_path / "gateway-state"
    state_dir.mkdir()
    backend = gw.PgGatewayStateBackend(pg_db)
    ident = _GAP["id"]
    backend.save_catalogue({ident: {"gap": _GAP, "root": "root", "problem": "goldbach", "inactive": False}})

    multi_file = retry_case == "multi-file"
    stale_path = _GAP["file"].removesuffix(".lean") + "/Part99.lean"
    settings = request.getfixturevalue("multi_file_host_settings") if multi_file else None
    task = {
        **gw.contract(_GAP),
        "account": "Team",
        "mode": "before_submit",
        "root": "root",
        "source": _SOURCE,
        "progress": True,
        "backend": "lean",
        "merge_version": 1,
    }
    remote = {"gap": ident, "kind": "prove", "handle": "Team", "state": "working", "submission_id": ""}
    claims, uploads, reports = [], [], []

    def fake_request(_args, endpoint, payload=None):
        if endpoint == gw.API:
            if multi_file:
                return host.gateway_snapshot(settings)
            return {"account": "Team", "mode": "before_submit", "candidates": [ident]}
        if endpoint.startswith(gw.API + "/" + ident):
            if multi_file:
                submit_format = parse_qs(urlsplit(endpoint).query).get("submit_format", [None])[0]
                return host.gateway_snapshot(settings, ident, submit_format=submit_format)
            return {**task, "submit_format": "source"}
        if endpoint.endswith("/credits"):
            return {"primary_model": "model", "primary_harness": "other"}
        assert endpoint == gw.API + "/report", endpoint
        reports.append(host.gateway_report(payload))
        return {"ok": True}

    def fake_official(repo, argv, env=None, *, certificate=None):
        lease = repo / ".git/goldbach-lease.json"
        if argv[0] == "claim":
            if retry_case == "dead-claim" and repo.name == ident:
                raise gw.GatewayError("claim rejected")
            claims.append(env["login"])
            _git(repo, "switch", "-qc", "proof")
            base = _git(repo, "rev-parse", "HEAD")
            if multi_file:
                # A previous layout in the leased branch left an obsolete generated part.
                _git(repo, "sparse-checkout", "add", "--", "/" + stale_path)
                (repo / stale_path).parent.mkdir(parents=True, exist_ok=True)
                (repo / stale_path).write_text("-- old layout\n", encoding="utf-8")
                _git(repo, "add", "--", stale_path)
                _git(repo, "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                     "commit", "-qm", "Previous layout")
            gw.save(lease, {"handle": env["login"], "branch": "proof", "gap": _GAP, "base": base})
            return ""
        if argv == ["submit", "--help"]:
            return "--harness {other}"
        if argv[0] == "submit":
            assert "--no-kproof" in argv and certificate is None
            assert not _git(repo, "status", "--porcelain", "--untracked-files=all")
            if multi_file:
                base = gw.read(lease)["base"]
                diff = _git(repo, "diff", "--no-renames", "--name-status", base, "HEAD")
                changes = [row.split("\t") for row in diff.splitlines()]
                paths = [path for status, path in changes if status == "A"]
                assert len(paths) == len(changes)
                assert paths == sorted(paths) and len(paths) == 34
                target = _GAP["file"]
                assert target in paths
                assert stale_path not in paths and not (repo / stale_path).exists()
                blobs = {}
                for path in paths:
                    if path != target:
                        assert re.fullmatch(re.escape(target[:-5]) + r"/Part[1-9][0-9]*\.lean", path)
                    assert _git(repo, "ls-tree", "HEAD", "--", path).startswith("100644 blob ")
                    blob = subprocess.check_output(["git", "show", f"HEAD:{path}"], cwd=repo)
                    assert blob == (repo / path).read_bytes()
                    assert 0 < len(blob) <= 128 * 1024
                    blobs[path] = blob
                assert 2 * 1024**2 < sum(map(len, blobs.values())) <= 16 * 1024**2
                sources = b"\n".join(blobs.values())
                for index in range(33):
                    assert sources.count(f"\nnamespace ProofMesh.Node_n{index}\n".encode()) == 1
                assert f"theorem {_GAP['module']}".encode() in blobs[target]
            else:
                assert (repo / _GAP["file"]).read_text(encoding="utf-8") == _SOURCE
            uploads.append(_git(repo, "rev-parse", "HEAD"))
            head = _git(repo, "rev-parse", "HEAD")
            # 远端已接受：lease 回执先落盘并登记 submission_id，随后本地才超时。
            gw.save(
                lease,
                {**gw.read(lease), "requested": {"uploaded": True, "head": head, "submission_id": "sub-99"}},
            )
            remote.update(state="submitted", submission_id="sub-99")
            raise TimeoutError("socket timeout after remote submit accepted")
        assert argv == ["status", "--json"], argv
        return json.dumps(remote)

    monkeypatch.setattr(gw, "request_json", fake_request)
    monkeypatch.setattr(gw, "account_env", lambda _repo, account: {"login": account})
    monkeypatch.setattr(gw, "official", fake_official)

    args = SimpleNamespace(state=state_dir, repo=official_repo, db=pg_db, token="tok")

    # 第 1 个 tick：claim 成功，submit 在远端接受后抛超时。
    gw.Gateway(args).cycle()
    job = backend.read_jobs()[ident]
    if retry_case == "dead-claim":
        old_key = host.make_idempotency_key("claim", ident, attempt_scope="attempt-0:team")
        assert job["state"] == "blocked"
        assert backend.outbox.get(old_key)["state"] == "FAILED_TERMINAL"
        gw.Gateway(args).manual_retry(ident)
        gw.Gateway(args).cycle()
        job = backend.read_jobs()[ident]
        assert job["attempt"] == 1
        assert job["claim_outbox_key"] == host.make_idempotency_key("claim", ident, attempt_scope="attempt-1:team")
        assert backend.outbox.get(old_key)["attempts"] == 1
    assert job["state"] == "submitting"
    assert claims == ["Team"]
    assert uploads == [job["head"]]
    submit_key = job["outbox_key"]
    assert submit_key.startswith("submit:" + ident + ":")
    failed = backend.outbox.get(submit_key)
    assert failed["state"] == host.OutboxState.FAILED_RETRYABLE.value
    assert failed["attempts"] == 1
    uuid_before_restart = failed["submission_uuid"]

    if retry_case == "dead-submit":
        # A later terminal failure blocks the same upload while its receipt is in flight.
        backend.outbox.record_failure(submit_key, ValueError("terminal error"))
        gw.Gateway(args).record(ident, state="blocked", resume_state="submitting", failures=3)
        gw.Gateway(args).manual_retry(ident)
        assert backend.read_jobs()[ident]["attempt"] == job["attempt"]
        assert backend.outbox.get(submit_key)["attempts"] == 0
    elif retry_case == "saved-receipt":
        backend.outbox.record_remote_accepted(submit_key, remote_ref="sub-99", recovered=True)
        gw.Gateway(args).record(ident, state="blocked", resume_state="submitting", failures=3)
        gw.Gateway(args).manual_retry(ident)
        assert backend.read_jobs()[ident]["state"] == "submitted"
        assert backend.read_jobs()[ident]["submission_id"] == "sub-99"

    # 第 2 个 tick（模拟网关进程重启）：只靠官方 status 对账，不重新上传。
    remote.update(state="accepted", published_sha="b" * 40)
    gw.Gateway(args).cycle()
    job = backend.read_jobs()[ident]
    assert job["state"] == "accepted"
    assert job["submission_id"] == "sub-99"
    assert job["published_sha"] == "b" * 40
    assert claims == ["Team"], "对账路径不得重新 claim"
    assert uploads == [job["head"]], "对账路径不得重复提交"

    reconciled = backend.outbox.get(submit_key)
    assert reconciled["state"] == host.OutboxState.RECONCILED.value
    assert reconciled["idempotency_key"] == submit_key == job["outbox_key"]
    assert reconciled["submission_uuid"] == uuid_before_restart == job["outbox_uuid"]
    metrics = backend.outbox.metrics()
    assert metrics["stats"]["reconciled_from_recovery"] == 1
    assert metrics["stats"]["duplicate_suppressed"] == 0
    assert metrics["by_state"]["RECONCILED"] == 2
    assert reports[-1]["outbox"]["by_state"]["RECONCILED"] == 2

    # PG 后端零 sidecar：state 目录连 checkout 都已在 accepted 时清掉。
    assert list(state_dir.rglob("*.json")) == []
    assert list(state_dir.iterdir()) == []


def test_remote_accept_probe_recovers_local_commit_without_redispatch():
    """outbox 处于 DISPATCHING 时重启，探测到远端已接受则只补本地 commit，不再派发。

    来源：``tests/test_v286_goldbach_sync_outbox.py::
    test_fault_injection_crash_mid_dispatch_and_after_remote_accepted``（Case A 前半段扩展）。
    """
    db = _MemorySettingsDB()
    remote_accepted = set()
    dispatches = []

    def crash_after_remote_accept(entry):
        dispatches.append(entry["submission_uuid"])
        remote_accepted.add(entry["submission_uuid"])
        raise SystemExit("simulated SIGKILL mid-dispatch")

    with pytest.raises(SystemExit):
        host.OutboxReconciler(host.GoldbachOutboxStore(db)).execute(
            action="submit",
            task_id="L-recovery-probe",
            artifact_sha256="sha-probe",
            dispatch=crash_after_remote_accept,
            now=1000.0,
        )
    key = host.make_idempotency_key("submit", "L-recovery-probe", artifact_sha256="sha-probe")
    stuck = host.GoldbachOutboxStore(db).get(key)
    assert stuck["state"] == host.OutboxState.DISPATCHING.value
    assert len(dispatches) == 1
    with pytest.raises(host.IllegalStateTransition):
        host.GoldbachOutboxStore(db).transition(key, host.OutboxState.RECONCILED, now=1001.0)

    committed = []

    def must_not_dispatch(_entry):
        raise AssertionError("recovery must not dispatch after the remote already accepted")

    entry, outcome = host.OutboxReconciler(host.GoldbachOutboxStore(db)).execute(
        action="submit",
        task_id="L-recovery-probe",
        artifact_sha256="sha-probe",
        dispatch=must_not_dispatch,
        probe_remote=lambda e: host.RemoteProbeResult(
            accepted=(e["submission_uuid"] in remote_accepted),
            remote_ref="rcpt-after-crash",
        ),
        local_commit=lambda e: committed.append(e["remote_ref"]),
        now=1005.0,
    )
    assert outcome == "reconciled"
    assert entry["state"] == host.OutboxState.RECONCILED.value
    assert entry["idempotency_key"] == key
    assert committed == ["rcpt-after-crash"]
    assert len(dispatches) == 1, "同一 UUID 只允许一次远端派发"
    assert host.GoldbachOutboxStore(db).metrics()["stats"]["reconciled_from_recovery"] == 1


# ---------------------------------------------------------------------------
# 2. 派发中途崩溃 / REMOTE_ACCEPTED 后本地 commit 崩溃
# ---------------------------------------------------------------------------


def test_crash_mid_dispatch_and_after_remote_accepted_recover_on_restart():
    """进程内 DISPATCHING 重建后只允许合法转移；REMOTE_ACCEPTED 崩溃后不再 probe/dispatch。

    来源：``tests/test_v286_goldbach_sync_outbox.py::
    test_fault_injection_crash_mid_dispatch_and_after_remote_accepted``。
    """
    db = _MemorySettingsDB()
    remote_claims = []
    local_accounting = []

    # Case A: DISPATCHING 时进程硬崩（SystemExit），远端其实已接受 claim。
    def crash_during_claim(entry):
        remote_claims.append(entry["submission_uuid"])
        raise SystemExit("simulated SIGKILL mid-claim")

    with pytest.raises(SystemExit):
        host.OutboxReconciler(host.GoldbachOutboxStore(db)).execute(
            action="claim",
            task_id="L-recovery-crash-claim",
            attempt_scope="initial",
            dispatch=crash_during_claim,
            local_commit=lambda e: local_accounting.append(e["remote_ref"]),
            now=2000.0,
        )
    claim_key = host.make_idempotency_key("claim", "L-recovery-crash-claim", attempt_scope="initial")
    stuck = host.GoldbachOutboxStore(db).get(claim_key)
    assert stuck["state"] == host.OutboxState.DISPATCHING.value
    assert stuck["attempts"] == 1

    # 重启：恢复路径只允许 DISPATCHING -> REMOTE_ACCEPTED -> RECONCILED。
    entry, outcome = host.OutboxReconciler(host.GoldbachOutboxStore(db)).execute(
        action="claim",
        task_id="L-recovery-crash-claim",
        attempt_scope="initial",
        dispatch=lambda _e: pytest.fail("must not double-claim after crash"),
        probe_remote=lambda e: host.RemoteProbeResult(
            accepted=(e["submission_uuid"] in remote_claims),
            remote_ref="lease-99",
        ),
        local_commit=lambda e: local_accounting.append(e["remote_ref"]),
        now=2005.0,
    )
    assert outcome == "reconciled"
    assert entry["state"] == host.OutboxState.RECONCILED.value
    assert len(remote_claims) == 1
    assert local_accounting == ["lease-99"]

    # Case B: 远端接受已持久化为 REMOTE_ACCEPTED，本地 commit 时崩溃。
    dispatch_count = 0

    def dispatch_ok(_entry):
        nonlocal dispatch_count
        dispatch_count += 1
        return "prog-7"

    def crash_on_first_commit(_entry):
        if len(local_accounting) == 1:
            raise SystemExit("crash after remote accepted before local commit")

    with pytest.raises(SystemExit):
        host.OutboxReconciler(host.GoldbachOutboxStore(db)).execute(
            action="report_progress",
            task_id="L-recovery-crash-progress",
            artifact_sha256="prog-sha-1",
            dispatch=dispatch_ok,
            local_commit=crash_on_first_commit,
            now=2010.0,
        )
    progress_key = host.make_idempotency_key(
        "report_progress", "L-recovery-crash-progress", artifact_sha256="prog-sha-1"
    )
    accepted = host.GoldbachOutboxStore(db).get(progress_key)
    assert accepted["state"] == host.OutboxState.REMOTE_ACCEPTED.value
    assert dispatch_count == 1

    entry_b, outcome_b = host.OutboxReconciler(host.GoldbachOutboxStore(db)).execute(
        action="report_progress",
        task_id="L-recovery-crash-progress",
        artifact_sha256="prog-sha-1",
        dispatch=lambda _e: pytest.fail("must not re-dispatch REMOTE_ACCEPTED entry"),
        probe_remote=lambda _e: pytest.fail("must not re-probe REMOTE_ACCEPTED entry"),
        local_commit=lambda e: local_accounting.append(e["remote_ref"]),
        now=2012.0,
    )
    assert outcome_b == "reconciled"
    assert entry_b["state"] == host.OutboxState.RECONCILED.value
    assert dispatch_count == 1
    assert local_accounting == ["lease-99", "prog-7"]
    by_state = host.GoldbachOutboxStore(db).metrics()["by_state"]
    assert by_state["RECONCILED"] == 2
    assert by_state["DISPATCHING"] == 0
    assert by_state["REMOTE_ACCEPTED"] == 0


# ---------------------------------------------------------------------------
# 3. 重复意图抑制：同一 intent 并发/重试复用同一幂等键与 UUID
# ---------------------------------------------------------------------------


def test_duplicate_intent_reuses_idempotency_key_and_uuid_under_concurrency_and_cas_retry():
    """6 路并发入队 + CAS 失效重试，只产生一条 intent、一个 UUID、一次远端派发。

    来源：``tests/test_v286_goldbach_sync_outbox.py::
    test_duplicate_intent_suppression_reuses_uuid_under_concurrency_and_cas_retry``
    （并发断言限定在入队与顺序重试，不断言在途派发竞态）。
    """
    db = _MemorySettingsDB()
    db.inject_stale_once(host.OUTBOX_SETTING_NAME)
    barrier = threading.Barrier(6)

    def enqueue(_index):
        barrier.wait(timeout=5)
        return host.GoldbachOutboxStore(db).enqueue_intent(
            "submit",
            "L-recovery-dup",
            artifact_sha256="same-kproof-sha256",
            now=3000.0,
        )

    with ThreadPoolExecutor(max_workers=6) as pool:
        results = list(pool.map(enqueue, range(6)))

    keys = {entry["idempotency_key"] for entry, _ in results}
    uuids = {entry["submission_uuid"] for entry, _ in results}
    assert len(keys) == 1
    assert len(uuids) == 1
    assert sum(1 for _, created in results if created) == 1
    assert host.GoldbachOutboxStore(db).metrics()["stats"]["duplicate_suppressed"] == 5
    key = next(iter(keys))
    uuid_value = next(iter(uuids))
    assert host.deterministic_submission_uuid(key) == uuid_value

    dispatches = []

    def record_dispatch(entry):
        dispatches.append(entry["submission_uuid"])
        return "rcpt-" + entry["submission_uuid"][:8]

    reconciler = host.OutboxReconciler(host.GoldbachOutboxStore(db))
    entry, outcome = reconciler.execute(
        action="submit",
        task_id="L-recovery-dup",
        artifact_sha256="same-kproof-sha256",
        dispatch=record_dispatch,
        now=3001.0,
    )
    assert outcome == "reconciled"
    assert entry["submission_uuid"] == uuid_value
    assert dispatches == [uuid_value]

    # 完成后的重试同样是抑制，不产生第二条远端提交。
    retried, retry_outcome = reconciler.execute(
        action="submit",
        task_id="L-recovery-dup",
        artifact_sha256="same-kproof-sha256",
        dispatch=lambda _e: pytest.fail("duplicate dispatch must never happen"),
        now=3005.0,
    )
    assert retry_outcome == "reconciled"
    assert retried["submission_uuid"] == uuid_value
    assert len(dispatches) == 1
    assert host.GoldbachOutboxStore(db).metrics()["stats"]["duplicate_suppressed"] >= 6


# ---------------------------------------------------------------------------
# 4. 退避预算耗尽：达到最大重试次数后进入 terminal，不再重试
# ---------------------------------------------------------------------------


def test_retry_backoff_budget_exhaustion_enters_terminal_failure():
    """重试退避按指数增长，用尽 ``max_attempts`` 后 dead-letter，后续 tick 永不再派发。

    来源：``tests/test_v286_goldbach_sync_outbox.py::
    test_retry_backoff_with_jitter_and_budget_exhaustion``。
    """
    rng = random.Random(42)
    delays = [
        host.compute_backoff_delay(attempt, base_seconds=2.0, max_seconds=10.0, jitter_ratio=0.25, rng=rng)
        for attempt in (1, 2, 3, 4, 10)
    ]
    assert 1.5 <= delays[0] <= 2.5
    assert 3.0 <= delays[1] <= 5.0
    assert 6.0 <= delays[2] <= 10.0
    assert 7.5 <= delays[3] <= 10.0
    assert delays[4] <= 10.0

    db = _MemorySettingsDB()
    store = host.GoldbachOutboxStore(db)
    reconciler = host.OutboxReconciler(store, base_backoff=4.0, max_backoff=16.0, jitter_ratio=0.0)
    seen_uuids = []

    def fail_503(entry):
        seen_uuids.append(entry["submission_uuid"])
        raise _http_error("https://www.goldbach.tech/api/submit", 503, "Service Unavailable")

    first, first_outcome = reconciler.execute(
        action="submit", task_id="L-recovery-retry", artifact_sha256="sha-retry", dispatch=fail_503,
        max_attempts=3, now=100.0,
    )
    assert first_outcome == "deferred"
    assert first["state"] == host.OutboxState.FAILED_RETRYABLE.value
    assert first["attempts"] == 1
    assert first["next_retry_at"] == 104.0

    early, early_outcome = reconciler.execute(
        action="submit", task_id="L-recovery-retry", artifact_sha256="sha-retry", dispatch=fail_503,
        max_attempts=3, now=103.9,
    )
    assert early_outcome == "deferred"
    assert early["attempts"] == 1
    assert len(seen_uuids) == 1, "退避窗口内不得重新派发"

    second, second_outcome = reconciler.execute(
        action="submit", task_id="L-recovery-retry", artifact_sha256="sha-retry", dispatch=fail_503,
        max_attempts=3, now=104.0,
    )
    assert second_outcome == "deferred"
    assert second["attempts"] == 2
    assert second["next_retry_at"] == 112.0

    third, third_outcome = reconciler.execute(
        action="submit", task_id="L-recovery-retry", artifact_sha256="sha-retry", dispatch=fail_503,
        max_attempts=3, now=112.0,
    )
    assert third_outcome == "terminal"
    assert third["state"] == host.OutboxState.FAILED_TERMINAL.value
    assert third["attempts"] == 3
    assert len(set(seen_uuids)) == 1
    assert len(seen_uuids) == 3

    dead, dead_outcome = reconciler.execute(
        action="submit", task_id="L-recovery-retry", artifact_sha256="sha-retry",
        dispatch=lambda _e: pytest.fail("must not retry dead-lettered entry"),
        max_attempts=3, now=999.0,
    )
    assert dead_outcome == "terminal"
    assert dead["state"] == host.OutboxState.FAILED_TERMINAL.value
    assert len(seen_uuids) == 3
    metrics = store.metrics()
    assert metrics["by_state"]["FAILED_TERMINAL"] == 1
    assert metrics["stats"]["retried"] == 2
    assert metrics["stats"]["dead_lettered"] == 1


# ---------------------------------------------------------------------------
# 5. terminal 4xx：远端明确拒绝直接 terminal，不重试
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(("diagnostic", "retryable"), [
    (b"Desk claim failed (429): rate_limited", True),
    (b"HTTP 503: try later", True),
    (b"connection reset by peer", True),
    (b"Desk claim failed (403): forbidden", False),
    (b"unrecognized CLI argument", False),
])
def test_official_cli_failure_class_survives_redaction(monkeypatch, tmp_path, diagnostic, retryable):
    private = b"fixture-private-lease"
    failed = subprocess.CompletedProcess([], 1, stdout=private, stderr=diagnostic + b" " + private)
    monkeypatch.setattr(sync.subprocess, "run", lambda *args, **kwargs: failed)
    store = host.GoldbachOutboxStore(_MemorySettingsDB())
    reconciler = host.OutboxReconciler(store, jitter_ratio=0)
    intent = dict(action="claim", task_id="L-demo-cli", attempt_scope="initial")
    entry, _ = reconciler.execute(**intent, dispatch=lambda _: sync.official("tool", tmp_path, "claim"), now=100.)
    expected = host.OutboxState.FAILED_RETRYABLE if retryable else host.OutboxState.FAILED_TERMINAL
    assert entry["state"] == expected.value
    assert private.decode() not in json.dumps(store.snapshot())
    if retryable:
        assert entry["next_retry_at"] > 100.
        recovered, outcome = reconciler.execute(**intent, dispatch=lambda _: "remote-ref", now=entry["next_retry_at"] + 1)
        assert outcome == "reconciled" and recovered["attempts"] == 2


@pytest.mark.parametrize("status_code", [400, 403, 404, 409, 422])
def test_terminal_4xx_rejection_dead_letters_without_retry(status_code):
    """远端 4xx 策略拒绝立即 terminal，第二次 tick 不再派发。

    来源：``tests/test_v286_goldbach_sync_outbox.py::
    test_terminal_4xx_policy_rejection_dead_letters_immediately``。
    """
    db = _MemorySettingsDB()
    store = host.GoldbachOutboxStore(db)
    reconciler = host.OutboxReconciler(store)
    calls = 0

    def reject(_entry):
        nonlocal calls
        calls += 1
        raise _http_error("https://www.goldbach.tech/api/claim", status_code, "policy rejected")

    entry, outcome = reconciler.execute(
        action="claim",
        task_id=f"L-recovery-reject-{status_code}",
        attempt_scope="initial",
        dispatch=reject,
        max_attempts=5,
        now=100.0,
    )
    assert outcome == "terminal"
    assert entry["state"] == host.OutboxState.FAILED_TERMINAL.value
    assert entry["error_class"] == host.ErrorClass.TERMINAL.value
    assert entry["attempts"] == 1
    assert calls == 1

    again, again_outcome = reconciler.execute(
        action="claim",
        task_id=f"L-recovery-reject-{status_code}",
        attempt_scope="initial",
        dispatch=reject,
        max_attempts=5,
        now=999.0,
    )
    assert again_outcome == "terminal"
    assert again["attempts"] == 1
    assert calls == 1
    assert store.metrics()["stats"]["dead_lettered"] == 1
    assert store.metrics()["stats"]["retried"] == 0


# ---------------------------------------------------------------------------
# 6. PG16 重开持久化 + zero-sidecar
# ---------------------------------------------------------------------------


def test_pg_outbox_and_sync_state_survive_connection_reopen(pg_db, tmp_path):
    """PG 后端下 outbox/sync_state 关闭连接再打开仍可见，恢复时不重复提交、无 sidecar。

    来源：``tests/test_v286_goldbach_sync_outbox.py::
    test_pg16_outbox_cas_persistence_and_crash_recovery_across_reopen``。
    走 PG16（``pg_db``）。
    """
    db = pg_db
    remote_accepted = set()
    dispatch_calls = 0

    def flaky_dispatch(entry):
        nonlocal dispatch_calls
        dispatch_calls += 1
        remote_accepted.add(entry["submission_uuid"])
        raise TimeoutError("simulated timeout after remote accept")

    reconciler = host.OutboxReconciler(host.GoldbachOutboxStore(db), base_backoff=10.0, jitter_ratio=0.0)
    first, first_outcome = reconciler.execute(
        action="submit", task_id="L-recovery-pg16", artifact_sha256="pg16-sha",
        dispatch=flaky_dispatch, now=1000.0,
    )
    assert first_outcome == "deferred"
    assert first["state"] == host.OutboxState.FAILED_RETRYABLE.value
    assert first["attempts"] == 1
    assert first["next_retry_at"] == 1010.0
    key = first["idempotency_key"]
    uuid_before = first["submission_uuid"]

    sync_state = host.GoldbachSyncStateStore(db)
    sync_state.set_retry_after(2000.0)
    sync_state.record_sync_run("priority", checked=1, now=1000.0)
    sync_state.record_sync_run("full", retirements=1, now=1001.0)

    # 关闭连接池后用同一 schema 重新打开：状态必须来自 PG，而不是进程内缓存。
    dsn, schema = db.dsn, db.schema
    db.close()
    with closing(ProofMeshDB(dsn, schema=schema)) as reopened:
        persisted = host.GoldbachOutboxStore(reopened).get(key)
        assert persisted["state"] == host.OutboxState.FAILED_RETRYABLE.value
        assert persisted["attempts"] == 1
        assert persisted["submission_uuid"] == uuid_before
        state_view = host.GoldbachSyncStateStore(reopened).snapshot()
        assert state_view["retry_after"] == 2000.0
        assert state_view["priority_sync_runs"] >= 1
        assert state_view["priority_checks"] >= 1
        assert state_view["full_sync_runs"] >= 1
        assert state_view["fast_retirements"] >= 1

        committed = []
        entry, outcome = host.OutboxReconciler(host.GoldbachOutboxStore(reopened)).execute(
            action="submit",
            task_id="L-recovery-pg16",
            artifact_sha256="pg16-sha",
            dispatch=lambda _e: pytest.fail("must not double-submit after PG reopen"),
            probe_remote=lambda e: host.RemoteProbeResult(
                accepted=(e["submission_uuid"] in remote_accepted),
                remote_ref="pg16-receipt",
            ),
            local_commit=lambda e: committed.append(e["remote_ref"]),
            now=1011.0,
        )
        assert outcome == "reconciled"
        assert entry["state"] == host.OutboxState.RECONCILED.value
        assert entry["idempotency_key"] == key
        assert entry["submission_uuid"] == uuid_before
        assert committed == ["pg16-receipt"]
        assert dispatch_calls == 1
        assert host.GoldbachOutboxStore(reopened).metrics()["stats"]["reconciled_from_recovery"] == 1

    assert list(tmp_path.rglob("*.json")) == []


# ---------------------------------------------------------------------------
# 7. 两级调度：priority/leased/focused 选择、tier 间隔与只读远端
# ---------------------------------------------------------------------------


def _create_recovery_tasks(runtime, task_ids):
    for task_id in task_ids:
        runtime.create_task(
            task_id=task_id,
            module_name="Conjectures.Demo.OutboxGap",
            frozen_statement="True",
            imports=[],
        )


def _root_node(conn, task_id):
    row = conn.execute(
        "SELECT node_id FROM nodes WHERE task_id=? AND parent_node_id IS NULL",
        (task_id,),
    ).fetchone()
    return row[0]


def _seed_note(conn, task_id, kind, content):
    conn.execute(
        """INSERT INTO task_notes(task_id,author_member,author_role,authority,kind,content,created_at)
        VALUES(?,?,'host','authoritative',?,?,?)""",
        (task_id, "goldbach-gateway:auto", kind, content, 1.0),
    )


def test_priority_selection_uses_lease_focus_and_priority_threshold(pg_db):
    """``list_priority_sync_tasks`` 只选 leased/focused/grace/priority>=50 的任务并按其排序。

    来源：``tests/test_v286_goldbach_sync_outbox.py::
    test_pg16_two_tier_priority_sync_grace_period_and_retirement_zero_sidecars``（选择部分）。
    走 PG16（``pg_db``），只读查询，不触碰远端。
    """
    runtime = GoldbachSyncRuntime(pg_db, Verifier("mock"))
    leased, leased_exp, focused, grace, high, edge, low = (
        "L-recovery-sel-leased",
        "L-recovery-sel-exp",
        "L-recovery-sel-focus",
        "L-recovery-sel-grace",
        "L-recovery-sel-high",
        "L-recovery-sel-edge",
        "L-recovery-sel-low",
    )
    _create_recovery_tasks(runtime, (leased, leased_exp, focused, grace, high, edge, low))
    now = 5000.0
    with pg_db.transaction() as conn:
        conn.execute("UPDATE tasks SET priority=60 WHERE task_id=?", (high,))
        conn.execute("UPDATE tasks SET priority=50 WHERE task_id=?", (edge,))
        conn.execute("UPDATE tasks SET priority=49 WHERE task_id=?", (low,))
        conn.execute(
            "UPDATE nodes SET status='LEASED',claimed_by='alice',lease_expires_at=? WHERE task_id=?",
            (now + 3600, leased),
        )
        node = _root_node(conn, leased_exp)
        conn.execute(
            "INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit) VALUES(?,1,8,32)",
            (leased_exp,),
        )
        conn.execute(
            """INSERT INTO explorations(task_id,node_id,version,direction,delegated_by,planner_agent,
            operations,minutes,token_budget,status,expires_at,created_at)
            VALUES(?,?,1,'identify','operator','goldbach-gateway:auto','[]',30,8000,'LEASED',?,1.0)""",
            (leased_exp, node, now + 3600),
        )
        _seed_note(conn, focused, "goldbach_focus_selected", "Selected for Goldbach focus.")
        _seed_note(conn, grace, "goldbach_grace_period", "Goldbach task paused (grace_period).")

    with pg_db.transaction(write=False) as conn:
        rows = host.list_priority_sync_tasks(conn, now=now, limit=20)
    by_id = {row["task_id"]: row for row in rows}
    assert set(by_id) == {leased, leased_exp, focused, grace, high, edge}
    assert low not in by_id
    assert by_id[leased]["leased_nodes"] == 1
    assert by_id[leased_exp]["leased_explorations"] == 1
    assert by_id[leased_exp]["research_enabled"] is True
    assert by_id[focused]["focused"] is True
    assert by_id[grace]["grace_paused"] is True
    assert by_id[high]["priority"] == 60
    assert by_id[edge]["priority"] == 50

    sort_keys = [
        (
            -(row["leased_nodes"] + row["leased_explorations"]),
            -int(row["focused"]),
            -row["priority"],
            row["task_id"],
        )
        for row in rows
    ]
    assert sort_keys == sorted(sort_keys), "优先级排序必须单调"
    assert rows[0]["task_id"] in {leased, leased_exp}

    with pg_db.transaction(write=False) as conn:
        limited = host.list_priority_sync_tasks(conn, now=now, limit=2)
    assert len(limited) == 2
    assert [row["task_id"] for row in limited] == [row["task_id"] for row in rows[:2]]


def test_two_tier_tick_schedules_full_then_priority_then_idle_and_defers_on_rate_limit(monkeypatch):
    """``run_two_tier_tick`` 先跑 full，再按间隔跑 priority，未到期 idle，限流窗口内 deferred。

    来源：``tests/test_v286_goldbach_sync_outbox.py::
    test_run_two_tier_tick_schedules_full_and_priority_tiers``。
    """
    db = _MemorySettingsDB()
    service = SimpleNamespace(db=db, verifier=SimpleNamespace(backend="mock"))
    calls = []

    def fake_full(service_, config, *, include_diagnostics=False, now=None):
        calls.append(("full", now))
        host.GoldbachSyncStateStore(service_.db).record_sync_run("full", now=now)
        return {"tier": "full", "focused": [], "retired": [], "errors": []}

    def fake_priority(service_, config=None, *, max_tasks=32, now=None, **kwargs):
        calls.append(("priority", now))
        host.GoldbachSyncStateStore(service_.db).record_sync_run("priority", checked=1, now=now)
        return {
            "tier": "priority",
            "checked": ["L-recovery-sel-leased"],
            "retired": [],
            "paused": [],
            "reopened": [],
            "deferred": False,
            "errors": [],
        }

    monkeypatch.setattr(sync, "reconcile", fake_full)
    monkeypatch.setattr(sync, "reconcile_priority", fake_priority)

    def tick(now):
        return sync.run_two_tier_tick(
            service, {}, full_interval=300.0, priority_interval=15.0, now=now
        )["tier"]

    assert tick(1000.0) == "full"
    assert tick(1020.0) == "priority"
    assert tick(1025.0) == "idle"
    assert tick(1310.0) == "full"
    assert calls == [("full", 1000.0), ("priority", 1020.0), ("full", 1310.0)]

    host.GoldbachSyncStateStore(db).set_retry_after(1400.0)
    deferred = sync.run_two_tier_tick(
        service, {}, full_interval=300.0, priority_interval=15.0, now=1350.0
    )
    assert deferred["tier"] == "deferred"
    assert deferred["retry_after"] == 1400.0
    assert calls == [("full", 1000.0), ("priority", 1020.0), ("full", 1310.0)]
    assert host.GoldbachSyncStateStore(db).get_retry_after() == 1400.0


def test_priority_tier_pauses_grace_retires_solved_reopens_and_defers_rate_limit(pg_db, monkeypatch):
    """priority tier 只查单任务状态：grace 暂停、solved 退役、撤销后重开、429 持久化退避。

    来源：``tests/test_v286_goldbach_sync_outbox.py::
    test_two_tier_sync_priority_handles_grace_period_solved_reopen_and_rate_limit``。
    走 PG16（``pg_db``）。
    """
    runtime = GoldbachSyncRuntime(pg_db, Verifier("mock"))
    grace_id, solved_id, idle_id = (
        "L-recovery-tier-grace",
        "L-recovery-tier-solved",
        "L-recovery-tier-idle",
    )
    _create_recovery_tasks(runtime, (grace_id, solved_id, idle_id))
    now = 6000.0
    with pg_db.transaction() as conn:
        for task_id in (grace_id, solved_id):
            conn.execute(
                "UPDATE nodes SET status='LEASED',claimed_by='alice',lease_expires_at=? WHERE task_id=?",
                (now + 3600, task_id),
            )
    service = SimpleNamespace(db=pg_db, verifier=SimpleNamespace(backend="mock"))
    # 全量 catalogue sweep / 任何远端写操作都不允许发生。
    monkeypatch.setattr(sync, "official", lambda *a, **kw: pytest.fail("full catalogue sweep must not run"))

    details = {
        grace_id: {
            "id": grace_id,
            "module": "Conjectures.Demo.OutboxGap",
            "statement": "True",
            "proved": False,
            "grace_period": True,
            "status": "grace_period",
        },
        solved_id: {
            "id": solved_id,
            "module": "Conjectures.Demo.OutboxGap",
            "statement": "True",
            "proved": True,
            "status": "proved",
        },
    }
    probed = []

    def fake_status(key):
        probed.append(key)
        return dict(details[key])

    monkeypatch.setattr(sync, "official_task_status", fake_status)
    report = sync.reconcile_priority(service, {"owner": "operator"}, now=now)
    assert report["tier"] == "priority"
    assert set(report["checked"]) == {grace_id, solved_id}
    assert idle_id not in probed
    assert report["paused"] == [grace_id]
    assert report["retired"] == [solved_id]
    assert report["deferred"] is False
    assert report["errors"] == []

    with pg_db.transaction(write=False) as conn:
        statuses = {
            row["task_id"]: row["status"] for row in conn.execute("SELECT task_id,status FROM tasks")
        }
        node_states = {
            row["task_id"]: row["status"] for row in conn.execute("SELECT task_id,status FROM nodes")
        }
        kinds = {
            (row["task_id"], row["kind"])
            for row in conn.execute("SELECT task_id,kind FROM task_notes WHERE author_role='host'")
        }
    assert statuses[grace_id] == sync.STANDBY
    assert statuses[solved_id] == sync.PROVED
    assert statuses[idle_id] == "ACTIVE"
    # 暂停保留窗口内的既有节点租约（完成中的证明仍可提交），但不再新发探索；
    # 退役（已判定 proved）会释放节点租约。
    assert node_states[grace_id] == "LEASED"
    assert node_states[solved_id] == "OPEN"
    assert (grace_id, "goldbach_grace_period") in kinds
    assert (grace_id, "goldbach_focus_paused") in kinds
    assert (solved_id, "goldbach_retired_from") in kinds

    # 外部 grace 窗口撤销且无判决 -> priority tier 重开任务。
    details[grace_id].update(grace_period=False, status="open")
    reopened = sync.reconcile_priority(service, {"owner": "operator"}, now=now + 20.0)
    assert reopened["reopened"] == [grace_id]
    with pg_db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM tasks WHERE task_id=?", (grace_id,)).fetchone()[0] == "ACTIVE"

    # 429 限流：retry_after 持久化，窗口内不再探测远端。
    with pg_db.transaction() as conn:
        conn.execute(
            "UPDATE nodes SET status='LEASED',claimed_by='alice',lease_expires_at=? WHERE task_id=?",
            (now + 7200, grace_id),
        )
    probed.clear()
    rate_limit_calls = []

    def rate_limited(key):
        rate_limit_calls.append(key)
        raise sync.RateLimited(now + 600.0)

    monkeypatch.setattr(sync, "official_task_status", rate_limited)
    limited = sync.reconcile_priority(service, {"owner": "operator"}, now=now + 50.0)
    assert limited["deferred"] is True
    assert host.GoldbachSyncStateStore(pg_db).get_retry_after() == now + 600.0
    assert rate_limit_calls == [grace_id]

    monkeypatch.setattr(
        sync, "official_task_status", lambda _key: pytest.fail("must not probe during rate-limit window")
    )
    skipped = sync.reconcile_priority(service, {"owner": "operator"}, now=now + 100.0)
    assert skipped["deferred"] is True
    assert skipped["checked"] == []
    assert host.GoldbachSyncStateStore(pg_db).snapshot()["priority_sync_runs"] >= 3


@pytest.fixture
def alternating_sync_desk(tmp_path, monkeypatch):
    catalogue, details, calls = {}, {}, []
    tool = tmp_path / "goldbach.py"
    tool.touch()
    config = {"owner": "operator", "tool": tool, "targets": []}

    def official(_tool, checkout, action, *args):
        calls.append(action)
        if action == "catalogue-status":
            return json.dumps({"gaps": list(catalogue.values())}).encode()
        if action == "status":
            return json.dumps({"gap": checkout.name, "kind": "prove", "state": "working"}).encode()
        pytest.fail(f"unexpected external command: {action}")

    def read_detail(url, timeout):
        key = parse_qs(urlsplit(url).query)["lemma"][0]
        calls.append(key)
        detail = details[key]
        if isinstance(detail, OSError):
            raise detail
        return BytesIO(json.dumps(detail).encode())

    monkeypatch.setattr(sync, "official", official)
    monkeypatch.setattr(sync, "build_opener", lambda _: SimpleNamespace(open=read_detail))
    return config, catalogue, details, calls


def test_retirement_records_one_prior_status_with_concurrent_writers(pg_db):
    task_id = "L-concurrent-retirement"
    _create_recovery_tasks(GoldbachSyncRuntime(pg_db, Verifier("mock")), (task_id,))
    entered = threading.Event()
    retry_pid = None

    def retry_retirement():
        nonlocal retry_pid
        with pg_db.transaction(lock="none") as conn:
            conn.execute("SET LOCAL statement_timeout = '10s'")
            retry_pid = conn.execute("SELECT pg_backend_pid()").fetchone()[0]
            entered.set()
            return sync.retire_proved_task(conn, task_id)

    with ThreadPoolExecutor(max_workers=1) as executor:
        # Independent transactions can hold different advisory locks. Both writes
        # must still be serialized on the task row.
        with pg_db.transaction(lock="none") as conn:
            retired = sync.retire_proved_task(conn, task_id)
            pending = executor.submit(retry_retirement)
            assert entered.wait(timeout=5)
            deadline = time.monotonic() + 5
            while not conn.execute(
                "SELECT pg_backend_pid() = ANY(pg_blocking_pids(?))", (retry_pid,)
            ).fetchone()[0]:
                assert time.monotonic() < deadline, "retry never waited for the task row"
                time.sleep(0.01)
        duplicate = pending.result(timeout=5)

    with pg_db.transaction(write=False) as conn:
        notes = conn.execute(
            "SELECT content FROM task_notes WHERE task_id=? AND kind='goldbach_retired_from' ORDER BY note_id",
            (task_id,),
        ).fetchall()
    assert [note[0] for note in notes] == ["ACTIVE"]
    assert retired is True
    assert duplicate is False


@pytest.mark.parametrize(
    "prior_status,expected", [(sync.STANDBY, sync.STANDBY), (None, "ACTIVE")],
    ids=["restore-prior-status", "use-legacy-fallback"],
)
def test_full_sync_reopens_task_with_legacy_duplicate_retirement(
    pg_db, alternating_sync_desk, prior_status, expected,
):
    config, catalogue, details, _ = alternating_sync_desk
    task_id = "L-legacy-duplicate-retirement"
    runtime = GoldbachSyncRuntime(pg_db, Verifier("mock"))
    _create_recovery_tasks(runtime, (task_id,))
    with pg_db.transaction() as conn:
        conn.execute("UPDATE tasks SET status=? WHERE task_id=?", (sync.PROVED, task_id))
        if prior_status is not None:
            _seed_note(conn, task_id, "goldbach_retired_from", prior_status)
        _seed_note(conn, task_id, "goldbach_retired_from", sync.PROVED)
        # The old reopen path could announce recovery while leaving the task retired.
        _seed_note(conn, task_id, "goldbach_reopened", "Goldbach withdrew the proved verdict.")

    catalogue[task_id] = {"id": task_id, "proved": False}
    details[task_id] = {
        **catalogue[task_id], "module": "Conjectures.Demo.OutboxGap", "statement": "True", "status": "open",
    }
    assert sync.reconcile(runtime, config, now=6000)["errors"] == []
    with pg_db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM tasks WHERE task_id=?", (task_id,)).fetchone()[0] == expected


@pytest.mark.parametrize(
    "verdict",
    [{"refutation": True}, {"resolved": True}, {"status": " CLOSED "}],
    ids=["refuted", "resolved", "closed"],
)
def test_full_and_priority_keep_terminal_verdict_until_confirmed_withdrawal(pg_db, alternating_sync_desk, verdict):
    config, catalogue, details, calls = alternating_sync_desk
    task_id, idle_id = "L-alternating-terminal", "L-alternating-idle"
    runtime = GoldbachSyncRuntime(pg_db, Verifier("mock"))
    _create_recovery_tasks(runtime, (task_id, idle_id))
    with pg_db.transaction() as conn:
        conn.execute("UPDATE tasks SET priority=60 WHERE task_id=?", (task_id,))
    catalogue[task_id] = {"id": task_id, "proved": False}
    catalogue[idle_id] = {"id": idle_id, "proved": False}
    target = {"id": task_id, "module": "Conjectures.Demo.OutboxGap", "statement": "True", "proved": False}
    details[task_id] = {**target, **verdict}

    if "status" in verdict:
        catalogue[task_id].update(verdict)
        assert sync.reconcile(runtime, config, now=6000)["retired"] == [task_id]
        catalogue[task_id] = {"id": task_id, "proved": False}
    else:
        assert sync.reconcile_priority(runtime, config, now=6000)["retired"] == [task_id]
    for now in (6300, 6600):
        assert sync.reconcile(runtime, config, now=now) == {"focused": [], "retired": [], "errors": []}
        assert sync.reconcile_priority(runtime, config, now=now + 15)["retired"] == []
    with pg_db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM tasks WHERE task_id=?", (task_id,)).fetchone()[0] == sync.PROVED
        notes = conn.execute("SELECT kind FROM task_notes WHERE task_id=?", (task_id,)).fetchall()
        assert [note[0] for note in notes] == ["goldbach_retired_from"]
    assert idle_id not in calls  # Steady-state catalogue entries do not need a detail request.

    for unconfirmed in ({**target, "statement": "False"}, {**target, "status": "unknown"}, OSError("offline")):
        details[task_id] = unconfirmed
        sync.reconcile(runtime, config, now=6900)
        with pg_db.transaction(write=False) as conn:
            assert conn.execute("SELECT status FROM tasks WHERE task_id=?", (task_id,)).fetchone()[0] == sync.PROVED

    details[task_id] = {**target, "grace_period": True}
    assert not sync.reconcile(runtime, config, now=7000)["errors"]
    with pg_db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM tasks WHERE task_id=?", (task_id,)).fetchone()[0] == sync.STANDBY

    details[task_id] = target  # Older open detail replies only contained proved=false.
    assert not sync.reconcile(runtime, config, now=7200)["errors"]
    with pg_db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM tasks WHERE task_id=?", (task_id,)).fetchone()[0] == "ACTIVE"
        assert conn.execute(
            "SELECT COUNT(*) FROM task_notes WHERE task_id=? AND kind='goldbach_reopened'", (task_id,),
        ).fetchone()[0] == 1


@pytest.mark.parametrize(
    "pause",
    [{"grace_period": True}, {"status": "answer_review"}, {"claims_closed": True}],
    ids=["grace-period", "answer-review", "closed-claims"],
)
def test_full_and_priority_keep_focus_paused_even_with_working_checkout(
    pg_db, alternating_sync_desk, tmp_path, pause,
):
    config, catalogue, details, calls = alternating_sync_desk
    task_id = "L-alternating-focus"
    runtime = GoldbachSyncRuntime(pg_db, Verifier("mock"))
    _create_recovery_tasks(runtime, (task_id,))
    checkout = tmp_path / "证明工作区" / task_id
    checkout.mkdir(parents=True)
    subprocess.run(["git", "init", "-q", str(checkout)], check=True)
    target = {"id": task_id, "module": "Conjectures.Demo.OutboxGap", "statement": "True", "imports": []}
    (checkout / ".git/goldbach-lease.json").write_text(json.dumps({"gap": target}), encoding="utf-8")
    config["targets"] = [{"id": task_id, "checkout": checkout}]
    catalogue[task_id] = {"id": task_id, "proved": False}
    details[task_id] = {**target, "proved": False}
    with pg_db.transaction() as conn:
        conn.execute(
            "INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit) VALUES(?,0,8,32)", (task_id,),
        )
        conn.execute(
            "UPDATE nodes SET status='LEASED',claimed_by='alice',lease_expires_at=? WHERE task_id=?",
            (9600.0, task_id),
        )
        _seed_note(conn, task_id, "goldbach_created", "Created by the Goldbach focus gateway.")
    assert sync.reconcile(runtime, config, now=6000)["focused"] == [task_id]

    details[task_id].update(pause)
    if "claims_closed" in pause:
        catalogue[task_id].update(pause)
        assert sync.reconcile(runtime, config, now=6015) == {"focused": [], "retired": [], "errors": []}
    else:
        assert sync.reconcile_priority(runtime, config, now=6015)["paused"] == [task_id]
    status_calls = calls.count("status")
    for now in (6300, 6600):
        assert sync.reconcile(runtime, config, now=now) == {"focused": [], "retired": [], "errors": []}
        report = sync.reconcile_priority(runtime, config, now=now + 15)
        assert report["paused"] == report["reopened"] == []
    assert calls.count("status") == status_calls
    with pg_db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM tasks WHERE task_id=?", (task_id,)).fetchone()[0] == sync.STANDBY
        assert conn.execute("SELECT status FROM nodes WHERE task_id=?", (task_id,)).fetchone()[0] == "LEASED"
        assert conn.execute(
            "SELECT COUNT(*) FROM task_notes WHERE task_id=? AND kind='goldbach_grace_period'", (task_id,),
        ).fetchone()[0] == 1

    details[task_id] = OSError("offline")
    assert not sync.reconcile(runtime, config, now=6900)["focused"]
    details[task_id] = target  # A frozen contract without a verdict is not an explicit reopen.
    assert sync.reconcile_priority(runtime, config, now=6915)["reopened"] == []
    catalogue[task_id] = {"id": task_id, "proved": False}
    details[task_id] = {**target, "proved": False, "status": "open"}
    assert sync.reconcile(runtime, config, now=7200) == {"focused": [task_id], "retired": [], "errors": []}
    with pg_db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM tasks WHERE task_id=?", (task_id,)).fetchone()[0] == "ACTIVE"
        assert conn.execute(
            "SELECT COUNT(*) FROM task_notes WHERE task_id=? AND kind='goldbach_grace_period'", (task_id,),
        ).fetchone()[0] == 0


def test_sync_tiers_keep_grace_paused_while_focus_disabled(pg_db, alternating_sync_desk):
    config, catalogue, details, _ = alternating_sync_desk
    paused_id, solved_id = "L-disabled-focus-grace", "L-disabled-focus-solved"
    runtime = GoldbachSyncRuntime(pg_db, Verifier("mock"))
    _create_recovery_tasks(runtime, (paused_id, solved_id))
    for key in (paused_id, solved_id):
        catalogue[key] = {"id": key, "proved": False}
        details[key] = {**catalogue[key], "module": "Conjectures.Demo.OutboxGap", "statement": "True"}
    with pg_db.transaction() as conn:
        conn.execute("UPDATE tasks SET priority=60")
        conn.execute(
            "INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit) VALUES(?,1,8,32)", (paused_id,),
        )
        conn.execute(
            """INSERT INTO explorations(task_id,node_id,version,direction,delegated_by,planner_agent,
            operations,minutes,token_budget,status,created_at)
            VALUES(?,?,1,'identify','operator','goldbach-gateway:auto','[]',30,8000,'OPEN',1.0)""",
            (paused_id, _root_node(conn, paused_id)),
        )
        _seed_note(conn, paused_id, "goldbach_created", "Created by the Goldbach focus gateway.")

    enabled = goldbach_policy.snapshot(pg_db)["value"]
    disabled = {**enabled, "enabled": False}
    goldbach_policy.update(pg_db, enabled, disabled)
    details[paused_id]["status"] = "grace_period"
    details[solved_id].update(proved=True, status="proved")
    catalogue[solved_id]["proved"] = True
    report = sync.reconcile_priority(runtime, config, now=6000)
    assert report["paused"] == [paused_id]
    assert report["retired"] == [solved_id]

    details[paused_id]["status"] = "open"
    assert sync.reconcile(runtime, config, now=6300)["focused"] == []
    assert sync.reconcile_priority(runtime, config, now=6315)["reopened"] == []
    with pg_db.transaction(write=False) as conn:
        statuses = {row[0]: row[1] for row in conn.execute("SELECT task_id,status FROM tasks")}
        assert statuses == {paused_id: sync.STANDBY, solved_id: sync.PROVED}
        assert conn.execute("SELECT status FROM explorations").fetchone()[0] == "FOCUS_PAUSED"
        assert {row[0] for row in conn.execute("SELECT kind FROM task_notes WHERE task_id=?", (paused_id,))} == {
            "goldbach_created", "goldbach_grace_period", "goldbach_focus_paused",
        }

    goldbach_policy.update(pg_db, disabled, enabled)
    assert sync.reconcile_priority(runtime, config, now=6330)["reopened"] == [paused_id]
    with pg_db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM tasks WHERE task_id=?", (paused_id,)).fetchone()[0] == "ACTIVE"
        assert conn.execute("SELECT status FROM explorations").fetchone()[0] == "OPEN"
        assert [row[0] for row in conn.execute("SELECT kind FROM task_notes WHERE task_id=?", (paused_id,))] == [
            "goldbach_created",
        ]


@pytest.mark.parametrize("marker", gw.LEASE_FILES)
def test_manual_retry_preserves_bound_claim_checkout(tmp_path, marker):
    args = SimpleNamespace(state=tmp_path, db=_MemorySettingsDB())
    backend = gw.PgGatewayStateBackend(args.db)
    backend.save_catalogue({})
    ident = "L-bound-claim"
    agent = gw.Gateway(args)
    agent.record(ident, state="claiming", account="Team", attempt=2, submission_id="")
    git_dir = agent.checkout_path(ident) / ".git"
    git_dir.mkdir(parents=True)
    (git_dir / marker).touch()
    outbox, _ = backend.outbox.enqueue_intent("claim", ident, attempt_scope="attempt-2:team")
    key = outbox["idempotency_key"]
    backend.outbox.begin_dispatch(key)
    backend.outbox.record_failure(key, ValueError("claim failed"))
    agent.record(ident, state="blocked", resume_state="claiming")
    gw.Gateway(args).manual_retry(ident)
    assert backend.read_jobs()[ident]["attempt"] == 2
    assert (git_dir / marker).exists()
    reopened = backend.outbox.get(key)
    assert reopened["state"] == "FAILED_RETRYABLE"
    assert reopened["submission_uuid"] == outbox["submission_uuid"]


def test_manual_retry_allows_failed_upload_with_same_uuid_once():
    store = host.GoldbachOutboxStore(_MemorySettingsDB())
    entry, _ = store.enqueue_intent("submit", "L-retry-upload", artifact_sha256="artifact", max_attempts=1)
    key = entry["idempotency_key"]
    store.begin_dispatch(key)
    assert store.record_failure(key, TimeoutError())["state"] == "FAILED_TERMINAL"
    store.reopen_for_manual_retry(key)
    retried, acquired = store.begin_dispatch(key)
    assert acquired and retried["attempts"] == 1
    assert retried["submission_uuid"] == entry["submission_uuid"]
    store.record_remote_accepted(key, remote_ref="receipt")
    store.reopen_for_manual_retry(key)
    accepted, acquired = store.begin_dispatch(key)
    assert not acquired and accepted["remote_ref"] == "receipt"
