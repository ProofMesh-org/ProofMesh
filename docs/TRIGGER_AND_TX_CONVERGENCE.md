# ProofMesh 显式事务与 PostgreSQL 触发器收口台账

本文记录 ProofMesh PostgreSQL 16 全部用户触发器的分类审计、第一族（参与者预算清理，迁移 `0019`）与第二族（摘要变更源，迁移 `0020`）的显式事务化切换证据，以及第三族的迁出路线与回滚方案（关联 `#876`）。

> [!IMPORTANT]
> - 严禁修改已发布的历史迁移（`0001`–`0019`），所有结构变更必须通过追加新迁移生效。
> - 严禁为追求「零触发器」而删除数据库层的防篡改完整性保护（如 `0012` 的 `internal_score_events` 仅追加与禁止 `TRUNCATE` 约束）。
> - 每次仅迁出一族业务副作用触发器，禁止同一计数同时在应用事务与触发器两处写入。

---

## 一、全库 `pg_trigger` 实时启用清单与分类（迁移 0020 后共 10 个）

由 `rust/crates/pm-data/tests/pg_trigger_convergence.rs` 在全新初始化库与旧库升级（`0018 -> 0019 -> 0020`）上实测对比，两者 `pg_trigger` 集合完全一致：

| 分类 | 表名 | 触发器名 | 状态 (`tgenabled`) | 来源 | 处置策略 |
| --- | --- | --- | --- | --- | --- |
| **业务副作用 · 族 1（已迁出）** | `nodes` | ~~`clear_participant_budget`~~ | 已移除 | 迁移 `0019` | **已迁至 13 处显式 Rust 事务 SQL，触发器与函数已移除** |
| **业务副作用 · 族 2（已迁出）** | `nodes` | ~~`summary_on_insert`~~ | 已移除 | 迁移 `0020` | **已迁至 `pm-data::summary_changes` 显式事务写入，触发器与函数已移除** |
| **业务副作用 · 族 2（已迁出）** | `nodes` | ~~`summary_on_update`~~ | 已移除 | 迁移 `0020` | 同上 |
| **业务副作用 · 族 2（已迁出）** | `negative_cache` | ~~`summary_on_failure`~~ | 已移除 | 迁移 `0020` | 同上 |
| **业务副作用 · 族 2（已迁出）** | `negative_cache` | ~~`summary_on_failure_update`~~ | 已移除 | 迁移 `0020` | 同上 |
| **业务副作用 · 族 3（待迁）** | `certificate_jobs` | `release_certificate_slot` | `O`（启用） | `base/triggers.sql` | 下一独立 PR：显式事务内按固定锁序扣减 `verifier_workers.active_jobs`，切换唯一写入方后追加迁移移除 |
| **业务副作用 · 族 3（待迁）** | `certificate_jobs` | `remove_certificate_slot` | `O`（启用） | `base/triggers.sql` | 同上 |
| **业务副作用 · 族 3（待迁）** | `verification_jobs` | `release_verifier_slot` | `O`（启用） | `base/triggers.sql` | 同上 |
| **业务副作用 · 族 3（待迁）** | `module_build_jobs` | `release_build_slot` | `O`（启用） | `base/triggers.sql` | 同上 |
| **可选事件外发（默认关闭）** | `verification_jobs` | `capture_verification_event` | `D`（禁用） | 迁移 `0008` | 仅事件归档消费者按需启用，非日常路径副作用 |
| **可选事件外发（默认关闭）** | `verification_jobs` | `capture_terminal_job` | `D`（禁用） | 迁移 `0009` | 同上 |
| **可选事件外发（默认关闭）** | `verifications` | `capture_verification_result` | `D`（禁用） | 迁移 `0009` | 同上 |
| **可选事件外发（默认关闭）** | `runtime_settings` | `capture_gateway_receipt` | `D`（禁用） | 迁移 `0009` | 同上 |
| **防篡改完整性保护（永久保留）** | `internal_score_events` | `internal_score_events_append_only_trigger` | `O`（启用） | 迁移 `0012` | **永久保留**：禁止 `UPDATE`/`DELETE` 并校验 `reversal` 精确冲正原事件 |
| **防篡改完整性保护（永久保留）** | `internal_score_events` | `internal_score_events_no_truncate_trigger` | `O`（启用） | 迁移 `0012` | **永久保留**：禁止 `TRUNCATE` 抹除计分审计账本 |

---

## 二、族 1（参与者预算清理，迁移 `0019`）写入口、锁序与不变式

原 `clear_participant_budget` 触发器在 `nodes.status` 离开 `'LEASED'` 时清空 5 个参与者预算字段：
`initial_activity_deadline_at = NULL`, `session_deadline_at = NULL`, `max_verify_attempts = NULL`, `token_budget = NULL`, `verify_attempts_used = 0`。

### 全部 13 处显式写入口（均在显式事务内与状态变更同一条 `UPDATE nodes` 原子完成）

