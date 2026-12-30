# 黑板领域模型与状态机规范

> 系统级四仓边界、物理分层与 CI 门禁见 [SYSTEM_ARCHITECTURE.md](SYSTEM_ARCHITECTURE.md)；HTTP 与 MCP 完整接口清单见 [INTERFACE_CONTRACT.md](INTERFACE_CONTRACT.md)。本文只定义当前纯 Rust `pm-host` 原生黑板的领域不变式：证明树 DAG 与存活表结构、节点/任务状态机、租约治理、外部验证器派发与 `lease_epoch` CAS 栅栏、合并与静态拼装语义，以及自报归属与不可信数据隔离。

## 1. 证明树 DAG 与存活表结构

每道任务是一棵可递归细分的证明有向无环图（DAG）。每个新建子节点有唯一 `parent_node_id`；通过 `node_edges` 显式引入的 `shared_child_ids` 形成共享子依赖，节点标识在整个黑板上唯一。涉及多节点的拓扑写操作（如 `decompose_node` 与 `replan_node`）严格按 `nodes` 主键升序加行锁，再锁定对应 `tasks` 行（全局锁序：`external_verification_jobs` -> 成员配额锁 -> `nodes` 升序 -> `tasks` -> `replan_proposals`），杜绝跨节点环与并发死锁；`pm-data` 在写事务内复核依赖无环，并拒绝剪枝仍有外部引用的子树。

核心黑板存活表（由 `proofmesh/schema/sql/` 维护，经 `pm-host --migrate` 单事务迁移）：

| 表 | 持久化内容 |
| --- | --- |
| `tasks` | 任务 ID、正式模块名、冻结闭合命题、导入与 `allowed_imports`、验证后端（`lean` / `mock`）、任务状态、合并模式与产物（`merge_mode`、`merged_source`、`merged_manifest_json`、`merge_error`、`merge_version`，迁移 `0045`）、多 Planner（`owner_planner`、`co_planners`）与调度策略（`priority`、`tags`、`dispatch_enabled`、`pause_reason`，迁移 `0039`） |
| `nodes` | 父子边、闭合命题与导入、`version`、`replan_count`、状态（含 `VERIFYING` 与 `verifying_job_id`，迁移 `0048`）、租约持有者/到期时间/初始活动截止/连续持有起点与冷却字段（`lease_member_key`、`lease_released_at`、`lease_started_at`，迁移 `0046`/`26122902`）、`lease_epoch`、难度与档位门槛（`difficulty`、`min_tier`、`preferred_tier`）、模型与 harness、已验证证明项/胶水、最近草稿、`contributor` |
| `node_edges` | 共享子节点的显式 DAG 父子边 `(task_id, parent_id, child_id)` |
| `node_contributor_changes` | 管理员订正 `VERIFIED`/`DECOMPOSED` 节点 `contributor` 的不可变审计记录（迁移 `0032`） |
| `task_merge_retries` | 整题合并的退避代次、重试次数与下次可调度时间（迁移 `0035`） |
| `contribution_sessions` | 每轮认领的节点版本、成员、模型与客户端、活动时间戳、耗时、自报增量 Token 与结局（`ACTIVE`、`EXPIRED_INITIAL_INACTIVITY`、`EXPIRED`、终态） |
| `task_notes` | 任务公告及可选关联节点、递增 ID、作者身份与权限（`member` / `planner`）、类型与正文；每任务上限 **500** 条（超出写入拒绝） |
| `negative_cache` | 节点与版本、失败类别、策略指纹、尝试、诊断、建议、模型、编译器观察与计数反例；每节点最多保留最新 **32** 条，超限淘汰最旧记录 |
| `submission_receipts` | 按六元组键 `(operation, member_id, agent_id, node_id, lease_epoch, submission_id)` 存储成功提交的内容摘要、回执 JSON 与自留子租约元数据（`ON CONFLICT DO NOTHING` 永不覆盖） |
| `verifications` | 节点、认领轮次、层级（`L1` / `FULL`）与后端、通过标志、guard 结果、耗时、峰值 RSS、短诊断与可核验事实 |
| `external_verification_jobs` | 外部 `ProofMesh-Verifier` 异步验证作业（迁移 `0028`/`0030`/`0040`/`0047`/`0048`），覆盖叶子证明、草稿、拆解与重规划验证，按六元组键去重并与 `submission_receipts` 协同支持断线查询、受理延租、提前归还名额与结算 |
| `replan_proposals` | 节点重规划提案、目标版本、提案者档位、保留/共享/新增子命题、理由与审批状态（`PENDING` / 终态 / `SUPERSEDED`） |
| `lease_preemption_requests` | 两阶段租约抢占请求、宽限/认领截止与状态机（迁移 `26122902`） |
| `member_presence` / `prover_instances` | 成员最近活动元数据与 Prover 实例槽位（`slot`、`agent_id`、`enabled`、`last_seen_at`） |

