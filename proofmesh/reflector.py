"""Deterministic read-only route reflector v2 for ProofMesh planners.

承接 Issue #66、PR #136 与 Issue #166 的全站实战评估，提供面向自主 Planner 与人类负责人的
确定性只读路线反思引擎（Reflector v2），完整覆盖四个核心阶段：
1. Agent 路线预评估（``pre_assessment``）：0 失败冷启动前的静态导入闭包预扫、
   跨节点同构克隆指纹聚类、人类导师劝退检测与 ``[meta]`` 覆盖率检查。
2. 路线执行期 Prover 反馈观察与总结（``prover_feedback``）：聚合当前/历史版本负缓存、
   Prover 建议动作分布与 ``verifications`` 验证池基础设施健康度，解耦环境故障噪声。
3. 当前路线与拆题风险等级研判（``risk_level`` / ``feasibility`` / ``risks``）：
   包含反双层洗白假绿灯（祖先 MML 衰减继承 + S 档外部隔离硬上限）、单次 ``MISSING_HYPOTHESIS``
   提权、MML 纳入跨族熔断与叶热点已验证资产向上回溯。
4. 路线切换与重走裁决反馈（``route_decision``）：明确是否需要切换路线与切换粒度，并按
   「有人类由人类裁决（``human_lead``）、无人类由 Planner Agent 自主裁决
   （``autonomous_planner_agent``）」输出可执行反馈与安全护栏。

核心设计不变量：
- 严格只读：绝不修改证明树、路由、租约或派发状态。
- 单事务原子快照：在单一 SQLite 只读事务内读取所有表，彻底消除版本/状态竞态窗口。
- 隐私与抗注入边界：绝不返回同伴自由文本、``claimed_by`` 成员身份或原始模型家族名。
- 诚实认识论：所有分数与风险等级均为可观测平台状态的启发式分诊信号，非数学证明或证伪。
"""

from __future__ import annotations

import json
import time
from collections import Counter, defaultdict

from .metacognition import (
    ACTIVE_STATUSES,
    CLOSED_STATUSES,
    STUCK_CLASSES,
    is_external_import_quarantine,
    parse_guidance_meta,
)
from .model_tiers import TIER_RANKS
from .reflector_static import (
    classify_verifier_health,
    detect_human_advisory,
    has_grh_import,
    is_mathlib_only_imports,
    scan_static_import_closure_risk,
    statement_clone_fingerprint,
)

POLICY = (
    "Read-only deterministic route reflector v2 over atomic platform state. "
    "It provides pre-execution route pre-assessment, execution-phase prover feedback "
    "synthesis (decoupling verifier infrastructure outages from mathematical blockers), "
    "anti-laundering route/decomposition risk grading, and route-switch decision guidance "
    "(human_lead when human oversight is present, autonomous_planner_agent otherwise). "
    "It includes no peer-authored text, does not prove or disprove mathematical statements, "
    "and never mutates the proof tree."
)

FEASIBILITY_BASIS = (
    "Rough heuristic over observable platform state only; high score means no "
    "observed blockers yet, not mathematical proof, and low score is a triage "
    "signal rather than a formal disproof."
)

FEASIBILITY_LEVELS = ("blocked", "low", "medium", "high", "resolved", "pruned")
RISK_LEVELS = ("low", "moderate", "high", "critical")
RISK_LEVEL_RANK = {name: idx for idx, name in enumerate(RISK_LEVELS)}
RISK_CATEGORIES = ("mathematical", "formalization", "structural", "progress")
CATEGORY_PRIORITY = {name: idx for idx, name in enumerate(RISK_CATEGORIES)}
SEVERITY_RANK = {"info": 0, "warn": 1, "high": 2}
MATH_FAILURE_CLASSES = frozenset({"STATEMENT_FALSE", "HYPOTHESIS_WEAK", "MISSING_HYPOTHESIS"})

# Prover 上报的 recommended_action 白名单枚举（避免将任意自由文本透传至输出，守住抗注入边界）。
_KNOWN_PROVER_ACTIONS = frozenset({
    "replan", "local_replan", "split", "route_pivot", "pivot", "retry",
    "add_import", "check_imports", "escalate", "quarantine", "weaken_statement",
    "fix_hypothesis", "pause", "skip",
})

# P0-0 衰减祖先风险继承参数（γ ≈ 0.71 × 56 = 40）。
ANCESTOR_MML_DECAY_DELTA = 40
QUARANTINE_SCORE_CAP = 50


def _parse_json_list(raw):
    if not raw:
        return []
    try:
        data = json.loads(raw)
    except (TypeError, ValueError):
        return []
    return list(data) if isinstance(data, list) else []


def _parse_disposition(raw):
    if not raw:
        return None
    try:
        data = json.loads(raw)
    except (TypeError, ValueError):
        return None
    if not isinstance(data, dict):
        return None
    return data.get("disposition") or "PENDING"


def _explicit_dependents(nodes_by_id, target_id):
    """返回显式 depends_on 边的反向传递闭包（已排序）。"""
    users = defaultdict(set)
    for node in nodes_by_id.values():
        for dep in node["depends_on"]:
            users[dep].add(node["node_id"])
    seen = {target_id}
    frontier = [target_id]
    while frontier:
        newly_seen = users[frontier.pop()] - seen
        seen.update(newly_seen)
        frontier.extend(newly_seen)
    return sorted(seen - {target_id})


def _subtree_nodes(children_by_parent, root_id):
    """返回分解树中 root_id 的全部真子孙节点（已排序）。"""
    seen = set()
    stack = list(children_by_parent.get(root_id, ()))
    while stack:
        current = stack.pop()
        if current in seen:
            continue
        seen.add(current)
        stack.extend(children_by_parent.get(current, ()))
    return sorted(seen)


def _branch_verified_assets(node_id, nodes_by_id, children_by_parent):
    """汇总可保留的已验证子树；若目标本身为叶节点则向上回溯整条受阻分支（P0-5）。"""
    direct = [cid for cid in children_by_parent.get(node_id, ()) if nodes_by_id[cid]["status"] == "VERIFIED"]
    desc = [did for did in _subtree_nodes(children_by_parent, node_id) if nodes_by_id[did]["status"] == "VERIFIED"]
    if direct or desc:
        return direct or desc

    # 目标节点自身没有已验证子孙时，沿 parent_node_id 向上收集受阻分支上全部已验证兄弟/子树。
    collected = []
    seen = set()
    cur = nodes_by_id.get(node_id)
    while cur is not None and cur.get("parent_node_id") is not None:
        parent_id = cur["parent_node_id"]
        for sib_id in children_by_parent.get(parent_id, ()):
            if sib_id == cur["node_id"]:
                continue
            sib = nodes_by_id.get(sib_id)
            if sib is None:
                continue
            if sib["status"] == "VERIFIED" and sib_id not in seen:
                seen.add(sib_id)
                collected.append(sib_id)
            else:
                for did in _subtree_nodes(children_by_parent, sib_id):
                    if nodes_by_id[did]["status"] == "VERIFIED" and did not in seen:
                        seen.add(did)
                        collected.append(did)
        cur = nodes_by_id.get(parent_id)
    return sorted(collected)


def _normalize_prover_action(raw):
    text = str(raw or "").strip().lower()
    if not text:
        return None
    if text in _KNOWN_PROVER_ACTIONS:
        return text
    for key in _KNOWN_PROVER_ACTIONS:
        if key in text:
            return key
    return "other"


def _node_failure_summary(rows):
    """聚合隐私安全的当前版本失败、反例与 Prover 建议动作计数。"""
    classes = Counter()
    families = set()
    members = set()
    math_families = set()
    import_families = set()
    compiler_verified = 0
    counterexamples = Counter()
    prover_actions = Counter()
    for row in rows:
        disposition = _parse_disposition(row.get("count_counterexample"))
        if disposition is not None:
            counterexamples["total"] += 1
            counterexamples[disposition.lower()] += 1
            if disposition == "CONFIRMED":
                classes["STATEMENT_FALSE"] += 1
            continue
        cls = row["failure_class"]
        classes[cls] += 1
        family = row.get("model_family") or ""
        if family not in ("", "unknown"):
            families.add(family)
            if cls in MATH_FAILURE_CLASSES:
                math_families.add(family)
            if cls == "MISSING_MATHLIB_LEMMA":
                import_families.add(family)
        if row.get("member_key"):
            members.add(row["member_key"])
        if row.get("compiler_digest"):
            compiler_verified += 1
        act = _normalize_prover_action(row.get("recommended_action"))
        if act:
            prover_actions[act] += 1
    return {
        "total": sum(classes.values()),
        "by_class": dict(classes),
        "family_count": len(families),
        "distinct_members": len(members),
        "compiler_verified": compiler_verified,
        "math_family_count": len(math_families),
        "import_family_count": len(import_families),
        "prover_recommended_actions": dict(prover_actions),
        "counterexamples": {
            "total": counterexamples["total"],
            "confirmed": counterexamples["confirmed"],
            "pending": counterexamples["pending"],
            "dismissed": counterexamples["dismissed"],
        },
    }


def _historical_failure_summary(rows):
    """聚合历史版本失败记录（用于 P0-0 反双层洗白）。"""
    mml_total = 0
    mml_families = set()
    math_total = 0
    total = 0
    for row in rows or ():
        if _parse_disposition(row.get("count_counterexample")) is not None:
            continue
        cls = row["failure_class"]
        total += 1
        if cls == "MISSING_MATHLIB_LEMMA":
            mml_total += 1
            fam = row.get("model_family") or ""
            if fam not in ("", "unknown"):
                mml_families.add(fam)
        if cls in MATH_FAILURE_CLASSES:
            math_total += 1
    return {
        "total": total,
        "mml_total": mml_total,
        "mml_family_count": len(mml_families),
        "math_total": math_total,
    }


