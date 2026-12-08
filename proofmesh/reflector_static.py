"""Reflector v2 零成本静态预评估与运维噪声分类模块（纯 Python 标准库）。

提供四项严格只读、零 LLM Token 的确定性能力，直接回应 Issue #166 的 P0-1 / P0-2 / P0-4：
1. 静态导入闭包预扫（``scan_static_import_closure_risk``）：针对仅开放基础 Mathlib 的冷启动任务，
   在 0 失败前提前识别高概率超导入闭包的显式解析命题模式。
2. 同构克隆陈述指纹（``statement_clone_fingerprint``）：对 Lean 命题做绑定变量关系与空白归一化，
   支撑跨节点/跨任务的已阻塞克隆簇预警（不泄露其他任务隐私原文）。
3. 非结构化人类导师劝退检测（``detect_human_advisory``）：仅输出布尔标记与命中计数，
   严守隐私与抗 Prompt 注入边界，绝不回传自由文本。
4. 验证池基础设施健康度分类（``classify_verifier_health``）：从 ``verifications`` 表中把容器/镜像/
   依赖/磁盘故障与真实 Lean 证明失败彻底解耦。
"""

from __future__ import annotations

import hashlib
import re

# 基础标准库前缀：若任务 allowed_imports 为空或全部落在此集合中，则判定为纯 Mathlib 闭包。
_BASE_IMPORT_PREFIXES = ("Mathlib", "Init", "Std", "Batteries", "Lean")

# 静态解析越界模式（仅在 mathlib_only 模式下作为冷启动启发式预评估信号，绝不作为数学证伪）。
_STATIC_CLOSURE_PATTERNS = (
    (
        "EXPLICIT_CHEBYSHEV_SQRT_BOUND",
        re.compile(r"Chebyshev\.psi\b.*?(?:0\.94|94\s*/\s*100|\b0\.[0-9]+\s*\*\s*(?:√|Real\.sqrt))", re.DOTALL),
        "显式切比雪夫 √x 级误差界在纯 Mathlib 导入闭包下通常缺少零点验证/显式 PNT 底座",
    ),
    (
        "RIEMANN_HYPOTHESIS_TAIL_BOUND",
        re.compile(r"(?:√|Real\.sqrt).*?(?:Real\.log.*?\^\s*2|log\s*²).*?/\s*\(?8\s*\*\s*(?:Real\.pi|π)\)?", re.DOTALL),
        "命题形式高度疑似依赖黎曼猜想/广义黎曼猜想（Schoenfeld √x·log²x/(8π) 尾界）；若验证池具备 Goldbach 已形式化证明的 GRH 基线（Main/Statements），请直接通过 imports=[\"Main\"] 引用 riemannHypothesis / LFunction_eq_zero_re，切勿徒手重证 RH/GRH 或误判缺失前提",
    ),
    (
        "EXPLICIT_AP_LARGE_SCALE_BOUND",
        re.compile(r"vonMangoldt.*?(?:10\s*\^\s*(?:\(\s*)?(?:10|11|12|13|14|15|19)|8000000000)", re.DOTALL),
        "大尺度算术级数 von Mangoldt 显式界在纯 Mathlib 下常需拆分纯初等桥梁与外部 BMOR/显式零点核",
    ),
    (
        "EXPLICIT_MERTENS_HIGH_PRECISION",
        re.compile(r"eulerMascheroniConstant.*?(?:2964e-9|6836e-9|1614e-6)", re.DOTALL),
        "高精度显式 Mertens 常数/余项在纯 Mathlib 下需将有限小区间与外部显式切比雪夫核分离",
    ),
)

# 人类导师非结构化劝退/高危警示模式（仅做统计标记，不回传任何原文）。
_ADVISORY_CONTENT_PATTERNS = (
    ("HUMAN_ADVICE_HEADER", re.compile(r"advice\s+by\s+[^\n]*(?:\(human\)|human)", re.IGNORECASE)),
    ("IMPRACTICAL_OR_UNPROVABLE", re.compile(r"\b(?:impractical|unprovable|fail-by-design|equivalent\s+to\s+rh)\b", re.IGNORECASE)),
    ("CHINESE_HARD_WARNING", re.compile(r"(?:等价于\s*RH|黎曼猜想|无法闭合|不可闭合|不切实际|假命题)", re.IGNORECASE)),
)

