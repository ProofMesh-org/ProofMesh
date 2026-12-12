"""Outbound-only Goldbach points adapter. Run separately from the submission loop."""

import hashlib
import hmac
import json
import logging
import os
import subprocess
import time
from contextlib import closing
from http.client import HTTPException, HTTPSConnection
from urllib.parse import urlsplit

from .db import ProofMeshDB
from .goldbach_policy import read_setting, save_setting
from .local_config import StaleSetting

LOG = logging.getLogger(__name__)
BATCH = "goldbach_points:batch:"
USER = "goldbach_points:user:"
HEARTBEATS = "goldbach_points:reports"


def freeze(conn, desk, gap, status, now):
    """Persist only scoring inputs, never proofs, with the gateway's accepted job."""
    submission = status.get("submission_id")
    run = status.get("run_id")
    if not submission or type(run) is not int or run <= 0 or status.get("verdict") != "ACCEPTED":
        raise ValueError("missing authoritative accepted receipt")
    key = f"{BATCH}{desk}:{submission}"
    if read_setting(conn, key, None)[1]:
        return
    rows = conn.execute("""SELECT node_id,parent_node_id,status,difficulty,contributor,statement
        FROM nodes WHERE status <> 'PRUNED' ORDER BY seq,node_id""")
    nodes = [dict(row) for row in rows]
    save_setting(
        conn,
        key,
        0,
        {
            "request": {"desk": desk, "gap": gap, "submission_id": submission, "run_id": run, "version": 1},
            "observed_at": now,
            "finished_at": status.get("finished_at"),
            "nodes": nodes,
            "state": "queued",
        },
    )


class Client:
    def __init__(self):
        endpoint = urlsplit(os.environ.get("PROOFMESH_POINTS_URL", "https://www.goldbach.tech"))
        if endpoint.scheme != "https" or not endpoint.hostname or endpoint.path not in ("", "/"):
            raise ValueError("expected an HTTPS origin")
        self.http = HTTPSConnection(endpoint.hostname, endpoint.port, timeout=10)
        self.secret = os.environ["GOLDBACH_PROOFMESH_SECRET"].encode()
        if not self.secret:
            raise ValueError("missing points secret")
        self.retry_at = 0

    def post(self, operation, data):
        path = "/api/internal/proofmesh/" + operation
        raw = json.dumps(data, separators=(",", ":")).encode()
        stamp = str(int(time.time()))
        message = f"POST\n{path}\n{stamp}\n".encode() + raw
        signature = hmac.new(self.secret, message, hashlib.sha256).hexdigest()
        try:
            self.http.request(
                "POST",
                path,
                raw,
                {
                    "Content-Type": "application/json",
                    "X-PM-Time": stamp,
                    "X-PM-Signature": signature,
                },
            )
            response = self.http.getresponse()
            body = response.read()
            if response.status == 429:
                delay = response.getheader("Retry-After", "60")
                self.retry_at = time.time() + (int(delay) if delay.isdecimal() else 60)
            if response.status != 200:
                raise OSError(f"points service HTTP {response.status}")
            return json.loads(body)
        except (HTTPException, OSError):
            self.http.close()
            raise


def active_reports(conn, now):
    # The 60 s freshness gate matches PROVER_HEARTBEAT_TTL_SECS. A node lease alone is insufficient.
    return conn.execute(
        """SELECT DISTINCT g.github_id,lower(g.login),n.task_id
        FROM prover_instances i JOIN github_members g USING(member_id)
        JOIN nodes n ON n.claimed_by=i.agent_id JOIN tasks t USING(task_id)
        WHERE i.enabled=1 AND i.session_hash IS NOT NULL AND i.last_seen_at>?
          AND n.status='LEASED' AND n.lease_expires_at>? AND t.status='ACTIVE'
        ORDER BY g.github_id,n.task_id""",
        (now - 60, now),
    ).fetchall()


def heartbeat(db, client, now):
    with db.transaction(write=False) as conn:
        previous, version = read_setting(conn, HEARTBEATS, {})
        active = active_reports(conn, now)
        if not active:
            return
        # Only read metadata for active gaps, never load the full public catalogue on each pulse.
        gaps = sorted({row[2] for row in active})
        catalogue = {}
        for gap, desk, inactive, failed in conn.execute(
            """
                WITH catalogue AS MATERIALIZED (
                    SELECT value::jsonb->'catalogue' AS entries FROM runtime_settings
                    WHERE name='goldbach_gateway_catalogue'
                )
                SELECT id, entries->id->>'problem', entries->id->>'inactive', entries->id->>'refresh_failed'
                FROM catalogue CROSS JOIN unnest(?::text[]) AS x(id)""",
            (gaps,),
        ):
            if desk and inactive != "true" and failed != "true":
                catalogue[gap] = desk
    wanted = {}
    for uid, login, gap in active:
        uid = str(uid)
        if gap not in catalogue:
            continue
        if uid not in wanted or previous.get(uid, {}).get("gap") == gap:
            wanted[uid] = {"uid": int(uid), "handle": login, "gap": gap, "desk": catalogue[gap]}
    previous = {uid: report for uid, report in previous.items() if report.get("until", 0) > now}
    keys = list(wanted)
    for offset in range(0, len(keys), 100):
        group = keys[offset : offset + 100]
        start, renew = [], []
        for uid in group:
            old, new = previous.get(uid, {}), wanted[uid]
            if old.get("lease_id") and old.get("until", 0) > now:
                if old["gap"] == new["gap"] and old["desk"] == new["desk"]:
                    renew.append(old["lease_id"])
                    continue
                new["lease_id"] = old["lease_id"]
            start.append(new)
        payload = {"renew": renew}
        if start:
            payload["start"] = start
        result = client.post("heartbeat", payload)
        if not result.get("ok"):
            raise ValueError("invalid heartbeat reply")
        with db.transaction() as conn:
            for uid in group:
                old = previous.get(uid, {})
                change = result.get("changes", {}).get(uid, {})
                if old.get("lease_id") in result.get("inactive", []) or change.get("error"):
                    previous.pop(uid, None)
                    update_user(conn, uid, report={"error": change.get("error", "expired")})
                    continue
                current = {**old, **wanted[uid], **change, "until": now + 180}
                previous[uid] = current
                if change:
                    update_user(
                        conn,
                        uid,
                        report={
                            k: current[k]
                            for k in ("gap", "desk", "lease_id", "credited_hours", "next_bonus_at")
                        },
                    )
            save_setting(conn, HEARTBEATS, version, previous)
            version += 1