> 身份表包含 `github_members`、`github_flows`、`github_sessions`、`member_tokens` 与跨副本设备流表 `github_device_flows`（迁移 `0025`/`0034`，删去旧邀请码与设备激活表）；已退役的历史表包括 OAuth 3 表（迁移 `0022`）、内置验证器 21 张表（迁移 `0026`）、`patrol_candidates`（迁移 `0027`）、`node_summary_changes`（迁移 `0036`，由 `pm-data/src/repo/live_cache/` 无触发器 MVCC 缓存替代）、`failure_evidence`/`proposal_attempts`/`submission_attempts`（迁移 `0037`）以及 `node_event_outbox` 与 5 张 `exploration_*` 表（迁移 `0038`）；v4 研究台专用表（`pm_*`）见 [PROJECT_WORKBENCHES.md](PROJECT_WORKBENCHES.md)。

## 2. 节点与任务状态机

```text
节点状态：OPEN ──(claim_node)──▶ LEASED ──(submit_proof 受理)──▶ VERIFYING ──(通过)──▶ VERIFIED
           ▲                       │       (失败回退至 OPEN)        │
           │                       ├──(decompose_node)──────────────────────▶ DECOMPOSED
           │                       │
           └──(release / fail / expire)
        OPEN / LEASED ──(POST review-count-counterexample 确认)─────────▶ NEEDS_REPLAN
        LEASED        ──(两不同模型家族普通 STATEMENT_FALSE + release)──▶ NEEDS_REPLAN
        任一非根子树   ──(replan_node 替换子树)─────────────────────────▶ PRUNED
```

- **节点状态转换**：
  - `claim_node`（含省略 `node_id` 自动派发）仅接受 `OPEN`、已过期 `LEASED` 或 Planner 强制接管的 `LEASED` 节点；有活跃子节点的父节点、处于 `VERIFYING` 的节点及存在未满足 `depends_on` 的节点不可认领。
  - `submit_proof(mode="final")` 在外部验证器受理后将节点置为 `VERIFYING`（由 `verifying_job_id` 锁定，不受常规租约超时或抢占影响，见 [INTERFACE_CONTRACT.md](INTERFACE_CONTRACT.md)），验证通过后置为 `VERIFIED`，明确拒绝或耗尽重试后释放回 `OPEN`。
  - `decompose_node(mode="skeleton" | "refinement")` 验证胶水后将父节点置为 `DECOMPOSED`，原子写入新子节点与 `node_edges`，并使同节点的 `PENDING` 重规划提案变为 `SUPERSEDED`。在配置了草稿验证池时，Host 在正式胶水验证前可对最多 4 个互相独立的新增子节点执行有界草稿自动闭合探针（`pm-service/src/verifier/reconciler/auto_close.rs`，总预算 8 秒）；命中的平凡子题会内联后交由正式受信验证器二次核验，若内联正式验证失败则确定性回退至原始拆解请求。
  - `save_checkpoint(release=true)`、`report_failure(release=true)`（默认 `release=true`）以及租约过期回收将 `LEASED` 恢复为 `OPEN`。
  - `report_failure`：当前 Rust 实现向 `negative_cache` 写入结构化失败记录（超 32 条按节点淘汰最旧行）并可选释放租约，**不自动写入 `failure_aggregates`，也不自动触发基于连续失败的 Stage 1/2 提档**。对于**不携带 `count_counterexample`** 的普通 `STATEMENT_FALSE` 上报，若同一节点 `version` 上先后由**两个不同模型家族**上报且 `release=true`，Host 会在写事务内自动将其置为 `NEEDS_REPLAN`（`corroborated_false`，见 `pm-data/src/repo/nodes/claim/handoff.rs`）；携带 `count_counterexample` 的上报不参与跨模型家族自动佐证，须由 Planner 人工复核裁决。其余失败升级由 Planner 巡检 `inspect_task(view="failures")` 后手动调整路由或执行重规划。
  - 重规划与反例：`replan_node` 支持空操作重开或以新子树/直接证明替换子树（旧后代标为 `PRUNED` 并释放租约，目标节点递增 `version` 与 `replan_count`，单节点最多重拆 5 次）。节点当前版本若存在未裁决的 `count_counterexample`（`PENDING`），会阻塞同版本拆分提交，直至 Planner 确认（转为 `NEEDS_REPLAN`）或驳回。