def _has_hypothesis_changes(raw):
    """判断节点是否真正声明了非空的 hypothesis_changes（兼容 NULL、空串及 JSON 空数组 '[]'）。"""
    if not raw:
        return False
    text = str(raw).strip()
    if not text or text == "[]":
        return False
    try:
        parsed = json.loads(text)
    except (TypeError, ValueError):
        return True
    return bool(parsed)


def _find_ancestor_mml_blocker(node, *, nodes_by_id, failures_by_node, hist_failures_by_node):
    """检查自身历史版本或祖先链（当前/历史版本）是否存在未解决的 MML 阻塞（P0-0）。"""
    # 若节点自身显式声明了非空假设变更，则允许解除旧版阻塞继承。
    if _has_hypothesis_changes(node.get("hypothesis_changes")):
        return None

    # 1) 检查节点自身历史版本（replan 升版本前的失败）。
    self_hist = _historical_failure_summary(hist_failures_by_node.get(node["node_id"], ()))
    if self_hist["mml_total"] >= 2 or self_hist["mml_family_count"] >= 2:
        return {
            "source_node_id": node["node_id"],
            "relation": "self_prior_version",
            "mml_reports": self_hist["mml_total"],
            "mml_family_count": self_hist["mml_family_count"],
        }

    # 2) 沿 parent_node_id 向上回溯祖先节点（当前版本 + 历史版本）。
    visited = {node["node_id"]}
    parent_id = node.get("parent_node_id")
    while parent_id and parent_id not in visited:
        visited.add(parent_id)
        parent = nodes_by_id.get(parent_id)
        if parent is None:
            break
        cur_f = _node_failure_summary(failures_by_node.get(parent_id, ()))
        hist_f = _historical_failure_summary(hist_failures_by_node.get(parent_id, ()))
        mml_total = cur_f["by_class"].get("MISSING_MATHLIB_LEMMA", 0) + hist_f["mml_total"]
        mml_fams = max(cur_f["import_family_count"], hist_f["mml_family_count"])
        if mml_total >= 2 or mml_fams >= 2:
            return {
                "source_node_id": parent_id,
                "relation": "ancestor",
                "mml_reports": mml_total,
                "mml_family_count": mml_fams,
            }
        parent_id = parent.get("parent_node_id")
    return None


def _risk(code, category, severity, node, claim, evidence, affected_nodes, minimal_check, unknowns, confidence):
    return {
        "code": code,
        "category": category,
        "severity": severity,
        "node_id": node["node_id"],
        "version": node["version"],
        "claim": claim,
        "evidence": evidence,
        "affected_nodes": list(affected_nodes),
        "minimal_check": minimal_check,
        "unknowns": list(unknowns),
        "confidence": confidence,
    }


def _rank_risks(risks):
    return sorted(
        risks,
        key=lambda item: (
            -SEVERITY_RANK[item["severity"]],
            CATEGORY_PRIORITY[item["category"]],
            -len(item["affected_nodes"]),
            item["node_id"],
            item["code"],
        ),
    )


def _determine_decision_authority(task_advisory, has_human_lead):
    """依据是否有人类负责人/导师在场，确定路线切换的裁决主体。

    规则：
    - 若调用方显式指定 ``has_human_lead=True/False``，以显式参数为准；
    - 否则若存在人类权威笔记介入，默认归属 ``human_lead``；
    - 无人类值守时，明确由 ``autonomous_planner_agent`` 在护栏内自主裁决。
    """
    if has_human_lead is not None:
        return "human_lead" if bool(has_human_lead) else "autonomous_planner_agent"
    if task_advisory["human_note_count"]:
        return "human_lead"
    return "autonomous_planner_agent"


def _compute_risk_level(level, top_risks, *, hard_math_block=False):
    codes = {r["code"] for r in top_risks}
    high_sev = any(r["severity"] == "high" for r in top_risks)
    if (
        hard_math_block
        or level == "blocked"
        or "CONFIRMED_COUNTEREXAMPLE" in codes
        or ("HIGH_REPLAN_CHURN" in codes and level in ("blocked", "low"))
    ):
        return "critical"
    if level == "low" or high_sev or "PENDING_COUNTEREXAMPLE" in codes:
        return "high"
    if level == "medium" or bool(top_risks):
        return "moderate"
    return "low"


def _compute_decomposition_health(top_risks, *, quarantined_external=False, ancestor_blocked=False):
    codes = {r["code"] for r in top_risks}
    if "HIGH_REPLAN_CHURN" in codes:
        return "churning"
    if ancestor_blocked or quarantined_external or "ANCESTOR_BLOCKED_UNRESOLVED" in codes:
        return "laundered_or_unverified"
    if "UNVERIFIED_BLAST_RADIUS" in codes or "BLOCKED_UPSTREAM_DEPENDENCY" in codes:
        return "needs_guardrails"
    return "healthy"


def _build_route_decision(
    *,
    scope,
    level,
    risk_level,
    recommended_action,
    top_risks,
    decomposition_health,
    decision_authority,
    preserve_nodes,
    recommendations,
    verifier_degraded=False,
):
    """构造面向 Planner 的路线切换裁决与反馈（区分人类裁决 vs Agent 自主裁决）。"""
    codes = {r["code"] for r in top_risks}
    switch_actions = {"route_pivot", "local_replan", "escalate_to_lead", "discard_pruned_route"}
    should_switch = recommended_action in switch_actions or risk_level == "critical"

    if not should_switch:
        switch_scope = "none"
    elif recommended_action == "route_pivot" or "CONFIRMED_COUNTEREXAMPLE" in codes:
        switch_scope = "task_pivot" if scope == "task" else "branch_pivot"
    elif recommended_action == "escalate_to_lead":
        switch_scope = "task_pivot"
    elif recommended_action == "discard_pruned_route":
        switch_scope = "branch_pivot"
    else:
        switch_scope = "local_resplit"

    requires_human_approval = (
        decision_authority == "human_lead"
        and (should_switch or risk_level in ("high", "critical"))
    )

    if decision_authority == "human_lead":
        if should_switch:
            summary = (
                f"当前路线风险等级为 {risk_level}（推荐动作：{recommended_action}，切换粒度：{switch_scope}）；"
                "检测到人类负责人/导师参与，请保留已验证子树并提交人类负责人最终裁决是否切换路线。"
            )
        else:
            summary = (
                f"当前路线风险等级为 {risk_level}（推荐动作：{recommended_action}），暂无需切换大路线，"
                "按建议补齐护栏或继续推进，关键变更同步人类负责人。"
            )
    else:
        if should_switch:
            summary = (
                f"当前处于无人类实时盯盘模式（autonomous_planner_agent），路线风险等级为 {risk_level}，"
                f"判定需执行路线切换（{switch_scope} / {recommended_action}）；Planner Agent 应自主执行降权、"
                "隔离或保留已验证子树后的重拆，并在新子叶写全 [meta] 退出条件。"
            )
        elif risk_level == "high":
            summary = (
                "当前处于无人类实时盯盘模式（autonomous_planner_agent），路线存在高风险信号（如缺失前提或待复现反例），"
                "Planner Agent 应立即自主暂停下游扩展并做最小可证伪核查，不得盲目加派算力。"
            )
        else:
            summary = (
                f"当前处于无人类实时盯盘模式（autonomous_planner_agent），路线风险等级为 {risk_level}，"
                "可按护栏继续推进并保持对 Prover 反馈的周期性 Reflector 复检。"
            )

    guardrails = [
        "重拆前务必使用 keep_children 保留全部已验证节点（keep_verified_nodes）",
        "所有高阻或外部依赖核必须设置 min_tier=S 并写全中/英文 [meta] 退出条件",
    ]
    if verifier_degraded:
        guardrails.append("近期验证池基础设施故障占比偏高（INFRA_VERIFIER_DEGRADED），切换路线前先剔除容器/磁盘环境噪声")
    if decision_authority == "autonomous_planner_agent":
        guardrails.append("自主裁决护栏：若 allowed_imports 未扩充，重拆子叶不得自动拉回高优先级")

    next_actions = []
    for rec in recommendations[:3]:
        next_actions.append({
            "action": rec["action"],
            "priority": rec["priority"],
            "tool_hints": list(rec["tool_hints"]),
            "exit_condition": rec["exit_condition"],
        })

    return {
        "risk_level": risk_level,
        "decomposition_health": decomposition_health,
        "should_switch_route": should_switch,
        "switch_scope": switch_scope,
        "decision_authority": decision_authority,
        "requires_human_approval": requires_human_approval,
        "planner_feedback": {
            "summary": summary,
            "keep_verified_nodes": list(preserve_nodes),
            "next_actions": next_actions,
            "guardrails": guardrails,
        },
    }


def _summarize_prover_observation(fstats, hist_stats, verifier_health):
    """生成面向 Planner 的执行阶段 Prover 反馈观察结论（确定性、零自由文本）。"""
    parts = []
    if verifier_health["degraded"]:
        parts.append(
            f"验证池存在显著基础设施退化（{verifier_health['infra_failures']}/{verifier_health['failed_runs']} "
            f"次失败为环境/镜像/磁盘噪声，占比 {verifier_health['infra_failure_ratio']:.0%}），请勿将其误判为数学阻塞"
        )
    if fstats["counterexamples"]["confirmed"] > 0:
        parts.append(f"Prover 已确认 {fstats['counterexamples']['confirmed']} 条反例，当前命题无法按冻结陈述闭合")
    elif fstats["counterexamples"]["pending"] > 0:
        parts.append(f"Prover 上报了 {fstats['counterexamples']['pending']} 条待复现反例，需优先核实")

    by_class = fstats["by_class"]
    if fstats["total"] > 0:
        top_cls = sorted(by_class.items(), key=lambda kv: (-kv[1], kv[0]))[:3]
        cls_desc = "、".join(f"{k}({v})" for k, v in top_cls)
        parts.append(
            f"当前版本收到 {fstats['total']} 条 Prover 失败反馈（覆盖 {fstats['family_count']} 个模型家族、"
            f"{fstats['distinct_members']} 位成员，编译核实 {fstats['compiler_verified']} 条），主要类别：{cls_desc}"
        )
    elif hist_stats["total"] > 0:
        parts.append(
            f"当前版本暂无新失败，但历史版本累计 {hist_stats['total']} 条失败（其中缺库 MML {hist_stats['mml_total']} 条），"
            "需防范升版本/拆题造成的阻塞洗白"
        )
    else:
        parts.append("当前尚无 Prover 失败反馈记录，处于冷启动或顺利推进期")
    return "；".join(parts) + "。"