# 志愿验证池基础设施故障特征（非 Lean 数学代码错误）。
_INFRA_DIGEST_RE = re.compile(
    r"(?:No such image|unknown module prefix\s+['\"]?Batteries['\"]?|"
    r"No space left on device|Errno\s*28|verifier dependency missing|"
    r"docker:\s*Error|Cannot connect to the Docker daemon|"
    r"timed out waiting for verifier|worker\s+unavailable|container\s+failed)",
    re.IGNORECASE,
)

# 变量归一化正则。仅对可证明为简单绑定变量的编号变量做 alpha-renaming，保留 x1/x2 的引用关系。
_LINE_COMMENT_RE = re.compile(r"--[^\n]*")
_BLOCK_COMMENT_RE = re.compile(r"/-.*?-/", re.DOTALL)
_GEN_VAR_RE = re.compile(r"\bx\d+\b")
_BINDER_GROUP_RE = re.compile(r"(?:∀|∃|\bforall\b)\s*((?:\([^()]*\)\s*)+),")
_BINDER_DECL_RE = re.compile(r"\(([^():]+):")
_WS_RE = re.compile(r"\s+")


def has_grh_import(imports) -> bool:
    """判断节点或任务导入列表是否已显式包含 Lean 已证明的 GRH 模块。"""
    for mod in imports or ():
        name = str(mod or "").strip()
        if name in ("Main", "ResearchSupport.GRH") or name.startswith(("New.", "ResearchSupport.GRHSource.")):
            return True
    return False


def is_mathlib_only_imports(allowed_imports) -> bool:
    """若任务未声明额外项目/外部定理模块，仅依赖基础 Mathlib 闭包则返回 True。"""
    if not allowed_imports:
        return True
    for mod in allowed_imports:
        name = str(mod or "").strip()
        if not name:
            continue
        root = name.split(".", 1)[0]
        if root not in _BASE_IMPORT_PREFIXES:
            return False
    return True


def scan_static_import_closure_risk(
    statement: str,
    allowed_imports,
    *,
    node_imports=None,
    grh_available: bool = False,
) -> list[dict]:
    """在 0 失败冷启动前对纯 Mathlib 任务的命题执行轻量静态导入闭包预扫。"""
    effective_imports = [*(allowed_imports or ()), *(node_imports or ())]
    if not statement or not is_mathlib_only_imports(effective_imports):
        return []
    hits = []
    for pattern_id, regex, hint in _STATIC_CLOSURE_PATTERNS:
        if regex.search(statement):
            if pattern_id == "RIEMANN_HYPOTHESIS_TAIL_BOUND" and grh_available:
                hint = (
                    "命题形式高度疑似依赖 RH/GRH（Schoenfeld √x·log²x/(8π) 尾界），"
                    "当前集群验证池已具备 Lean 完整证明的 GRH 模块（Main/Statements），"
                    "但本节点尚未导入；请直接传 imports=[\"Main\"] 使用 riemannHypothesis / LFunction_eq_zero_re，"
                    "切勿徒手重证 RH/GRH"
                )
            hits.append({"pattern": pattern_id, "hint": hint})
    return hits


def _normalize_numbered_bound_variables(text: str) -> str:
    """保守地 alpha-rename 简单绑定组中的 xN 变量，同时保留变量之间的引用关系。"""
    declared = []
    for binder_group in _BINDER_GROUP_RE.finditer(text):
        for declaration in _BINDER_DECL_RE.finditer(binder_group.group(1)):
            declared.extend(_GEN_VAR_RE.findall(declaration.group(1)))
    if not declared or len(declared) != len(set(declared)):
        return text
    used = set(_GEN_VAR_RE.findall(text))
    if used != set(declared):
        # Free or shadowed numbered variables are left untouched, so a rename never
        # changes the identity relation of a partially parsed statement.
        return text
    replacements = {name: f"_v{index}" for index, name in enumerate(dict.fromkeys(declared))}
    return _GEN_VAR_RE.sub(lambda match: replacements[match.group(0)], text)


