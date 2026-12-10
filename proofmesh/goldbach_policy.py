"""Exchange the gateway's public candidate pool and the administrator's desired policy."""

import json
import os
import re

from .local_config import StaleSetting


def import_legacy_settings(conn, state_path):
    """Seed missing rows from the old Host state files during writable bootstrap."""
    existing = {row[0] for row in conn.execute(
        "SELECT name FROM runtime_settings WHERE name IN ('pool','policy')")}
    for name in ("pool", "policy"):
        if name in existing:
            continue
        path = state_path.with_name(f"{state_path.name}.goldbach-{name}.json")
        try:
            fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
        except FileNotFoundError:
            continue
        with os.fdopen(fd, encoding="utf-8") as stream:
            value = json.load(stream)
        if not isinstance(value, dict):
            raise ValueError(f"expected a JSON object in {path}")
        conn.execute("""INSERT INTO runtime_settings(name,value,version) VALUES(?,?,1)
            ON CONFLICT(name) DO NOTHING""", (name, json.dumps(value)))


def read_setting(conn, name, default):
    row = conn.execute("SELECT value,version FROM runtime_settings WHERE name=?", (name,)).fetchone()
    return (json.loads(row[0]), row[1]) if row else (default, 0)


def save_setting(conn, name, version, value):
    payload = json.dumps(value)
    if version:
        result = conn.execute("""UPDATE runtime_settings SET value=?,version=version+1
            WHERE name=? AND version=?""", (payload, name, version))
    else:
        result = conn.execute("""INSERT INTO runtime_settings(name,value,version) VALUES(?,?,1)
            ON CONFLICT(name) DO NOTHING""", (name, payload))
    if result.rowcount != 1:
        raise StaleSetting("配置已更新，请重新载入后再保存")


def publish_pool(db, limit, ids, *, expected_version=None):
    pool = {"focus_limit": limit, "ids": ids}
    with db.transaction() as conn:
        current, version = read_setting(conn, "pool", None)
        if expected_version is not None and expected_version != version:
            raise StaleSetting("候选池已更新")
        if current != pool:
            save_setting(conn, "pool", version, pool)


def snapshot(db, default_limit=3):
    with db.transaction(write=False) as conn:
        return _snapshot(conn, default_limit)


def _snapshot(conn, default_limit):
    rows = {name: (json.loads(value), version) for name, value, version in conn.execute(
        "SELECT name,value,version FROM runtime_settings WHERE name IN ('pool','policy')")}
    pool, pool_version = rows.get("pool", (None, 0))
    saved, version = rows.get("policy", ({}, 0))
    default = dict(enabled=True, focus_limit=pool["focus_limit"] if pool else default_limit, mode="auto", task_ids=[])
    return dict(editable=True, version=version, pool_version=pool_version, registered=pool is not None,
                candidates=pool["ids"] if pool else [], default=default, value={**default, **saved}, overridden=bool(saved))


def update(db, expected, value, *, expected_version=None):
    with db.transaction() as conn:
        current = _snapshot(conn, 3)
        if expected != current["value"] or (expected_version is not None and expected_version != current["version"]):
            raise StaleSetting("攻关配置已更新，请重新载入后再保存")
        if value is None:
            changes = {}
        else:
            if not isinstance(value, dict) or value.keys() != current["default"].keys():
                raise ValueError("请提供完整的攻关配置")
            if type(value["enabled"]) is not bool or value["mode"] not in ("auto", "manual"):
                raise ValueError("无效的攻关开关或选题方式")
            if type(value["focus_limit"]) is not int or not 1 <= value["focus_limit"] <= 100:
                raise ValueError("同时攻关题数应为 1 到 100 的整数")
            ids = value["task_ids"]
            if (not isinstance(ids, list) or not all(isinstance(i, str) for i in ids)
                    or len(ids) != len(set(ids))):
                raise ValueError("请填写不重复的候选题号")
            if not current["registered"] and any(not re.fullmatch(r"L-[a-z0-9]+(?:-[a-z0-9]+)*", i) for i in ids):
                raise ValueError("请填写有效的 Goldbach 题号")
            if current["registered"] and set(ids).difference(current["value"]["task_ids"], current["candidates"]):
                raise ValueError("请选择候选池内的题号，每题只填一次")
            if value["enabled"] and value["mode"] == "manual" and not ids:
                raise ValueError("启用手动选题时请至少选择一道题")
            changes = value
        save_setting(conn, "policy", current["version"], changes)
        return {"key": "goldbach_focus", "value": {**current["default"], **changes}}
