"""Local PG16 + Caddy rehearsal for #890. No service manager or shared database."""

import argparse
import collections
import concurrent.futures
import contextlib
import http.client
import json
import logging
import math
import os
import random
import re
import secrets
import shutil
import socket
import subprocess as sp
import sys
import tempfile
import threading
import time
import uuid
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.parse import quote
from urllib.request import Request, urlopen

import psycopg


class VerifierWorker:
    """Minimal stdlib verifier HTTP client for the #890 recovery rehearsal."""

    def __init__(
        self,
        url,
        *,
        worker_id,
        token=None,
        backend="mock",
        selfcheck_interval=0,
        poll_wait=0,
        auto_update=False,
    ):
        self.url = url.rstrip("/")
        self.worker_id = worker_id
        self.token = token
        self.backend = backend
        self.selfcheck_interval = selfcheck_interval
        self.poll_wait = poll_wait
        self.auto_update = auto_update
        self._verification_replay = False
        self._active = 0

    def _post(self, path, payload, timeout=10):
        headers = {"Content-Type": "application/json"}
        if self.token:
            headers["Authorization"] = "Bearer " + self.token
        data = json.dumps(payload).encode("utf-8")
        req = Request(self.url + "/api/verifiers/" + path, data=data, headers=headers)
        try:
            with urlopen(req, timeout=timeout) as response:
                return json.load(response)
        except HTTPError as exc:
            exc.close()
            raise

    def _post_replayable(self, path, payload):
        deadline = time.monotonic() + 4.5
        for attempt in range(1, 9):
            timeout = min(1.5, deadline - time.monotonic())
            if timeout <= 0:
                raise TimeoutError("verification retry budget exhausted")
            try:
                reply = self._post(path, payload, timeout=timeout)
                if not isinstance(reply, dict):
                    raise http.client.HTTPException("missing verification response")
                if path == "jobs/claim":
                    if "job" not in reply:
                        raise http.client.HTTPException("missing verification lease")
                elif reply.get("ok") is not True:
                    raise http.client.HTTPException("missing verification acknowledgement")
                return reply
            except (HTTPError, URLError, TimeoutError, OSError, http.client.HTTPException, ValueError) as exc:
                transient = not isinstance(exc, HTTPError) or exc.code in (408, 429, 500, 502, 503, 504)
                if not transient or attempt == 8 or not self._verification_replay:
                    raise
                ceiling = min(1.0, 0.25 * 2 ** (attempt - 1))
                delay = random.uniform(ceiling / 2, ceiling)
                if time.monotonic() + delay >= deadline:
                    raise
                time.sleep(delay)

    def _heartbeat(self):
        payload = {
            "worker_id": self.worker_id,
            "backend": self.backend,
            "active_jobs": self._active,
            "max_concurrency": 1,
            "capabilities": {"kinds": ["L1"], "classes": ["SHORT"]},
        }
        if self._verification_replay:
            response = self._post_replayable("heartbeat", payload)
        else:
            response = self._post("heartbeat", payload)
        self._verification_replay = bool((response or {}).get("verification_replay") is True)
        return response

    def run_once(self):
        claim_body = {
            "worker_id": self.worker_id,
            "backend": self.backend,
            "kinds": ["L1"],
            "classes": ["SHORT"],
            "wait_seconds": self.poll_wait,
            "only_own": False,
            "claim_id": uuid.uuid4().hex,
        }
        submit = self._post_replayable if self._verification_replay else self._post
        response = submit("jobs/claim", claim_body)
        job = response.get("job")
        if job is None:
            return False
        self._active = 1
        try:
            completion = self._verification_result(job, threading.Event())
            complete_body = {
                "worker_id": self.worker_id,
                "job_id": job["job_id"],
                "lease_epoch": job["lease_epoch"],
                **completion,
            }
            submit(f"jobs/{quote(job['job_id'], safe='')}/complete", complete_body)
            return True
        finally:
            self._active = 0

now = time.monotonic
graph = "/api/cluster/live?public=1"
runtime = "/api/runtime"
taken = set()
MODES = ("planned", "failed_candidate", "exit", "surge")
METHODS = ("heartbeat", "claim", "complete", "dashboard")


