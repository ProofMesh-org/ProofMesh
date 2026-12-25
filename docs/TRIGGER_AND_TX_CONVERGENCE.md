# ProofMesh 显式事务与 PostgreSQL 触发器收口台账

本文记录三族业务副作用触发器向显式 Rust 事务迁移的审计证据（#876），并维护当前 PostgreSQL 触发器台账（截至迁移 `0032`，`0032` 无新增触发器）。

> [!IMPORTANT]
> - 严禁修改已发布的历史迁移，所有结构变更均通过追加新迁移生效。
> - 严禁为追求「零触发器」而删除数据库层的防篡改完整性保护与并发不变式守卫（`0012` 的 `internal_score_events` 仅追加与禁止 `TRUNCATE` 约束、`0031` 的 `/api/v4/projects` 派发守卫永久保留）。
> - 三族业务副作用触发器分三次独立迁移（`0019`、`0020`、`0021`）逐族切换唯一写入方，杜绝任何双写或双重扣减；其中族 3 所涉内置验证表已随迁移 `0026` 整体退役。

---

## 一、迁移 0032 后的触发器清单

迁移 `0026` 删除内置验证作业表及相关采集函数；迁移 `0029` 在旧网关停写后移除回执采集触发器及其函数（已有 `gateway.receipt` 事件仍可解码和回放，升级不会重置验证结果采集开关，也不会修改积分账本）；迁移 `0031` 新增 `pm_reject_guarded_work_change()` 与 4 个 `/api/v4/projects` 派发并发守卫触发器；迁移 `0032` 仅新增 `node_contributor_changes` 表与索引，无触发器变更。

`rust/crates/pm-data/tests/pg_migration_integration.rs` 检查新库和已启用采集的旧库，验证回执停采、历史行保留和验证结果触发器的状态。

| 分类 | 表名 | 触发器名 | 状态 (`tgenabled`) | 来源 | 处置策略 |
| --- | --- | --- | --- | --- | --- |
| **业务副作用 · 族 1（已迁出）** | `nodes` | ~~`clear_participant_budget`~~ | 已移除 | 迁移 `0019` | **已迁至显式 Rust 事务 SQL，触发器与函数已移除** |
| **业务副作用 · 族 2（已迁出）** | `nodes` | ~~`summary_on_insert`~~ | 已移除 | 迁移 `0020` | **已迁至 `pm-data::summary_changes` 显式事务写入，触发器与函数已移除** |
| **业务副作用 · 族 2（已迁出）** | `nodes` | ~~`summary_on_update`~~ | 已移除 | 迁移 `0020` | 同上 |
| **业务副作用 · 族 2（已迁出）** | `negative_cache` | ~~`summary_on_failure`~~ | 已移除 | 迁移 `0020` | 同上 |
| **业务副作用 · 族 2（已迁出）** | `negative_cache` | ~~`summary_on_failure_update`~~ | 已移除 | 迁移 `0020` | 同上 |
| **业务副作用 · 族 3（已随表退役）** | `certificate_jobs` / `verification_jobs` / `module_build_jobs` | ~~`release_certificate_slot`~~、~~`remove_certificate_slot`~~、~~`release_verifier_slot`~~、~~`release_build_slot`~~ | 已随表退役 | 迁移 `0021` 移除触发器；迁移 `0026` 删表 | **已随迁移 `0026` 整体退役（21 张内置验证表与 `worker_slots.rs` 已删除）** |
| **可选事件外发（默认关闭）** | `verifications` | `capture_verification_result` | 新库为 `D`（禁用） | 迁移 `0009` | 按需采集验证结果，升级保留原开关 |
| **历史事件采集** | `verification_jobs` | ~~`capture_verification_event`~~ | 已移除 | 迁移 `0026`（原定义 `0008`） | 保留旧归档解码和回放 |
| **历史事件采集** | `verification_jobs` | ~~`capture_terminal_job`~~ | 已移除 | 迁移 `0026`（原定义 `0009`） | 保留旧归档解码和回放 |
| **历史事件采集** | `runtime_settings` | ~~`capture_gateway_receipt`~~ | 已移除 | 迁移 `0029`（原定义 `0009`） | 旧网关停采，保留历史回执和账本 |
| **防篡改完整性保护（永久保留）** | `internal_score_events` | `internal_score_events_append_only_trigger` | `O`（启用） | 迁移 `0012` | **永久保留**：禁止 `UPDATE`/`DELETE` 并校验 `reversal` 精确冲正原事件 |
| **防篡改完整性保护（永久保留）** | `internal_score_events` | `internal_score_events_no_truncate_trigger` | `O`（启用） | 迁移 `0012` | **永久保留**：禁止 `TRUNCATE` 抹除计分审计账本 |
| **并发不变式守卫（永久保留）** | `pm_work_items` | `pm_work_dispatch_guard` | `O`（启用） | 迁移 `0031` | **永久保留**：`BEFORE UPDATE OR DELETE`，存在活跃 `pm_project_dispatch_guards` 时经 `pm_reject_guarded_work_change()` 拦截并发改代/删除（SQLSTATE `55000`） |
| **并发不变式守卫（永久保留）** | `pm_project_benches` | `pm_bench_dispatch_guard` | `O`（启用） | 迁移 `0031` | 同上，按 `work_id` 升序加锁校验该研究台是否存在活跃派发守卫 |
| **并发不变式守卫（永久保留）** | `pm_deliveries` | `pm_delivery_dispatch_guard` | `O`（启用） | 迁移 `0031` | 同上，锁定所属 `pm_work_items` 后拦截存在活跃派发守卫的交付修改/删除 |
| **并发不变式守卫（永久保留）** | `pm_delivery_verifications` | `pm_delivery_verification_dispatch_guard` | `O`（启用） | 迁移 `0031` | 同上，精确比对 `OLD.delivery_id` / `NEW.delivery_id` 拦截活跃派发守卫期间的验证台账篡改 |

