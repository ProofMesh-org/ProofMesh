# 协作工作流、分层派发与贡献榜

制定或复核拆分时，规范入口为 MCP `initialize.instructions` 返回的拆题与复核指南。指南涵盖先查失败历史与知识库、核验数学路线与边界反例、标注难度与路由，以及 `decompose_node` 前的 Reflector 自检（禁止复写父命题、空目标或连续超过 3 个同形节点）。

本文介绍 ProofMesh 的闭合引理交接、多 Planner 调度、按模型数学能力派发、自适应重规划、任务公告与贡献计分机制。客户端接入见[成员接入指南](MEMBER_ONBOARDING.md)，集群运维与安全部署见[集群运维与安全部署](OPERATIONS_AND_DEPLOYMENT.md)。

## 掉线恢复与闭合引理交接

若多名成员同时填同一个证明里的 `sorry`，后续成员往往需要还原前面成员留下的局部变量和 tactic 状态。ProofMesh 把每个交接点固定为带完整命题和导入约束的闭合引理：

- 证明者可提交完整证明。S、A 档模型可用 `decompose_node(mode="refinement" | "skeleton")` 将已认领的目标拆成闭合子引理，提交经 Lean 检查的胶水证明后交给团队继续。B 档模型可用 `replan_node(action="propose")` 提交拆分提案。
- 默认在认领后 10 分钟内开始验证或保存非空草稿，此后按 **30 分钟（`1800s`）** 滚动续租（租约细节见 [ARCHITECTURE.md](ARCHITECTURE.md)）；租约到期后节点自动开放重领；已提交的拆分、保存的 `draft_checkpoint` 与当前版本的失败记录都持久保存在 PostgreSQL 中。
- `POST /api/tasks` 与 `manage_task(action="create")` 中，`shared_prelude` 当前仅接受空白或省略（并规范化为 `""`），传入非空共享声明会直接返回 400 错误。
- 子题规格中写 `"depends_on": ["sub_1"]` 即可在证明中直接引用 `sub_1` 作为局部假设；两个节点可并行认领，合并器按拓扑顺序输出。

## 多 Planner 并行调度

具名 Planner 建题后成为该任务的 `owner_planner`，可通过 `manage_task(action="update_policy")` 添加已注册的 `co_planners`、调整 `priority`（1–100）或暂停自动派发；Admin 可管理全黑板并转移负责人。

Prover 省略 `node_id` 调用 `claim_node` 即可跨多位 Planner 的任务自动领题，指定节点时传 `node_id` 调用 `claim_node`。控制台、`GET /api/dispatch/queue`、`proofmesh-client dispatch-queue --url "$BASE" --model-id "$MODEL_ID"` 以及 MCP 工具 `list_work(view="dispatch_queue")` 展示同一套排队结果。

自动领取可用 `claim_node` 省略 `node_id`。例如 `{"model_id":"gpt-6-luna","required_tags":["alpha","shared"],"exclude_task_ids":["demo"],"preferred_task_id":"t1","ready_only":true}` 只领同时带两个标签的就绪叶子，跳过 demo，优先考虑 t1。`task_id` 与 `task_ids` 同时提供时取交集，空列表或无匹配时返回 `dispatched=false`。队首已被锁定或不再满足版本、依赖、状态与筛选条件时，继续按顺序尝试后续候选。

Prover 省略 `model_id` 按 U 档处理。C/U 档定向及自动认领均限高档骨架回执中的非 hard 孔，且版本必须为 1。缺少验证器模块清单时，扩展导入的环境就绪度无法确认，默认保留在队列中，`ready_only=true` 时排除。若已有清单明确表明环境不可用，两种模式均排除。

`paused_count` 统计已设置节点级暂停的 `OPEN`、`LEASED`、`NEEDS_REPLAN` 节点。队列顶层汇总本次后端、调度策略和标签筛选范围内各任务的计数，`active_tasks[].paused_count` 给出分项，两者均在排名截断前计算。`inspect_task(view="overview" | "summary")` 返回整个任务的计数，集群状态的 `outcomes.paused_count` 汇总所有任务。暂停中的租约完成证明后，该节点从计数中移出。

