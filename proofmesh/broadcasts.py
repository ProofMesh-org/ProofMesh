"""Durable global notices and scheduler policy. Times are Unix seconds."""
import time

from .schema._source import read_sql

HANDOFF_GRACE_SECONDS = 300


SCHEMA = read_sql("base/broadcasts.sql")


def policy(conn, now=None):
    now = time.time() if now is None else now
    row = conn.execute("""SELECT id,action,task_id,deadline,expires_at,body,starts_at FROM global_notices
        WHERE action!='inform' AND starts_at<=? ORDER BY id DESC LIMIT 1""", (now,)).fetchone()
    if row is None:
        return dict(generation=0, mode="normal", task_id=None, deadline=None)
    active = row["expires_at"] is None or now < row["expires_at"]
    return dict(generation=row["id"], mode=row["action"] if active else "normal",
                task_id=row["task_id"] if active else None, deadline=row["deadline"] if active else None,
                body=row["body"] if active else None, starts_at=row["starts_at"], expires_at=row["expires_at"])


def permits(state, task_id):
    return state["mode"] == "normal" or (state["mode"] == "focus" and state["task_id"] == task_id)


def publish(conn, publisher, request_key, body, audience="agent", level="info", public=False,
            action="inform", task_id=None, starts_at=None, expires_at=None, deadline=None):
    now = time.time()
    if not isinstance(request_key, str) or not 1 <= len(request_key) <= 128:
        raise ValueError("expected request_key of 1–128 characters")
    if not isinstance(body, str) or not body.strip() or len(body) > 4096:
        raise ValueError("expected notice text of 1–4096 characters")
    if audience not in ("human", "agent") or level not in ("info", "warning", "critical"):
        raise ValueError("unknown audience or level")
    if type(public) is not bool or public and audience != "human":
        raise ValueError("only human notices may be public")
    if action not in ("inform", "normal", "pause", "focus") or action != "inform" and audience != "agent":
        raise ValueError("invalid scheduling action")
    if (task_id is not None) != (action == "focus"):
        raise ValueError("focus requires a target task")
    for stamp in (starts_at, expires_at, deadline):
        if stamp is not None and (type(stamp) not in (int, float) or not -1e15 < stamp < 1e15):
            raise ValueError("expected finite Unix time")
    previous = conn.execute("SELECT * FROM global_notices WHERE publisher=? AND request_key=?",
                            (publisher, request_key)).fetchone()
    start = starts_at if starts_at is not None else (previous["created_at"] if previous else now)
    if action == "pause" and deadline is None:
        deadline = min(start + 300, expires_at) if expires_at is not None else start + 300
    values = dict(audience=audience, level=level, public=int(public), body=body, action=action,
                  task_id=task_id, starts_at=start, expires_at=expires_at, deadline=deadline)
    if previous:
        if any(previous[k] != v for k, v in values.items()):
            raise ValueError("request_key already used for another notice")
        return dict(previous)
    if expires_at is not None and expires_at <= start or deadline is not None and (
            action not in ("pause", "focus") or deadline < start or expires_at is not None and deadline > expires_at):
        raise ValueError("invalid notice time window")
    notice = dict(conn.execute("""INSERT INTO global_notices(publisher,request_key,audience,level,public,body,
        action,task_id,starts_at,expires_at,deadline,created_at) VALUES(:publisher,:request_key,:audience,:level,
        :public,:body,:action,:task_id,:starts_at,:expires_at,:deadline,:now) RETURNING *""",
        dict(values, publisher=publisher, request_key=request_key, now=now)).fetchone())
    if action != "inform":
        apply_grace(conn, now)
    return notice


def validate_id(notice_id):
    if type(notice_id) is not int or not 0 < notice_id < 2**63:
        raise ValueError("invalid notice ID")


def revoke(conn, publisher, notice_id):
    validate_id(notice_id)
    row = conn.execute("SELECT action FROM global_notices WHERE id=?", (notice_id,)).fetchone()
    if row is None:
        raise KeyError(notice_id)
    if row["action"] != "inform":
        raise ValueError("publish a normal generation to resume dispatch")
    conn.execute("""UPDATE global_notices SET revoked_at=?,revoked_by=? WHERE id=? AND revoked_at IS NULL""",
                 (time.time(), publisher, notice_id))
    return {"revoked": notice_id}


