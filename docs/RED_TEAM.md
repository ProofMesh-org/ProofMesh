# 红队审计（Red Team · 历史归档）

> **状态（Cutover-4C）**：旧版 `run_red_team_audit`（MCP）、`GET /api/tasks/<task_id>/red-team`（REST）与 `proofmesh red-team`（CLI）均已随 Cutover-4C 退役并从 `pm-host` 移除。拆题与证明卫生硬守卫现已内建于原生 `pm_domain::reflector`、`pm_service::mcp::skeleton` 与独立 `ProofMesh-Verifier` 流水线。本文仅保留为历史设计档案。

> [!WARNING]
> **接口状态（#387，已退役）**：原 `run_red_team_audit`（MCP）、`GET /api/tasks/<task_id>/red-team`（REST）与 `proofmesh red-team`（CLI）已随 Python 控制面退役，**当前 `pm-host` 中无对应实现**（调用 MCP 返回 `-32602`，REST 返回 `404`）。本文仅保留 16 项结构审计规则作为参考设计清单；现役 Rust 拆分门禁见 [REFLECTOR_PILOT.md](REFLECTOR_PILOT.md)。

红队审计的设计目标是作为一个**确定性的、只读的**审查层：它不重新证明任何东西——Lean 仍然是证明正确性的唯一权威——它审的是 Lean 看不到的东西：

- 冻结原题与根节点陈述是否一致（有没有偷换命题）；
- 拆题形状是否合理：重复子引理、子引理等于父命题、单子节点拆分、缺胶水、胶水没用到某个子节点；
- `depends_on` 是否引用不存在的节点、是否成环；
- 已存证明文本（`verified_body`、`glue_proof`、`shared_prelude`）里是否夹带 `sorry` / `admit` / `axiom` / `opaque` / `unsafe` / `native_decide` / `implemented_by` / `extern`。

报告只读，不改变证明树。`high` 是硬性不变式，其余是给 Planner / 审查者的建议。

## 原入口（已退役）

以下入口在 Python 控制面退役前使用，当前 `pm-host` 均已移除：

- MCP（已退役）：`run_red_team_audit(task_id, node_id=None, child_specs=None, keep_children=None, glue_proof="")`
- CLI（已退役）：`proofmesh red-team --db "$PROOFMESH_DATABASE_URL" <task_id> [--json]`
- REST（已退役）：`GET /api/tasks/<task_id>/red-team`

## 报告

```json
{
  "task_id": "even_sum_bound",
  "scope": "task",
  "policy": "Red team is a hard gate for structural invariants ...",
  "summary": {"nodes": 3, "findings": 1, "by_severity": {"info": 0, "warn": 0, "high": 1},
              "highest_severity": "high", "ok": false},
  "findings": [
    {"code": "STATEMENT_MISMATCH", "severity": "high", "node_id": "demo_root",
     "detail": "根节点陈述与冻结原题不一致",
     "suggested_action": "恢复冻结陈述，或说明为何需要重新冻结"}
  ]
}
```

## 检查项

| code | 级别 | 含义 |
| :--- | :--- | :--- |
| `ROOT_MISSING` / `ROOT_COUNT` | high | 没有根节点 / 根节点不唯一 |
| `STATEMENT_MISMATCH` | high | 根节点陈述与 `frozen_statement` 不一致 |
| `EMPTY_STATEMENT` | high | 节点陈述为空 |
| `ORPHAN_NODE` | high | 父节点不存在 |
| `DUPLICATE_CHILD` | warn | 兄弟子引理陈述完全相同 |
| `CHILD_EQUALS_PARENT` | high | 子引理与父命题相同（没有缩小目标） |
| `SINGLE_CHILD_SPLIT` | warn | 只有一个子节点的拆分 |
| `DUPLICATE_CHILD_ID` | high | 拟议批次重复使用节点 ID |
| `CHILD_ID_EXISTS` | high | 拟议节点 ID 已被现有节点占用 |
| `GLUE_MISSING` | high | 分解节点没有胶水证明 |
| `GLUE_UNUSED_CHILD` | warn | 胶水证明没有引用某个子节点 |
| `DEPENDS_ON_MISSING` | high | `depends_on` 引用了不存在的节点 |
| `DEPENDS_ON_PRUNED` | high | 活跃或拟议节点依赖了将被重拆剪枝的节点 |
| `DEPENDS_ON_CYCLE` | high | `depends_on` 成环或自依赖 |
| `PROOF_HYGIENE` | high | 已存证明文本含禁止构造（`sorry`/`axiom`/…） |
| `SPLIT_STATE` | info | 有子节点的节点状态不是 `DECOMPOSED`/`NEEDS_REPLAN` |

## 与 Lean、Planner 的分工

| 层 | 谁负责 |
| :--- | :--- |
| 证明在 kernel 层是否正确 | Lean（编译 + 验证器） |
| 形式化是否忠实、拆题是否合理、有没有夹带公理 | 红队审计（硬门 + 建议） |
| 是否采纳、是否重拆、是否合并 | Planner / 负责人 |

红队**不是裁判**：它给出可复现的证据与建议动作；`high` 项应在合并前修复，其余由 Planner 结合上下文裁决。

## 边界

- 确定性检查不判断"数学上是否优雅/是否最优拆法"，这需要人工或 LLM 评审；
- `GLUE_UNUSED_CHILD` 依赖"子节点 ID 作为假设名出现在胶水里"的命名约定，改写风格可能产生误报；
- 审计不会自动修复任何东西，也不会阻断普通认领与提交（是否把 `high` 变成合并硬门由 Host 策略决定）。