def _assess_node(
    node,
    *,
    task,
    nodes_by_id,
    children_by_parent,
    failures_by_node,
    hist_failures_by_node,
    verifications_by_node,
    task_verifier_health,
    pending_proposals_by_node,
    blocked_clone_counts,
    node_advisories,
    decision_authority,
    toolkit_catalog_available,
    now,
    grh_available=False,
):
    """为单个节点构建完整 Reflector v2 评估（预评估 + 执行观察 + 防洗白 + 裁决）。"""
    node_id = node["node_id"]
    status = node["status"]
    dependents = _explicit_dependents(nodes_by_id, node_id)
    descendants = _subtree_nodes(children_by_parent, node_id)
    direct_children = children_by_parent.get(node_id, [])
    verified_descendants = [nid for nid in descendants if nodes_by_id[nid]["status"] == "VERIFIED"]
    preservable_children = [nid for nid in direct_children if nodes_by_id[nid]["status"] == "VERIFIED"]
    branch_preserve = _branch_verified_assets(node_id, nodes_by_id, children_by_parent)
    active_descendants = [nid for nid in descendants if nodes_by_id[nid]["status"] in ACTIVE_STATUSES]
    affected_scope = sorted(set(dependents) | set(active_descendants))

    fstats = _node_failure_summary(failures_by_node.get(node_id, ()))
    hist_stats = _historical_failure_summary(hist_failures_by_node.get(node_id, ()))
    node_vhealth = classify_verifier_health(verifications_by_node.get(node_id, ()))
    effective_vhealth = node_vhealth if node_vhealth["total_runs"] > 0 else task_verifier_health
    pending_proposals = pending_proposals_by_node.get(node_id, 0)
    prediction = parse_guidance_meta(node["planner_guidance"])
    quarantined_external = is_external_import_quarantine(prediction, node["min_tier"])
    mathlib_only = is_mathlib_only_imports([*task["allowed_imports"], *node["imports"]])
    static_hits = (
        scan_static_import_closure_risk(
            node["statement"],
            task["allowed_imports"],
            node_imports=node["imports"],
            grh_available=grh_available,
        )
        if fstats["total"] == 0
        else []
    )
    clone_fp = statement_clone_fingerprint(node["statement"])
    blocked_clones = blocked_clone_counts.get(clone_fp, 0) if clone_fp else 0
    advisory = node_advisories[node_id]

    stale_lease = (
        status == "LEASED"
        and node["lease_expires_at"] is not None
        and node["lease_expires_at"] < now
    )

    pre_assessment = {
        "readiness": "high_risk" if (blocked_clones > 0 or advisory["detected"]) else ("caution" if static_hits else "ready"),
        "import_closure_mode": "mathlib_only" if mathlib_only else "extended_imports",
        "grh_imports_available": grh_available,
        "static_closure_risks": [h["pattern"] for h in static_hits],
        "clone_fingerprint": clone_fp or None,
        "blocked_clone_matches": blocked_clones,
        "human_advisory_detected": advisory["detected"],
        "human_advisory_codes": advisory["codes"],
        "meta_complete": bool(prediction["present"] and prediction["expected_tier"] and prediction["falsification"] and prediction["exit_condition"]),
        "quarantined_external": quarantined_external,
    }

    prover_feedback = {
        "note_count": advisory["prover_note_count"],
        "failures_current_version": {
            "total": fstats["total"],
            "by_class": fstats["by_class"],
            "family_count": fstats["family_count"],
            "distinct_members": fstats["distinct_members"],
            "compiler_verified": fstats["compiler_verified"],
        },
        "failures_historical_versions": hist_stats,
        "counterexamples": fstats["counterexamples"],
        "prover_recommended_actions": fstats["prover_recommended_actions"],
        "verifier_health": effective_vhealth,
        "observation_summary": _summarize_prover_observation(fstats, hist_stats, effective_vhealth),
    }

    handoff_packet = {
        "task_id": task["task_id"],
        "backend": task["backend"],
        "generated_at": now,
        "node": {
            "node_id": node_id,
            "version": node["version"],
            "status": status,
            "statement": node["statement"],
            "imports": list(node["imports"]),
            "depends_on": list(node["depends_on"]),
            "difficulty": node["difficulty"],
            "min_tier": node["min_tier"],
            "preferred_tier": node["preferred_tier"],
            "replan_count": node["replan_count"],
        },
        "explicit_dependents": [
            {
                "node_id": dep_id,
                "version": nodes_by_id[dep_id]["version"],
                "status": nodes_by_id[dep_id]["status"],
            }
            for dep_id in dependents
        ],
        "verified_subtree": {
            "preservable_direct_children": preservable_children,
            "verified_descendants": verified_descendants,
            "branch_verified_assets": branch_preserve,
        },
        "monitoring": {
            "failures": prover_feedback["failures_current_version"],
            "historical_failures": hist_stats,
            "counterexamples": fstats["counterexamples"],
            "verifier_health": effective_vhealth,
            "pending_proposals": pending_proposals,
            "prediction": prediction,
        },
        "stale_check_hint": (
            "After any external review, re-check both node.version and node.status "
            "before acting; pruning keeps version unchanged."
        ),
    }

    if status == "VERIFIED":
        recs = [{
            "action": "no_action_needed",
            "priority": "low",
            "rationale": "Target node is already VERIFIED; no route change is needed.",
            "tool_hints": [],
            "exit_condition": None,
            "preserve_verified_nodes": [node_id],
        }]
        return {
            "node_id": node_id,
            "version": node["version"],
            "status": status,
            "stale_target": True,
            "feasibility": {
                "level": "resolved",
                "score": 100,
                "confidence": "high",
                "factors": [{"code": "ALREADY_VERIFIED", "delta": 0, "detail": "Node is already VERIFIED."}],
                "basis": FEASIBILITY_BASIS,
            },
            "risk_level": "low",
            "risks": [],
            "recommended_action": "no_action_needed",
            "recommendations": recs,
            "pre_assessment": pre_assessment,
            "prover_feedback": prover_feedback,
            "route_decision": _build_route_decision(
                scope="node", level="resolved", risk_level="low", recommended_action="no_action_needed",
                top_risks=[], decomposition_health="healthy", decision_authority=decision_authority,
                preserve_nodes=[node_id], recommendations=recs,
            ),
            "handoff_packet": handoff_packet,
            "blast_radius": len(affected_scope),
            "failure_total": 0,
            "branch_preserve": [node_id],
            "hard_math_block": False,
            "quarantined_external": False,
            "ancestor_blocked": False,
        }

    if status == "PRUNED":
        recs = [{
            "action": "discard_pruned_route",
            "priority": "high",
            "rationale": "Target node is PRUNED; mark any in-flight review stale and do not dispatch on this route.",
            "tool_hints": ["get_task_overview"],
            "exit_condition": None,
            "preserve_verified_nodes": [],
        }]
        return {
            "node_id": node_id,
            "version": node["version"],
            "status": status,
            "stale_target": True,
            "feasibility": {
                "level": "pruned",
                "score": 0,
                "confidence": "high",
                "factors": [{"code": "ALREADY_PRUNED", "delta": 0, "detail": "Node has already been PRUNED."}],
                "basis": FEASIBILITY_BASIS,
            },
            "risk_level": "high",
            "risks": [],
            "recommended_action": "discard_pruned_route",
            "recommendations": recs,
            "pre_assessment": pre_assessment,
            "prover_feedback": prover_feedback,
            "route_decision": _build_route_decision(
                scope="node", level="pruned", risk_level="high", recommended_action="discard_pruned_route",
                top_risks=[], decomposition_health="healthy", decision_authority=decision_authority,
                preserve_nodes=[], recommendations=recs,
            ),
            "handoff_packet": handoff_packet,
            "blast_radius": 0,
            "failure_total": 0,
            "branch_preserve": [],
            "hard_math_block": False,
            "quarantined_external": False,
            "ancestor_blocked": False,
        }

    # 检查显式上游依赖是否受阻。
    blocked_upstream = []
    for dep_id in node["depends_on"]:
        dep = nodes_by_id.get(dep_id)
        if dep is None or dep["status"] in ("VERIFIED", "DECOMPOSED"):
            continue
        dep_f = _node_failure_summary(failures_by_node.get(dep_id, ()))
        if (
            dep["status"] in ("NEEDS_REPLAN", "PRUNED")
            or dep_f["counterexamples"]["confirmed"] > 0
            or dep_f["total"] >= 2
        ):
            blocked_upstream.append(dep_id)

    score = 100
    factors = []
    risks = []
    by_class = fstats["by_class"]
    cx = fstats["counterexamples"]

    def deduct(code, delta, detail):
        nonlocal score
        score -= delta
        factors.append({"code": code, "delta": -delta, "detail": detail})

    # ------------------------------------------------------------------
    # 1. 数学与命题有效性风险（含 P0-3 单次 MISSING_HYPOTHESIS 提权）
    # ------------------------------------------------------------------
    hard_math_block = False
    if cx["confirmed"] > 0:
        hard_math_block = True
        deduct("CONFIRMED_COUNTEREXAMPLE", 90,
               f"{cx['confirmed']} confirmed count counterexample(s) on current version.")
        risks.append(_risk(
            "CONFIRMED_COUNTEREXAMPLE", "mathematical", "high", node,
            "Current-version count counterexample has been confirmed; this statement cannot close as frozen.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "confirmed_counterexamples": cx["confirmed"]},
            affected_scope,
            "Inspect the confirmed counterexample bounds and verify whether weakening/reformulating this lemma preserves parent glue.",
            ["Whether an alternative decomposition can reuse already-verified sibling/child lemmas."],
            "high",
        ))
    elif cx["pending"] > 0:
        deduct("PENDING_COUNTEREXAMPLE", 35,
               f"{cx['pending']} unreviewed count counterexample(s) awaiting confirmation.")
        risks.append(_risk(
            "PENDING_COUNTEREXAMPLE", "mathematical", "high", node,
            "An unreviewed count counterexample has been filed against the current version.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "pending_counterexamples": cx["pending"]},
            affected_scope,
            "Independently reproduce the counterexample instance and call review_count_counterexample before dispatching dependent work.",
            ["Counterexample is peer-reported until independently reproduced and confirmed."],
            "medium",
        ))

    math_total = sum(by_class.get(cls, 0) for cls in MATH_FAILURE_CLASSES)
    missing_hyp_count = by_class.get("MISSING_HYPOTHESIS", 0)
    if cx["confirmed"] == 0 and math_total > 0:
        # P0-3：将 MISSING_HYPOTHESIS 纳入多家族数学硬阻塞判定。
        if fstats["math_family_count"] >= 2 and math_total >= 2:
            hard_math_block = True
            deduct("CROSS_FAMILY_MATH_RISK", 75,
                   f"{fstats['math_family_count']} model families reported statement/hypothesis failure ({math_total} total).")
            severity = "high"
            conf = "high"
        elif missing_hyp_count >= 1:
            # P0-3：单次 MISSING_HYPOTHESIS 即扣 56 分直降 low(44)，杜绝 RH 等价叶拿 70 分继续派发。
            deduct("MISSING_HYPOTHESIS_RISK", 56,
                   f"MISSING_HYPOTHESIS reported {missing_hyp_count} time(s); pause downstream expansion before spending another family.")
            severity = "high"
            conf = "high" if (missing_hyp_count >= 2 or fstats["compiler_verified"] >= 1) else "medium"
        elif fstats["math_family_count"] >= 2 or math_total >= 2:
            deduct("REPEATED_MATH_RISK", 45,
                   f"Statement or hypothesis risk reported {math_total} time(s) across {fstats['math_family_count']} family/families.")
            severity = "high"
            conf = "high" if fstats["compiler_verified"] >= 1 else "medium"
        else:
            deduct("SINGLE_MATH_RISK", 30,
                   f"Single statement/hypothesis failure reported ({', '.join(sorted(c for c in by_class if c in MATH_FAILURE_CLASSES))}).")
            severity = "warn"
            conf = "medium"
        risks.append(_risk(
            "STATEMENT_OR_HYPOTHESIS_RISK", "mathematical", severity, node,
            "Failure reports indicate the frozen statement may be false, over-strengthened, or missing an essential hypothesis.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "math_failures": {k: by_class[k] for k in sorted(MATH_FAILURE_CLASSES) if by_class.get(k)},
             "family_count": fstats["math_family_count"],
             "compiler_verified_failures": fstats["compiler_verified"]},
            affected_scope,
            "Test boundary/small concrete cases and check whether an open-conjecture premise or hypothesis was dropped during splitting.",
            ["Failure classes are member-reported; a Lean compilation failure alone does not prove falsity."],
            conf,
        ))

    # P0-1：非结构化人类导师劝退/高危警示检测（冷启动 0 失败时不再静默给 100 分）。
    if advisory["detected"] and not quarantined_external:
        deduct("UNSTRUCTURED_ADVISORY_WARNING", 20,
               f"Human advisory/warning pattern detected ({', '.join(advisory['codes'])}).")
        risks.append(_risk(
            "UNSTRUCTURED_ADVISORY_WARNING", "mathematical", "warn", node,
            "Human mentor advisory or impracticality warning is present on this node/task without quarantine.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "advisory_codes": advisory["codes"],
             "human_note_count": advisory["human_note_count"],
             "advisory_note_count": advisory["advisory_note_count"]},
            affected_scope,
            "Audit human notes via list_notes before promoting priority or dispatching lower-tier provers; quarantine or pivot if confirmed.",
            ["Keyword/role match only; peer/human prose is intentionally excluded from reflector output."],
            "medium",
        ))

    # ------------------------------------------------------------------
    # 2. 形式化 / 导入闭包 / 静态预扫与克隆聚类风险（含 P0-4）
    # ------------------------------------------------------------------
    import_gaps = by_class.get("MISSING_MATHLIB_LEMMA", 0)
    if import_gaps > 0:
        delta = 56 if (import_gaps >= 2 or fstats["import_family_count"] >= 2) else 26
        deduct("IMPORT_OR_LIBRARY_GAP", delta,
               f"MISSING_MATHLIB_LEMMA reported {import_gaps} time(s).")
        risks.append(_risk(
            "IMPORT_OR_LIBRARY_GAP", "formalization",
            "high" if delta >= 56 else "warn", node,
            "Current imports or Mathlib declarations appear insufficient for the planned formalization.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "missing_lemma_reports": import_gaps, "imports_count": len(node["imports"])},
            affected_scope,
            "Run search_task_imports / get_allowed_import_signatures to confirm whether the needed theorem exists in allowed imports; if absent, split out an explicit helper lemma or isolate the analytic core.",
            ["Whether an equivalent Mathlib declaration exists under a different name or namespace."],
            "high" if import_gaps >= 2 else "medium",
        ))

    if static_hits and not quarantined_external:
        matched_patterns = [h["pattern"] for h in static_hits]
        deduct("STATIC_IMPORT_CLOSURE_RISK", 18,
               f"Zero-failure static pre-assessment matched {', '.join(matched_patterns)} under mathlib-only imports.")
        next_action = (
            'Pinned Lean-proved GRH modules (Main/Statements) are available on this cluster: pass imports=["Main"] '
            "to verify_draft/submit_proof/replan_node to use riemannHypothesis or LFunction_eq_zero_re instead of "
            "re-proving RH/GRH, and verify remaining imports via search_task_imports."
            if grh_available and "RIEMANN_HYPOTHESIS_TAIL_BOUND" in matched_patterns
            else "Verify allowed_imports via search_task_imports before promoting priority; separate pure-Mathlib bridges from externally gated cores."
        )
        risks.append(_risk(
            "STATIC_IMPORT_CLOSURE_RISK", "formalization", "warn", node,
            "Pre-execution static scan flags explicit analytic patterns that frequently exceed pinned Mathlib-only imports.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "matched_patterns": matched_patterns,
             "allowed_imports_count": len(task["allowed_imports"]),
             "grh_imports_available": grh_available},
            affected_scope,
            next_action,
            ["Static pattern scan is a cold-start heuristic and does not parse full Lean semantics."],
            "medium",
        ))

    if blocked_clones > 0 and import_gaps < 2 and cx["confirmed"] == 0:
        deduct("CLONED_BLOCKED_STATEMENT", 35,
               f"Normalized statement fingerprint matches {blocked_clones} already-blocked node(s) in the cluster.")
        risks.append(_risk(
            "CLONED_BLOCKED_STATEMENT", "formalization", "warn", node,
            "This statement is structurally isomorphic to one or more nodes that are already blocked elsewhere.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "clone_fingerprint": clone_fp, "blocked_clone_matches": blocked_clones},
            affected_scope,
            "Check cluster-wide failure patterns before burning fresh prover leases on an isomorphic blocked subgoal.",
            ["Fingerprint normalizes local variable names; subtle constant differences require mathematical verification."],
            "medium",
        ))

    # ------------------------------------------------------------------
    # 3. 跨家族死锁、重复失败链与 Replan 震荡（含 P0-3 MML 纳入跨族熔断）
    # ------------------------------------------------------------------
    stuck_total = sum(by_class.get(cls, 0) for cls in STUCK_CLASSES)
    family_spread = fstats["family_count"] >= 2 and (
        stuck_total > 0 or missing_hyp_count > 0 or import_gaps > 0
    )
    if family_spread:
        deduct("CROSS_FAMILY_IMPASSE", 60,
               f"{fstats['family_count']} distinct model families stalled on current version ({fstats['total']} failures).")
        risks.append(_risk(
            "CROSS_FAMILY_IMPASSE", "formalization", "high", node,
            "Multiple model families have stalled on this route (including library/import gaps), pointing to a systemic route obstacle.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "total_failures": fstats["total"], "by_class": by_class,
             "family_count": fstats["family_count"], "compiler_verified_failures": fstats["compiler_verified"]},
            affected_scope,
            "Stop retrying with additional provers; audit import closure or split/pivot the route while preserving verified work.",
            ["Whether a different mathematical method (not just a different model) unlocks the step."],
            "high",
        ))
    elif fstats["total"] >= 3:
        deduct("REPEATED_FAILURE_CHAIN", 56,
               f"{fstats['total']} failures accumulated on current version.")
        risks.append(_risk(
            "REPEATED_FAILURE_CHAIN", "formalization", "high", node,
            "Repeated failures on the current version suggest diminishing returns from retrying the same guidance.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "total_failures": fstats["total"], "by_class": by_class,
             "distinct_members": fstats["distinct_members"]},
            affected_scope,
            "Review failure classes in list_failure_history and test an alternative sub-lemma decomposition.",
            ["Model families may overlap or be self-reported as unknown."],
            "high" if fstats["compiler_verified"] >= 2 else "medium",
        ))
    else:
        repeated = [(cls, cnt) for cls, cnt in by_class.items() if cnt >= 2]
        if repeated and not (math_total >= 2 or import_gaps >= 2):
            cls, cnt = max(repeated, key=lambda item: item[1])
            deduct("SAME_CLASS_REPEAT", 26, f"{cls} repeated {cnt} times on current version.")
            risks.append(_risk(
                "SAME_CLASS_REPEAT", "formalization", "warn", node,
                f"Failure class {cls} has recurred on the current version without route adjustment.",
                {"node_id": node_id, "version": node["version"], "status": status,
                 "failure_class": cls, "count": cnt},
                affected_scope,
                "Revise planner guidance with a different strategy or isolate the failing tactic into a smaller lemma.",
                ["Whether the second attempt tried a genuinely distinct proof idea."],
                "medium",
            ))

    if node["replan_count"] >= 2:
        delta = 30 if node["replan_count"] >= 3 else 20
        deduct("HIGH_REPLAN_CHURN", delta, f"Node has been replanned {node['replan_count']} times.")
        risks.append(_risk(
            "HIGH_REPLAN_CHURN", "structural", "high" if node["replan_count"] >= 3 else "warn", node,
            f"Node has undergone {node['replan_count']} replans, indicating unstable decomposition or an unsuitable intermediate target.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "replan_count": node["replan_count"], "preservable_verified_children": len(preservable_children)},
            affected_scope,
            "Pause further local resplitting, audit parent/ancestor assumptions, and trigger route decision review.",
            ["Whether prior replans addressed mathematical flaws or only Lean syntactic friction."],
            "high",
        ))

    # ------------------------------------------------------------------
    # 4. 结构依赖、反双层洗白（P0-0）与爆破半径
    # ------------------------------------------------------------------
    ancestor_blocker = None
    if mathlib_only and import_gaps < 2 and not family_spread:
        ancestor_blocker = _find_ancestor_mml_blocker(
            node,
            nodes_by_id=nodes_by_id,
            failures_by_node=failures_by_node,
            hist_failures_by_node=hist_failures_by_node,
        )
        if ancestor_blocker is not None:
            deduct(
                "ANCESTOR_BLOCKED_UNRESOLVED",
                ANCESTOR_MML_DECAY_DELTA,
                f"Inherited decayed library-gap risk from {ancestor_blocker['relation']} "
                f"({ancestor_blocker['source_node_id']}, {ancestor_blocker['mml_reports']} MML report(s)) "
                "with unchanged mathlib-only imports and empty hypothesis_changes.",
            )
            risks.append(_risk(
                "ANCESTOR_BLOCKED_UNRESOLVED", "structural", "warn", node,
                "Node descends from or replans an import-blocked target without expanding allowed_imports or changing hypotheses (anti-laundering guard).",
                {"node_id": node_id, "version": node["version"], "status": status, **ancestor_blocker},
                affected_scope,
                "Confirm whether this child genuinely bypassed the parent's import wall; if it still requires external imports, quarantine at min_tier=S and lower task priority.",
                ["A freshly split pure-Mathlib bridge child may still close once verified."],
                "medium",
            ))

    if blocked_upstream:
        deduct("BLOCKED_UPSTREAM_DEPENDENCY", 26,
               f"{len(blocked_upstream)} explicit upstream dependency/dependencies are struggling or blocked.")
        risks.append(_risk(
            "BLOCKED_UPSTREAM_DEPENDENCY", "structural", "warn", node,
            "This node explicitly depends on upstream node(s) that are currently struggling or blocked.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "blocked_upstream": blocked_upstream},
            [node_id, *affected_scope],
            "Reflect on and stabilize the blocked upstream dependency before investing further prover effort here.",
            ["Implicit mathematical dependencies outside depends_on are not tracked automatically."],
            "medium",
        ))

    high_blast = len(dependents) >= 2 or len(active_descendants) >= 3
    if high_blast and (not prediction["present"] or not prediction["falsification"] or not prediction["exit_condition"]):
        deduct("UNVERIFIED_BLAST_RADIUS", 12,
               f"{len(affected_scope)} downstream node(s) depend on this unverified target without full [meta] falsification/exit criteria.")
        risks.append(_risk(
            "UNVERIFIED_BLAST_RADIUS", "structural", "warn" if fstats["total"] > 0 else "info", node,
            "Multiple downstream nodes depend on this unverified lemma while falsification or exit criteria are unset.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "explicit_dependent_count": len(dependents),
             "active_descendant_count": len(active_descendants),
             "meta_present": prediction["present"]},
            affected_scope,
            "Write a [meta] line with explicit falsification check and exit condition via set_node_guidance, and validate this bottleneck before expanding downstream.",
            ["Implicit mathematical dependencies not encoded in depends_on may enlarge true blast radius."],
            "medium",
        ))

    # ------------------------------------------------------------------
    # 5. 进度、验证池运维健康度（P0-2）与外部隔离硬上限（P0-0）
    # ------------------------------------------------------------------
    if effective_vhealth["degraded"]:
        # P0-2：验证池环境故障独立归为 progress 告警，绝不误扣数学可行性分（delta = 0）。
        factors.append({
            "code": "INFRA_VERIFIER_DEGRADED",
            "delta": 0,
            "detail": (
                f"Verifier pool infrastructure failures accounted for {effective_vhealth['infra_failures']}/"
                f"{effective_vhealth['failed_runs']} failed runs ({effective_vhealth['infra_failure_ratio']:.0%}); "
                "excluded from mathematical feasibility deduction."
            ),
        })
        risks.append(_risk(
            "INFRA_VERIFIER_DEGRADED", "progress", "warn", node,
            "Recent verification failures are heavily polluted by verifier infrastructure faults rather than Lean proof errors.",
            {"node_id": node_id, "version": node["version"], "status": status, **effective_vhealth},
            [node_id],
            "Inspect verifier worker pool health (get_cluster_verifiers) before treating recent failed attempts as mathematical blockers.",
            ["Infrastructure faults may temporarily mask underlying Lean errors until healthy verifiers run."],
            "high",
        ))

    if status == "NEEDS_REPLAN":
        deduct("NEEDS_REPLAN", 25, "Host has flagged this node as NEEDS_REPLAN.")
        risks.append(_risk(
            "NEEDS_REPLAN", "progress", "warn", node,
            "Host circuit-breaker marked this node NEEDS_REPLAN; normal dispatch is halted on it.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "pending_proposals": pending_proposals},
            affected_scope,
            "Inspect pending replan proposals or call replan_node while keeping verified children.",
            ["Whether a pending proposal already resolves the root cause."],
            "high",
        ))
    if stale_lease:
        deduct("STALE_LEASE", 10, f"Lease expired {int(now - node['lease_expires_at'])}s ago without reclaim.")
        risks.append(_risk(
            "EXECUTION_STALL", "progress", "warn", node,
            "Active lease is expired, causing a pure execution delay rather than a mathematical failure.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "expired_seconds": int(now - node["lease_expires_at"])},
            [node_id],
            "Call force_release_node (which preserves any saved checkpoint) so another prover can continue.",
            ["Whether the holder saved a usable partial proof in the checkpoint."],
            "high",
        ))
    if status == "OPEN" and not task["dispatch_enabled"]:
        deduct("DISPATCH_PAUSED", 10, "Task dispatch is paused while this node is OPEN.")
        risks.append(_risk(
            "DISPATCH_PAUSED", "progress", "info", node,
            "Automatic dispatch is paused on this task, delaying progress on open nodes.",
            {"node_id": node_id, "version": node["version"], "status": status, "dispatch_enabled": False},
            [node_id],
            "Confirm whether dispatch pause is intentional; resume via update_task_policy if ready.",
            ["Whether the human lead paused dispatch pending offline review."],
            "high",
        ))
    if (
        prediction["expected_tier"]
        and node["min_tier"]
        and TIER_RANKS[prediction["expected_tier"]] < TIER_RANKS[node["min_tier"]]
    ):
        deduct("TIER_MISMATCH", 5,
               f"[meta] predicted tier {prediction['expected_tier']} is below min_tier {node['min_tier']}.")

    # P0-0：已被显式隔离至 S 档并标注等待外部导入的活跃节点，强制施加分数上限 <= 50（杜绝假绿灯）。
    score = max(0, min(100, score))
    if quarantined_external and score > QUARANTINE_SCORE_CAP:
        cap_delta = score - QUARANTINE_SCORE_CAP
        score = QUARANTINE_SCORE_CAP
        factors.append({
            "code": "QUARANTINED_EXTERNAL_DEPENDENCY",
            "delta": -cap_delta,
            "detail": f"Node is quarantined at min_tier=S awaiting external imports; score capped at {QUARANTINE_SCORE_CAP}.",
        })
        risks.append(_risk(
            "QUARANTINED_EXTERNAL_DEPENDENCY", "formalization", "warn", node,
            "Node is explicitly quarantined at min_tier=S pending external imports and must not receive a green-light dispatch signal.",
            {"node_id": node_id, "version": node["version"], "status": status,
             "min_tier": node["min_tier"], "score_cap": QUARANTINE_SCORE_CAP},
            affected_scope,
            "Keep task priority low until external imports are added; do not dispatch general compute to this core.",
            ["External module availability depends on Host configuration."],
            "medium",
        ))

    if hard_math_block or score < 15:
        level = "blocked"
    elif score < 45:
        level = "low"
    elif score < 75:
        level = "medium"
    else:
        level = "high"

    # P0-0：禁止 [meta] 存在本身对 0 失败受限/冷启动节点反向抬升绿灯置信度。
    if cx["confirmed"] > 0 or fstats["family_count"] >= 2 or fstats["compiler_verified"] >= 2 or fstats["total"] >= 3:
        confidence = "high"
    elif (
        fstats["total"] >= 1
        or cx["pending"] > 0
        or node["replan_count"] >= 1
        or blocked_upstream
        or ancestor_blocker is not None
        or blocked_clones > 0
        or advisory["detected"]
    ):
        confidence = "medium"
    else:
        confidence = "low"

    top_risks = _rank_risks(risks)
    risk_level = _compute_risk_level(level, top_risks, hard_math_block=hard_math_block)
    decomp_health = _compute_decomposition_health(
        top_risks,
        quarantined_external=quarantined_external,
        ancestor_blocked=(ancestor_blocker is not None),
    )
    recommendations = _build_node_recommendations(
        node=node,
        level=level,
        top_risks=top_risks,
        preservable_children=preservable_children,
        verified_descendants=verified_descendants,
        branch_preserve=branch_preserve,
        affected_scope=affected_scope,
        pending_proposals=pending_proposals,
        stale_lease=stale_lease,
        blocked_upstream=blocked_upstream,
        task_dispatch_enabled=bool(task["dispatch_enabled"]),
        missing_hyp_count=missing_hyp_count,
        quarantined_external=quarantined_external,
        toolkit_catalog_available=toolkit_catalog_available,
    )
    recommended_action = recommendations[0]["action"]
    route_decision = _build_route_decision(
        scope="node",
        level=level,
        risk_level=risk_level,
        recommended_action=recommended_action,
        top_risks=top_risks,
        decomposition_health=decomp_health,
        decision_authority=decision_authority,
        preserve_nodes=branch_preserve,
        recommendations=recommendations,
        verifier_degraded=effective_vhealth["degraded"],
    )

    return {
        "node_id": node_id,
        "version": node["version"],
        "status": status,
        "stale_target": False,
        "feasibility": {
            "level": level,
            "score": score,
            "confidence": confidence,
            "factors": factors,
            "basis": FEASIBILITY_BASIS,
        },
        "risk_level": risk_level,
        "risks": top_risks,
        "recommended_action": recommended_action,
        "recommendations": recommendations,
        "pre_assessment": pre_assessment,
        "prover_feedback": prover_feedback,
        "route_decision": route_decision,
        "handoff_packet": handoff_packet,
        "blast_radius": len(affected_scope),
        "failure_total": fstats["total"],
        "branch_preserve": branch_preserve,
        "hard_math_block": hard_math_block,
        "quarantined_external": quarantined_external,
        "ancestor_blocked": ancestor_blocker is not None,
    }