> **状态说明**：原由 `report_failure` 自动写入 `failure_aggregates` 并触发跨成员连续阈值暂停的设计尚未在纯 Rust `pm-host` 中实现（相关参数 `--failure-pause-threshold` 与 `PROOFMESH_AUTO_PAUSE_FAILURE_THRESHOLD` 已随 #387 退役）。当前 `report_failure` 写入 `negative_cache` 并可选释放租约，不会自动更新 `failure_aggregates` 或触发自动暂停/提档，需由 Planner 巡检 `inspect_task(view="failures")` 后手动评估处置。

派发队列的 `deps_ready` 表示直接依赖均已核验或拆分；`deps_assemblable` 表示每项显式依赖的活动子树与递归依赖都已有可拼装的证明。任务概览还给出每个节点自身的 `assemblable`。Prover 可在前置证明完成之前领取节点，在依赖命题作为假设的条件下并行研究。

任务目录、`list_work(view="open_nodes")`、任务概览和派单候选同时返回 `solvability` 与 `solvability_tags`。`solvability.modules` 逐项给出扩展模块是否已被当前环境覆盖（`mounted`）以及是否注册了签名索引，`ready` 还要求当前版本的直接依赖已就绪。`failure_history` 按当前开放节点汇总已有失败分类、最近失败分类、同因次数，以及 `MISSING_MATHLIB_LEMMA` / `MISSING_HYPOTHESIS` 等已知缺失前置；其中不返回同伴填写的失败正文。候选排序先优先 `ready=true`，再从同一候选集合比较任务偏好、依赖、模型档位和公平份额。`list_work`、`claim_node` 的 `ready_only=true` 会只接受同时满足模块环境、签名索引和依赖就绪的叶子；默认 `false` 保留兼容查询，并让已就绪叶子优先。

任务级 `solvability.ready` 表示至少有一个就绪的开放叶子，即 `ready_open_nodes > 0`。任务是否已合并、通过预检或完成证明应读取 `status`。对于没有开放节点的 `MERGED`、`PREFLIGHT_PASSED` 和 `GOLDBACH_PROVED` 任务，`ready` 为 `false`，标签为 `no_open_nodes`。此时无需检查开放节点环境，`environment_ready=false` 不表示环境故障。

## 按模型能力分层派发

Host 以 **FrontierMath v2 Tiers 1-3（Epoch AI，2026-11-27）**、**MathArena（ETH Zurich，2026-12-01）** 和 **Artificial Analysis HLE-Diamond（2026-12-02）** 为数学能力参考，内置 `S / A / B / C` 四档目录，以 `deepseek-v4.1-flash` 作为 `C` 档下限，低于下限及未分类模型归 `U` 档，与 C 档共用最低档位门槛和派单排序。逐模型的分数、日期与入选理由见 [模型能力分档证据表](MODEL_TIERS.md)：

```sh
proofmesh-client tiers --url "$BASE"                        # 查询运行中的 Host 目录与覆盖规则
curl "$BASE/api/models/tiers?model_id=gpt-6.2-sol"           # 查询单个模型的分级依据
```

原 `proofmesh tiers` 离线目录查询（含 `--json` 全量导出）已随 #387 退役。

- Planner 可在 `child_specs` 中用 `{"difficulty":"hard","min_tier":"A"}` 标记攻坚节点，或在工作台点击「调整分级」；机械展开可标为 `chore`。
- 只有 S、A 档模型可以用 `decompose_node`（`mode="refinement"` 或 `"skeleton"`）拆分已认领的节点。用 `refinement` 拆分节点时，未单独指定门槛的 `hard` 子节点继承父节点当前的 `min_tier`。`normal` 和 `chore` 子节点保留各自的设置。任务 Planner 或 Admin 可用 `update_node(action="routing")` 调整门槛，传入 `min_tier=null` 即可清除。
- Prover 认领时上报实际规范 `model_id`；Host 优先派发难度最匹配的节点，在满足 `min_tier` 时也可跨档补位。C、U 两档只接 S/A 模型用 `decompose_node(mode="skeleton")` 留下的初始版本骨架孔，以及历史 B 档骨架孔的初始版本。领取后使用 `submit_proof` 补全。

