"""Deterministic metacognition monitor for one proof task.

The monitor observes *platform state only*: planner guidance (including the
``[meta]`` prediction line), routing fields, leases and current-version failure
records.  It cannot read an agent's private reasoning and never returns
peer-authored text; every finding is evidence, and the planner decides what to
do with it.
"""

from __future__ import annotations

import re
import time
from collections import Counter

from .model_tiers import classify_model

STUCK_CLASSES = frozenset({"LOCAL_STUCK", "TACTIC_TIMEOUT", "OOM_BLOWUP"})
SEVERITIES = ("info", "warn", "high")
SEVERITY_RANK = {name: index for index, name in enumerate(SEVERITIES)}
TIER_RANK = {"S": 4, "A": 3, "B": 2, "C": 1, "U": 0}
ACTIVE_STATUSES = ("OPEN", "LEASED", "NEEDS_REPLAN")
CLOSED_STATUSES = ("VERIFIED", "DECOMPOSED", "PRUNED")

_META = re.compile(r"\[meta\]([^\n]*)", re.IGNORECASE)
_MINUTES = re.compile(r"(?:预计|~|≈)?\s*(\d+(?:\.\d+)?)\s*(?:min|mins|分钟)")
_TIER = re.compile(r"(?:档位|tier)\s*[:：]?\s*([SABC])(?![A-Za-z])|[·・]\s*([SABC])(?=\s|；|;|$)")
_EXIT = re.compile(r"退出[:：]\s*([^；;]+)")
_FALSIFICATION = re.compile(r"伪证[:：]\s*([^；;]+)")

POLICY = ("Deterministic monitor over observable platform state. It cannot read an agent's private "
          "reasoning, includes no peer-authored text, and is evidence only: the planner decides.")


def parse_guidance_meta(guidance):
    """Parse the planner's ``[meta]`` prediction line from node guidance."""
    text = guidance or ""
    match = _META.search(text)
    result = {"present": bool(match), "expected_minutes": None, "expected_tier": None,
              "falsification": None, "exit_condition": None}
    if not match:
        return result
    line = match.group(1)
    minutes = _MINUTES.search(line)
    if minutes:
        result["expected_minutes"] = float(minutes.group(1))
    tier = _TIER.search(line)
    if tier:
        result["expected_tier"] = (tier.group(1) or tier.group(2)).upper()
    exit_condition = _EXIT.search(line)
    if exit_condition:
        result["exit_condition"] = exit_condition.group(1).strip()[:160]
    falsification = _FALSIFICATION.search(line)
    if falsification:
        result["falsification"] = falsification.group(1).strip()[:160]
    return result


def _signal(code, severity, detail, action):
    return {"code": code, "severity": severity, "detail": detail, "action": action}