---

## 二、族 1（参与者预算清理，迁移 `0019`）写入口与不变式

原 `clear_participant_budget` 触发器在 `nodes.status` 离开 `'LEASED'` 时清空 5 个参与者预算字段：
`initial_activity_deadline_at = NULL`, `session_deadline_at = NULL`, `max_verify_attempts = NULL`, `token_budget = NULL`, `verify_attempts_used = 0`。

当前离开 `'LEASED'` 状态时原子清零上述 5 个字段的显式 Rust 写入口（共 15 处 SQL 语句，均在显式事务内与状态变更同一条 `UPDATE nodes` 完成）：
1. `pm-data/src/reclaim.rs` (`REOPEN_EXPIRED_NODES` `-> OPEN`)
2. `pm-data/src/repo/account.rs`（释放实例关联租约 `-> OPEN`）
3. `pm-data/src/repo/account/auth.rs`（吊销 PAT 释放关联租约 `-> OPEN`）
4. `pm-data/src/repo/account/members.rs`（2 处：移除成员 / 吊销成员令牌释放租约 `-> OPEN`）
5. `pm-data/src/repo/nodes/decomposition.rs` (`DECOMPOSE_PARENT_NODE` `-> DECOMPOSED`)
6. `pm-data/src/repo/nodes/claim/sql.rs` (`SAVE_CHECKPOINT_AND_RELEASE` `-> OPEN`)
7. `pm-data/src/repo/nodes/claim/sql.rs` (`RELEASE_NODE_TO_OPEN` `-> OPEN`)
8. `pm-data/src/repo/nodes/verification.rs` (`COMMIT_VERIFIED_LEAF_NODE` `-> VERIFIED`)
9. `pm-data/src/repo/planner/helpers.rs` (`force_release_node_session_tx` `-> OPEN`)
10. `pm-data/src/repo/planner/replanning.rs`（3 处：剪枝后代 `-> PRUNED`、重置目标 `-> OPEN`、确认反例 `-> NEEDS_REPLAN`）
11. `pm-data/src/repo/planner/replanning/proposals.rs`（2 处：采纳重拆提案剪枝后代 `-> PRUNED`、更新目标节点 `-> DECOMPOSED`）

> 注：此外，`pm-data/src/repo/nodes/mod.rs`（`CAS_CLAIM_NODE`）在 `LEASED -> LEASED` 接管时以 `CASE WHEN status = 'LEASED'` 显式清零原参与者的会话预算；`pm-data/src/repo/nodes/claim/sql.rs`（`SAVE_CHECKPOINT_KEEP_LEASE`）与 `pm-data/src/repo/external_verifier.rs` 仅在首次提交非空草稿或外部验证入队时置 `initial_activity_deadline_at = NULL`，保留当前有效租约预算。

---

## 三、族 2（摘要变更源 `node_summary_changes`，迁移 `0020`）写入口与不变式

原 4 个触发器（`summary_on_insert`、`summary_on_update`、`summary_on_failure`、`summary_on_failure_update`）已统一收口至 `pm-data/src/summary_changes.rs`（`touch_node_summary_change`、`touch_node_summary_change_by_id`、`touch_node_summary_changes`），覆盖全部 `nodes` 插入/监听列更新与 `negative_cache` 写入路径，遵循 `nodes -> node_summary_changes (ORDER BY node_id ASC)` 单向锁序与事务原子提交/回滚，彻底杜绝并发 `23505`。

---

## 四、族 3（Worker 槽位计数 `verifier_workers.active_jobs`，已随迁移 `0026` 整体退役）

> **历史审计摘要（已退役）**：原 4 个槽位释放触发器（`release_certificate_slot`、`remove_certificate_slot`、`release_verifier_slot`、`release_build_slot`）曾于迁移 `0021` 迁至 `pm-data/src/worker_slots.rs` 显式事务，按 `job -> verifier_workers (ORDER BY worker_id ASC)` 无环锁序扣减 `verifier_workers.active_jobs`。随后内置验证队列与 Worker 控制面已于 #985 / #1018 迁至独立 `ProofMesh-Verifier` 仓库，迁移 `0026` 删除了 `verifier_workers`、`verification_jobs`、`certificate_jobs`、`module_build_jobs` 等 21 张内置表，`worker_slots.rs` 亦已删除，当前控制面不再维护本地 Worker 槽位计数器。

---

## 五、兼容性与不可逆边界

1. 迁移 `0019`、`0020`、`0021` 仅移除触发器与触发器函数；迁移 `0026`、`0029`、`0031` 属于不可逆架构演进（删表、停采回执与新增派发守卫），已应用后不可通过旧版二进制回滚。
2. 族 1 与族 2 的现行 Rust SQL 均在事务内幂等写入；升级新库或历史库均通过 `pm-host --migrate` 按 `proofmesh/schema/sql/manifest.json` 顺序单事务执检。

