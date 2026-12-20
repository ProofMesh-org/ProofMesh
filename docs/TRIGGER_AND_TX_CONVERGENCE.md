# ProofMesh 显式事务与 PostgreSQL 触发器收口台账

本文记录 ProofMesh PostgreSQL 16 全部用户触发器的分类审计、第一族（参与者预算清理，迁移 `0019`）的显式事务化切换证据，以及后续各族的分步迁出路线与回滚方案（关联 `#876`）。

> [!IMPORTANT]
> - 严禁修改已发布的历史迁移（`0001`–`0018`），所有结构变更必须通过追加新迁移生效。
> - 严禁为追求「零触发器」而删除数据库层的防篡改完整性保护（如 `0012` 的 `internal_score_events` 仅追加与禁止 `TRUNCATE` 约束）。
> - 每次仅迁出一族业务副作用触发器，禁止同一计数同时在应用事务与触发器两处写入。

---

## 一、全库 `pg_trigger` 实时启用清单与分类（迁移 0019 后共 14 个）

由 `rust/crates/pm-data/tests/pg_trigger_convergence.rs` 在全新初始化库与旧库升级（`0018 -> 0019`）上实测对比，两者 `pg_trigger` 集合完全一致：

| 分类 | 表名 | 触发器名 | 状态 (`tgenabled`) | 来源 | 处置策略 |
| --- | --- | --- | --- | --- | --- |
| **业务副作用 · 族 1（已迁出）** | `nodes` | ~~`clear_participant_budget`~~ | 已移除 | 迁移 `0019` | **已迁至 13 处显式 Rust 事务 SQL，触发器与函数已移除** |
| **业务副作用 · 族 2（待迁）** | `nodes` | `summary_on_insert` | `O`（启用） | `base/triggers.sql` | 下一独立 PR：收口全部节点/失败写入口显式写入 `node_summary_changes` 后追加迁移移除 |
| **业务副作用 · 族 2（待迁）** | `nodes` | `summary_on_update` | `O`（启用） | `base/triggers.sql` | 同上 |
| **业务副作用 · 族 2（待迁）** | `negative_cache` | `summary_on_failure` | `O`（启用） | `base/triggers.sql` | 同上 |
| **业务副作用 · 族 2（待迁）** | `negative_cache` | `summary_on_failure_update` | `O`（启用） | `base/triggers.sql` | 同上 |
| **业务副作用 · 族 3（待迁）** | `certificate_jobs` | `release_certificate_slot` | `O`（启用） | `base/triggers.sql` | 独立 PR：显式事务内按固定锁序扣减 `verifier_workers.active_jobs`，切换唯一写入方后移除 |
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
10. `pm-data/src/repo/planner/helpers.rs` (`force_release_node`)：Planner 强制释放 / 暂停强释（`LEASED -> OPEN`）
11. `pm-data/src/repo/planner/replanning.rs`：重拆剪枝后代节点（`-> PRUNED`）
12. `pm-data/src/repo/planner/replanning.rs`：重拆重置目标节点（`-> OPEN`）
13. `pm-data/src/repo/planner/replanning.rs` (`review_count_counterexample`)：确认反例转待重拆（`-> NEEDS_REPLAN`）

> 注：`LEASED -> LEASED` 强制接管路径（`pm-data/src/repo/nodes/mod.rs` `CAS_CLAIM_NODE`）原本即已显式重置 `session_deadline_at`、`max_verify_attempts`、`token_budget`、`verify_attempts_used = 0`，本次保持不变。

### 锁序与失败回滚不变式

- 所有 13 处更新均在同一条 `UPDATE nodes` 中完成，不新增任何额外锁或跨表往返，严格遵守既有 `nodes (ORDER BY node_id ASC FOR UPDATE) -> tasks` 全局无环锁序。
- 若外层事务因冲突、取消或错误触发 `ROLLBACK`，节点状态与 5 个参与者预算字段原子回滚至原状。

### 回滚方案

1. **应用层回退**：回退 `pm-host` 二进制前，先执行一次恢复触发器的手工 SQL（重新创建 `pm_trg_clear_participant_budget()` 与 `clear_participant_budget`）或保留新版二进制（新版在有触发器或无触发器下均幂等）；
2. **数据无损**：迁移 `0019` 仅删除 `BEFORE UPDATE` 触发器与函数，不改表结构也不删任何行，随时可安全重装触发器回退。