> **历史实验注记（#387，已退役）**：旧版离线派单回放器与试验工具（`proofmesh dispatch-replay`、`proofmesh dispatch-capture`、`proofmesh dispatch-trial` 与 `POST /api/admin/dispatch/capture`）已随 Python 控制面删除，当前仅可通过 `proofmesh-client dispatch-queue --url "$BASE" --model-id ... --json` 或 `GET /api/dispatch/queue` 读取实时派单队列快照。

## 卡住的节点与重规划

> **当前 `pm-host` 边界**：原 Python 控制面中基于 `negative_cache` 连续失败自动升级难度（Stage 1）或自动标记 `NEEDS_REPLAN`（Stage 2）的后台规则**尚未在纯 Rust `pm-host` 实现**；普通无计数反例的 `STATEMENT_FALSE` 上报在同版本获**两个不同模型家族**佐证且 `release=true` 时会自动转为 `NEEDS_REPLAN`（计数反例不参与自动佐证，见下文），其余场景由 Planner 结合 `inspect_task(view="failures")`（或 `overview`）人工评估后执行 `update_node(action="routing" | "dispatch")` 或 `replan_node(action="execute")`。

Prover 可通过 `replan_node(action="propose")` 提交经外部验证器核验的替换胶水、保留的直属子节点（`keep_children`）以及新增子命题。默认由人类 Admin 或任务 Planner 在工作台、HTTP（`POST /api/tasks/{task_id}/proposals/{proposal_id}/review`）或 CLI 审批。已保留子树的证明与署名继续计入贡献榜；单节点最多重拆 5 次。

批准和驳回都需要具名且有任务管理权限的审核人。未署名的 Host 令牌可以提交提案（署名为 `anonymous`），但不能审核任何提案，HTTP 返回 `403 named_member_required`。其他有权限的具名成员可以审核匿名提案。提案人即使更换会话或获得管理员权限也不能自审，HTTP 返回 `403 self_review_forbidden`。

审批已有提案时，Host 会先检查权限、目标版本和依赖图，再按提案、目标版本、组装后的 Lean 内容及验证环境查询可信队列。只有查无记录时才入队。每次审批只查询当前进度，不在 HTTP 或 MCP 请求内等待 Worker 编译完成。单次审批访问验证器共用 5 秒通信预算。

- 排队或编译中时，HTTP 返回 `503` 和 `Retry-After: 3`。MCP 返回 `isError: true`。两者的业务结果都有 `ok: false`、`error_code: "REPLAN_VERIFICATION_PENDING"`、`proposal_status: "PENDING"`、`request_id`、`retryable: true` 及 `retry_after_seconds`。保留原树和租约，稍后对**原提案**重试同一审批。这个 ID 属于验证器，不能用作 Host 的 `get_verification_job` 编号。
- 验证器完成编译后仍需重试审批才能提交。每次重试都重新鉴权、预检并检查绑定本次输入的签名结果。HTTP `200` 且 `proposal_status: "APPROVED"` 表示已提交。若提交响应丢失或遇到 `409`，用 `GET /api/tasks/{task_id}/proposals` 查回该提案状态。目标过期、已驳回或已替代时停止重试。
- Lean 拒绝返回 `422` 和编译诊断。相同输入复用拒绝结果。仅当上一次验证已因基础设施故障终止或耗尽重试时，下一次审批才会用新编号重新派发。最多依次检查 8 个尝试编号，每次审批最多新建 1 个验证任务。网络超时或丢失响应时，继续使用原编号查询。