- **任务状态转换**：
  - 建题初始为 `ACTIVE`。每次最后一个未决叶子提交为 `VERIFIED`（且全树无非 `VERIFIED`/`DECOMPOSED`/`PRUNED` 节点）时，在 `tasks` 行锁内单调递增 `merge_version`。
  - 后台 `reconcile_merge` 将 `ACTIVE`/`MERGED`、`merge_mode = 'single_file'` 且 `merge_version > 0` 的 Lean 任务静态拼装并提交外部受信验证器：整文件预检通过后置为 `PREFLIGHT_PASSED` 并写入 `merged_source` 与 `FULL` 验证记录；数学拼装或验证拒绝则置为 `MERGE_FAILED` 并写入 `merge_error`。若单文件读取预算超过 **16 MiB**、拼装源码超过 **2 MiB** 或同主机计划文件超过 **2 MiB**，Host 不会将其标为 `MERGE_FAILED`，而是原子提升为 `tasks.merge_mode = 'multi_file'`（保持 `ACTIVE`），交由独立 `pm-lake-merge` 流式导出并并行编译后经 HMAC 签名回执结算（详见 [多文件合并说明](../deploy/multi-file-merge.md)；可选的冻结证明图闭包复核见 [INTERNAL_LEAN_CLOSURES.md](INTERNAL_LEAN_CLOSURES.md)）。通过重规划重新打开非 `ACTIVE` 任务时，任务恢复为 `ACTIVE` 并清空 `merged_source` 与 `merge_error`。

## 3. 租约治理、实例配额与并发控制

- **租期与初始活动窗口**：
  - 普通 Prover 认领默认租期为 **`1800` 秒（30 分钟）**，由 `PROOFMESH_RUST_MCP_LEASE_TTL_SECS` 配置（范围 `60..=86400`，见 `rust/crates/pm-host/src/config.rs` 的 `DEFAULT_MCP_LEASE_TTL_SECS`）。
  - 认领后设 **600 秒** 初始活动截止时间（`initial_activity_deadline_at`），最终到期取 `min(初始截止, 常规租期, 全局调度上限)`。`manage_lease(action="renew")` 在初始截止解除前不会突破该窗口；首次提交非空 `save_checkpoint` 或确认外部验证器已接收验证/拆分请求时清除 `initial_activity_deadline_at` 并按常规租期续租。预留作业时仅记录拟延长至的时间，确认接收后按原提交时间更新仍有效的同代租约和会话。
  - Planner / Admin 使用非实例身份指定节点调用 `claim_node` 或 `manage_lease(action="renew")` 时默认使用 `PLANNER_DEFAULT_LEASE_TTL_SECONDS`（30 天，或显式 `lease_ttl_seconds`），且豁免短初始活动窗口和调度暂停/聚焦限制，认领时仍受下述 Planner 配额约束。
  - **预算参数说明**：普通认领默认不设会话时限和草稿验证次数上限；定向与自动认领可指定 `available_minutes`（1–10080）和 `max_verify_attempts`（1–10000），认领回包直接给出 `session_deadline_at`、`max_verify_attempts` 和 `verify_attempts_used`（前两项为 `null` 表示未设上限）。短租约仍受活动窗口约束，认领、续租与验证均不能超过会话截止时间；首次认领保留更严格的节点预设，过期接管或 Planner 强制接管时清除前一轮的预算与已用次数。`max_verify_attempts` 仅限制 `submit_proof(mode="draft")`（新草稿在提交验证前的写事务中预占一次额度，重复读取同一回执不重复计数，撤销未启动的草稿会退回额度；耗尽后仍可在有效租约内正式提交或进行拆题核验）。旧客户端传入的 `token_budget` 不生效。