def build_report(conn, task_id, now=None, detail="summary", tier_overrides=None):
    """Build the metacognition report for ``task_id`` from the database."""
    now = time.time() if now is None else now
    task = conn.execute("SELECT task_id,status,dispatch_enabled,owner_planner FROM tasks WHERE task_id=?",
                        (task_id,)).fetchone()
    if task is None:
        raise KeyError(task_id)
    nodes = [dict(row) for row in conn.execute(
        """SELECT node_id,status,difficulty,min_tier,preferred_tier,claimed_by,lease_expires_at,
                  version,replan_count,planner_guidance,model_id,model_family
           FROM nodes WHERE task_id=? ORDER BY rowid""", (task_id,))]
    failures = {}
    for row in conn.execute(
            """SELECT c.node_id,c.failure_class,c.model_family,c.member_key
               FROM negative_cache c JOIN nodes n ON n.node_id=c.node_id
               WHERE n.task_id=? AND c.version=n.version""", (task_id,)):
        failures.setdefault(row["node_id"], []).append(dict(row))
    pending = conn.execute("SELECT count(*) FROM replan_proposals WHERE task_id=? AND status='PENDING'",
                           (task_id,)).fetchone()[0]

    reports, counts = [], Counter()
    for node in nodes:
        prediction = parse_guidance_meta(node["planner_guidance"])
        rows = failures.get(node["node_id"], [])
        classes = Counter(row["failure_class"] for row in rows)
        families = sorted({row["model_family"] for row in rows if row["model_family"] not in ("", "unknown")})
        members = len({row["member_key"] for row in rows if row["member_key"]})
        signals = []
        active = node["status"] in ACTIVE_STATUSES
        if active:
            if not prediction["present"]:
                signals.append(_signal("META_MISSING", "info", "活动节点没有 [meta] 预测",
                                       "在 set_node_guidance 写一行 [meta]：预计耗时·档位 / 伪证 / 退出"))
            if node["status"] == "OPEN" and not node["planner_guidance"].strip():
                signals.append(_signal("GUIDANCE_EMPTY", "info", "开放节点没有数学指导",
                                       "用 set_node_guidance 写下一条可执行的数学路线"))
            repeated = [(name, count) for name, count in classes.items() if count >= 2]
            if repeated:
                name, count = max(repeated, key=lambda item: item[1])
                signals.append(_signal("SAME_CLASS_REPEAT", "warn", f"{name} 在当前版本出现 {count} 次",
                                       "换一条路线写进指导，不要重复催同一方法"))
            family_stuck = len(families) >= 2 and any(
                name in STUCK_CLASSES or name == "MISSING_HYPOTHESIS" for name in classes)
            if family_stuck:
                signals.append(_signal("FAMILY_SPREAD", "high",
                                       f"{len(families)} 个模型家族在当前版本卡住（{', '.join(sorted(classes))}）",
                                       "replan_node：保留已证子树、缩小子目标"))
            elif sum(classes.values()) >= 3:
                signals.append(_signal("STUCK_CHAIN", "high", f"当前版本累计 {sum(classes.values())} 次失败",
                                       "replan_node 或向上汇报，不要继续叠加同一路线"))
            if node["status"] == "LEASED" and node["lease_expires_at"] is not None and node["lease_expires_at"] < now:
                signals.append(_signal("STALE_LEASE", "warn",
                                       f"租约已过期 {int(now - node['lease_expires_at'])} 秒仍未回收",
                                       "force_release_node 回收（保留 checkpoint）"))
            if node["replan_count"] >= 2:
                signals.append(_signal("HIGH_CHURN", "warn", f"已重拆 {node['replan_count']} 次",
                                       "停止继续重拆；向上归并或交给人"))
            if (prediction["expected_tier"] and node["min_tier"]
                    and TIER_RANK[prediction["expected_tier"]] < TIER_RANK[node["min_tier"]]):
                signals.append(_signal("TIER_MISMATCH", "info",
                                       f"预测档位 {prediction['expected_tier']} 低于 min_tier {node['min_tier']}",
                                       "对齐预测与 min_tier（set_node_routing）"))
            if node["status"] == "NEEDS_REPLAN":
                signals.append(_signal("NEEDS_REPLAN", "warn", "节点已被 Host 标记 NEEDS_REPLAN",
                                       "replan_node 或审批已有提案"))
        for signal in signals:
            counts[signal["code"]] += 1
        reports.append({
            "node_id": node["node_id"], "status": node["status"],
            "difficulty": node["difficulty"], "min_tier": node["min_tier"],
            "preferred_tier": node["preferred_tier"], "claimed": bool(node["claimed_by"]),
            "claimed_tier": classify_model(node["model_id"], tier_overrides)["tier"] if node["claimed_by"] else None,
            "version": node["version"],
            "replan_count": node["replan_count"], "prediction": prediction,
            "failures": {"total": sum(classes.values()), "by_class": dict(classes),
                         "family_count": len(families), "distinct_members": members},
            "signals": signals,
        })

    active_reports = [report for report in reports if report["status"] in ACTIVE_STATUSES]
    coverage = (sum(1 for report in active_reports if report["prediction"]["present"])
                / len(active_reports)) if active_reports else 1.0
    global_signals = []
    if pending:
        global_signals.append(_signal("PENDING_PROPOSALS", "warn", f"{pending} 个提案待审",
                                      "list_replan_proposals 并审批或拒绝"))
    if active_reports and coverage < 0.5:
        global_signals.append(_signal("META_COVERAGE_LOW", "info",
                                      f"仅 {coverage:.0%} 的活动节点带 [meta] 预测",
                                      "为攻坚和不确定节点补写预测"))
    if not task["dispatch_enabled"] and any(report["status"] == "OPEN" for report in reports):
        global_signals.append(_signal("DISPATCH_PAUSED", "warn", "派发已暂停但仍有开放节点",
                                      "确认是否有意暂停，否则恢复派发"))

    actions = {}
    for signal in [*global_signals, *(signal for report in reports for signal in report["signals"])]:
        entry = actions.setdefault(signal["action"], {"action": signal["action"], "severity": signal["severity"],
                                                      "nodes": []})
        entry["severity"] = max(entry["severity"], signal["severity"], key=SEVERITY_RANK.get)
    for report in reports:
        for signal in report["signals"]:
            if report["node_id"] not in actions[signal["action"]]["nodes"]:
                actions[signal["action"]]["nodes"].append(report["node_id"])
    ordered = sorted(actions.values(), key=lambda item: (-SEVERITY_RANK[item["severity"]], item["action"]))
    highest = max((signal["severity"] for signal in [*global_signals,
                   *(signal for report in reports for signal in report["signals"])]),
                  key=SEVERITY_RANK.get, default=None)
    summary = {
        "nodes": len(reports),
        "open": sum(report["status"] == "OPEN" for report in reports),
        "leased": sum(report["status"] == "LEASED" for report in reports),
        "needs_replan": sum(report["status"] == "NEEDS_REPLAN" for report in reports),
        "closed": sum(report["status"] in CLOSED_STATUSES for report in reports),
        "active": len(active_reports),
        "pending_proposals": pending,
        "meta_coverage": round(coverage, 3),
        "signal_counts": dict(counts),
        "highest_severity": highest or "none",
    }
    return {
        "task_id": task["task_id"], "generated_at": now, "policy": POLICY,
        "detail": detail,
        "summary": summary,
        "global_signals": global_signals,
        "nodes": reports if detail != "summary" else [],
        "recommended_actions": ordered,
    }