1. `pm-data/src/reclaim.rs` (`REOPEN_EXPIRED_NODES`)：逾期租约回收（`LEASED -> OPEN`）
2. `pm-data/src/goldbach_sync/priority.rs` (`retire`)：任务上游完结释放活跃租约（`LEASED -> OPEN`）
3. `pm-data/src/repo/account.rs`：Prover 实例吊销释放租约（`LEASED -> OPEN`）
4. `pm-data/src/repo/account/auth.rs`：设备轮换/吊销释放租约（`LEASED -> OPEN`）
5. `pm-data/src/repo/account/members.rs`：成员降权/移除释放租约（`LEASED -> OPEN`）
6. `pm-data/src/repo/nodes/decomposition.rs` (`DECOMPOSE_PARENT_NODE`)：拆解提交（`LEASED -> DECOMPOSED`）
7. `pm-data/src/repo/nodes/claim/sql.rs` (`SAVE_CHECKPOINT_AND_RELEASE`)：保存断点并释放（`LEASED -> OPEN`）
8. `pm-data/src/repo/nodes/claim/sql.rs` (`RELEASE_NODE_TO_OPEN`)：上报失败并释放（`LEASED -> OPEN`）
9. `pm-data/src/repo/nodes/verification/sql.rs` (`COMMIT_VERIFIED_LEAF_NODE`)：验证通过落库（`LEASED -> VERIFIED`）
10. `pm-data/src/repo/planner/helpers.rs` (`force_release_node_session_tx`)：Planner 强制释放 / 暂停强释（`LEASED -> OPEN`）
11. `pm-data/src/repo/planner/replanning.rs`：重拆剪枝后代节点（`-> PRUNED`）
12. `pm-data/src/repo/planner/replanning.rs`：重拆重置目标节点（`-> OPEN`）
13. `pm-data/src/repo/planner/replanning.rs` (`review_count_counterexample`)：确认反例转待重拆（`-> NEEDS_REPLAN`）

> 注：`LEASED -> LEASED` 强制接管路径（`pm-data/src/repo/nodes/mod.rs` `CAS_CLAIM_NODE`）原本即已显式重置 `session_deadline_at`、`max_verify_attempts`、`token_budget`、`verify_attempts_used = 0`，保持不变。

---

## 三、族 2（摘要变更源 `node_summary_changes`，迁移 `0020`）写入口、锁序与不变式

原 4 个触发器（`summary_on_insert`、`summary_on_update`、`summary_on_failure`、`summary_on_failure_update`）在 `nodes` 插入、11 个监听列更新以及 `negative_cache` 插入/更新时隐式 `UPSERT node_summary_changes`。现已统一收口至 `pm-data/src/summary_changes.rs`（`touch_node_summary_change`、`touch_node_summary_change_by_id`、`touch_node_summary_changes`）。

### 全部 21 处显式写入口（覆盖全部 `nodes` 与 `negative_cache` 监听列写路径）

1. `pm-data/src/bench.rs` (`seed_benchmark_data`)：基准根节点初始化
2. `pm-data/src/goldbach_sync/import.rs`：外部导入任务插入根节点
3. `pm-data/src/goldbach_sync/priority.rs` (`retire`)：上游完结批量释放 `LEASED` 节点（`RETURNING node_id`）
4. `pm-data/src/reclaim.rs` (`reclaim_if_leader`)：逾期租约批量回收
5. `pm-data/src/repo/account.rs` (`release_agents_nodes_then_sessions`)：实例吊销批量释放（`RETURNING node_id`）
6. `pm-data/src/repo/account/auth.rs`：成员移除释放租约（`RETURNING node_id`）
7. `pm-data/src/repo/account/members.rs`：令牌吊销释放租约（`RETURNING node_id`）
8. `pm-data/src/repo/nodes/claim.rs` (`claim_node`)：认领指定节点
9. `pm-data/src/repo/nodes/claim.rs` (`claim_next_node`)：自动认领下一开放节点
10. `pm-data/src/repo/nodes/claim.rs` (`save_checkpoint`)：保存断点（保持或释放租约）
11. `pm-data/src/repo/nodes/claim.rs` (`report_failure`)：写入 `negative_cache` 并可选释放租约
12. `pm-data/src/repo/nodes/decomposition.rs` (`commit_decomposition`)：批量写入新建子节点、父节点 `DECOMPOSED` 及可选保留认领子节点
13. `pm-data/src/repo/nodes/verification.rs` (`commit_verified_proof`)：叶子节点验证通过 `VERIFIED`
14. `pm-data/src/repo/planner.rs` (`create_task`)：创建任务根节点
15. `pm-data/src/repo/planner.rs` (`set_node_guidance`)：更新 `planner_guidance`
16. `pm-data/src/repo/planner.rs` (`set_node_routing`)：更新 `difficulty` / `min_tier` / `preferred_tier`
17. `pm-data/src/repo/planner.rs` (`set_node_dispatch`)：暂停/恢复节点派发
18. `pm-data/src/repo/planner.rs` (`resolve_failure_aggregate`)：恢复自动暂停节点
19. `pm-data/src/repo/planner/helpers.rs` (`force_release_node_session_tx`)：强制释放节点
20. `pm-data/src/repo/planner/replanning.rs` (`replan_node`)：剪枝后代（`RETURNING node_id`）并重置目标节点
21. `pm-data/src/repo/planner/replanning.rs` (`review_count_counterexample`)：审核反例更新 `negative_cache`（及确认时转 `NEEDS_REPLAN`）

### 锁序与失败回滚不变式

- 所有调用均位于已持有对应 `nodes` 行锁的显式读写事务内，遵循 `nodes -> node_summary_changes (ORDER BY node_id ASC)` 单向锁序；批量操作通过 `SELECT node_id, task_id FROM nodes WHERE node_id = ANY($1) ORDER BY node_id ASC` 保证唯一且有序，杜绝并发 `23505` 与多行死锁。
- 若外层事务因冲突、取消或错误触发 `ROLLBACK`，`nodes` / `negative_cache` 变更与 `node_summary_changes` 游标推进原子回滚。

### 回滚方案（族 1 & 族 2）

1. **应用层回退**：回退 `pm-host` 二进制前，先执行恢复触发器的手工 SQL（重新创建已移除的触发器与函数）；新版二进制的 `ON CONFLICT (node_id) DO UPDATE` 与显式预算清零在触发器存在或不存在时均安全幂等。
2. **数据无损**：迁移 `0019` 与 `0020` 仅移除触发器与函数，不改表结构也不删除任何行，随时可无损重装触发器回退。