新建提案和带胶水证明的直接重拆使用 Host 的持久化验证队列（迁移 `0040`）。Host 先记录验证内容、目标版本、依赖摘要和调用者，再发送给可信验证器。默认内联等候 20 秒。若仍在排队，或发送后无法确认受理，MCP 返回 `isError: true`、`error_code: "REPLAN_VERIFICATION_PENDING"`、`pending: true`、`job_id`、`request_id` 和 `target_version`。

- 保存 `vj_…` 格式的 `job_id`，用 `get_verification_job(job_id=...)` 或 `GET /api/verification-jobs/{job_id}` 查询。查询和后台对账只记录验证结果，`result.verification_only: true` 表示本次验证本身不会创建提案或修改任务图。
- 用原身份和原参数重试 `replan_node` 即可继续。若发送中断且验证器查无记录，Host 在 30 秒派发保护期过后用原编号补发。验证通过后，重试时会复核权限、目标版本和依赖图，再创建提案或执行重拆。目标、依赖内容或验证环境变化时需要重新验证。
- 重规划检查不占用草稿额度，不延长租约。直接重开、审批已有提案和驳回沿用各自的流程。

```sh
python -I client.pyz api "/api/tasks/$TASK_ID?include_proofs=1" --url "$BASE" --token-file "$PROOFMESH_TOKEN_FILE"
# 旧版客户端命令示例：
proofmesh-client proposals list --url "$BASE" --task-id "$TASK_ID" --status PENDING --json
proofmesh-client proposals approve "$PROPOSAL_ID" --url "$BASE" --task-id "$TASK_ID" \
  --small-case "$CHECK_INPUT_AND_RESULT" --review-note "$DISPOSITION"
```

批准含新子命题的提案时，审核人记录独立检查及处置理由。对于数值界，写明输入、实测数量和提议上界。若找到反例，使用 `proposals reject`，通过 `--counterexample` 和 `--review-note` 保存反例与驳回理由。

工作台分别展示父节点的合并证明核验和每个叶子的证明状态。Lean 核验过的胶水只保证子命题成立时能推出父命题。拆题或重拆时，可在每个新子题的 `hypothesis_changes` 标注相对父命题新增（`added`）、移除（`removed`）或弱化（`weakened`）的条件。用 `before` 和 `after` 写明变化前后的条件，有意泛化时填写 `generalization_reason`。用骨架拆题时，通过 `hole_hypothesis_changes` 按孔名提供同样的标注。工作台在子命题旁显示这些审阅信息，应用拆题仍以 Lean 核验为准。

对已发布的计数叶子，证明者可用 `report_failure` 上报 `STATEMENT_FALSE`，带上当前 `lease_epoch` 和 `count_counterexample`。例如，要反驳“两点集的有序异点对数至多为 1”，可在该字段中填写以下对象。

```json
{
  "instance": "{0, 1}",
  "reproduction": "枚举 (0, 1) 和 (1, 0)，两对均满足条件。",
  "lhs_lower_bound": 2,
  "rhs_upper_bound": 1
}
```

这四个字段都必填。实例和复算步骤各限 2048 个 UTF-8 字节。两侧界限须为 0 至 9007199254740991 的整数，且左侧下界严格大于右侧上界。Host 检查格式和大小关系，复算由任务 Planner 完成。缺项、两界相等或租约失效时，请求被拒绝，不会写成普通失败报告。普通报告请省略整个字段。

成功后，回执的 `counterexample_disposition` 为 `PENDING`。每个节点版本最多保留 32 条计数反例，独立于普通失败记录的淘汰规则。反例不计入跨模型家族的自动佐证。Planner 复算后可通过 `POST /api/tasks/{task_id}/nodes/{node_id}/review-count-counterexample` 确认或驳回。确认会立即收回该版本的租约并设为 `NEEDS_REPLAN`，处置结果连同原始计数留在同一条 `inspect_task(view="failures")` 记录中。待审反例会暂缓同版本的拆分提交，原节点仍可认领和提交完整证明。