def feed(conn, member=None, *, after_id=0, audience="agent", public=False, unread=False, latest=False):
    if type(after_id) is not int or not 0 <= after_id < 2**63:
        raise ValueError("invalid cursor")
    if type(unread) is not bool:
        raise ValueError("unread must be boolean")
    now = time.time()
    state = policy(conn, now)
    order = "DESC" if latest else "ASC"
    rows = [dict(r) for r in conn.execute(f"""SELECT id,body,level,action,task_id,starts_at,expires_at,deadline
        FROM global_notices n WHERE id>? AND audience=? AND revoked_at IS NULL
        AND (action='inform' OR (id=? AND action=?) OR (id>? AND starts_at>?))
        AND (audience='agent' OR starts_at<=?) AND (expires_at IS NULL OR expires_at>?)
        AND (?=0 OR public!=0) AND (?=0 OR NOT EXISTS(SELECT 1 FROM global_receipts r WHERE
        r.notice_id=n.id AND r.member=? AND acknowledged_at IS NOT NULL)) ORDER BY id {order} LIMIT ?""",
        (after_id, audience, state["generation"], state["mode"], state["generation"], now, now, now, public, unread, member,
         8 if unread and latest else 100))]
    if member and audience == "agent":
        conn.executemany("INSERT INTO global_receipts VALUES(%s,%s,%s,NULL) ON CONFLICT DO NOTHING",
                         [(row["id"], member, now) for row in rows])
    result = dict(notices=rows, next_cursor=max((row["id"] for row in rows), default=after_id))
    if audience == "agent":
        result["schedule"] = state
    return result


def acknowledge(conn, member, notice_id):
    validate_id(notice_id)
    if not member:
        raise PermissionError("a member identity is required")
    changed = conn.execute("""UPDATE global_receipts SET acknowledged_at=coalesce(acknowledged_at,?)
        WHERE member=? AND notice_id=?""", (time.time(), member, notice_id))
    if not changed.rowcount:
        raise ValueError("notice has not been delivered to this member")
    return {"acknowledged": notice_id}


def overview(conn):
    leases = []
    for table, holder, expiry in (("nodes", "claimed_by", "lease_expires_at"),
                                 ("explorations", "agent", "expires_at"),
                                 ("verification_jobs", "worker_id", "lease_expires_at"),
                                 ("module_build_jobs", "worker_id", "lease_expires_at"),
                                 ("certificate_jobs", "worker_id", "lease_expires_at")):
        leases.extend(dict(r) for r in conn.execute(f"""SELECT ?::text AS queue,{holder} AS holder,{expiry} AS expires_at
            FROM {table} WHERE status IN ('LEASED','CLAIMED') AND {expiry}>?""", (table, time.time())))
    notices = conn.execute("""SELECT n.*, count(r.member) delivered,count(r.acknowledged_at) acknowledged
        FROM global_notices n LEFT JOIN global_receipts r ON n.id=r.notice_id GROUP BY n.id ORDER BY n.id DESC LIMIT 100""")
    return dict(schedule=policy(conn), notices=[dict(r) for r in notices], leases=leases)


def apply_grace(conn, now):
    """Bound proof and research leases, leaving verifier writeback to its epoch checks."""
    state = policy(conn, now)
    if state["deadline"] is None:
        return
    cutoff = state["deadline"] + HANDOFF_GRACE_SECONDS
    conn.execute("""UPDATE exploration_grants SET handoff_until=?
        WHERE handoff_until>? AND (work_id,epoch) IN (
            SELECT work_id,epoch FROM explorations WHERE status='LEASED' AND expires_at>=?
            AND (?::text IS NULL OR task_id!=?))""",
        (cutoff, cutoff, state["deadline"], state["task_id"], state["task_id"]))
    for table, expiry in (("nodes", "lease_expires_at"), ("explorations", "expires_at")):
        conn.execute(f"""UPDATE {table} SET {expiry}=? WHERE status='LEASED' AND {expiry}>?
                     AND (?::text IS NULL OR task_id!=?)""",
                     (state["deadline"], state["deadline"], state["task_id"], state["task_id"]))


def lease_limit(conn, task_id, expires_at):
    state = policy(conn)
    if state["deadline"] is not None and not permits(state, task_id):
        return min(expires_at, state["deadline"])
    return expires_at