def update_user(conn, uid, *, report=None, batch=None, award=0):
    key = USER + str(uid)
    record, version = read_setting(conn, key, {"heartbeat": 0, "solve": 0})
    if report is not None:
        if "lease_id" in report:
            prior = record.get("report", {})
            previous = prior.get("credited_hours", 0) if prior.get("lease_id") == report["lease_id"] else 0
            record["heartbeat"] += max(0, report["credited_hours"] - previous)
        record["report"] = report
    if batch is not None:
        record["solve"] += award
        record["last"] = {"gap": batch["gap"], "points": award}
    save_setting(conn, key, version, record)


def distribution_awards(reply, members, previous):
    """Only a complete posted receipt or explicit revocation changes the local balance."""
    if not isinstance(reply, dict):
        raise ValueError("invalid distribution receipt")
    state = reply.get("state")
    awards = reply.get("awards")
    if state == "pending" and "awards" not in reply:
        return previous
    if state == "no_credit" and awards == {}:
        return {}
    expected = {str(uid) for uid, _, _ in members}
    if (state != "posted" or not isinstance(awards, dict) or set(awards) != expected
            or any(type(value) is not int or value < 0 for value in awards.values())):
        raise ValueError("invalid distribution receipt")
    return awards


def distribute(db, client, key, data, version, now):
    if "nodes" in data:
        proc = subprocess.run(
            [os.getenv("PROOFMESH_POINTS_SCORER", "pm-contribution")],
            input=json.dumps(data.pop("nodes")).encode(),
            stdout=subprocess.PIPE,
            check=True,
            timeout=60,
        )
        weights = json.loads(proc.stdout)
        data["request"].update(total=sum(weights.values()), members=[])
        data["unbound"] = dict(weights)
    request = data["request"]
    previous = data.get("paid", {})
    current = previous
    if not request["total"]:
        data["state"] = "no_weight"
    else:
        with db.transaction(write=False) as conn:
            bindings = {
                member: (uid, handle)
                for member, uid, handle in conn.execute(
                    "SELECT member_id,github_id,lower(login) FROM github_members"
                )
            }
        for member, weight in list(data["unbound"].items()):
            if member in bindings:
                uid, handle = bindings[member]
                request["members"].append([uid, handle, weight])
                del data["unbound"][member]
        request["members"].sort()
        # Commit the exact payload before transmission so a lost reply can be replayed.
        with db.transaction() as conn:
            save_setting(conn, key, version, data)
            version += 1
        result = client.post("distributions", request)
        current = distribution_awards(result, request["members"], previous)
        data["state"] = result["state"]
        # Poll unsettled pools only. Check late bindings hourly and past credits daily.
        interval = 3600 if data["unbound"] else 86400
        data["next"] = now + (120 if data["state"] == "pending" else interval)
        data.pop("failures", None)
        data["receipt"] = result
    with db.transaction() as conn:
        for uid in current.keys() | previous.keys():
            delta = current.get(uid, 0) - previous.get(uid, 0)
            if delta:
                update_user(conn, uid, batch=request, award=delta)
        data["paid"] = current
        save_setting(conn, key, version, data)


def process_due(db, client, now):
    with db.transaction(write=False) as conn:
        due = conn.execute(
            """SELECT name,value,version FROM runtime_settings
            WHERE starts_with(name,?) AND value::jsonb->>'state' <> 'no_weight'
            AND COALESCE((value::jsonb->>'next')::float8,0)<=?
            ORDER BY COALESCE((value::jsonb->>'next')::float8,0),name LIMIT 10""",
            (BATCH, now),
        ).fetchall()
    for key, raw, version in due:
        if time.time() >= now + 40 or time.time() < client.retry_at:
            break
        try:
            distribute(db, client, key, json.loads(raw), version, now)
        except StaleSetting:
            continue
        except (OSError, ValueError, HTTPException, subprocess.SubprocessError) as exc:
            LOG.warning("distribution failed for %s: %s", key, type(exc).__name__)
            # Move the failing batch behind fresh receipts. Keep the persisted payload for retries.
            with db.transaction() as conn:
                batch, current = read_setting(conn, key, {})
                batch["failures"] = min(7, batch.get("failures", 0) + 1)
                batch["next"] = max(client.retry_at, now + min(3600, 30 * 2 ** batch["failures"]))
                save_setting(conn, key, current, batch)


def main():
    if os.environ.get("PROOFMESH_POINTS_ENABLED") != "1":
        raise SystemExit("points sync disabled")
    client = Client()
    with closing(ProofMeshDB(must_exist=True)) as db:
        while True:
            now = time.time()
            try:
                if now >= client.retry_at:
                    heartbeat(db, client, now)
            except (OSError, ValueError, HTTPException) as exc:
                LOG.warning("heartbeat failed: %s", type(exc).__name__)
            process_due(db, client, now)
            time.sleep(max(0, now + 60 - time.time()))


if __name__ == "__main__":
    main()