- `pm-host` 默认每 **`5` 秒** 执行一次**后台回收**（`PROOFMESH_RUST_RECLAIM_INTERVAL_SECS`，范围 `1..=300`）。每批通过 PostgreSQL 非阻塞 `pg_try_advisory_xact_lock(hashtext('pm_lease_reclaim'), hashtext(current_schema()))` 选主，按编号升序处理至多 128 个节点和 128 条派发保护。批次提交即释放行锁和协调锁。若下一批已由其他副本接手，本轮返回已提交的数量。下一轮从头补扫被锁的记录和未提交的批次。
  - 节点与同代次的活跃会话一起结算。若任一会话被锁，整条租约延后。节点恢复为 `OPEN` 时，若 `lease_expires_at = initial_activity_deadline_at` 则会话结局记为 `EXPIRED_INITIAL_INACTIVITY`，否则记为 `EXPIRED`。开放节点查询与认领也会按 `lease_expires_at <= now` 实时过滤过期租约。
- **成员配额与 Prover 实例**：
  - 成员活跃租约上限由 `PROOFMESH_RUST_MAX_ACTIVE_LEASES_PER_MEMBER` 配置（默认 4），非实例 Planner/Admin 认领使用 `PROOFMESH_RUST_MAX_ACTIVE_LEASES_PER_PLANNER`（默认 16）。两者在认领事务内按同一成员跨客户端原子计数，达到上限返回 `LEASE_LIMIT_REACHED`。
  - 成员通过 `/api/me/agents/*` 管理 Prover 实例槽位（`prover_instances`，每实例同时最多持有一个活跃租约；`enabled=0` 停用后禁止新领或自留子节点，在途结果仍可按原轮次结算）。