def statement_clone_fingerprint(statement: str) -> str:
    """生成保留绑定变量引用关系的 16 位稳定同构克隆指纹。"""
    if not statement:
        return ""
    text = _BLOCK_COMMENT_RE.sub(" ", statement)
    text = _LINE_COMMENT_RE.sub(" ", text)
    text = _WS_RE.sub(" ", text).strip()
    text = _normalize_numbered_bound_variables(text)
    if len(text) < 24:
        return ""
    return hashlib.sha256(text.encode("utf-8")).hexdigest()[:16]


def detect_human_advisory(note_rows) -> dict:
    """Classify notes by stored provenance without returning free text."""
    matched_codes = set()
    human_note_count = advisory_note_count = prover_note_count = 0
    for row in note_rows:
        if row.get("author_role") == "prover":
            prover_note_count += 1
            continue
        if row.get("authority") != "human" and row.get("author_role") != "human":
            continue
        human_note_count += 1
        codes = {code for code, pattern in _ADVISORY_CONTENT_PATTERNS
                 if pattern.search(row.get("content") or "")}
        if row.get("kind") == "blocker":
            codes.add("HUMAN_BLOCKER_NOTE")
        if codes:
            advisory_note_count += 1
            matched_codes.update(codes)

    return {
        "detected": bool(matched_codes),
        "codes": sorted(matched_codes),
        "human_note_count": human_note_count,
        "advisory_note_count": advisory_note_count,
        "prover_note_count": prover_note_count,
    }


def classify_verifier_health(verification_rows) -> dict:
    """从 verifications 表聚合验证池健康度，将基础设施故障与真实 Lean 证明错分离。"""
    total = 0
    ok_runs = 0
    failed_runs = 0
    infra_failures = 0
    lean_code_failures = 0
    guard_rejections = 0
    unchecked_failures = 0
    infra_reasons = set()

    for row in verification_rows or ():
        total += 1
        if int(row.get("ok") or 0) == 1:
            ok_runs += 1
            continue
        failed_runs += 1
        guard_ok = int(row.get("guard_ok") if row.get("guard_ok") is not None else 1)
        if guard_ok == 0:
            guard_rejections += 1
            continue
        compiler_checked = int(row.get("compiler_checked") if row.get("compiler_checked") is not None else 1)
        digest = str(row.get("lean_error_digest") or "")
        fact = str(row.get("verifiable_fact") or "")
        combined = f"{digest} {fact}"
        is_infra = bool(_INFRA_DIGEST_RE.search(combined))
        if is_infra:
            infra_failures += 1
            if "No such image" in combined or "docker:" in combined.lower():
                infra_reasons.add("DOCKER_IMAGE_OR_DAEMON")
            elif "Batteries" in combined or "verifier dependency missing" in combined.lower():
                infra_reasons.add("MISSING_VERIFIER_DEPENDENCY")
            elif "No space left on device" in combined or "Errno 28" in combined:
                infra_reasons.add("VERIFIER_DISK_FULL")
            else:
                infra_reasons.add("VERIFIER_INFRA_FAULT")
        elif compiler_checked == 0:
            unchecked_failures += 1
        else:
            lean_code_failures += 1

    infra_ratio = round(infra_failures / failed_runs, 3) if failed_runs > 0 else 0.0
    degraded = infra_failures >= 2 and infra_ratio > 0.30
    return {
        "total_runs": total,
        "ok_runs": ok_runs,
        "failed_runs": failed_runs,
        "lean_code_failures": lean_code_failures,
        "infra_failures": infra_failures,
        "guard_rejections": guard_rejections,
        "unchecked_failures": unchecked_failures,
        "infra_failure_ratio": infra_ratio,
        "degraded": degraded,
        "infra_reasons": sorted(infra_reasons),
    }