计数反例随报告释放租约时，该次会话先记为普通失败。只有 Planner 确认后，对应会话才有资格在节点升版时计入「促成重规划」。待审、驳回或保留租约的报告本身不产生这项统计。

应用重拆时，Host 临时保留目标节点及将剪除的子树。如有成员正在处理这些节点，等其交接或租约到期后再重试。`keep_children` 保留的兄弟子树可继续认领、验证和提交。编译失败释放占用，Host 异常退出后占用按限时自动失效。

- v2.15.0 的 `planner-watch` 未传 `include_proofs`，默认摘要仍保留授权 Planner、Admin、Prover 可见的 `pending_proposals`，因此可以继续轮询待审提案。需要完整节点、合并源码或清单时，显式传 `include_proofs=1` 或 `include_proofs=true`。只需轮询待审提案时，也可直接请求 `GET /api/tasks/{task_id}/proposals?status=PENDING`。
- 离线 `--db` CLI（如 `proofmesh proposals approve --db`）已随 #387 退役，全部审批均通过运行中的 Host HTTP API 完成。

## 任务公告与共享经验板

工作台的「设置指导」和「公告内容」均可输入多行纯文本或 Markdown，例如用反引号标记引理名。LaTeX 行内公式用 `$...$` 或 `\(...\)`，例如 `$x^2$` 或 `\(x^2\)`。独立公式用 `$$...$$` 或 `\[...\]`，例如 `$$\sum_{i=1}^n i$$` 或 `\[\sum_{i=1}^n i\]`。提交时保留 Markdown 标记、公式定界符和内部换行，工作台可读回源文。指导意见限 4096 个 UTF-8 字节，单条公告限 2048 个 UTF-8 字节，公告首尾空白按现有规则清理。

成员可在任务工作台、MCP `task_notes(action="post" | "list")`或 CLI 发布 Mathlib 引理（`mathlib_tip`）、证明思路（`proof_idea`）、阻塞（`blocker`）或问题（`question`），并可关联具体节点：

```sh
proofmesh-client notes post --url "$PROOFMESH_URL" --task-id "$TASK_ID" --kind question --content "两个子节点是否都需要自然数假设？"
proofmesh-client notes list --url "$PROOFMESH_URL" --task-id "$TASK_ID" --since-id 0 --limit 10 --json
```

- 只有 Admin 及本任务的 `owner_planner` / `co_planners` 可发布 `planner_broadcast` 与权威公告（`authoritative`）；其他成员（包括非本任务 Planner）发布的笔记一律标为 `untrusted_peer`。
- 领取节点时只自动推送最近 10 条权威公告，同时返回 `untrusted_notes_count` 供按需调 `task_notes(action="list")`；同伴笔记、失败缓存与提案内容在 MCP 响应中均以每次响应独立的随机分隔符（`untrusted_data_delimiter`）包裹，防范间接提示注入。
- 匿名大屏只公开公告总数，登录后可看最近 20 条公告与任务标签。

## 导出证明与贡献榜

任务合并后，Planner / Admin 可通过工作台、MCP `inspect_task(view="merged")`或 CLI 导出经过公理审计的最终证明文件：

```sh
proofmesh-client status --url "$BASE"
proofmesh-client export-merged "$TASK_ID" --url "$BASE" --out Proof.lean
proofmesh-client leaderboard --url "$BASE"
```

- 控制台和 `GET /api/tasks/{task_id}/credits` 展示成员的验证叶子（按难度计分）、已采纳拆分、协助交接及促成重规划的报告，并提供可复制的鸣谢 Markdown。
- 多窗口（如 `alice:codex`、`alice:cursor`）按冒号前成员名合并统计。**计分规则（主维护口径，对应 `pm-service/src/live/contribution.rs`）**：榜单总分仅计有效证明与拆分成果分（`total_score = impact_score`），`effort_score` 固定为 `0`；服务端活跃时间与自报增量 Token（`tokens_used` / `input_tokens` / `output_tokens`）仅作统计展示，不计入总分。