def host_environment(dsn, token):
    # No inherited Host, member, dashboard, scheduler or database configuration.
    return {
        "PROOFMESH_DATABASE_URL": dsn,
        "PROOFMESH_RUST_BACKEND": "mock",
        "PROOFMESH_CAPABILITIES": "health,runtime,verifiers,live",
        "PROOFMESH_RUST_PUBLIC_DASHBOARD": "true",
        "PROOFMESH_RUST_BACKGROUND_TASKS": "0",
        "PROOFMESH_RUST_MEMBER_TOKENS": f"Fixture:{token}:trusted_verifier",
        "PROOFMESH_RUST_PG_MAX_CONNECTIONS": "8",
        "RUST_LOG": "error,sqlx::pool::acquire=debug",
        "NO_COLOR": "1",
    }


def method_metrics(events):
    methods = {}
    for method in METHODS:
        samples = [(dur, status) for label, dur, status in events if label == method]
        result = summary([duration for duration, _ in samples])
        result["status"] = dict(collections.Counter(str(c) for _, c in samples))
        methods[method] = result
    return methods


def loopback_port():
    while True:
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
            if port not in taken:
                taken.add(port)
                return port


def get(port, path):
    con = http.client.HTTPConnection("127.0.0.1", port, timeout=12)
    try:
        con.request("GET", path)
        res = con.getresponse()
        data = res.read()
        return (
            res.status,
            (res.getheader("X-Lab-Backend") or "").removeprefix("tcp/"),
            data,
        )
    finally:
        con.close()


def wait_ready(port, proc):
    end = now() + 12
    while now() < end:
        if proc.poll() is not None:
            raise RuntimeError(f"child exited with {proc.returncode}")
        try:
            status, backend, payload = get(port, runtime)
            if status == 200 and json.loads(payload).get("version"):
                return backend
        except OSError:
            pass
        time.sleep(0.02)
    raise TimeoutError("local instance did not become ready")


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=4)
        except sp.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


def summary(values):
    seq = sorted(values)
    if not seq:
        return {"n": 0}
    return {
        "n": len(seq),
        **{
            k: round(seq[math.ceil(p * len(seq)) - 1], 3)
            for k, p in [("p95_ms", 0.95), ("p99_ms", 0.99), ("max_ms", 1)]
        },
    }


def seed(db, host, env):
    assert db.info.server_version // 10000 == 16
    assert db.execute("SELECT to_regclass('verification_jobs')").fetchone()[0] is None
    db.execute("CREATE EXTENSION pg_stat_statements")
    sp.run([host, "--migrate"], env=env, check=True, timeout=45)
    db.execute("""INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
                  SELECT 'lab-'||i, 'Lab'||i, 'synthetic', '[]', 'mock' FROM generate_series(1,20) i""")
    db.execute("""INSERT INTO nodes(node_id,task_id,statement,imports)
                  SELECT 'n'||i, 'lab-'||((i%20)+1), 'synthetic', '[]' FROM generate_series(1,12344) i""")
    db.execute("""INSERT INTO verifier_workers(worker_id,backend,last_heartbeat_at,capabilities)
                  SELECT 'offline-'||i,'mock',0,'{}' FROM generate_series(1,380) i""")
    db.execute("ANALYZE")