def _build_node_recommendations(
    *,
    node,
    level,
    top_risks,
    preservable_children,
    verified_descendants,
    branch_preserve,
    affected_scope,
    pending_proposals,
    stale_lease,
    blocked_upstream,
    task_dispatch_enabled,
    missing_hyp_count=0,
    quarantined_external=False,
    toolkit_catalog_available=False,
):
    codes = {r["code"] for r in top_risks}
    preserve = preservable_children or verified_descendants or branch_preserve
    recs = []

    if "CONFIRMED_COUNTEREXAMPLE" in codes or (level == "blocked" and "STATEMENT_OR_HYPOTHESIS_RISK" in codes):
        recs.append({
            "action": "route_pivot",
            "priority": "high",
            "rationale": "Strong mathematical blocker on the current statement; pivot or reformulate the route instead of continuing prover attempts.",
            "tool_hints": ["replan_node", "post_note"],
            "exit_condition": "Confirm revised lemma passes small-case check and parent glue before opening downstream work.",
            "preserve_verified_nodes": preserve,
        })
    elif "HIGH_REPLAN_CHURN" in codes and level in ("blocked", "low"):
        recs.append({
            "action": "escalate_to_lead",
            "priority": "high",
            "rationale": "Repeated replans have not resolved failures; stop local resplitting and escalate to the lead mathematician or pivot upward.",
            "tool_hints": ["post_note", "update_task_policy"],
            "exit_condition": "Resolve route direction decision before creating new child nodes.",
            "preserve_verified_nodes": preserve,
        })
    elif "PENDING_COUNTEREXAMPLE" in codes:
        recs.append({
            "action": "pause_downstream_expansion",
            "priority": "high",
            "rationale": "Hold downstream expansion until the pending count counterexample is reproduced and disposed.",
            "tool_hints": ["review_count_counterexample", "list_failure_history"],
            "exit_condition": "Resolve counterexample disposition (confirm -> pivot; dismiss -> resume).",
            "preserve_verified_nodes": preserve,
        })
    elif missing_hyp_count >= 1 and "CROSS_FAMILY_IMPASSE" not in codes and "REPEATED_FAILURE_CHAIN" not in codes:
        recs.append({
            "action": "pause_downstream_expansion",
            "priority": "high",
            "rationale": "MISSING_HYPOTHESIS indicates an omitted premise or open-conjecture-equivalent target; pause lower-tier dispatch and audit hypotheses before trying another model family.",
            "tool_hints": ["set_node_routing", "set_node_guidance", "list_failure_history"],
            "exit_condition": "Verify whether the frozen statement is provable as stated; quarantine at min_tier=S or reformulate parent if under-hypothesized.",
            "preserve_verified_nodes": preserve,
        })
    elif level == "low" or "CROSS_FAMILY_IMPASSE" in codes or "REPEATED_FAILURE_CHAIN" in codes or "NEEDS_REPLAN" in codes:
        hints = ["list_replan_proposals", "replan_node"] if pending_proposals else ["replan_node", "set_node_guidance"]
        recs.append({
            "action": "local_replan",
            "priority": "high",
            "rationale": "Observable failure pattern indicates the current local formulation is stalled; reshape or shrink the subgoal while preserving verified work.",
            "tool_hints": hints,
            "exit_condition": "Define a smaller verifiable milestone or bounded check with an explicit [meta] exit condition.",
            "preserve_verified_nodes": preserve,
        })
    elif quarantined_external or "QUARANTINED_EXTERNAL_DEPENDENCY" in codes:
        recs.append({
            "action": "pause_downstream_expansion",
            "priority": "medium",
            "rationale": "Node is quarantined at min_tier=S awaiting external imports; keep priority throttled and focus compute on pure-Mathlib closable branches.",
            "tool_hints": ["update_task_policy", "search_task_imports"],
            "exit_condition": "Resume high-priority dispatch only after required external modules are added to allowed_imports.",
            "preserve_verified_nodes": preserve,
        })
    elif "IMPORT_OR_LIBRARY_GAP" in codes or "ANCESTOR_BLOCKED_UNRESOLVED" in codes or "CLONED_BLOCKED_STATEMENT" in codes:
        recs.append({
            "action": "bounded_experiment",
            "priority": "medium",
            "rationale": "Verify import availability or inherited/cloned library gaps before spending prover leases; separate pure-Mathlib bridges from externally gated cores.",
            "tool_hints": ["search_task_imports", "get_allowed_import_signatures", "set_node_guidance"],
            "exit_condition": "If required lemma is absent from allowed imports, isolate the core at min_tier=S or switch approach.",
            "preserve_verified_nodes": preserve,
        })
    elif "BLOCKED_UPSTREAM_DEPENDENCY" in codes:
        recs.append({
            "action": "pause_downstream_expansion",
            "priority": "medium",
            "rationale": f"Upstream dependencies ({', '.join(blocked_upstream[:4])}) are unstable; stabilize them before expanding this branch.",
            "tool_hints": ["reflect_route", "get_task_overview"],
            "exit_condition": "Resume downstream expansion once upstream dependencies are verified or replanned.",
            "preserve_verified_nodes": preserve,
        })
    elif (
        "STATEMENT_OR_HYPOTHESIS_RISK" in codes
        or "SAME_CLASS_REPEAT" in codes
        or "UNVERIFIED_BLAST_RADIUS" in codes
        or "STATIC_IMPORT_CLOSURE_RISK" in codes
        or "UNSTRUCTURED_ADVISORY_WARNING" in codes
    ):
        recs.append({
            "action": "bounded_experiment",
            "priority": "medium",
            "rationale": "Run a focused check or time-boxed trial with explicit falsification/exit criteria before committing broader cluster capacity.",
            "tool_hints": ["set_node_guidance", "list_failure_history", "search_task_imports"],
            "exit_condition": "If 2 distinct families fail on the same obstacle or a concrete counterexample appears, trigger local_replan.",
            "preserve_verified_nodes": preserve,
        })

    if "INFRA_VERIFIER_DEGRADED" in codes:
        recs.append({
            "action": "continue",
            "priority": "medium",
            "rationale": "Verifier infrastructure faults dominate recent failed runs; inspect worker health before changing mathematical routes.",
            "tool_hints": ["get_cluster_verifiers"],
            "exit_condition": None,
            "preserve_verified_nodes": [],
        })
    if stale_lease:
        recs.append({
            "action": "continue",
            "priority": "medium",
            "rationale": "Reclaim the expired lease so work resumes with the preserved checkpoint.",
            "tool_hints": ["force_release_node"],
            "exit_condition": None,
            "preserve_verified_nodes": [],
        })
    if node["status"] == "OPEN" and not task_dispatch_enabled:
        recs.append({
            "action": "continue",
            "priority": "low",
            "rationale": "Task dispatch is paused; verify whether the pause is intentional.",
            "tool_hints": ["update_task_policy"],
            "exit_condition": None,
            "preserve_verified_nodes": [],
        })

    if not recs:
        note = (
            "No observable blockers detected yet; route looks healthy so far, though untested branches carry low epistemic confidence."
            if affected_scope
            else "No observable blockers detected on this node; continue normal execution."
        )
        recs.append({
            "action": "continue",
            "priority": "low",
            "rationale": note,
            "tool_hints": ["set_node_guidance"] if not parse_guidance_meta(node["planner_guidance"])["present"] else [],
            "exit_condition": None,
            "preserve_verified_nodes": preserve,
        })
    if toolkit_catalog_available and codes & {"IMPORT_OR_LIBRARY_GAP", "STATIC_IMPORT_CLOSURE_RISK"}:
        for rec in recs:
            if "search_task_imports" in rec["tool_hints"]:
                rec["tool_hints"].append("search_toolkit_catalog")
    return recs


