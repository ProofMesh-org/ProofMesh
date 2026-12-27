> **归档文档（历史留痕，不再维护）**：适用版本/基线 `RFC #263 / ec62542`；现役替代入口见 [Host 接口契约](../INTERFACE_CONTRACT.md)。

# 在线成员、实例与租约的统计口径（RFC #263）

[讨论与裁决](https://github.com/ProofMesh-org/ProofMesh/issues/263) · 待维护者确认。本文列出当前行为和建议验收值，未变更 API 或页面。

## 现有 Rust Host 怎样计数

以 `dev` 的 `ec62542` 为基线，取同一快照时刻 `t`。数据源见 [cluster.rs](../rust/crates/pm-data/src/repo/cluster.rs)，聚合见 [snapshot.rs](../rust/crates/pm-service/src/live/snapshot.rs)。

- P 是活动窗口内有 Planner 角色的成员。V 是窗口内有 Prover 角色的成员与有效节点租约持有者的并集。两者按成员去重，窗口包含左端点，取 `online.window_seconds`，路由[默认 300 秒](../rust/crates/pm-router/src/lib.rs)。
- R 是 `ACTIVE_RESEARCHERS` 查询返回的有效探索操作者集合。单有 Researcher 角色不够。
- W 是心跳距今不超过当前 `worker_stale_seconds` 的 Verifier Worker 集合，按 `worker_id` 计。使用 Host 生效值，[服务默认值](../rust/crates/pm-service/src/live/mod.rs)为 90 秒。在线不保证可派单。
- `online.role_counts` 按 Researcher → Planner → Prover 的优先级给每个成员只计一次，Verifier 单独计入 |W|。`online.total_nodes` 等于 |R ∪ P ∪ V| + |W|。同一个人名下的 Worker 也单独计数。
- `online.planners.count` 和 `online.provers.count` 各自统计完整集合，允许交叉。两者相加不能得到去重人数。例如一人同时有 Planner 和 Prover 活动且无探索，两个 count 都为 1，角色分桶中 Planner 为 1、Prover 为 0。

## 建议展示与验收

建议主看板分列以下四项。个人中心只展示本人的实例、可确认归属的 Worker 和租约。个人的活跃状态可显示来源（近期活动、节点租约、探索），避免把租约解释成进程存活。

| 指标 | 去重单位 | 判定规则 |
| --- | --- | --- |
| 最近活跃成员 | 规范成员键 | 上述 R ∪ P ∪ V。只运行 Worker 不推断成员有操作 |
| 在线 Prover 实例 | `agent_id` | 已启用且会话有效，心跳满足 `last_seen_at > t - 60s`，沿用[实例认证窗口](../rust/crates/pm-service/src/auth/mod.rs)。有心跳但无配额仍计在线 |
| 在线 Verifier Worker | `worker_id` | 沿用 W。无归属的 Worker 只计入全局，不能按名称猜测所有者 |
| 有效节点租约 | `(node_id, lease_epoch)` | 节点为 LEASED 且 `lease_expires_at > t`。不含探索租约或验证作业 |

下表每行是独立场景，未列出的信号均为空。旧总数列专供兼容性比对。

| 场景 | 成员 | Prover 实例 | Worker | 租约 | 旧总数 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 直接使用成员令牌持有一个租约，无实例心跳 | 1 | 0 | 0 | 1 | 1 |
| 已释放租约，Prover 最后活动恰在窗口左端点 | 1 | 0 | 0 | 0 | 1 |
| 同一人三实例、一个在线 Worker、两个节点租约 | 1 | 3 | 1 | 2 | 2 |
| 同一人兼 P、V、R，另有一个在线 Worker | 1 | 0 | 1 | 0 | 2 |
| 无归属 Worker 心跳年龄恰等于生效阈值 | 0 | 0 | 1 | 0 | 1 |
| 实例心跳已满 60 秒，但节点租约仍有效 | 1 | 0 | 0 | 1 | 1 |
| 租约恰在 t 到期，成员活动窗口已过 | 0 | 0 | 0 | 0 | 0 |

## 裁决与兼容顺序

1. 请维护者确认四项是否分列、成员集合是否保持上述定义，以及个人中心是否纳入已绑定 Worker。
2. 确认后先用表中场景核对 Host 聚合，再按需增补独立计数与窗口元数据。保留旧字段、原有分桶和可见范围。公开视图只新增聚合量，不增加个人、实例、Worker 或租约标识。
3. Web 依据字段可用性切换。旧 Host 缺少某项时显示“暂无数据”，不能填 0 或从旧总数估算实例数。回退 Web 时继续使用原有字段。旧总数如需退役，另行约定支持窗口。