class Worker(VerifierWorker):
    def __init__(self, lab, index, port):
        super().__init__(
            f"http://127.0.0.1:{port}",
            worker_id=f"lab-{index}",
            token=lab.token,
            backend="mock",
            selfcheck_interval=0,
            poll_wait=0,
            auto_update=False,
        )
        self.lab = lab
        self.through_proxy = port == getattr(lab, "front", None)
        self.done = 0
        self.executions = 0
        self._hardware_for_heartbeat = lambda: None
        self.drop = set()
        self.batch = None

    def _post(self, path, payload, timeout=10):
        method = path.rsplit("/", 1)[-1]
        t = now()
        code = 0
        try:
            result = super()._post(path, payload, timeout)
            code = 200
            if method == "claim":
                assigned = result["job"]["job_id"]
                if self.batch is not None:
                    # Parallel consumers may acquire the seeded jobs in any order.
                    assert assigned in self.batch.jobs
                    self.expected = assigned
                else:
                    assert assigned == self.expected
            else:
                assert result["ok"] is True
        except HTTPError as e:
            code = e.code
            raise
        finally:
            if self.through_proxy:
                self.lab.hit(method, t, code)
        if method in self.drop:
            self.drop.remove(method)
            self.lab.switch()
            # Sample before the claim arrives (0), or before completion is
            # acknowledged (1). Neither value should undo the server's commit.
            self._heartbeat()
            server = self.lab.db.execute(
                "SELECT active_jobs FROM verifier_workers WHERE worker_id=%s",
                (self.worker_id,),
            ).fetchone()[0]
            assert server == int(method == "claim")
            raise ConnectionResetError("simulate reply lost after upstream commit")
        self.acks[method] = now()
        return result

    def _verification_result(self, job, lease_lost):
        if self.batch is not None:
            self.batch.ready.wait()
            if not self.batch.release.wait(timeout=30):
                raise TimeoutError("timed out waiting to complete in-flight work")
        self.executions += 1
        assert job["lease_epoch"] == 1 and job["attempts"] == 1
        return {
            "result": {
                "ok": True,
                "guard_ok": True,
                "backend": "mock",
                "compiler_checked": False,
                "duration_ms": 7,
            }
        }

    def ping(self):
        self.acks = {}
        self._heartbeat()
        assert self._verification_replay and "heartbeat" in self.acks


class Batch:
    """Hold one real lease per Worker across the event, before sending any result."""

    def __init__(self, lab):
        self.lab = lab
        self.workers = [lab.prepare() for _ in range(lab.options.in_flight)]
        self.jobs = {w.expected for w in self.workers}
        self.ready = threading.Barrier(len(self.workers) + 1, timeout=15)
        self.release = threading.Event()
        self.acks = []

    def process(self, worker):
        worker.batch = self
        try:
            return self.lab.cycle(worker)
        except BaseException:
            self.ready.abort()
            raise
        finally:
            worker.batch = None

    def check_leases(self):
        # Both the slot and the claim must be committed before the event.
        pairs = {(w.expected, w.worker_id) for w in self.workers}
        assert {job for job, _ in pairs} == self.jobs
        assert len(pairs) == len(self.jobs) == len(self.workers)
        actual = self.lab.db.execute("""
            SELECT j.job_id, w.worker_id FROM verification_jobs j
              JOIN verifier_workers w USING (worker_id)
             WHERE j.status='CLAIMED' AND j.attempts=1 AND j.lease_epoch=1
               AND w.active_jobs=1""").fetchall()
        assert len(actual) == len(pairs) and set(actual) == pairs

    @contextlib.contextmanager
    def hold(self):
        with concurrent.futures.ThreadPoolExecutor(len(self.workers)) as pool:
            futures = [pool.submit(self.process, w) for w in self.workers]
            try:
                self.ready.wait()
                self.check_leases()
                yield
                self.check_leases()
            finally:
                self.release.set()
                for future in futures:
                    self.acks.append(future.result())