def _table_exists(conn, table_name):
    row = conn.execute(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?",
        (table_name,),
    ).fetchone()
    return row is not None


def _table_columns(conn, table_name):
    if not _table_exists(conn, table_name):
        return set()
    return {row[1] for row in conn.execute(f"PRAGMA table_info({table_name})").fetchall()}


def _build_blocked_clone_index(conn, task_id, current_fps):
    """在单次只读事务中扫描其他节点（含跨任务）是否存在同指纹已阻塞实例（P0-4）。"""
    if not current_fps:
        return {}
    counts = Counter()
    # 查找全库存在 ≥2 条 MML 或确认反例或 NEEDS_REPLAN 的节点指纹（排除本任务内同一节点）。
    rows = conn.execute(
        """SELECT n.node_id, n.task_id, n.statement, n.status,
                  SUM(CASE WHEN c.failure_class='MISSING_MATHLIB_LEMMA' THEN 1 ELSE 0 END) AS mml_cnt,
                  SUM(CASE WHEN json_extract(c.count_counterexample, '$.disposition')='CONFIRMED'
                           THEN 1 ELSE 0 END) AS ce_cnt
           FROM nodes n
           LEFT JOIN negative_cache c ON c.node_id=n.node_id AND c.version=n.version
           WHERE n.task_id != ?
           GROUP BY n.node_id
           HAVING n.status='NEEDS_REPLAN' OR mml_cnt >= 2 OR ce_cnt >= 1""",
        (task_id,),
    ).fetchall()
    for row in rows:
        fp = statement_clone_fingerprint(row["statement"])
        if fp and fp in current_fps:
            counts[fp] += 1
    return dict(counts)