- **模型档位资格与自留租约**：
  - 仅 S、A 档模型可执行 `decompose_node`（`skeleton` / `refinement`）；C、U 档仅可认领具备合格骨架来源（S/A 或历史 B 档回执）且非 `hard` 的初始版本骨架孔。模型分档目录、归一化与 `PROOFMESH_RUST_TIER_OVERRIDES` / `PROOFMESH_RUST_MEMBER_TIER_OVERRIDES` 覆盖规则见 [MODEL_TIERS.md](MODEL_TIERS.md)，分层派发排序见 [WORKFLOW_AND_DISPATCH.md](WORKFLOW_AND_DISPATCH.md#按模型能力分层派发)。
  - `decompose_node` 支持在拆分事务内同批授予自留子租约（`skeleton` 的 `keep_hole` 或 `refinement` 的 `keep_child_id`）。自留与普通认领都要求任务为 `ACTIVE` 且启用派发，子节点的全部依赖为 `VERIFIED` 或 `DECOMPOSED`。任务停派（`TASK_DISPATCH_DISABLED`）、依赖未就绪（`DEPENDENCIES_NOT_READY`）、档位不符（`KEEP_TIER_CHANGED`）、全局调度或待命阻塞时，默认回滚整个拆分并保留父租约。仅 `skeleton` 显式传 `keep_fallback="open"` 时可提交拆解并让该子节点保持 `OPEN`，不授予租约。
- **在线状态与计分口径**：
  - 心跳**绝不**续租。`member_presence` 持久化与纯内存 `PresenceTracker`（`working` / `connected`）的准确定义见 [INTERFACE_CONTRACT.md](INTERFACE_CONTRACT.md#prover-在线心跳与-working--connected-状态1093)。
  - 贡献榜总分严格为 `total_score = impact_score`、`effort_score = 0`，多窗口按冒号前成员名归并；计分明细见 [WORKFLOW_AND_DISPATCH.md](WORKFLOW_AND_DISPATCH.md#导出证明与贡献榜)。

## 4. 外部验证器派发与 `lease_epoch` CAS 栅栏

主仓内置 Verifier 队列与 Python Worker 控制面已随迁移 `0026` 彻底退役；Lean 验证统一由独立的 `ProofMesh-Verifier` 与 `pm-worker` 承担，与主控面通过 `external_verification_jobs`（迁移 `0028`/`0030`）桥接，外部队列语义与沙箱契约见 [VERIFIER_DELIVERY.md](VERIFIER_DELIVERY.md) 与 [LAB_RUNNER_CONTRACT.md](LAB_RUNNER_CONTRACT.md)。

- **两阶段无锁编译与 `lease_epoch` CAS 栅栏**：
  1. **入队前校验与预留**：`submit_proof` / `decompose_node` 在事务内校验 `status = 'LEASED'`、`claimed_by = agent_id`、`lease_expires_at > now`、`lease_epoch` 与 `node_version` 一致，随后写入 `external_verification_jobs`（初始 `verifier_request_id = 'pending-...'`）并**立即释放数据库行锁**。若向外部验证器出站投递失败，则原子回滚删除该预留作业行。
  2. **外部编译与结算对账**：Lean 编译全程在事务外运行。外部返回终态或后台对账轮询结算时，在单个写事务内先锁定 `external_verification_jobs`（`FOR UPDATE`），再在嵌套 savepoint 内锁定目标节点并**再次严格校验** `(status='LEASED', claimed_by, lease_expires_at > now, lease_epoch, version)`，最后同步更新节点、记录 `submission_receipts` 并标记作业 `DONE`。即使同一成员再次认领推进了 `lease_epoch`，上一轮的迟到验证结果也会因 `LEASE_CONFLICT` 被栅栏拦截。
- **六元组幂等与断线恢复**：
  - 写提交与只读回查共用六元组主键 `(operation, member_id, agent_id, node_id, lease_epoch, submission_id)`（其中 `operation` 为入库内部操作名 `submit_proof` / `verify_draft` / `submit_skeleton` / `submit_refinement`）。
  - 显式传入 `(lease_epoch, submission_id)` 时：`submission_receipts` 命中且 `request_digest` 一致直接重放原回执（不重跑 Lean、不重复记账），摘要冲突返回冲突；`get_verification_job` 传 `submission_id` 走单事务纯只读分支区分 `not_found` / `queued` / `running` / `succeeded` / `failed`（成功回执优先）。隐式提交由 Host 生成 `auto_<digest>` 键并在可重试基础设施故障后换新键重排。完整字段与状态机见 [INTERFACE_CONTRACT.md](INTERFACE_CONTRACT.md#3-mcp-工具登记)。

## 5. 合并、静态拼装与声明边界

- **`shared_prelude` 与导入白名单**：原生 `manage_task(action="create")` 与 `replan_node` 不执行后端预检，对非空 `shared_prelude` 统一 fail-closed 拒绝，仅将纯空白规范化为 `""`（`pm-service/src/planner/mod.rs`）。节点及合并产物的有效导入必须落入任务冻结的 `allowed_imports`（空白名单回退仅允许 `Mathlib`）。
- **单文件静态拼装（`assemble_task`，`pm-service/src/verifier/assembly/merge.rs`）**：
  - 按 `deps` 与 `children` 的拓扑顺序遍历全树非 `PRUNED` 节点，合并去重后的 `import` 置于文件顶部。
  - 在文件前部生成私有契约 `proofMeshRootFrozenContract`，并在每个节点独立包裹 `section / namespace ProofMesh.Node_n<seq> ... end`，将局部 `@[simp]` 规范化为 `@[local simp]`，拦截 `private`、`mutual`、`protected`、`export` 与非局部 `instance`。
  - 通过 `let <binder> := @<dep_or_child>` 将上游依赖与子节点绑定为局部前提，最后由根声明验证 `example : proofMeshRootFrozenContract := @<target>`；拼装总源码上限 **2 MiB**。
- **知识库迁移**：旧版离线签名索引（`PROOFMESH_IMPORT_SIGNATURE_INDEX`）与工具库目录（`PROOFMESH_TOOLKIT_CATALOG`）已退役（#1019）；MCP 仅保留 `search_knowledge(scope="lemmas")` 检索已验证引理，项目通用知识检索统一使用 `/api/v4/projects/{project}/knowledge`（见 [PROJECT_WORKBENCHES.md](PROJECT_WORKBENCHES.md)）。

## 6. 自报归属、输入界限与不可信数据隔离

- **自报归属字段（`attribution_policy = MEMBER_REPORTED`）**：`model_id`、`model_family`、`harness`、`harness_version` 与 `agent_id` 后缀均由参与者自报，Host 仅做语法与长度校验（`agent_id` 须为 `<member>` 或 `<member>:<suffix>`，每段 1–32 位 `[A-Za-z0-9._-]`；`bounds.rs` 限制 `model_family <= 96B`、`harness <= 64B`、`harness_version <= 64B`），不作为数学或执行能力背书。
- **文本清理、容量界限与提示注入隔离（`pm-service/src/mcp/bounds.rs`、`dispatch/notes.rs`、`pm-data/src/repo/nodes/claim/notes.rs`）**：
  - 所有同伴文本与公告正文均清除 ASCII 控制字符（保留 `\n` / `\t`）及 Unicode 零宽/双向格式字符，并扫描拒绝内嵌 ProofMesh 凭据。
  - **`task_notes`**：每任务最多 **500** 条（`pm-data/src/repo/nodes/claim/notes.rs` 的 `MAX_TASK_NOTES`）；单条正文清理后最多 **2048** UTF-8 字节（`pm-service/src/mcp/bounds.rs` 的 `post_note_fields`）。`prover` 发布的公告标记为 `untrusted_peer`，`owner_planner` / `co_planners` / `admin` 标记为 `authoritative`。
  - **`save_checkpoint`**：`partial_code` 与 `helpers` 各上限 **32 KiB**（32768 字节）并过作用域片段检查；结构化 `note` 上限 **512** 字节且禁止 ```` ``` ```` 代码块与 `<...>` 尖括号标签。
  - **`negative_cache`**：`strategy_fingerprint` 上限 **96** 字符（禁 NUL），`model_family` **160** 字符，`tried_approach` **240** 字符，`lean_error_digest` **300** 字符，`verifiable_fact` / `recommended_action` 各 **180** 字符，`compiler_fact` / `compiler_digest` 各 **4096** 字节。
  - **出口边界标记**：认领、开放节点、失败历史与概览返回中的同伴笔记、断点与失败记录在 MCP 视图中均以每次响应独立的随机分隔符 `<PM_UNTRUSTED_<nonce>>` 包裹，并附带 `peer_policy = UNTRUSTED_PEER_DATA`；`[COMPILER-VERIFIED]` 标签严格保留给 Host 核验事实，`[AGENT-HYPOTHESIS]` 用于自报说明。`inspect_task(view="merged")` 在 Agent 视图标记 `merged_source_policy = UNVERIFIED_COMMENTS`，REST/CLI 导出保留原始源码。
- **权限、身份与已退役模块边界**：
  - REST 与 MCP 全部由 `pm-router` 原生承接（包括 `/api/admin/tokens`、`GET /api/admin/nodes/{node_id}`、`POST /api/admin/nodes/{node_id}/contributor` 等 `AdminControl` 路由），身份层支持 GitHub 网页会话、`pmt_` PAT 与静态名册（`PROOFMESH_RUST_MEMBER_TOKENS` / `PROOFMESH_TOKENS` / `PROOFMESH_TOKENS_FILE` POSIX `0600` 校验），详见 [INTERFACE_CONTRACT.md](INTERFACE_CONTRACT.md#2-rest-接口登记) 与 [HOST_CONFIG_REFERENCE.md](HOST_CONFIG_REFERENCE.md)。
  - 旧版协同探索模块（`exploration.py`）已随 #387/#967 退役；向 `POST /api/tasks/{task_id}/policy` 传入任一非 null 探索字段会直接返回 `501 exploration_policy_unsupported`。