class Lab:
    def __init__(self, stack, db, work, options, token, env):
        self.stack, self.db, self.work = stack, db, work
        self.token, self.env, self.options = token, env, options
        self.events_by_mode = collections.defaultdict(list)
        self.pool_by_mode = collections.defaultdict(list)
        self.stats, self.pool_times, self.holds = [], [], []
        self.worker_events = []
        self.n = 0
        # Only the process handles returned by this fixture may be signalled.
        self.active, self.spare = self.spawn(), self.spawn()
        self.front, self.admin = loopback_port(), loopback_port()
        self.proxy_env = {"HOME": work, "XDG_CONFIG_HOME": work, "XDG_DATA_HOME": work}
        self.conf = Path(work) / "Caddyfile"
        self.write_proxy()
        self.proxy = sp.Popen(
            [options.caddy, "run", "--config", str(self.conf)],
            env=self.proxy_env,
            stdout=sp.DEVNULL,
            stderr=sp.DEVNULL,
        )
        stack.callback(stop, self.proxy)
        observed = wait_ready(self.front, self.proxy)
        assert observed == self.address(self.active), (
            observed,
            self.address(self.active),
        )
        self.clients = [Worker(self, i, self.front) for i in range(20)]
        for worker in self.clients:
            worker.ping()
        assert self.db.execute(
            "SELECT count(*),count(*) FILTER (WHERE last_heartbeat_at>0) FROM verifier_workers"
        ).fetchone() == (400, 20)
        status, _, snapshot = get(self.front, graph)
        assert status == 200 and isinstance(json.loads(snapshot), dict), status
        print(
            "READY PG16, Caddy, 2 Hosts, 12344 nodes, 400 workers, 20 online, dashboard bytes",
            len(snapshot),
            flush=True,
        )

    def hit(self, event, start, status):
        finished = now()
        self.stats.append((event, 1000 * (finished - start), status))
        if event != "dashboard":
            self.worker_events.append((event, finished, status))

    def spawn(self, reject=False):
        port = loopback_port()
        config = dict(self.env, PROOFMESH_RUST_BIND=f"127.0.0.1:{port}")
        if reject:
            config["PROOFMESH_CAPABILITIES"] = "fixture_not_a_route"
        proc = sp.Popen(
            [self.options.host], env=config, stdout=sp.PIPE, stderr=sp.STDOUT
        )
        self.stack.callback(stop, proc)

        def drain():
            with proc.stdout as stream:
                for line in stream:
                    stripped = re.sub(rb"\x1b\[[\d;]*m", b"", line)
                    match = re.search(rb"ac?quired_after_secs=([0-9.eE+-]+)", stripped)
                    if match:
                        self.pool_times.append(1000 * float(match[1]))

        threading.Thread(target=drain, daemon=True).start()
        if reject:
            assert proc.wait(timeout=8) != 0
            return
        wait_ready(port, proc)
        Worker(self, 0, port).ping()
        return port, proc

    @staticmethod
    def address(server):
        return f"127.0.0.1:{server[0]}"

    def write_proxy(self):
        self.conf.write_text(
            f"""{{
    admin 127.0.0.1:{self.admin}
    auto_https off
}}
http://127.0.0.1:{self.front} {{
    bind 127.0.0.1
    reverse_proxy {self.address(self.active)} {self.address(self.spare)} {{
        header_down X-Lab-Backend {{http.reverse_proxy.upstream.address}}
        lb_policy first
        # No proxy POST replay. A failed dial marks only this upstream.
        fail_duration 2s
        max_fails 1
        transport http {{
            dial_timeout 150ms
            response_header_timeout 12s
            keepalive off
        }}
    }}
}}
""",
            encoding="utf-8",
        )

    def switch(self):
        self.active, self.spare = self.spare, self.active
        self.write_proxy()
        sp.run(
            [self.options.caddy, "reload", "--config", str(self.conf)],
            env=self.proxy_env,
            stdout=sp.DEVNULL,
            stderr=sp.DEVNULL,
            timeout=8,
            check=True,
        )
        observed = wait_ready(self.front, self.proxy)
        assert observed == self.address(self.active), (
            observed,
            self.address(self.active),
        )

    def prepare(self):
        self.n += 1
        job = "synthetic-" + str(self.n)
        self.db.execute(
            """INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,
                            trust_tier,preferred_member_id) VALUES (%s,'L1','mock','synthetic draft',
                            extract(epoch FROM clock_timestamp()),'DRAFT','Fixture')""",
            (job,),
        )
        worker = self.clients[self.n % len(self.clients)]
        worker.expected = job
        return worker

    def cycle(self, worker):
        worker.ping()
        assert worker.run_once() is True
        worker.done += 1
        assert worker.executions == worker.done
        observed = self.db.execute(
            """
            SELECT j.status,j.lease_epoch,j.attempts,w.active_jobs,w.jobs_completed,w.total_compile_ms,
                   a.finished_at IS NOT NULL,r.report_hash IS NOT NULL,r.claim_key IS NOT NULL
            FROM verification_jobs j
            JOIN verifier_workers w ON j.worker_id=w.worker_id
            JOIN verification_attempts a ON j.job_id=a.job_id AND a.epoch=j.lease_epoch
            JOIN verification_attempt_receipts r ON r.job_id=j.job_id AND r.epoch=a.epoch
            WHERE j.job_id=%s AND j.worker_id=%s""",
            (worker.expected, worker.worker_id),
        ).fetchall()
        assert observed == [
            ("DONE", 1, 1, 0, worker.done, worker.done * 7, True, True, True)
        ], observed
        worker.acks["persisted"] = now()
        return worker.acks

    def validate(self):
        assert self.db.execute("""SELECT count(*),count(*) FILTER (WHERE status='DONE'),
                          sum(attempts) FROM verification_jobs""").fetchone() == (
            self.n,
            self.n,
            self.n,
        )
        assert self.db.execute("""SELECT count(*),count(report_hash),count(DISTINCT claim_key)
                           FROM verification_attempt_receipts""").fetchone() == (
            self.n,
            self.n,
            self.n,
        )
        assert self.db.execute(
            "SELECT count(*) FROM verification_attempts"
        ).fetchone() == (self.n,)
        assert self.db.execute(
            "SELECT sum(active_jobs),sum(jobs_completed) FROM verifier_workers"
        ).fetchone() == (0, self.n)

    def poll(self, stop_event, burst=False):
        while not stop_event.is_set():
            t, code = now(), 0
            try:
                code, _, body = get(self.front, graph)
                if code == 200 and not body.startswith(b"{"):
                    code = 0
            except (OSError, http.client.HTTPException):
                pass
            self.hit("dashboard", t, code)
            if stop_event.wait(0.25 if burst else 0.65):
                return

    def db_sample(self, stop_event):
        with psycopg.connect(
            self.env["PROOFMESH_DATABASE_URL"], autocommit=True
        ) as observer:
            while not stop_event.wait(0.1):
                waiting, active = observer.execute("""
                    SELECT count(*) FILTER (WHERE wait_event_type='Lock'),count(*)
                    FROM pg_stat_activity WHERE datname=current_database() AND state='active'
                    AND pid <> pg_backend_pid()""").fetchone()
                self.holds.append((waiting, active))

    def rotate(self):
        candidate = self.spawn()
        old = self.spare
        self.spare = candidate
        self.switch()
        stop(old[1])

    def trial(self, mode, index):
        seconds = self.options.observe
        self.db.execute("SELECT pg_stat_statements_reset()")
        start_n, start_stats = self.n, len(self.stats)
        start_pool, start_holds = len(self.pool_times), len(self.holds)
        event_start = len(self.worker_events)
        pending = Batch(self) if self.options.in_flight else None
        slot = None if pending else self.prepare()
        extra = threading.Event()
        baseline = threading.Event()
        bg = concurrent.futures.ThreadPoolExecutor(max_workers=24)
        futures = [bg.submit(self.poll, baseline) for _ in range(2)]
        futures.append(bg.submit(self.db_sample, baseline))
        try:
            time.sleep(0.15)
            with pending.hold() if pending else contextlib.nullcontext():
                t0 = now()
                if mode in ("planned", "failed_candidate"):
                    deploy = (
                        bg.submit(self.rotate)
                        if mode == "planned"
                        else bg.submit(self.spawn, True)
                    )
                    # In serial mode keep probing via the old Host until readiness.
                    while slot is not None and not deploy.done():
                        self.cycle(slot)
                        slot = self.prepare()
                        time.sleep(0.03)
                    deploy.result()
                elif mode == "exit":
                    self.active[1].kill()
                    self.active[1].wait(timeout=3)
                elif mode == "surge":
                    futures.extend(bg.submit(self.poll, extra, True) for _ in range(20))
            batch_metrics = {}
            if pending:
                # The first claims predate T0. Require a full new batch afterwards.
                fresh = Batch(self)
                with fresh.hold():
                    pass
                acks = {
                    key: max(row[key] for row in fresh.acks)
                    for key in ("heartbeat", "claim", "complete", "persisted")
                }
                batch_metrics["in_flight"] = {
                    "pending_persisted_ms": [
                        round(1000 * (row["persisted"] - t0), 3)
                        for row in pending.acks
                    ],
                    "fresh_after_ms": [
                        {k: round(1000 * (v - t0), 3) for k, v in row.items()}
                        for row in fresh.acks
                    ],
                }
            else:
                acks = self.cycle(slot)
            confirmed = max(acks.values())
            stable_start = len(self.stats)
            if mode == "exit":
                expected = self.address(self.spare)
                assert wait_ready(self.front, self.proxy) == expected
                self.active = self.spawn()
                self.switch()
            else:
                assert wait_ready(self.front, self.proxy) == self.address(self.active)
            longest, cycles = 0, 0
            while now() < confirmed + seconds:
                if now() - t0 >= min(5, seconds):
                    extra.set()
                tick = now()
                self.cycle(self.prepare())
                cycles += 1
                longest = max(longest, now() - tick)
                time.sleep(
                    max(0, min(confirmed + seconds - now(), 0.25 - (now() - tick)))
                )
        finally:
            extra.set()
            baseline.set()
            bg.shutdown()
            for f in futures:
                f.result()
        self.validate()
        sql = self.db.execute("""SELECT sum(calls),sum(total_exec_time)/sum(calls),
                 max(max_exec_time) FROM pg_stat_statements WHERE query NOT LIKE '%%pg_stat_%%'
                 AND dbid=(SELECT oid FROM pg_database WHERE datname=current_database())""").fetchone()
        stats = self.stats[start_stats:]
        events = self.worker_events[event_start:]
        first_success = next(
            end for _, end, status in events if status == 200 and end >= t0
        )
        failures = [
            {"method": event, "status": status, "after_ms": round(1000 * (end - t0), 3)}
            for event, end, status in events
            if status != 200
        ]
        self.events_by_mode[mode].extend(stats)
        self.pool_by_mode[mode].extend(self.pool_times[start_pool:])
        methods = method_metrics(stats)
        holds = self.holds[start_holds:]
        pool = summary(self.pool_times[start_pool:])
        assert all(methods[method]["n"] for method in METHODS)
        return {
            **batch_metrics,
            "mode": mode,
            "trial": index,
            "after_ms": {k: round(1000 * (v - t0), 3) for k, v in acks.items()},
            "first_worker_ack_ms": round(1000 * (first_success - t0), 3),
            "worker_failures": failures,
            "recovery_ms": round(1000 * (confirmed - t0), 3),
            "stable_s": round(now() - confirmed, 3),
            "stable_worst_cycle_ms": round(1000 * longest, 3),
            "stable_cycles": cycles,
            "stable_errors": sum(
                c != 200 for e, _, c in self.stats[stable_start:] if e != "dashboard"
            ),
            "http_5xx": sum(c >= 500 for _, _, c in stats),
            "stable_over_5s": int(longest > 5.0),
            "worker_502": sum(c == 502 for e, _, c in stats if e != "dashboard"),
            "jobs": self.n - start_n,
            "methods": methods,
            "retries": sum(e != "dashboard" for e, _, _ in stats)
            - 3 * (self.n - start_n),
            "pool": pool,
            "lock_samples": sum(w > 0 for w, _ in holds),
            "db_samples": len(holds),
            "peak_active_sql": max((n for _, n in holds), default=0),
            "sql_calls": int(sql[0]),
            "sql_avg_ms": round(sql[1], 4),
            "sql_max_ms": round(sql[2], 3),
        }