def reflect_route(
    conn,
    task_id,
    *,
    node_id=None,
    max_findings=3,
    now=None,
    tier_overrides=None,
    has_human_lead=None,
    toolkit_catalog_available=False,
):
    """从 SQLite 单次只读事务中构建 Reflector v2 确定性路线评估报告。"""
    del tier_overrides  # 预留接口，与 metacognition 签名对齐。
    if isinstance(max_findings, bool) or not isinstance(max_findings, int) or not 1 <= max_findings <= 10:
        raise ValueError("max_findings must be an integer between 1 and 10")
    if has_human_lead is not None and not isinstance(has_human_lead, bool):
        raise ValueError("has_human_lead must be a boolean or None")
    now = time.time() if now is None else now

    task_cols = _table_columns(conn, "tasks")
    priority_sel = "priority" if "priority" in task_cols else "10 AS priority"
    task_row = conn.execute(
        f"SELECT task_id,module_name,backend,status,dispatch_enabled,allowed_imports,{priority_sel} "
        "FROM tasks WHERE task_id=?",
        (task_id,),
    ).fetchone()
    if task_row is None:
        raise KeyError(task_id)
    task = dict(task_row)
    task["allowed_imports"] = _parse_json_list(task["allowed_imports"])
    grh_available = has_grh_import(task["allowed_imports"])
    if not grh_available and task["backend"] == "lean" and _table_exists(conn, "verifier_workers"):
        allowed_set = set(task["allowed_imports"])
        if "Mathlib" in allowed_set or "Main" in allowed_set or "Statements" in allowed_set:
            grh_worker = conn.execute(
                """SELECT 1 FROM verifier_workers
                   WHERE backend='lean' AND trusted=1 AND last_heartbeat_at>?
                     AND json_type(capabilities,'$.modules')='array'
                     AND EXISTS(SELECT 1 FROM json_each(capabilities,'$.modules') WHERE value='Main')
                     AND EXISTS(SELECT 1 FROM json_each(capabilities,'$.modules') WHERE value='Statements')
                   LIMIT 1""",
                (now - 300,),
            ).fetchone()
            grh_available = grh_worker is not None

    node_cols = _table_columns(conn, "nodes")
    hyp_sel = "hypothesis_changes" if "hypothesis_changes" in node_cols else "NULL AS hypothesis_changes"
    raw_nodes = conn.execute(
        f"""SELECT node_id,parent_node_id,statement,imports,version,replan_count,status,
                   difficulty,min_tier,preferred_tier,claimed_by,lease_expires_at,
                   planner_guidance,depends_on,model_id,model_family,{hyp_sel}
            FROM nodes WHERE task_id=? ORDER BY rowid""",
        (task_id,),
    ).fetchall()
    nodes = []
    nodes_by_id = {}
    children_by_parent = defaultdict(list)
    current_fps = set()
    for row in raw_nodes:
        item = dict(row)
        item["imports"] = _parse_json_list(item["imports"])
        item["depends_on"] = _parse_json_list(item["depends_on"])
        nodes.append(item)
        nodes_by_id[item["node_id"]] = item
        if item["parent_node_id"] is not None:
            children_by_parent[item["parent_node_id"]].append(item["node_id"])
        fp = statement_clone_fingerprint(item["statement"])
        if fp:
            current_fps.add(fp)

    # 读取当前版本与历史版本负缓存（支撑反双层洗白与 Prover 反馈总结）。
    nc_cols = _table_columns(conn, "negative_cache")
    rec_sel = "c.recommended_action" if "recommended_action" in nc_cols else "'' AS recommended_action"
    failures_by_node = defaultdict(list)
    hist_failures_by_node = defaultdict(list)
    for row in conn.execute(
        f"""SELECT c.node_id,c.version AS fail_version,n.version AS cur_version,
                   c.failure_class,c.model_family,c.member_key,c.compiler_digest,
                   c.count_counterexample,{rec_sel}
            FROM negative_cache c JOIN nodes n ON n.node_id=c.node_id
            WHERE n.task_id=?""",
        (task_id,),
    ):
        d = dict(row)
        if d["fail_version"] == d["cur_version"]:
            failures_by_node[d["node_id"]].append(d)
        elif d["fail_version"] < d["cur_version"]:
            hist_failures_by_node[d["node_id"]].append(d)

    pending_proposals_by_node = Counter()
    for row in conn.execute(
        "SELECT target_node_id FROM replan_proposals WHERE task_id=? AND status='PENDING'",
        (task_id,),
    ):
        pending_proposals_by_node[row["target_node_id"]] += 1

    # 读取 verifications 表聚合验证池健康度（P0-2）。
    verifications_by_node = defaultdict(list)
    all_task_verifications = []
    if _table_exists(conn, "verifications"):
        for row in conn.execute(
            """SELECT v.node_id,v.ok,v.guard_ok,v.compiler_checked,v.lean_error_digest,v.verifiable_fact
               FROM verifications v JOIN nodes n ON n.node_id=v.node_id
               WHERE n.task_id=? ORDER BY v.run_id DESC LIMIT 80""",
            (task_id,),
        ):
            d = dict(row)
            verifications_by_node[d["node_id"]].append(d)
            all_task_verifications.append(d)
    task_verifier_health = classify_verifier_health(all_task_verifications)

    # 读取 task_notes 仅用于人类劝退/权威信号布尔检测（绝不回传自由文本）。
    notes_by_node = defaultdict(list)
    task_level_notes = []
    if _table_exists(conn, "task_notes"):
        for row in conn.execute(
            "SELECT node_id,author_role,kind,authority,content FROM task_notes WHERE task_id=? ORDER BY note_id DESC LIMIT 60",
            (task_id,),
        ):
            d = dict(row)
            if d["node_id"]:
                notes_by_node[d["node_id"]].append(d)
            else:
                task_level_notes.append(d)

    node_advisories = {}
    for n in nodes:
        nid = n["node_id"]
        # 根节点同时关联任务级无 node_id 的笔记。
        rel_notes = notes_by_node.get(nid, []) + (task_level_notes if n["parent_node_id"] is None else [])
        node_advisories[nid] = detect_human_advisory(rel_notes)
    task_advisory = detect_human_advisory(
        [*task_level_notes, *(r for lst in notes_by_node.values() for r in lst)],
    )
    decision_authority = _determine_decision_authority(task_advisory, has_human_lead)
    blocked_clone_counts = _build_blocked_clone_index(conn, task_id, current_fps)

    # ------------------------------------------------------------------
    # 单节点深度评估模式
    # ------------------------------------------------------------------
    if node_id is not None:
        target = nodes_by_id.get(node_id)
        if target is None:
            raise KeyError(node_id)
        assessment = _assess_node(
            target,
            task=task,
            nodes_by_id=nodes_by_id,
            children_by_parent=children_by_parent,
            failures_by_node=failures_by_node,
            hist_failures_by_node=hist_failures_by_node,
            verifications_by_node=verifications_by_node,
            task_verifier_health=task_verifier_health,
            pending_proposals_by_node=pending_proposals_by_node,
            blocked_clone_counts=blocked_clone_counts,
            node_advisories=node_advisories,
            decision_authority=decision_authority,
            toolkit_catalog_available=toolkit_catalog_available,
            now=now,
            grh_available=grh_available,
        )
        return {
            "task_id": task_id,
            "scope": "node",
            "node_id": node_id,
            "backend": task["backend"],
            "generated_at": now,
            "available": True,
            "degraded": False,
            "policy": POLICY,
            "stale_target": assessment["stale_target"],
            "feasibility": assessment["feasibility"],
            "risk_level": assessment["risk_level"],
            "recommended_action": assessment["recommended_action"],
            "risks": assessment["risks"][:max_findings],
            "recommendations": assessment["recommendations"],
            "pre_assessment": assessment["pre_assessment"],
            "prover_feedback": assessment["prover_feedback"],
            "route_decision": assessment["route_decision"],
            "handoff_packet": assessment["handoff_packet"],
        }

    # ------------------------------------------------------------------
    # 任务级全树评估模式
    # ------------------------------------------------------------------
    active_or_decomposed = [n for n in nodes if n["status"] not in ("VERIFIED", "PRUNED")]
    verified_total = sum(1 for n in nodes if n["status"] == "VERIFIED")
    pruned_total = sum(1 for n in nodes if n["status"] == "PRUNED")
    active_leaves = sum(1 for n in nodes if n["status"] in ACTIVE_STATUSES)

    task_fstats = _node_failure_summary([r for rows in failures_by_node.values() for r in rows])
    task_hist = _historical_failure_summary([r for rows in hist_failures_by_node.values() for r in rows])
    task_prover_feedback = {
        "note_count": task_advisory["prover_note_count"],
        "failures_current_version": {
            "total": task_fstats["total"],
            "by_class": task_fstats["by_class"],
            "family_count": task_fstats["family_count"],
            "distinct_members": task_fstats["distinct_members"],
            "compiler_verified": task_fstats["compiler_verified"],
        },
        "failures_historical_versions": task_hist,
        "counterexamples": task_fstats["counterexamples"],
        "prover_recommended_actions": task_fstats["prover_recommended_actions"],
        "verifier_health": task_verifier_health,
        "observation_summary": _summarize_prover_observation(task_fstats, task_hist, task_verifier_health),
    }

    if not active_or_decomposed:
        all_pruned = verified_total == 0 and pruned_total > 0
        level = "pruned" if all_pruned else "resolved"
        action = "discard_pruned_route" if all_pruned else "no_action_needed"
        rlevel = "high" if all_pruned else "low"
        recs = [{
            "action": action,
            "priority": "low",
            "rationale": "No active routes remain in this task.",
            "tool_hints": ["get_merged_proof"] if not all_pruned else [],
            "exit_condition": None,
            "preserve_verified_nodes": [],
        }]
        return {
            "task_id": task_id,
            "scope": "task",
            "node_id": None,
            "backend": task["backend"],
            "generated_at": now,
            "available": True,
            "degraded": False,
            "policy": POLICY,
            "summary": {
                "nodes": len(nodes),
                "active": active_leaves,
                "verified": verified_total,
                "pruned": pruned_total,
                "pending_proposals": sum(pending_proposals_by_node.values()),
                "blocked_nodes": 0,
                "low_feasibility_nodes": 0,
                "medium_feasibility_nodes": 0,
            },
            "feasibility": {
                "level": level,
                "score": 0 if all_pruned else 100,
                "confidence": "high",
                "factors": [{"code": "NO_ACTIVE_NODES", "delta": 0,
                             "detail": "All nodes are already closed (VERIFIED or PRUNED)."}],
                "basis": FEASIBILITY_BASIS,
            },
            "risk_level": rlevel,
            "recommended_action": action,
            "risks": [],
            "hotspots": [],
            "recommendations": recs,
            "pre_assessment": {
                "readiness": "ready",
                "import_closure_mode": "mathlib_only" if is_mathlib_only_imports(task["allowed_imports"]) else "extended_imports",
                "static_risk_nodes": 0,
                "clone_blocked_nodes": 0,
                "human_advisory_nodes": 0,
                "missing_meta_active_nodes": 0,
                "quarantined_external_nodes": 0,
                "summary": "任务所有节点均已关闭（已验证或已剪枝）。",
            },
            "prover_feedback": task_prover_feedback,
            "route_decision": _build_route_decision(
                scope="task", level=level, risk_level=rlevel, recommended_action=action,
                top_risks=[], decomposition_health="healthy", decision_authority=decision_authority,
                preserve_nodes=[], recommendations=recs,
            ),
        }

    assessments = [
        _assess_node(
            node,
            task=task,
            nodes_by_id=nodes_by_id,
            children_by_parent=children_by_parent,
            failures_by_node=failures_by_node,
            hist_failures_by_node=hist_failures_by_node,
            verifications_by_node=verifications_by_node,
            task_verifier_health=task_verifier_health,
            pending_proposals_by_node=pending_proposals_by_node,
            blocked_clone_counts=blocked_clone_counts,
            node_advisories=node_advisories,
            decision_authority=decision_authority,
            toolkit_catalog_available=toolkit_catalog_available,
            now=now,
            grh_available=grh_available,
        )
        for node in active_or_decomposed
    ]

    hotspots_ordered = sorted(
        assessments,
        key=lambda a: (
            a["feasibility"]["score"],
            0 if a["status"] in ACTIVE_STATUSES else 1,
            -a["blast_radius"],
            -a["failure_total"],
            a["node_id"],
        ),
    )
    worst = hotspots_ordered[0]
    all_risks = [risk for a in assessments for risk in a["risks"]]
    top_risks = _rank_risks(all_risks)

    level_counts = Counter(a["feasibility"]["level"] for a in assessments)
    pending_total = sum(pending_proposals_by_node.values())

    overall_score = worst["feasibility"]["score"]
    overall_level = worst["feasibility"]["level"]
    overall_factors = list(worst["feasibility"]["factors"])
    if pending_total > 0 and overall_level == "high":
        overall_score = max(0, overall_score - 10)
        overall_level = "medium" if overall_score < 75 else "high"
        overall_factors.append({
            "code": "PENDING_REPLAN_PROPOSALS",
            "delta": -10,
            "detail": f"{pending_total} pending replan proposal(s) awaiting planner review.",
        })

    confidences = {a["feasibility"]["confidence"] for a in assessments}
    if "high" in confidences:
        overall_confidence = "high"
    elif "medium" in confidences:
        overall_confidence = "medium"
    else:
        overall_confidence = "low"

    hotspot_summaries = [
        {
            "node_id": a["node_id"],
            "version": a["version"],
            "status": a["status"],
            "feasibility_level": a["feasibility"]["level"],
            "feasibility_score": a["feasibility"]["score"],
            "risk_level": a["risk_level"],
            "failure_total": a["failure_total"],
            "blast_radius": a["blast_radius"],
            "recommended_action": a["recommended_action"],
        }
        for a in hotspots_ordered[:max_findings]
    ]

    # P0-5：任务级可保留已验证子树取最差热点所属分支的全部已验证资产（避免叶热点返回 []）。
    task_preserve = worst["branch_preserve"] or sorted(n["node_id"] for n in nodes if n["status"] == "VERIFIED")
    recommendations = [dict(r) for r in worst["recommendations"]]
    if recommendations and not recommendations[0].get("preserve_verified_nodes") and task_preserve:
        recommendations[0]["preserve_verified_nodes"] = list(task_preserve)
    if pending_total > 0 and all("list_replan_proposals" not in r["tool_hints"] for r in recommendations):
        recommendations.append({
            "action": "local_replan",
            "priority": "medium",
            "rationale": f"{pending_total} pending replan proposal(s) exist on this task and should be reviewed.",
            "tool_hints": ["list_replan_proposals", "review_replan_proposal"],
            "exit_condition": None,
            "preserve_verified_nodes": list(task_preserve),
        })

    # 任务级路线预评估汇总。
    static_risk_nodes = sum(1 for a in assessments if a["pre_assessment"]["static_closure_risks"])
    clone_blocked_nodes = sum(1 for a in assessments if a["pre_assessment"]["blocked_clone_matches"] > 0)
    human_advisory_nodes = sum(1 for a in assessments if a["pre_assessment"]["human_advisory_detected"])
    quarantined_nodes = sum(1 for a in assessments if a["quarantined_external"])
    missing_meta_active = sum(
        1 for a in assessments if a["status"] in ACTIVE_STATUSES and not a["pre_assessment"]["meta_complete"]
    )
    if clone_blocked_nodes > 0 or human_advisory_nodes > 0:
        pre_readiness = "high_risk"
    elif static_risk_nodes > 0 or quarantined_nodes > 0:
        pre_readiness = "caution"
    else:
        pre_readiness = "ready"

    pre_summary = (
        f"导入闭包模式：{'仅基础 Mathlib' if is_mathlib_only_imports(task['allowed_imports']) else '含扩展导入'}；"
        f"静态高风险节点 {static_risk_nodes} 个、已阻塞克隆命中 {clone_blocked_nodes} 个、"
        f"人类警示 {human_advisory_nodes} 个、外部隔离核 {quarantined_nodes} 个、缺完整 [meta] 活叶 {missing_meta_active} 个。"
    )
    task_pre_assessment = {
        "readiness": pre_readiness,
        "import_closure_mode": "mathlib_only" if is_mathlib_only_imports(task["allowed_imports"]) else "extended_imports",
        "static_risk_nodes": static_risk_nodes,
        "clone_blocked_nodes": clone_blocked_nodes,
        "human_advisory_nodes": human_advisory_nodes,
        "missing_meta_active_nodes": missing_meta_active,
        "quarantined_external_nodes": quarantined_nodes,
        "summary": pre_summary,
    }

    overall_risk_level = _compute_risk_level(
        overall_level,
        top_risks,
        hard_math_block=any(a["hard_math_block"] for a in assessments),
    )
    overall_decomp_health = _compute_decomposition_health(
        top_risks,
        quarantined_external=any(a["quarantined_external"] for a in assessments),
        ancestor_blocked=any(a["ancestor_blocked"] for a in assessments),
    )
    task_route_decision = _build_route_decision(
        scope="task",
        level=overall_level,
        risk_level=overall_risk_level,
        recommended_action=recommendations[0]["action"],
        top_risks=top_risks,
        decomposition_health=overall_decomp_health,
        decision_authority=decision_authority,
        preserve_nodes=task_preserve,
        recommendations=recommendations,
        verifier_degraded=task_verifier_health["degraded"],
    )

    return {
        "task_id": task_id,
        "scope": "task",
        "node_id": None,
        "backend": task["backend"],
        "generated_at": now,
        "available": True,
        "degraded": False,
        "policy": POLICY,
        "summary": {
            "nodes": len(nodes),
            "active": active_leaves,
            "verified": verified_total,
            "pruned": pruned_total,
            "pending_proposals": pending_total,
            "blocked_nodes": level_counts["blocked"],
            "low_feasibility_nodes": level_counts["low"],
            "medium_feasibility_nodes": level_counts["medium"],
        },
        "feasibility": {
            "level": overall_level,
            "score": overall_score,
            "confidence": overall_confidence,
            "factors": overall_factors,
            "basis": FEASIBILITY_BASIS,
        },
        "risk_level": overall_risk_level,
        "recommended_action": recommendations[0]["action"],
        "risks": top_risks[:max_findings],
        "hotspots": hotspot_summaries,
        "recommendations": recommendations,
        "pre_assessment": task_pre_assessment,
        "prover_feedback": task_prover_feedback,
        "route_decision": task_route_decision,
    }