def run(options, work):
    user, password, dbname = (
        quote(os.environ[k], safe="") for k in ("PGUSER", "PGPASSWORD", "PGDATABASE")
    )
    dsn = (
        f"postgresql://{user}:{password}@127.0.0.1:{int(os.environ['PGPORT'])}/{dbname}"
    )
    with contextlib.ExitStack() as stack:
        db = stack.enter_context(psycopg.connect(dsn, autocommit=True))
        data = Path(db.execute("SHOW data_directory").fetchone()[0]).resolve()
        if not (
            len(data.parents) >= 3
            and data.parents[2].name.startswith("pg_virtualenv.")
            and data.parts[-3:] == ("data", "16", "regress")
        ):
            raise RuntimeError("expected a private pg_virtualenv -t -v 16 cluster")
        token = secrets.token_hex(24)
        env = host_environment(dsn, token)
        seed(db, options.host, env)
        lab = Lab(stack, db, work, options, token, env)
        return exercise(lab, options, data.parents[2])


def exercise(lab, options, cluster):
    # Drop two acknowledgements, once each after the upstream committed.
    worker = lab.prepare()
    worker.drop.update(["claim", "complete"])
    start = now()
    acks = lab.cycle(worker)
    lab.validate()
    assert not worker.drop and worker.done == 1
    lost = {
        "simulated": 2,
        "attempts": 1,
        "confirmed_ms": round(1000 * (acks["persisted"] - start), 3),
        "pool": summary(lab.pool_times),
    }
    print("LOST REPLIES", json.dumps(lost), flush=True)
    results = []
    modes = {}
    for index in range(1, options.rounds + 1):
        for mode in MODES:
            record = lab.trial(mode, index)
            results.append(record)
            print("TRIAL", json.dumps(record, sort_keys=True), flush=True)
    for mode in MODES:
        modes[mode] = {
            "methods": method_metrics(lab.events_by_mode[mode]),
            "pool": summary(lab.pool_by_mode[mode]),
        }
    pg_log = (cluster / "log/postgresql-16-regress.log").read_text(errors="replace")
    total = {
        "already_open_warnings": pg_log.count(
            "there is already a transaction in progress"
        ),
        "readonly_violations": sum(
            "ERROR:" in line and "read-only transaction" in line
            for line in pg_log.splitlines()
        ),
        "rounds": options.rounds,
        "observation_s": options.observe,
        "jobs": lab.n,
        "worst_ms": max(r["recovery_ms"] for r in results),
        "stable_errors": sum(r["stable_errors"] for r in results),
        "http_5xx": sum(r["http_5xx"] for r in results),
        "stable_over_5s": sum(r["stable_over_5s"] for r in results),
        "planned_502": sum(r["worker_502"] for r in results if r["mode"] == "planned"),
    }
    print("MODES", json.dumps(modes, sort_keys=True), flush=True)
    print("TOTAL", json.dumps(total), flush=True)
    if options.output_json:
        report = {
            "lost_replies": lost,
            "trials": results,
            "modes": modes,
            "total": total,
        }
        options.output_json.write_text(
            json.dumps(report, sort_keys=True, indent=2) + "\n", encoding="utf-8"
        )
    assert all(r["stable_s"] >= options.observe and r["stable_cycles"] for r in results)
    assert not total["already_open_warnings"] and not total["readonly_violations"]
    assert total["worst_ms"] <= 5000 and not total["stable_errors"]
    assert not total["planned_502"] and not total["stable_over_5s"]
    if options.require_pool_stats:
        assert all(r["pool"]["n"] > 0 for r in results), (
            "missing SQLx acquisition metrics"
        )
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--host", required=True, type=Path, help="local pm-host executable"
    )
    parser.add_argument("--caddy", default="caddy", help="local Caddy 2 executable")
    parser.add_argument(
        "--rounds", type=int, default=1, help="repetitions per scenario"
    )
    parser.add_argument(
        "--observe", type=int, default=3, help="seconds after each recovery"
    )
    parser.add_argument(
        "--require-pool-stats",
        action="store_true",
        help="require SQLx acquire timing logs",
    )
    parser.add_argument(
        "--output-json", type=Path, help="save aggregate and per-trial metrics"
    )
    parser.add_argument(
        "--in-flight",
        type=int,
        default=0,
        metavar="N",
        help="hold N distinct Workers across each event, then claim N fresh jobs (1-20)",
    )
    options = parser.parse_args()
    if not 0 <= options.in_flight <= 20:
        parser.error("use 0 for serial mode or 1-20 in-flight Workers")
    if not __debug__ or min(options.rounds, options.observe) <= 0:
        parser.error("enable assertions and use positive counts")
    if not options.host.is_file() or not os.access(options.host, os.X_OK):
        parser.error("expected an executable --host")
    options.host = options.host.resolve()
    options.caddy = shutil.which(options.caddy)
    if not options.caddy:
        parser.error("Caddy not found")
    if os.environ.get("PM_LOCAL_REHEARSAL") == "child":
        logging.disable(logging.CRITICAL)
        with tempfile.TemporaryDirectory(prefix="pm-ha-") as work:
            return run(options, work)
    # No external DSN, authentication configuration or remote switch command.
    with tempfile.TemporaryDirectory(prefix="pm-ha-home-") as home:
        return sp.call(
            [
                "pg_virtualenv",
                "-t",
                "-v",
                "16",
                "-o",
                "max_connections=220",
                "-o",
                "shared_preload_libraries=pg_stat_statements",
                sys.executable,
                "-I",
                "-B",
                str(Path(__file__).resolve()),
                *sys.argv[1:],
            ],
            env={
                "HOME": home,
                "PATH": os.environ["PATH"],
                "LC_ALL": "C.UTF-8",
                "PM_LOCAL_REHEARSAL": "child",
            },
        )


if __name__ == "__main__":
    sys.exit(main())
