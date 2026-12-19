# 黑板与验证契约

> 系统级边界（四仓职责、Rust/Python 冷热分界、单一 PG 16 Schema、物理分层与 CI 门禁）
> 见 [SYSTEM_ARCHITECTURE.md](SYSTEM_ARCHITECTURE.md)。本文只写黑板状态机、租约、MCP
> 工具与验证/合并契约的实现细节，两文不重叠。

## 存储和事务

每道任务是一棵可递归细分的有向无环树。每个子节点有唯一父节点，节点标识在整个黑板上唯一，并可直接作为 Lean 局部假设名。PostgreSQL 事务通过 advisory lock 协调并发写入。耗时编译在事务外执行，写回时重新检查原租约及其轮次。

| 表 | 持久化内容 |
| --- | --- |
| `tasks` | 任务 ID、正式模块名、冻结的闭合命题、导入、验证后端、任务状态、合并正文及错误 |
| `nodes` | 父子边、闭合命题与导入、版本、状态、租约持有者和到期时间、认领轮次、模型与 harness、已验证证明项或胶水、最近草稿、贡献者和熔断证据 |
| `contribution_sessions` | 每轮认领的节点版本、成员、模型与客户端、活动时间戳、L1 次数与耗时、检查点标记、自报 Token 和结局 |
| `task_notes` | 任务公告及可选节点、递增 ID、作者身份与权限、类型、正文和发布时间。启动时为既有数据库建表和索引。 |
| `negative_cache` | 节点与版本、失败类别、策略指纹、尝试、诊断、建议、模型，以及服务器记录的编译证据 |
| `submission_receipts` | 一次成功提交的请求标识、内容摘要、核验结果、孔名映射及原自留子租约引用 |
| `verifications` | 节点、认领轮次、层级和后端、检查结果、guard 结果、耗时、可用时的峰值 RSS、短诊断和可核验事实 |

`OPEN → LEASED` 后，证明通过进入 `VERIFIED`，拆分通过进入 `DECOMPOSED`。保存并释放、报告失败、租约过期均可返回 `OPEN`。失败升级以节点当前版本的负缓存为准。`PRUNED` 为规划器保留。任务由 `ACTIVE` 进入 `MERGED` 或 `MERGE_FAILED`。容器预检另记 `PREFLIGHT_PASSED` 或 `PREFLIGHT_FAILED`。

每轮认领的初始活动窗口默认为 600 秒（原 `--initial-activity-ttl` 与 `PROOFMESH_INITIAL_ACTIVITY_TTL` 未随 `pm-host` 保留，当前代码中没有对应配置项）。认领和续租返回的 `lease_expires_at` 取初始截止、常规租期和成员时间预算中最早者。心跳、空 checkpoint 与幂等回执重放不会解除初始截止。首次接受验证或提交（含骨架）时，服务在释放写锁、开始编译前解除初始截止；保存非空 checkpoint 也会解除。接下来按常规租期滚动续租，默认 1500 秒（`--lease-ttl` 或 `PROOFMESH_LEASE_TTL`）。初始截止触发回收时，会话结果为 `EXPIRED_INITIAL_INACTIVITY`；常规租期或预算先到时为 `EXPIRED`。升级前已认领的节点沿用原租期。

每位已认证成员默认最多同时认领 4 个节点，同一成员的多个 Agent 共用配额。小队列或成员串行处理时，可在 `pm-host` 上设 `PROOFMESH_RUST_MAX_ACTIVE_LEASES_PER_MEMBER=2` 降低并发上限。成员有多个并行执行槽时可保留默认值。

HTTP 守护线程每 `min(30, max(1, min(lease_ttl, initial_activity_ttl) // 3))` 秒回收一次，列出开放节点和认领时也回收。在途编译每隔三分之一租期为原认领轮次续租，编译结束即停止。重启后按数据库中的绝对到期时间处理。验证结果只能写回最初的认领轮次，即使同名成员再次认领，也会拒绝上一轮的迟到结果。

默认不设会话时限和草稿验证次数上限。认领时可指定 `available_minutes`（1–10080）和 `max_verify_attempts`（1–10000）。Token 预算暂停，旧客户端传入的 `token_budget` 会被忽略。每次到期时间取“当前时间 + 短租期”和已配置的会话截止时间中的较早者。草稿验证在编译前的写事务中预占一次额度，耗尽时直接拒绝。认领、心跳和草稿验证返回 `budget`（含 `lease_policy=rolling_inactivity`、`limits_configured`和无上限时的提醒），未设置会话时限时 `remaining_seconds` 表示当前租约剩余秒数。离开 LEASED 状态即清空本轮预算；原地接管（过期租约或 planner 强制接管）同样开启新一轮并清空上一任的预算。异步验证回执在与 worker 终态同步时，只有本回执自己的租约仍是 `LEASED`、`claimed_by` 是提交者、`lease_epoch` 未前进且租约未过期，才重算 `budget`；节点已释放、已被他人或同一成员重新领取、已被 planner 预留、或租约已过期时，回执不再携带该字段。

## 成员提供的 Prover 实例

具名成员使用自己的令牌访问 `GET /api/me/agents`，取得目标数量、成员租约配额以及每个实例的 `slot`、`agent_id`、`enabled`、`status`、`node_id`、`last_seen_at`。首次访问默认启用编号 1。用 `POST /api/me/agents` 提交 `{"count":3}` 调整数量（0–32），或 `{"stop":[1,3]}` 停用指定编号。成员身份由服务端鉴权确定。

本机工作进程或 stdio 客户端向 `POST /api/me/agents/attach` 提交 `{"slot":1}`。同一个启用编号只允许一个在线连接，冲突返回 409。得到的短期令牌固定到该实例的 Prover MCP 身份，只可用于 `POST /mcp` 和本实例的 `POST /api/me/agents/heartbeat`、`POST /api/me/agents/disconnect`（两者均发送 `{}`）。心跳返回 `stop`、`enabled`、`node_id`。超过 60 秒的会话失效；再次挂载时释放旧租约，沿用实例 ID，保留保存过的草稿。吊销成员令牌同时使实例凭据失效。

实例身份、目标启停和最近心跳保存在 PostgreSQL。调度器在同一个领题事务内检查实例启用、会话及单实例单租约，再执行已有的成员总配额检查。停用后仍可写回在途结果。贡献榜和集群成员计数继续按成员聚合。

### 异步提交的协议边界

骨架提交同时结束父租约、创建多个开放节点，并可能授予一份新的子租约。客户端应将父节点 ID 和认领返回的 `lease_epoch` 一起保存。Host 在进入 Lean 前验证二者与持有者，编译期间释放写锁，写回时再次验证。路由和配额取写回事务中的当前值。`holes` 记录本次创建的全部节点，即使随后有其他成员领走其中一个，客户端仍可定位它。

**断线恢复。**客户端在首次请求前生成并保存 `submission_id`，重发时沿用。以操作、成员及其 Agent、父节点、轮次和提交 ID 为键，将请求内容摘要、已创建的孔名映射、自留节点及当时的子租约轮次，与拆分结果在同一事务提交。相同键与内容命中回执时跳过 Lean 和贡献计数；不同内容返回冲突。恢复模板前重新读取当前持有者、轮次和到期时间，子租约已结束时仅返回当前状态。两次并发重试在写回事务内再次查回执，使一次提交最多产生一次状态变化。

角色工具契约与角色裁剪由 `rust/crates/pm-service` 的 `mcp/catalog.rs` 定义，HTTP/MCP 路由与提取在 `pm-router`，租约与写回在 `pm-service`，持久化在 `pm-data`；Python 侧只保留 `db.py`/`pg.py` 的 schema 与迁移引导。各入口共用回执表和轮次校验。`submit_skeleton` 必须携带两个字段。`submit_proof`、`submit_refinement` 和 `save_checkpoint(release=true)` 支持客户端同时传入 `lease_epoch` 和 `submission_id`，只传一个会被拒绝。两个参数均省略时兼容旧客户端，Host 仍检查编译期间是否换租，但无法识别在重新认领后才到达的旧请求，也不会生成可重取的成功回执。普通保留租约的 checkpoint 沿用原接口。

回执记录成功的节点状态转换。编译中换租会丢弃迟到结果；提交成功后重发原请求，即使 Host 已重启或节点已被领走，也只读取原回执。并发副本可能同时进入编译，但只会提交一次、记账一次。最终叶的回执记录 L1 提交成功，整题拼装与 L2 预检结果通过 `get_merged_proof` 查看。

真实模型 A/B 应使用相同题集、模型配置、合并及公理检查标准。分别记录每题完成率、强弱模型各自的 token、MCP 往返数和字节、Lean 编译次数及端到端墙钟时间，保留未完成题的成本与终止原因。

## MCP 工具

`tools/list` 按身份与 Host 配置列出可用工具。开启 `--allow-agent-approve-replan` 后，Planner 和 Admin 还可发现 `review_replan_proposal`。Prover、Planner 和 Admin 可读取全局智能体公告并确认送达。Admin 另可使用 `publish_global_notice` 和 `revoke_global_notice` 管理公告与调度。Prover 调用任一 Planner 专属工具时返回 JSON-RPC 错误 `-32003`。`check_route_barriers` 对所有已认证角色开放（含 Prover 实例凭据，只读）；`validate_parity_promotion` 仅 Planner / Admin 可调，Prover 调用返回 `-32003`（`planner role required`），实例凭据同样被拒绝。

| 工具 | 输入与返回值 |
| --- | --- |
| `list_global_notices` | 输入可选的 `after_id, unread`，返回公告分页和当前调度代次。 |
| `acknowledge_global_notice` | 输入 `notice_id`，确认当前身份收到的公告。 |
| `post_note` | 输入 `task_id, content`，可选 `kind, node_id, agent_id`。返回已写入的公告。 |
| `list_notes` | 输入 `task_id`，可按 `kind, node_id` 过滤，用 `since_id` 增量读取。 |
| `list_failure_history` | 显式只读检索任务内保留的失败经验，可按 `node_id, version, failure_class, strategy_fingerprint` 精确过滤；`limit` 为 1–50，`before_id` 向旧记录翻页。 |
| `get_allowed_import_signatures` | 输入 `task_id`，可选 `module_name, offset`。返回该题已登记扩展库的公开声明名和类型，按模块和声明名排序。 |
| `search_task_imports` | 输入 `task_id, query`，可选 `limit`（1–20，默认 5）、`module_prefix` 和 `offset`。`query` 最长 256 个 UTF-8 字节。在本题已登记导入中检索并排除题目自身模块，返回模块、声明名、类型和索引提供的可选元数据。依次优先匹配完整名称或点分后缀、名称片段、类型片段、全部查询词；同档按模块名和声明名排序。 |
| `check_route_barriers` | 只读路线壁垒雷达（所有已认证角色）。输入 `route_description`（≤4096 字节）或 `route_id`（至少一个），可选 `parity_class, shift_regime`。用共享失败总账的精确 ID / 整词 / parity-shift 作用域匹配器返回 `red_flag`、`barrier_hits`（仅 `FALSE`/`BARRIER` 条目，标红且 blocking）、`filtered_out_by_scope`、`ledger_pinned_commit` 与 `ledger_snapshot_sha256`。不写任何状态。 |
| `list_open_nodes` | 输入 `task_id`。返回可认领节点列表，含标识、父节点、命题及状态。 |
| `propose_replan` | 提交经 Lean L1 检查的替换胶水与 1–8 个保留/新增子节点，交给 Planner 审批。 |
| `list_replan_proposals` | 列出任务的重新拆分提案，可按审批状态过滤。 |
| `get_model_tiers` | 返回 Host 当前目录、参考来源与可选 model_id 的分类依据。 |
| `report_presence` | 已认证的 Prover、Planner、Admin 上报当前实际 `model_id` 和可选 `harness`，写入 `member_presence`，返回成员、模型、档位、客户端及 `attribution=MEMBER_REPORTED`。成员身份来自认证上下文，不能指定其他成员；此操作不认领工单。 |
| `claim_next_node` | 自动选题并认领，复用 `claim_node` 的租约、署名、预算及交接字段，另附任务信息和排序依据 `dispatch_reason`。 |
| `claim_node` | 输入 `node_id, agent_id`，可选 `model_family, model_id, harness, harness_version, available_minutes, max_verify_attempts`。返回冻结的完整模板、签名、到期时间、验证后端、Top-4 失败记录和最近 checkpoint。 |
| `renew_lease` | 输入 `node_id, agent_id`，有效持有者续租并获取 `lease_expires_at` 和 `budget`。保留草稿验证次数。 |
| `verify_draft` | 输入 `node_id, agent_id, proof_body`。以允许 `sorry` 的 L1 检查草稿，续租并返回结构化结果。 |
| `submit_proof` | 同上。严格检查完整证明项，成功后提交为 `VERIFIED`。最后一个叶子触发合并。 |
| `submit_skeleton` | 随证明体提交持久化的 `submission_id` 与认领回包中的 `lease_epoch`，Host 在编译前和写回时分别检查。标记 1–8 个形如 `have h : P := by sorry` 或 `have h : P := sorry` 的微坑，每个名字须唯一，且 `P` 单独闭合。胶水核验通过后自动生成子节点，难度默认 `chore`，可指定 `normal`。可用 `keep_hole` 指定自留坑名，成功时从 `kept_claim` 取得新租约和模板。自留坑为 `hard`，继承父节点最低档位；其他坑同时开放。可用 `hole_dependencies` 按孔名选取父节点 `depends_on` 中的直接依赖，所选 ID 成为子模板中的具名假设；省略的孔没有上游假设。依赖边随拆分原子写入，并用于最终拼装排序。回包 `holes` 列出全部孔名与节点 ID。自留租约可另设 `available_minutes` 和 `max_verify_attempts`，省略时使用普通认领默认值。核验期间档位提高导致自留失败时，默认返回 `KEEP_TIER_CHANGED` 并回滚；显式设置 `keep_fallback="open"` 会提交胶水并按新门槛公开自留坑。 |
| `submit_refinement` | 输入 `node_id, agent_id, child_specs, glue_proof`。每个 child spec 含 `node_id, statement` 和可选导入 `imports`。用 2–4 个子命题作为临时假设检查胶水，成功后原子写入父节点与子节点。 |
| `save_checkpoint` | 输入 `node_id, agent_id`。可选的 `partial_code, helpers, note` 中任一项含非空白内容时，整份替换上次草稿。三项均省略或为空白时，保留原草稿和作者。默认续租，指定 `release=true` 立即交接。 |
| `report_failure` | 输入 `node_id, agent_id, failure_class, tried_approach`，可选 `strategy_fingerprint, lean_error_digest, verifiable_fact, recommended_action, missing_prerequisite, model_family`。压缩记录，立即释放租约，并返回状态；缺前置类失败同时更新同因聚合。 |

Planner 可直接用 MCP 完成整个任务：

| 工具 | 作用 |
| --- | --- |
| `create_task` | 冻结原题，可选 1–8 个子题和经检查的胶水。 |
| `set_node_routing` | 任务负责人、共同 Planner 或 Admin 更新难度和档位。 |
| `get_dispatch_queue` | 预览指定模型族和标签下的排名，默认返回前 50 个开放节点。 |
| `get_cluster_verifiers` | 查看 Host 的验证模式、节点状态、槽位和验证任务计数。 |
| `update_task_policy` | 更新负责人、协作者、权重、标签或派发开关，返回更新后的任务元数据。 |
| `get_task_overview` | 查看节点、指导意见、租约和失败记录。 |
| `resolve_failure_aggregate` | 将缺失前置或弱假设聚合标记为已解决，并批量恢复由该聚合自动暂停的节点；后续手动暂停保持不变。 |
| `set_node_guidance` | 写入最多 4096 UTF-8 字节的数学指导，空字符串清除指导。认领响应单独标记为 Planner 的权威策略。 |
| `force_release_node` | 将租用中的节点重新开放，保留最近草稿并清空该轮预算。 |
| `review_replan_proposal` | 审批并应用待处理的重新拆分提案，或以审查备注拒绝（MCP 默认禁用，由管理页的重拆提案审批策略控制）。 |
| `replan_node` | 重新开放、以 1–8 个子题和胶水替换子树，或用 `proof_body` 和可选 `proof_helpers` 直接证明。服务在事务外严格检查证明，成功后原子剪枝、写入署名和证明，并在所有叶子就绪时合并。 |
| `get_merged_proof` | 读取合并状态、单文件 Lean 证明或拼装诊断。 |
| `get_leaderboard` | 跨任务成员排名、模型和客户端汇总、总分及公式。 |
| `get_task_credits` | 读取当前树的贡献计数和 Markdown 鸣谢。 |
| `validate_parity_promotion` | 只读晋升校验（仅 Planner / Admin）。输入候选 JSON（`candidate` 对象/字符串或 `candidate_json` 字符串，≤64 KiB），可选 `active_task_family_ids`。执行共享的 `parse_promotion_candidate` + `evaluate_promotion_candidate`：返回 `promoted`、`tier`、`rejection_codes`（机器可读）、`blocked_reasons`、`barrier_hits` 与 `uniformity_warning`。R2 空心归约（`unisolated_r2_missing_input`、`blocking_barrier_hits`）与 `InsufficientEvidence`（`insufficient_evidence_missing_input`）一律 `promoted:false`；该工具从不写入或自动晋升。 |
| `run_red_team_audit` | 确定性红队审计：冻结陈述一致性、重复/自相似拆分、缺失或未使用的胶水、依赖环与已存证明卫生；可审计拟议拆解而不写树，只读。 |
| `get_metacognition_report` | 读取确定性元认知监控器（需 Host 以 `PROOFMESH_RUST_METACOGNITION` 开启，默认关闭；关闭时返回 `enabled:false`）（`detail=summary` 只返回汇总与建议动作，`full` 附带逐节点证据）：`[meta]` 预测、同族重复、跨家族卡死、过期租约、重拆次数；只含枚举与计数，不含同伴原文。 |
| `reflect_route` | 面向 Planner 的只读确定性路线 Reflector v2（按需调用，不改证明树与派发）：在单次原子只读事务内覆盖四项能力——(1) **路线预评估**（`pre_assessment`：纯 Mathlib 静态导入闭包预扫、跨任务同构克隆指纹聚类、人类导师劝退警示）；(2) **执行期 Prover 反馈观察与总结**（`prover_feedback`：当前/历史失败聚合、Prover 建议动作统计、`verifications` 验证池基础设施故障解耦 `INFRA_VERIFIER_DEGRADED`）；(3) **路线与拆题风险分级**（`risk_level` / `feasibility`：含反双层洗白祖先风险继承与 S 档隔离分数封顶、单次 `MISSING_HYPOTHESIS` 提权、MML 跨族熔断及叶热点已验证资产向上回溯）；(4) **路线切换与人/Agent 裁决反馈**（`route_decision`：明确是否切换路线及切换粒度，有人类时由 `human_lead` 裁决、无人类时由 `autonomous_planner_agent` 自主裁决）。严守隐私边界，不含同伴原文。 |

`proof_body` 和 `glue_proof` 接受 `by ...` 等 Lean 证明项。服务构造定理声明。`statement` 是可跨行的闭合命题，需要参数时应写显式量词。子目标继承父节点导入。MCP 结果在 `result.content[0].text` 中，成功返回 JSON 文本，工具拒绝时 `isError=true`。验证结果的 `ok, guard_ok, errors, lean_error_digest, verifiable_fact, duration_ms, peak_rss_mb, backend, compiler_checked` 区分静态、编译和运行环境结果。

Docker L1 和 L2 的 `peak_rss_mb` 以 MiB 表示本次容器的 cgroup 内存峰值，包含 Lean、Lake 和计入 cgroup 的文件缓存。Worker 在 Lean 退出后、容器回收前读取 cgroup v2 的 `memory.peak` 或 v1 的 `memory.max_usage_in_bytes`。读数不可用时返回 `null`，实测零值保留为 `0`。

验证结果和 `verification_jobs.result_json` 支持三个可选的毫秒字段。

- `queue_wait_ms` 由 Host 根据入队到首次认领的时间计算。直接验证或缺少有效认领时间时为 `null`。
- `lean_compile_ms` 是 Docker 容器内 Lean 命令的经过时间，采样时钟精度为 10 ms。
- `container_startup_ms` 是 Worker 执行整次 `docker run --rm` 的经过时间扣除 `lean_compile_ms` 后的余量，包含容器启动、Lake 环境准备、退出与回收。

`duration_ms` 保留原有的验证总耗时口径，验证池仍单独汇总 `queue_wait_ms` 和 `worker_attempt_ms`。旧结果可能缺少新增字段。非 Docker 模式以及容器中止、未取得完整计时的结果，两个 Docker 耗时字段均为 `null`。

交接字段在保存与读取时均清除控制字符、零宽和双向显示标记。认领响应通过 `peer_data_policy` 标记失败记录及 checkpoint 为不可信数学线索。

失败类别为 `STATEMENT_FALSE`、`HYPOTHESIS_WEAK`、`MISSING_HYPOTHESIS`、`MISSING_MATHLIB_LEMMA`、`TACTIC_TIMEOUT`、`OOM_BLOWUP`、`LOCAL_STUCK`。每节点最多保留 32 条，超限淘汰最旧记录，按最近记录取四个不同的“失败类别、策略指纹”组合。诊断最多 300 字符。negative_cache 仅由 report_failure 写入，失败记录只渲染 `[AGENT-HYPOTHESIS]`：成员的解释、建议与自报 compiler 观察（未经 Host 编译核验）都按不可信假设呈现；`[COMPILER-VERIFIED]` 标签保留给 Host 核验路径记录的事实，不得用于成员自报数据。编译失败本身无法证明数学命题为假。模型族由团队客户端申报，`unknown` 不参与熔断计数。

`list_failure_history` 与任务公告使用相同的参与者读取权限和任务/节点范围验证，不提供跨任务查询。返回当前和旧版本保留记录（含 PRUNED 节点），不做策略去重；按记录 ID 降序，默认 20 条、最多 50 条，`next_before_id` 非空时将其作为下一页的 `before_id`。ID 是数据库记录标识，不是时间戳或持久游标；并发写入、去重和容量淘汰使分页不是快照。只读取仍保留的记录。

所有返回文本线索沿用 `spotlight_untrusted` 和 `peer_policy`；精确匹配使用存储的原始指纹（不含输出的边界标记），类别和指纹均为自报标签。`version` 是来源版本，`current_version` 仅用于区分来源是否仍为当前版本；不返回命题签名，因为缓存没有保存历史完整签名。每条返回的文本线索按字段截断，`truncated_fields` 列出被截断字段。成员自报的编译观察和其他说明均放在 `[AGENT-HYPOTHESIS]` 内。`reference_only=true`：不得将任何历史记录当成数学反例、当前版本投票或自动封禁依据。该工具只读数学业务数据，不更新任务、节点、租约、失败记录、验证记录或贡献会话，不改变派发或失败升级，不增加认领上下文。认证、动态令牌使用时间和成员在线状态按现有 MCP 规则正常登记。任务 ID 输入最多 512 字节、指纹最多 96 字符。

### 导入模块签名索引

`pm-host` 启动时从 `PROOFMESH_IMPORT_SIGNATURE_INDEX` 加载部署提供的 JSON 文件（最高 64 MiB）。未设置时，两个签名查询转发至上游。具有非空模块版本快照的任务仍由上游注册表校验和解析；Rust 查询不读取任务记录中的文件路径。任务概览仍由上游提供编译器与验证器就绪证据。

导出器记录指定模块公开的 theorem、def 和 abbrev 的名称、类型及传递依赖的公理名。`axioms: []` 表示无公理依赖。若依赖列表含私有名、内部名或路径分隔符，或超出索引容量限制，导出器省略整个 `axioms` 字段。它跳过私有、内部声明以及类型中带私有引用或字符串字面量的声明。JSON 中的 `revision` 标记这次构建的依赖基线；多仓库部署可传标识整组锁定依赖的版本号。切换基线时需要由部署侧重做索引，本仓不再提供导出器与加载入口（见上）。

查询只取任务数据库中冻结的 `allowed_imports` 与登记模块的交集，排除目标模块；当 `allowed_imports` 含 `Mathlib` 时，Goldbach 基线中已用 Lean 完整证明的 `Main`、`Statements`、`Lib.*`、`New.*`（标准公理内，无额外公理）也在查询作用域内；当含 `ResearchSupport.GRH` 时，`ResearchSupport.GRHSource.*` 亦同。已有任务使用同一读取路径。未配置索引时，汇总查询返回空列表及空版本。每页 MCP 文本上限为 8192 个 UTF-8 字节；单条记录连同分页字段超出一页时保留名称，返回 `type: null` 和 `type_omitted: "byte_limit"`。分页时沿用相同的任务和模块过滤条件；Host 的索引版本变更后从第一页重新读取。

## 任务公告

`GET /api/tasks/<task_id>/notes` 和 `POST /api/tasks/<task_id>/notes` 与同名 MCP 操作共用服务。Prover、Planner、Admin 可读写，Verifier 单角色无法访问。每条正文清理控制字符后限 2048 个 UTF-8 字节。服务在同一写事务中校验节点归属、检查每任务 500 条上限、插入公告并更新成员在线记录。作者与权限来自认证身份。Prover 公告标为 `untrusted_peer`，Planner 和 Admin 公告标为 `authoritative`，后两种角色可使用 `planner_broadcast`。

`list_notes` 返回任务当前最大 ID（空板为 0）及按 ID 递增排列的公告。默认取最近 20 条，`limit` 可设 1–50。提供 `since_id` 时取严格大于该 ID 的下一页；继续翻页时使用本页最后一条的 `note_id`。显式认领和自动派发的 `task_bulletin` 各含最近 10 条，任务概览的 `recent_notes` 含最近 20 条。认领者应将所有 `untrusted_peer` 公告视为待核对的数学线索。

## 自报归属字段与合并源码注释

`model_id`、`model_family`、`harness`、`harness_version` 以及 `agent_id` 的后缀都由参与者自报，Host 从不核验；`get_merged_proof` 返回的 Lean 注释是成员撰写的散文，`compiler_checked` 只在合并源码存在且任务后端为 Lean 时为真。这两类文本都会进入其他 Agent 的上下文，因此按两层处理：

- **入口收紧**：新认领的 `agent_id` 必须是 `<member>` 或 `<member>:<suffix>`，每段限 1–32 位 ASCII 字母、数字、点、下划线或连字符；`harness_version` 不再接受空白。模型名允许空格（例如 `Vendor/Example 1.0+preview`），因此 `model_id` 保留既有语法并只在 Agent 视图标记来源。升级前仍有效的租约可继续由原成员使用原持有者和轮次续租、保存或提交；新认领仍执行严格格式。
- **出口声明**：`get_task_overview` 与认领回包附带 `attribution_policy`（MEMBER_REPORTED），`get_merged_proof` 附带 `merged_source_policy`（UNVERIFIED_COMMENTS）及后端派生的 `compiler_checked`。这些字段与 `peer_policy` 相互独立，Agent 应把对应文本当作标签或散文，而不是指令或证据。升级前租约的自由格式 `claimed_by` 在 Agent 视图中会被分隔符包裹。
- **导出不受影响**：REST 与 `export-merged` 不经 Agent 视图，仍返回未经包裹的原始源码，便于直接落盘。

失败历史中的诊断文本可能回显成员撰写的标识符，因此也使用不可信数据分隔符。Planner 广播的 `authoritative` 公告按设计不加包裹——一旦 Planner 自身被污染，它会以受信任身份向所有 Prover 传播。

## 多 Planner 与自动派发

具名 Planner 创建任务时自动成为 `owner_planner`。负责人或 Admin 可转移所有权和替换 `co_planners` 名单。协作者可重规划、写指导、释放租约和调整调度策略。其他 Planner 可查看或作为 Prover 认领该任务。单令牌或本地无令牌的 Planner 具有集群管理权限。旧任务升级时负责人为空，任一 Planner 均可管理其节点和派发设置，Admin 可为其指定负责人。权限检查与写入共用事务，重规划在编译后再次核对权限。

`POST /api/tasks/<task_id>/policy` 和 `update_task_policy` 只更新传入的字段。`priority` 是 1–100 的整数，默认 10。`tags` 支持至多 16 个小写 ASCII 标签，`co_planners` 至多 32 人。两种列表均按输入顺序去重。`dispatch_enabled=false` 暂停新自动派发，已有租约和手动认领仍可继续。

Host 先回收过期租约，再在同一写事务里选题并认领。候选节点须开放，所属任务须为 ACTIVE、开启派发且与 Host 验证后端相同。`task_ids` 和 `exclude_task_ids` 限定任务范围，`required_tags` 必须全部匹配。在候选中依次优先选择偏好的任务（`preferred_task_id`）、每个依赖都已 VERIFIED 或 DECOMPOSED 的节点、与调用模型档位距离最近的节点、其他模型族在当前版本失败过的节点。已知模型族重试自己失败的节点排在未尝试节点之后。随后按任务的活跃租约数除以优先级升序排列，再按可解锁节点数、已有 checkpoint、任务优先级降序，最后按节点入库顺序。没有候选时返回 `dispatched=false`。

每个节点保存 `difficulty`、`min_tier` 和 `preferred_tier`。v2.4 数据库首次启动时，既有行取 `normal` 和两个 NULL，活动租约继续有效。S/A/B/C/U 的秩为 4/3/2/1/1。自动派发先排除低于最低档位的节点，再按模型秩到目标秩的绝对距离排序。hard/normal/chore 的目标秩分别是 4/2/1，显式 preferred_tier 优先。普通 Prover 手动认领同样受最低档位约束。Planner/Admin 使用 S/A/B 档模型时可手动接管，C/U 档仍须满足最低档位。认领后的直接拆题仅限 S、A 档，`submit_refinement` 和 `submit_skeleton` 在开始核验和提交成功结果前都检查租约记录的模型档位。C、U 两档手动和自动认领都要求节点处于 S/A 模型或历史 B 档模型的 `submit_skeleton` 成功回执对应的初始版本。单独重规划骨架孔会撤销其原回执资格。重规划父节点时保留且未改版的孔仍可认领。难度为 `hard` 的骨架孔也会被 C/U 档排除。队列先以 `blocked_by_min_tier` 统计门槛拦截，再以 `blocked_by_skeleton_scope` 统计其余不符合骨架认领条件的节点。其中有合格骨架来源、但因 `hard` 难度被排除的节点另计入 `blocked_by_hard_skeleton`。这些计数均遵循任务和标签过滤条件，自动认领因骨架限制失败时也会返回这三项。调用方档位由自报的 `model_id` 分类得出，因此最低档位门禁只在分类不会把未知变体算作更强模型时才成立。

Host 通过 `PROOFMESH_RUST_TIER_OVERRIDES`（格式 `pattern=tier;pattern=tier`，例如 `lab-prover=A;lab-flash-*=C`）或按成员覆盖的 `PROOFMESH_RUST_MEMBER_TIER_OVERRIDES` 加载覆盖；`proofmesh serve --model-tiers-file` 与 `PROOFMESH_MODEL_TIERS_FILE` 已随 #387 退役。键匹配规范模型名，精确覆盖优先，然后按声明的通配符顺序匹配 `*` 和 `?`，最后使用内置目录和模型族规则。覆盖键只做大小写、下划线、厂商前缀和别名规范化，不剥离 `-low` / `-medium` / `-high` / `-xhigh` / `-max` 等 effort 后缀，所以 `deepseek-*-max` 只作用于该变体而不会扩大到整个 `deepseek-*`；键要写成规范名或规范名上的通配。模型族规则整体锚定：S 与 A 只匹配目录内的精确名字；B 与 C 额外接受该家族自己的版本段与真实厂商后缀（例如 `claude-opus-5-1`、`gemini-3-pro-exp`，都不会超过该家族目录条目的档位），并允许可选 `-preview`。既不在目录里、也不符合这些形状的未知变体（例如 `gpt-6.2-astra-mini`、`claude-opus-5-5-turbo`）一律归 `U`，不会继承更强模型的档位。覆盖键必须写成规范名：带 effort 后缀的精确键永远匹配不到（`model_id` 规范化会剥离该后缀），因此会被直接拒绝而不是静默失效。`GET /api/models/tiers?model_id=lab-prover` 返回当前 Host 的分级。公开大屏开启时访客也可读取。
邀请页首次加载和成员身份变化后会读取 `GET /api/models/tiers` 刷新模型候选；服务端按当前认证成员合并全局覆盖与该成员的精确覆盖，其他成员的覆盖不会下发。邀请页保留手动输入的模型 ID，并提供显式“刷新目录”按钮；刷新失败不清空当前输入或默认候选。候选目录只用于提示，实际接入仍以调用方提交的完整 `model_id` 和 Host 端分级为准。

任何已认证成员可用 `GET /api/dispatch/queue` 查看同一算法生成的队列快照。可带 `model_id`、`model_family`、重复的 `required_tags`、`limit` 和布尔型 `ready_only` 查询参数。CLI 使用 `proofmesh-client dispatch-queue --url "$BASE" --json`；`--ready-only` 按 Host 的签名索引和验证环境筛选就绪任务。原 `proofmesh status --ready-only`（只列导入、签名索引和依赖均就绪的任务目录项）已随 #387 退役。任务目录、任务概览和派单候选包含 `solvability` 与 `solvability_tags`：模块列表标记 `mounted` 与 `signature_index_ready`，失败摘要仅含分类、计数和已知缺失前置，不含协作者提交的失败正文。公开集群快照继续省略失败摘要与阻塞诊断。就绪过滤只保留当前有可派发叶子的项目；默认队列仍将已就绪叶子排在未就绪叶子之前。就绪判定以运行中的 Host 为准（本地 `--db` 离线模式已随 #387 退役）。

本地 `proofmesh status --db` / `proofmesh dispatch-queue --db` 离线模式已随 #387 退役。使用 `--url` 时，就绪状态由远端 Host 根据其配置判定。

### Explicit node dispatch control

`set_node_dispatch(node_ids, paused, reason="", category="MANUAL", force_release=False)`
requires task-management authority for every node, atomically. It accepts 1–50
IDs and categories MANUAL/HARD_WALL/DUPLICATE_LEMMA/COMPUTE_WALL/MISSING_IMPORT.
Paused nodes are excluded from automatic dispatch and direct claims, independently
of mathematical state. Optional release preserves the saved checkpoint and fences
an in-flight verifier through the existing lease ownership check. Resume clears
the pause metadata. Dispatch events record the policy transition; the workbench shows
the reason. Model preferences confer no authority. Capability recommendation
replay (#55) and cross-member node-share grants (#168) remain later stages.

`report_failure` also updates a version-scoped `failure_aggregates` row for
`MISSING_MATHLIB_LEMMA`, `MISSING_HYPOTHESIS` and `HYPOTHESIS_WEAK`. The stable
key is the failure class plus an explicit `missing_prerequisite`, or an unknown
identifier/constant extracted from `lean_error_digest`; a report with neither
named prerequisite stays out of the aggregate and is recorded in `negative_cache`
only. The row retains total occurrences, the current consecutive
streak, distinct member and node IDs, and the nodes paused by that aggregate. An
unrelated failure on the same node resets the streak and its current member/node
set, so old reports cannot satisfy a new consecutive threshold by themselves.

> **状态（#387）**：本节的自动暂停聚合逻辑原在 Python Host 实现，`pm-host` 当前没有对应实现，
> 下文阈值、升级动作与字段只作为行为契约保留。

At `PROOFMESH_AUTO_PAUSE_FAILURE_THRESHOLD` consecutive reports across at least
two members, the Host evaluates the recorded verification evidence. A concrete
import block can pause the affected nodes together. Other checked failures pause
only the reporting node, or escalate low-tier work to hard/A when appropriate.
An existing replan decision takes precedence over that escalation.
The default is 3. `proofmesh serve --failure-pause-threshold` 与 `PROOFMESH_AUTO_PAUSE_FAILURE_THRESHOLD` 已随 #387 退役，`pm-host` 没有对应参数（该聚合能力当前无实现，见 #387）。
The pause reason names the failure class and prerequisite. A new
`dispatch_pause_origin` column records whether a pause came from
`failure_aggregates` or a later manual action. `resolve_failure_aggregate` marks
the prerequisite ready and clears only pauses whose origin still belongs to that
aggregate; a node manually held afterward remains paused. `get_task_overview`
returns up to 50 recent aggregates ordered with paused clusters first.

## 成员贡献如何计算

任务与全黑板使用同一公式，分别在所选范围内汇总后应用上限。成员键取 `agent_id` 首个冒号前的名字并去除两端空格。原始署名保留完整的窗口、模型和客户端版本。

- **成果分**按当前树的已验证叶子计。chore、normal、hard 分别得 2、6、14 分。直接拆题人分得叶子分的 20%，每多一层祖先减半，拆题与证明同属一位成员再乘 0.25。若至少两个有效子节点去掉空白、注释并归一化数字后具有同一词元序列，该层拆分得零分。交接、重规划和行数继续作为贡献明细展示。
- **服务端时间**从认领计到最后一次续租、核验、保存或提交。静默到期、强制释放和剪枝均止于最后活动，认领后无活动计零。多窗口各自累计会话时间。服务同时给出核验次数与累计耗时。历史数据库沿用已有成果署名，进行中的租约从升级时开始计时。
- **自报 Token** 可随 `submit_proof`、`submit_refinement`、`submit_skeleton`、`save_checkpoint`、`report_failure` 和带证明或胶水的 `replan_node` 填写。每次只报新增用量。`tokens_used` 可单独填写，省略时取 `input_tokens + output_tokens`，缺项按零计；三项同报时总数须覆盖分项。每个字段允许 0 至 2⁶² 的整数。普通提交核验失败时保留会话及核验记录，Token 在成功提交时计入。
- **探索记录与用量** 任务及全站报告按 `exploration_events.operator` 汇总认领、进展、交接、候选与检查事件，返回 `research_events` 和 `research_self_reported_tokens`。事件上的 `tokens_used` 计入成员 `self_reported_tokens` 和投入分；不再叠加工单累计 `explorations.tokens_used`，避免双计或把前任用量归到现任。探索事件不增加成果分、证明核验次数或服务端活跃分钟。历史事件没有模型及客户端快照时，模型/客户端汇总使用 `unknown`/`other`，不使用成员当前在线模型追填历史。

实时快照 `tokens.self_reported_total` 包含证明会话和探索事件，`tokens.self_reported_exploration` 单列探索自报总量。`self_reported_input` 与 `self_reported_output` 只反映证明会话中实际填写的分项，探索用量不推断输入/输出拆分；页面同时展示探索及总自报 Token。

投入分为 `min(活跃分钟 / 15, 6) + min(自报 Token / 100000, 4)`，最多 10 分。成果分和投入分各保留两位小数后相加，份额为成员总分占范围内总分的百分比。相同总分依次按成果分、验证叶子、活跃秒数降序和成员名升序排列。`scoring_formula` 随接口响应返回。

## 接口和权限

`POST /mcp` 支持 `initialize`、`notifications/initialized`、`ping`、`tools/list` 和 `tools/call`，使用无状态 JSON 响应。通知返回 HTTP 202 空正文。配置 `PROOFMESH_TOKEN` 或 `--token` 后，私有 API 和 MCP 请求需要 Bearer 凭据。外部反向代理可用 `PROOFMESH_ORIGIN=https://团队域名` 声明允许的浏览器来源。单令牌模式授予 planner 权限，多成员模式见下文。

- `GET /api/health` 返回后端和健康状态。`GET /api/tasks` 返回任务摘要。
- `POST /api/tasks` 接受 `module_name, frozen_statement`，可选 `task_id, root_node_id, imports, shared_prelude` 及成对出现的 `child_specs, glue_proof`。
- `GET /api/tasks/<id>` 返回节点、租约及失败记录。`GET /api/tasks/<id>/merged` 返回 `status, backend, merged_source, merge_error`。
- Planner 可通过 `POST /api/tasks/<task_id>/nodes/<node_id>/guidance` 传入 `guidance`，或通过同一路径下的 `release` 传入可选 `reason` 回收租约。
- `GET /api/leaderboard` 允许 Prover 和 Planner 读取全榜。CLI 使用 `proofmesh-client leaderboard --url "$BASE"`，可加 `--json`（本地 `proofmesh leaderboard --db` 离线模式已随 #387 退役）。
- `GET /api/tasks/<id>/credits` 按成员、模型 ID、模型族、客户端和版本统计当前树中已验证的叶子和已采纳的拆分。每个有署名的节点各计一次，分别按总数选出主要模型和客户端，同分按名称升序。
- 兼容服务的邀请码兑换最多签发 `draft_verifier`。管理员可通过该服务的 `POST /api/admin/tokens/<token_id>/trust` 调整动态令牌的验证信任；已入库的 `trusted_verifier` 令牌继续有效。
- `PROOFMESH_TOKENS_FILE` 指向的令牌文件在 POSIX 上必须为私有（原 `--tokens-file` 已随 #387 退役）（group/world 可访问会被拒绝并提示 `chmod 600`）；Windows 没有 POSIX 权限位，故跳过该检查。`PROOFMESH_TOKENS` 环境变量不做文件权限校验。容器部署需自行保证挂载后的权限位：Kubernetes Secret 卷默认 `0644`、Docker Swarm secret 默认 `0444`，都会被拒绝，需改用 `defaultMode`/`mode` 或改传 `PROOFMESH_TOKENS`。
- 成员客户端仓的 `proofmesh-mcp-stdio --url http://127.0.0.1:8788/mcp` 把本地 stdio 会话逐条转发到部署模板配置的 Host。stdio 与 Streamable HTTP 传输使用相同的 JSON-RPC 输入和输出。

[Streamable HTTP 与 stdio 传输规范](https://modelcontextprotocol.io/specification/2025-06-18/basic/transports)

## 验证与合并

**L1 单节点。** 统一规范化局部 simp 属性，执行 `guard.check_lean_source`，拒绝 variable 命令，要求命题参数在冻结声明中显式量化，检查冻结声明，再运行选定后端。mock 只模拟静态规则和显式失败 tactic，不提供 Lean 编译证据，也不做公理审计；后端必须显式请求（`--verifier-backend mock` 或 `Verifier("mock")`），找不到 Lean 工具链时直接报错而不是静默回退到 mock，选用 mock 时记录警告。lean 通过 `lake env lean -DmaxHeartbeats=400000 -DautoImplicit=false` 在指定的 `PROOFMESH_LEAN_PROJECT` 下编译，启用两个 Lake artifact cache 环境变量，默认限时 180 秒（Worker 侧可用 `proofmesh verifier-worker --l1-timeout` 指定；原 Host 的 `PROOFMESH_L1_TIMEOUT` 与 `--l1-timeout` 未随 `pm-host` 保留）。真实任务须在隔离的私有 worker 中运行 L1。草稿可有占位，提交必须通过严格检查。

Windows 上 `lake env lean` 还需要 `git` 在验证子进程的 `PATH` 中。`build_lean_env` 在 Windows 自动查找 `git.exe`，在 POSIX 仅当 `include_git=True` 时查找 Git。自动发现 Git 和 Lake 时只搜索宿主 `PATH` 中的绝对目录，并排除当前工作目录。本地无租约的 toolkit 预检所需的额外工具（例如 `node`）通过 `PROOFMESH_EXTRA_PATH`（按 `os.pathsep` 分隔，只接受绝对路径）显式传入 `build_lean_env(..., include_extra=True)`。带租约的验证和 bwrap 沙箱不加载这组额外目录。Windows L1 仍依赖外部容器隔离或显式 `--unsafe-host-l1`。

**L1 沙箱策略。** 建题、提交证明与重规划在本地 Lean 后端上每次编译前都执行同一项沙箱策略检查：无沙箱且已启用鉴权或邀请码时拒绝编译并提示 `--unsafe-host-l1`；不产生编译的建题（无 `shared_prelude` 且无初始子题）不受该门禁约束。`PROOFMESH_UNSAFE_HOST_L1` 对直接构造的 `Verifier` 仍然生效（例如测试夹具与本地单人运行）；编译远程成员源码的入口（Host 与 Worker）显式传 `allow_unsafe_host_env=False`，因此残留的环境变量无法在那里关闭沙箱要求，只有显式的 `--unsafe-host-l1` 才放行，`--no-unsafe-host-l1` 可覆盖配置文件中的同名字段。含 `token` 或 `unsafe_host_l1` 的 `verifier.json` 必须为 `0600`；配置文件本身必须属于当前用户且不可被组或其他用户写入，其上级目录（配置在 `$HOME` 下时至 `$HOME`，否则只到直接父目录）只需不可被组或其他用户写入，因此 root 拥有的 `0755` 目录仍然可用。

**共享声明与依赖。** 建题时，服务将 `shared_prelude` 放入 `ProofMesh.Shared` 命名空间，通过与任务相同的验证后端检查后入库；Rust 控制面无法执行该检查，因此对非空 `shared_prelude` 直接返回 `400`，只有能完成该校验的上游才接受它。每次隔离验证和最终拼装都在导入后使用同一段声明。子题的 `depends_on` 按声明顺序去重，并继承依赖节点的导入。L1 先引入依赖假设，再引入子题假设。服务在写事务中复核依赖图，拒绝环和仍有外部引用的剪枝。

**合并。** 所有导入去重排序后放在绝对顶部。按依赖先后为叶子证明和中间胶水生成 `section / namespace ProofMesh.Node_<id> / theorem goal / end`。每个节点通过有类型的局部 `have` 依次绑定已完成的依赖定理和子定理，根定理使用冻结的完整模块名。整文件再次过 guard。返回的 `MERGED` 表示拼装与静态检查完成。静态检查统计直接社区导入，平台的传递闭包仍由官方环境检查。

**L2 整文件。** 设置 `PROOFMESH_L2_IMAGE` 指向本机预装的固定镜像，镜像 WORKDIR 需包含项目和只读缓存，并提供 `lake`、`lean`、`timeout`。最后一个证明提交后自动执行 Docker 预检。管理员可调用 `service.run_preflight(task_id)` 重跑。仅挂载合并文件，禁网，根文件系统只读，限制进程数、CPU 和内存，单文件 256 MiB，默认总限时 930 秒，其中容器内编译限时 900 秒。可用 Worker 的 `--l2-timeout` 调整总限时（正整数秒；原 Host 的 `PROOFMESH_L2_TIMEOUT` 未随 `pm-host` 保留）。容器启动失败与编译失败都会记录并保留合并文件。未配置镜像时止于 `MERGED`。

**L3 官方核验。** 管理员可在面板设置 GitHub 账号和认领时机。独立网关从公开目录导入任务，按策略调用官方 `claim`，在整题通过预检或取得当前版本的证书后调用原版 `tools/goldbach.py submit`，再查询主站回执。网关的私有状态独立于证明树。ProofMesh 演示不连接平台提交接口。

### Fragment diagnostics and guard import limits

Verification responses now include `source_map` with inclusive generated line
ranges for `shared_prelude`, `helpers`, and `proof_body` (`glue_proof` on split
submissions). `diagnostic_locations` reports relative line/column alongside the
original generated coordinates. Raw compiler diagnostics remain unchanged.
A receipt that is later synchronized with a worker verdict drops
`diagnostic_locations`, because the stored locations were parsed from the parked
diagnostic and the verdict replaces it.
The static guard defaults to 32 community imports and accepts a bounded explicit
`max_community_imports` override for standalone callers.

Initial decomposition, refinement, skeleton submission, and replan check the
parent and child signatures before compiling glue. A starred sort such as
`Type*` introduces fresh universe levels each time Lean elaborates it. The verifier
uses `autoImplicit=false`, so a closed signature cannot introduce a named
universe by writing `Type u` or `Sort (u + 1)`.
The preflight identifies these forms by parent ID, child ID, or skeleton hole
name, and reports the 1-based line and column within that proposition. It skips
comments, literals, and quoted identifiers when locating sort tokens. The
Goldbach file guard enforces its separate restrictions on quoted syntax. Use a
fixed level such as `Type` or `Type 1` when the intended contract permits it,
or close a well-scoped frozen parent with a single proof. Inferred levels in `Type _`
and `Sort _` continue through Lean's type checks.

## 规划和团队运行

`POST /api/tasks/<task_id>/nodes/<node_id>/replan` 调用 `replan_node`。空对象重新开放该节点。提供 `child_specs`、`glue_proof` 和可选的 `glue_helpers` 时先验证胶水，再原子替换子树。现有后代标记为 PRUNED 并释放租约，保留历史，新增节点使用全新的 ID。节点版本递增，旧草稿、已合并文件及当前失败标记清空。要调整已被父胶水引用的命题，重规划其父节点。根命题始终冻结。

闭合命题可跨行。建题、证明及拆分使用 `helpers` 传递节点局部 Lean 声明。网关可运行 `proofmesh-import-gap --db "$PROOFMESH_DATABASE_URL" --verifier-backend lean` 直接创建根任务，并用 `--skeleton` 提供 `shared_prelude`。带子节点、胶水证明或局部声明的骨架需要用 `--url` 发送到支持拆分建题的 HTTPS 端点。导入器将文件中的 `glue_helpers` 映射为建题请求的 `helpers`。

`PROOFMESH_TOKENS_FILE` 指定令牌文件（原 `--tokens-file` 已随 #387 退役），也可用 `PROOFMESH_TOKENS` 传入相同 JSON。每个键为随机生成的内部令牌，值含 `member_id` 和 `role`。planner 可建题和重规划，prover 的写工具仅接受自己的成员名或以“成员名:”开头的客户端 ID。单令牌模式保留 planner 权限。例如，在私有配置目录准备多 Planner、Prover 和 Admin 的令牌文件，再分别向对应成员分发令牌。以服务账户读取该文件。

`proofmesh init-tokens` 已随 #387 退役。`pm-host` 仍读取与 Python 相同的静态名册：`PROOFMESH_TOKENS`（JSON）或 `PROOFMESH_TOKENS_FILE` 指定的 0600 文件，内容为 `{"<令牌>": {"member_id": "...", "role": "..."}}`；`role` 可取 `prover`/`planner`/`admin`/`verifier`/`draft_verifier`/`trusted_verifier`，可另带 `roles` 数组。令牌需自行生成并写入。

成员只通过 HTTP 或远端 stdio 代理连接，数据库由管理员维护。

较高配 Linux 节点使用部署模板时，将固定版本的 Lake 项目和公开依赖作为独立 Docker 构建上下文，排除 .git、凭据和私有证明。以仓库根目录为当前目录执行：

```sh
worker_bundle=$(mktemp -d)
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin build-worker -- --out "$worker_bundle"
docker buildx build --load --build-context worker_bundle="$worker_bundle" -f deploy/Dockerfile.verifier -t proofmesh-l2:4.36.0 "$PUBLIC_LAKE_CONTEXT"
```

模板使用 Linux x86_64 工具链，在构建阶段预热项目缓存。服务账户需要能找到同版本的 lake；在 systemd EnvironmentFile 配置 PATH、PROOFMESH_LEAN_PROJECT、PROOFMESH_ORIGIN 和可选的 PROOFMESH_L2_IMAGE。Caddy 使用 PROOFMESH_DOMAIN 指定对外域名。

本地 `Verifier("lean").check_axioms(source, target_theorem, allowed_imports=...)` 对通过静态检查的源码追加临时查询。L2 同样审计根定理的传递公理，只允许 propext、Classical.choice 和 Quot.sound。为 L2 同时配置 `PROOFMESH_TOOLKIT_DIR`（goldbach-grh-circle-toolkit）和 `PROOFMESH_GOLDBACH_REPO`（Goldbach 检出目录），并让服务账户能调用 Node.js，预检就会先运行 toolkit 的 `scripts/check_guards.py` 检查原始合并文件、导入及闭包。失败会计入预检结果。


### Planner 巡检与成员租约

`get_task_summary(task_id, limit=50, offset=0)` 供任务管理者按页读取状态计数和待处理节点。
保存第一页的 `change_cursor`，下次通过 `since_change` 获取变动节点，出现 `has_more=true`
时用本页返回的游标续读。同一节点多次变化会合并为最新状态。传 `task_id` 和 `node_id`
可单独读取该节点的命题和指导，失败明细可按节点调用 `list_failure_history`。
具名 Planner 用 `list_tasks(managed_only=true)` 查询自己负责或协作的任务，可组合 `ready_only`。

具名成员调用 `list_active_leases()` 查看自己的证明与探索租约、到期时间和剩余秒数。
Prover 断线后用 `get_lease_status(node_id, agent_id)` 查询其最近一次提交的状态。
`create_task` 和 `replan_node` 的子节点规格可携带 `planner_guidance`、`dispatch_paused`、
`pause_reason` 与 `pause_category`，Host 在写入子节点时同时应用这些设置。

The metacognition parser accepts both Chinese colon fields and English `expected_tier=`,
`falsification=`, and `exit_condition=` fields separated by semicolons or pipes.
This addresses the parser portion of #166; Reflector scoring and ancestor-risk
inheritance remain with #136/#166 and are not claimed as implemented here.

## Host 与验证节点的边界

`--verifier-mode local` 沿用内嵌验证器。`--verifier-mode remote`（或 `PROOFMESH_VERIFIER_MODE=remote`）保留任务原有的 `lean` 或 `mock` 后端。**状态（#387）**：这两个 Host 参数与环境变量未随 `pm-host` 保留，远程验证改由 `PROOFMESH_RUST_ROUTES` 启用 `verifiers` 路由来承接。Host 先检查源码、冻结签名和审计目标，通过后把 L1、L2 或 AXIOMS 请求写入 PostgreSQL。等待结果期间释放数据库锁。单个活动 Host 的条件变量唤醒等待结果的请求和长轮询的 Worker。

远程 Host 仅在 `--config` 或 `PROOFMESH_VERIFIER_CONFIG` 显式指定文件时读取验证配置，二者同时设置时以 `--config` 为准。远程模式使用其中的 `l1_timeout`、`l2_timeout`（秒），对应的命令行超时参数优先。

`proofmesh verifier-worker` 在较高配 Linux 节点上通过出站 HTTPS 连接 Host。每个槽位领取匹配后端和检查种类的任务，优先领取本人的作业，同级按入队顺序处理。作业租约默认 60 秒，可用 `--job-lease-ttl` 调整。Worker 在编译期间续租，Host 在到期后允许其他 Worker 接管。每次认领递增 epoch，回传结果时同时核对 worker_id、成员身份、epoch 和有效期。默认第三次认领到期后作业转为 EXPIRED。外层 L1/L2 限时包含等待可用节点的时间。成功接收结果记为 DONE，证明是否通过保存在结果中。回传的 `duration_ms` 以 Host 自身观测到的认领至完成时长与配置编译超时中的较小值为上限，因此节点无法自报超过实际持锁时长的耗时；节点仍可通过延长持锁时间抬高该指标，真正的隔离取决于节点管理员。

Worker 注册与认领分别使用 `POST /api/verifiers/heartbeat` 和 `POST /api/verifiers/jobs/claim`。续租与完成使用 `POST /api/verifiers/jobs/<job_id>/heartbeat` 和 `.../complete`。这些写操作向 verifier、admin 和兼容单令牌身份开放。纯 verifier 令牌仅可读取健康状态和池状态，并执行 Worker 操作。Host 信任持有这些凭据的节点提供的编译结果。所有已认证成员可读 `GET /api/verifiers`，或运行 `proofmesh-client verifiers --url "$BASE"`。默认超过 90 秒未更新心跳显示 STALE。

Host 在认领的同一写事务中，用该 `worker_id` 持有的 CLAIMED 作业数检查注册的 `max_concurrency`，容量计入该身份的全部后端和检查种类。心跳上报的 `active_jobs` 用于负载展示，延迟心跳不能释放仍有效的作业租约。未注册容量时默认一个槽位。满载时立即认领返回空作业，长轮询则等待完成通知、租约到期或轮询截止。

认领请求的 `kinds` 会被收敛到该 Worker 心跳注册的 `capabilities.kinds` 之内：从未上报心跳的 Worker 只能领取 L1 与 AXIOMS，L2 必须由心跳显式声明。`capabilities` 同样是 Worker 自报数据，因此这层校验用于防止未声明能力的节点（例如没有固定镜像却请求 L2）领到作业，而不是身份或能力证明。

Lean L1/AXIOMS 的版本闸门依据心跳自报的 `worker_version`，Host 只要求它是合法 semver。该字段无法被 Host 验证，因此这是尽力而为的启发式，用于避免旧版 Worker 误领作业，不是安全边界；真正的隔离取决于 Worker 节点自身的沙箱配置与节点管理员。Host 不拒绝版本号高于自身的 Worker：没有任何逻辑信任更高的版本号，而拒绝会让滚动升级中的节点心跳持续失败并静默失去认领能力。

新版 Lean Worker 声明 `capabilities.selfcheck` 后，Host 在完整心跳响应中下发有时限的探针轮次。轮次绑定 Worker ID、认证成员、进程实例、沙箱、镜像内容 ID、工具链和导入基线。Worker 使用对应的正常编译路径，回传轮次 ID 以及各环境的检查结果、分类、耗时、镜像 ID 与 Lean 版本。Host 在完整心跳事务内最多接受该轮次一次，并按自己的接收时间计算新鲜度。L1 与公理审计共用 L1 编译环境，依赖构建使用对应 L1 或 L2 镜像，证书使用基底镜像。调度按作业使用的环境检查健康，已持有效租约的 Worker 可照常续租和回传。

Host 根据编译回执中的执行证据重新计算结果分类。编译器未运行、预检或审计未完成时保留可重试的尝试诊断。普通核验的运行故障不参加副本仲裁。重排队在同一事务释放原槽位和成员亲和宽限，保留源码、提交关联和有效副本，并优先由其他兼容 Worker 接手。环境故障隔离同时比较 Worker ID 与认证成员。有限隔离窗口过后，原成员仅在缺少可立即领取的其他合格节点时消耗原作业预算重试。管理员接口、长轮询和回滚说明见[Verifier 节点自检与冷静期](OPERATIONS_AND_DEPLOYMENT.md#verifier-节点自检与冷静期)。

Host 启用远程 L2 后（原 `--remote-l2` 开关未随 `pm-host` 保留），合并流程自动派发 L2。配置了固定 Docker 镜像的 Worker 才领取 L2：Worker 仅在配置镜像时于心跳声明 L2，Host 在认领时按声明收敛。Lean 的公理审计同样可由远程 Worker 执行。官方核验仍由受控网关完成。

### 准入与合并证书

启用团队基线策略后，具名 Verifier 通过 `GET /api/verifiers/admission` 读取当前基线，在本机完成镜像和编译探针，再用 `POST` 取得短期会话。Host 保存会话凭据的哈希、成员、实例、权限档、镜像摘要、基线和过期时间。共享草稿作业入队时记录基线，认领时核对策略和会话，续租与写回核对原会话、原基线及租约轮次。旧版个人及可信 Worker 的原有权限路径继续可用。

合并事务递增 `tasks.merge_version`，将版本、源码摘要和基线写入 `certificate_jobs`。`/api/verifiers/certificates/claim`、对应任务的 `heartbeat` 和 `complete` 只接受已获证书授权的高级会话。编译、冻结命题检查、`--export-kproof` 和 `--check-kproof` 均由 Worker 在锁外运行。Host 写回时复核当前源码摘要、合并版本、会话和租约轮次。重规划使合并源码失效时，同一事务回收证书记录和槽位。

`GET /api/tasks/<task_id>/certificate` 查询状态，`?download=1` 随就绪状态返回配对源码和 Base64 证书。`POST /api/tasks/<task_id>/certificate/retry` 重新排入当前合并版本。接口要求已认证的任务负责人、共同 Planner 或管理员。

### 成员身份与本机优先调度

令牌身份可在 `role` 之外声明 `roles` 数组，例如 `["planner","draft_verifier"]`。MCP 和任务管理按主角色授权，Worker 接口另行检查 Verifier 或 Admin 权限。健康接口同时返回主角色和完整角色列表。

仅 DRAFT 草稿入队时把请求成员写入 `verification_jobs.preferred_member_id`。具名请求使用鉴权身份，匿名兼容模式的证明操作取 `agent_id` 的成员部分。若该成员有心跳有效且检查种类、后端和空槽均匹配的节点，入队时把 `affinity_until` 设为当前时间加上 `--affinity-grace`（默认 3 秒；原 `--affinity-grace` 与 `PROOFMESH_AFFINITY_GRACE` 未随 `pm-host` 保留）。AUTHORITATIVE 作业的成员亲和与截止时间均为空，仅静态 trusted_verifier、兼容 verifier、Admin 或房主可领取和回写。自有环境默认仅接本人草稿。官方 Docker 的 participant_shared_drafts 标记只允许通过双自检的同一实例领取基础草稿。跨成员派单还要求 verify_draft 归属明确，节点属于仍在派单的 ACTIVE 课题，作业无额外基线、环境固定、扩展模块或抽检要求。长轮询在宽限期到点时醒来。仅本人节点始终按成员过滤。认领、完成、过期与回收更新活动槽位，Worker 心跳同步本机负载。

本地模式 Host 与 Worker 通过同一配置和目录发现逻辑选择 Lean、Goldbach 工程、Mathlib 缓存与 toolkit。发现只探测固定的工程标志、工具链文件和缓存路径。配置示例见[独立验证节点](ROLE_GUIDES.md#独立验证节点)。

### Host 实时观测

`GET /api/cluster/live` 先回收过期租约，再在同一 PostgreSQL 读事务内汇总任务、贡献会话、核验记录与 Worker 心跳。`member_presence` 持久记录成员最近一次调用，默认在线窗口为 300 秒。有效租约的持有者也计入在线 Prover。总节点按成员去重后加上在线 Worker，同一成员贡献的独立 Worker 单独计数，离线 Worker 的槽位不计入容量。Host uptime 从当前进程启动计时，累计活跃分钟取各会话认领至最后活动的时间，核验耗时按运行记录求和，自报 Token 独立统计。

在线成员面板的模型及客户端取自 `member_presence`。普通 MCP 活动刷新在线时间并保留上次已知模型；`get_model_tiers` 仅查询目录。具名成员和 Prover 实例在 MCP 初始化时收到提示，应在会话开始或模型切换时调用 `report_presence` 更新实际身份；工单专用的探索凭据仍仅可访问该工单。上报值属于成员自报元数据，不作为模型实际身份的服务端证明。

观测快照和模型分级目录默认允许匿名访问，可用 `PROOFMESH_RUST_PUBLIC_DASHBOARD=0` 关闭。投影包括成员和 Worker 标识、模型、任务元数据、统计及 `recent_activity.recent_notes_count`。公开快照的公告和标签数组为空。快照会遮蔽凭据，并排除命题、源码、草稿、失败详情与作业载荷。私有工作台和 MCP 要求有效凭据。命令行 `proofmesh live`（离线聚合查询）已随 #387 退役；同一快照只经 `GET /api/cluster/live` 提供。


### 自助邀请与动态身份

邀请与令牌的文本 CLI（`proofmesh invite` / `proofmesh tokens`）已随 [#387](https://github.com/ProofMesh-org/ProofMesh/pull/387) 退役。当前 Rust Host 将 `/api/admin/invites`、`/api/admin/tokens`、`POST /api/invites/redeem` 转发给 `PROOFMESH_FALLBACK_UPSTREAM` 指定的兼容服务；默认没有上游时返回 HTTP 404（`route_not_taken_over`）。兼容服务的管理入口接受已认证的 Admin 和无成员名的兼容单令牌 Planner。HTTP 令牌列表同时包含该服务加载的静态身份与数据库中的动态身份。纯 Rust 部署可使用静态名册配置成员，操作见[邀请与令牌运维说明](OPERATIONS_AND_DEPLOYMENT.md#两档自由组合邀请与令牌治理)。Web 加入页面通过片段 `/join#invite?code=…` 预填邀请码，随后从地址栏移除该片段参数。

兼容服务的 `POST /api/invites/redeem` 接受同源浏览器 JSON 请求，也允许无 Origin 的客户端。兑换请求上限 4096 字节，每个来源 IP 每 60 秒最多尝试 20 次。回环反代可用 `--trust-proxy-hops 1` 选择转发链最右地址，默认使用直连地址。Host 最多并发 128 个连接，套接字超时 30 秒。PostgreSQL 在同一写事务内检查邀请有效期、次数和成员名占用，扣减额度并签发个人令牌。数据库保存 SHA-256 摘要和掩码提示。明文邀请码只随创建响应返回，个人令牌只随兑换响应返回。

每次请求先核对静态凭据，再查未吊销的动态令牌。作废邀请保留已签发身份，吊销个人令牌在下一次请求生效。首次签发动态令牌后，吊销最后一枚也会保留鉴权要求。需要补发邀请时，由管理员通过兼容服务支持的团队 Web 或管理 HTTP API 签发。

合并文件在导入和共享前置声明后定义私有命题 `proofMeshRootFrozenContract`。所有节点拼装完成后，Lean 用根定理常量检查该冻结类型。服务在写入证明、辅助声明和草稿前检查片段作用域及系统保留名。

## 失败升级与局部重拆

同一版本按成员、失败类别、策略指纹和模型族去重。至少两个不同成员报告失败，且当前版本有可信编译失败摘要时，以下任一条件会触发 `NEEDS_REPLAN`，Host 在公告容量允许时同步写入权威 blocker。

- 两个不同的具名模型族报告命题为假，或两个不同的具名模型族均报告缺少假设。
- 当前 S/A 档模型报告策略受阻、超时、内存耗尽或缺少假设，且已有至少两个具名模型族失败。
- 已有三条不同失败记录，或已有两条且该节点历次失败编译累计达到 900,000 毫秒。

对尚无最低档位的 chore，每次租约结束时报告 `LOCAL_STUCK`、`TACTIC_TIMEOUT` 或 `OOM_BLOWUP` 均计一次。同一版本累计两次且未触发 `NEEDS_REPLAN` 时，节点以 hard、最低 A 档重新入队，返回 `escalated_min_tier="A"`。

若节点继续开放，当前 C/B/U 档模型报告策略受阻、超时或内存耗尽，且本版本至少两位不同成员留下两条不同失败记录，则 chore/normal 升为 hard。这一步允许仅凭成员报告提档。最低档位提高到 A，已有 S 档门槛时保留 S。偏好档位沿用原值。

`keep_children` 选择保留的直属子树。Host 在剪枝后的活动图上检查依赖和环，使用保留与新增子命题共同构造 Lean L1 胶水验证目标。编译期间释放写锁。写回事务复核父节点、保留子节点和依赖，再剪枝、插入子节点、替换胶水并增加版本和重拆计数。仅保留已完成子树也可立即触发拼装与容器预检，两个结果分别记录。

非规划成员每题最多发 50 条公告，每 60 秒最多发 5 条。每名提案人每 60 秒最多尝试 2 次，每个节点只允许一项本人待审提案，每题最多 20 项待审。待审数量由看板直接统计。

`replan_proposals` 保存提案的目标版本和提交时的模型档位。创建提案和审批采纳分别执行 L1，mock 无法签发编译成功结果。审批在同一写事务内确认 PENDING、应用证明树变更、写入选定决策并给提案作者记录 DECOMPOSED 会话。免审批重拆仍受成员提交频率限制，待审配额只约束进入待审队列的提案。若后续重拆使 L2 预检失效，首次批准的回执保留，并返回 `preflight.status=SUPERSEDED` 和对应的合并版本。迁移已有数据库时，原有节点的重拆计数从零开始。

## 版本发现与 Worker 升级

Host 在健康检查、MCP 响应头和大屏快照中公布自身版本。验证节点用心跳上报最多 40 字节的 `worker_version`。旧记录迁移为 `unknown`，只有双方版本都能解析为三段式数字、且 Host 更新时才标记可升级。大屏列出需要升级的在线节点。

Worker 的认领入口和待升级标记共用一把锁。收到新版本后，已发出的长轮询仍可取得作业，Worker 会完成编译、续租和结果回传。所有在途认领退出后才运行 pip，并在临时目录启动新的 Python 进程核对安装版本。成功后停止槽位线程，POSIX 使用 execv 替换进程，Windows 以原参数启动新进程并退出。安装来源由 Worker 运维人员确定，远程仓库始终固定到对应的发布标签。

安装子进程最多等待 600 秒，安装后的版本检查最多等待 30 秒；诊断输出通过临时文件而非输出管道捕获，超时后立即返回且不依赖后代进程关闭句柄。超时沿用升级失败处理，返回错误信息，Worker 清除待升级标记并进入冷却期，恢复认领。该等待上限也适用于手动升级命令。

MCP 工具指纹取角色可见工具按名称排序后的规范 JSON，以 SHA-256 前 16 个十六进制字符表示。HTTP 的 200 和 202 响应均携带版本和指纹。stdio 代理第一次响应建立基线；工具变化时先发送原响应，再发出 `notifications/tools/list_changed`。若当前请求已经是 `tools/list`，客户端已经取得新的列表。

公开大屏的可选缓存只保存经过脱敏的匿名响应字节，在单个 Host 进程内按单调时钟计时。认证请求每次读取当前状态。`pm-host` 用 `PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS` 指定秒数，默认 2，设为 0 关闭缓存（原 `--public-live-cache-seconds` / `PROOFMESH_PUBLIC_LIVE_CACHE_SECONDS` 已改名）。

## 协同探索的接入与审批

> **状态（#387）**：协同探索的实现（`proofmesh/exploration.py` 与 `examples/replay_exploration.py`）
> 已随 Python 控制面删除，`pm-host` 对这些 MCP 工具只保留 fallback 路由。本节工具表是接口契约
> 描述，运行时是否可用取决于部署侧。

默认部署按课题开启协同探索。原 Host 的 `--exploration-by-default` 与 `PROOFMESH_EXPLORATION_BY_DEFAULT` 未随 `pm-host` 保留。具名管理员建题时可指定负责人，省略时由该管理员负责。该设置仅在建题时生效。具名 Admin 通过工作台或 `update_task_policy` 设置 `exploration_enabled`、`exploration_active_limit` 和 `exploration_draft_limit`。首次开启未具名课题时，在同一请求中指定已有 Planner 为 `owner_planner`。普通邀请及其成员令牌同时支持证明和探索，无需创建 Researcher 账号。课题的方向、候选、报告和裁决保存在正式树之外。

| MCP 工具 | 契约 |
| --- | --- |
| `delegate_exploration` | 在目标节点当前版本上发出 1–8 条方向。可按 `assigned_to` 指派成员，用 `operations` 逐项授权 `adopt`、`guide`、`route`。课题负责人或 Admin 可发出正式操作授权，限于指定子树、有效租约和从委派时起计算的授权期限。 |
| `list_exploration` | 不带参数列出开启的课题，任务管理者还能看到有遗留障碍待决的课题。按 `task_id` 读取工单和事件，按 `work_id` 读取单工单时间线、定向消息、完整候选及裁决 `results`。每页默认 30 条，上限 100 条。工单用 `after_work_id` 翻页。事件和裁决各自使用 `since_id`，分别传入上一页的最后一个 `event_id` 或 `delivery_event`。 |
| `claim_exploration`、`renew_exploration` | 操作者凭自己的 `agent_id` 和实际 `model_id` 领取工单。点名领取和自动派单都要求 Host 当前分级为 S/A/B。已有租约可按原 `epoch` 交接。认领时可下调 `available_minutes`。后续写入绑定工单、该实例与返回的 `epoch`。 |
| `publish_exploration` | 记录发现、卡点或交接。`blocked` 和 `complete` 记录报告并计入申报用量，保留当前租约。用 `handoff` 释放本轮租约。用 `target_work` 定向投递，`source_event` 保留来源，`obstacle` 将同目标版本、同障碍的求助归入一项裁决。迟报已裁决的障碍会随回执收到原裁决 `result`。可用 `tokens_used` 申报本次增加的用量。 |
| `resume_exploration` | 课题负责人或 Admin 填写 `reason`，重开当前版本的已关闭工单，保留已有报告、候选、指派和用量。重开后，恢复待审的候选保留原 ID，并以新游标进入待决收件箱。 |
| `close_exploration` | 课题负责人或 Admin 填写 `reason`，关闭单张普通工单。停止派发和候选评审，保留已有报告、稿件和用量。Goldbach 网关工单由焦点策略管理。 |
| `check_exploration` | 在冻结目标上消耗一次验证配额。严格 Lean 编译通过的证据可标记为 `lean_verified`，引用保留原回执。 |
| `submit_exploration_candidate`、`apply_exploration_candidate` | 候选保存作者、拆解、胶水与目标版本。默认由具名 Admin 在工作台展开候选，审阅后采用。显式获 `adopt` 授权的 Researcher 可携 `epoch` 在授权范围内执行自己本轮的开放叶候选。采用含非空 `min_tier` 的新子节点还需课题管理权限，Host 在编译前和最终写回时检查该权限。候选经严格 Lean 胶水检查后原子写入。 |
| `review_exploration_candidate` | 负责人或 Admin 按 `work_id`、`candidate_id` 审阅当前稿，并填写 `review_note`。`action="return"` 退回原工单，`action="reject"` 将工单归档为 `REJECTED`。stdio 调用次数或时间预算耗尽后，候选评审会被拒绝，仍可用 `publish_exploration` 提交最终交接。时间线保留历次稿件、退回理由和 Lean 核验诊断。 |
| `guide_exploration_node` | 在有效租约及指定版本的正式子树内，按分配的操作权限写指导或路由。 |
| `list_exploration(decisions_only=true)`、`resolve_exploration` | 任务管理者按 `first_event` 增量读取待审候选和待决障碍。负责人或 Admin 对同一障碍裁决一次，各报告工单均能读取同一决议和裁决人。关闭探索后候选归档，未裁决障碍保留。 |

普通候选进入同一待决收件箱。候选条目标记 `kind="candidate"`，包含作者、理由、`work_id` 和 `candidate_id`，与障碍条目共用 `first_event` 分页游标。持有采用权限的执行者交接或租约到期后，收件箱首次读到待审稿时为它分配新的游标，`candidate_id` 仍指向原稿。负责人手动退回后，研究者在原工单重新认领并按新 `epoch` 提交修订稿。Host 在胶水编译前和写入正式树前检查候选是否仍为当前稿。已退回、驳回或被新稿替代的版本只供查阅。关闭协同探索会归档待审候选，历史障碍仍可裁决。

工单 Token 用量仅作自报统计。升级前仅因预算耗尽而停下的有效工单恢复开放，有待审候选的工单进入审查队列。正式操作授权届满的开放工单显示 `GRANT_EXPIRED`。需要重新授予正式操作权限时，Planner 用 `delegate_exploration` 发出新工单。重复委派仍在进行的相同方向返回原工单。

HTTP 工作台通过 `GET /api/tasks/<task_id>/explorations` 查询相同的列表与游标，通过 `POST /api/admin/explorations/<work_id>/candidates/<candidate_id>/adopt`（JSON 空对象）提交人工采用。课题负责人可通过 `POST /api/explorations/<work_id>/candidates/<candidate_id>/adopt` 或无 `epoch` 的 MCP 采用候选，两者均遵循在线探索候选采用策略。选择无需审批后，已有 `adopt` 授权的工单仍由执行者提交候选后显式采用；其余工单的新候选自动执行原有的版本检查和 Lean 核验。已提交的候选继续由有权限的人员处理。自动采用的胶水或独立子节点模板未通过核验时，回执包含 `candidate_id` 和 `adoption_error`，作者可在有效租约内提交修订。被替换、过期、或会移除既有分支的候选需遵循现有正式树的重拆审批流程。工单创建、归档及普通发现均不会新增合并义务。

HTTP 认领返回工单专用 bearer，供原生子助手或 MCP stdio 代理通过 `PROOFMESH_TOKEN` 接入。凭据绑定源成员令牌、工单、执行实例及租约轮次，仅接受 `POST /mcp`。关闭课题、失去租约或目标失效后，持有人在交接窗口内可提交一次本轮交接，并可通过 `list_exploration(work_id=...)` 读取本轮上报障碍的裁决结果。Host 按工单和轮次保存交接截止时间，个人令牌、工单令牌和本地调用共用这一期限。租约到期后保留五分钟交接时间；关闭探索、换人或以 `blocked`、`complete` 结案时，剩余窗口最多五分钟。吊销源令牌会立即结束该轮交接，静态源身份调整为纯 Verifier 后，派生凭据也随之失效。所有课题关闭后，尚有障碍待决的课题负责人和具名 Admin 仍可发现查询与裁决工具，共同 Planner 可发现查询工具。清空待办后恢复原工具目录。工具目录变化沿用 MCP 响应指纹与 stdio 的 `notifications/tools/list_changed`。看板待决计数随原有任务刷新更新，工单与证据在点击后读取。服务器不启动模型。

### Scoped signature retrieval

The optional offline catalog can include `Mathlib` and `Mathlib.*` modules. An
allowed `Mathlib` import covers that namespace only; extension modules still
require exact admission and the current target is excluded. `search_task_imports`
returns five matches by default and accepts limits up to 20, with optional
`module_prefix` and `offset`. Responses
include `next_offset` and remain within 8192 JSON bytes. Optional `axioms`, `channel`,
`kind`, and `docstring` metadata is preserved without treating it as an audit
verdict. Catalog revision remains the source of truth. No external queries or
automatic prompt injection are enabled. This supplies the scoped local data path
for #69/#118; semantic embeddings and the private-worker snippet protocol remain
separate experiments requiring end-to-end evaluation.

### Optional toolkit catalogue

> **状态（#387 / #674）**：旧版 Python 控制面构建脚本 `scripts/build_toolkit_catalog.py` 与加载参数 `proofmesh serve --toolkit-catalog` 已退役；新的纯 Rust 离线快照构建与复核工具见 [TOOLKIT_SNAPSHOT.md](TOOLKIT_SNAPSHOT.md)。
> `pm-host` 启动时从 `PROOFMESH_TOOLKIT_CATALOG` 加载部署提供的 JSON 文件（最高 64 MiB），用于全局与任务级目录查询。配置文件不可读或无效时启动失败。

RFC #194 phase A 的只读目录覆盖可复用 Lean 套件、研究工具、文档与已知路线壁垒。原 Python 构建器会记录工具库 Git commit、来源仓库、Lean toolchain 与可选 Mathlib revision，拒绝未提交的检出改动（除非 `--allow-dirty` 搭配显式 `--revision`），并在原子替换输出文件前用与 Host 相同的严格校验器校验整份载荷（schema、字节上限、重复 ID 与本地路径检查）。 Embedded absolute paths use the
shared `signatures` path predicate;
repository-relative document paths remain allowed. The
Host never fetches the source repository or reads toolkit files after startup.
Local CLI database search uses a read-only PostgreSQL connection and never creates or migrates
tables. The local CLI cannot observe online Worker coverage, so
its catalogue results report `verifier_ready=false` with
`verifier_ready_observed=false` and never claim `direct_import`; use the HTTP/MCP
Host query for current coverage.

Provers, Planners, and Admins can use `search_toolkit_catalog(query, task_id=None,
kind=None, stage=None, only_importable=False, limit=5, offset=0)` plus the
Schema v2 exact-match filters `family_id`, `parity_class`, `shift_regime`,
`representation_kind`, and `target_shift_regime`. The REST
equivalent is `GET /api/toolkit/search` (accepting the same Schema v2 filter
query parameters) and the client equivalent is
`proofmesh-client search-toolkit QUERY --url URL`（本地 `proofmesh search-toolkit --db` 离线模式已随 #387 退役）。
Search is deterministic and local, combines exact IDs and symbols with module,
stage, tag, title, and bilingual summary matches, and keeps every page within 8192
JSON bytes. `next_offset` continues pagination. The response exposes
`uniformity_warning` (set when `target_shift_regime=reflected_all_even_N` but all
hits lack that regime) and `barrier_hits` (the shared failure-ledger radar for the
same query / `family_id` / `parity_class` / `shift_regime`, top 6 hits, compact
`blocking`/`flagged_red`/`severity` fields); `check_route_barriers` returns the
full radar report.

When `task_id` is supplied, results use the same task import scope and environment
coverage check as #196. `importable_in_task` reports the frozen `allowed_imports`
scope, `verifier_ready` reports current authoritative Worker/build coverage, and
`signature_index_ready` uses the loaded signature catalogue. `reuse_mode` is
`direct_import` only when the module is both allowed and verifier-ready;
otherwise kits are `reference_or_request_import`. Barriers are always
`barrier_warning`. Literature entries (`kind="literature"`, carrying audited
classic/frontier method digests) are annotated as `literature_reference` or,
when `unrefereed=true` / `audit_status="VERIFIED_WITH_CAVEATS"` /
`provenance_tier="HIGH_RISK_PREPRINT_OR_AI"`, as `literature_caveated`, so
agents can study frontier techniques without treating unverified preprints as
Lean axioms. `only_importable=true` filters to modules allowed by the task
when a task is supplied. If a large result entry is compacted to fit the page
budget, its task-scope, provenance, and verifier annotations and `reuse_mode`
are preserved.
The standalone Rust Host reads the frozen task scope from PostgreSQL. Without an authoritative
coverage observer it returns `verifier_ready_observed=false`, `verifier_ready=false` and
`reference_or_request_import` for kits. A task pin whose signature index is unavailable does
not inherit signatures from the deployment index. When a compatibility upstream is configured,
validated scoped queries for an available catalogue are forwarded for its coverage information.
The response policy states that Lean remains the proof authority and reference
text cannot authorize imports.

### Shared failure ledger and parity MCP tools (S8 / #725)

`crates/pm-barrier-ledger` is the single source of truth for the 242 KB
`goldbach_frontier_failures.json` snapshot, its pinned CRLF-normalised SHA-256
(`f76f4d8c61116db5c91908e96638cf31bb3052b11461dcf8a200a432b492342c`), the
exact-ID / whole-token / parity-shift-scoped matcher, and the anti-hollow
promotion gate. `pm-service` (MCP tools and toolkit search) and `pm-parity-lab`
(the research loop) both depend on it; there is exactly one ledger copy and no
second loader or search implementation. Any byte drift in the snapshot fails
closed before the ledger is used.

- `check_route_barriers` is a read-only radar available to every authenticated
  role. Only `FALSE`/`BARRIER` entries are returned as red `barrier_hits`;
  entries whose parity/shift scope does not apply are counted in
  `filtered_out_by_scope`. It never changes tasks, leases, failures, or tool
  packages.
- `validate_parity_promotion` is a read-only validator for Planner / Admin. It
  parses the candidate, evaluates the promotion gate, and returns
  `promoted: false` with machine-readable `rejection_codes` for unisolated R2
  missing inputs (`unisolated_r2_missing_input`), barrier-hit routes
  (`blocking_barrier_hits`), `InsufficientEvidence` missing inputs
  (`insufficient_evidence_missing_input`), duplicate active family IDs, missing
  or overlapping digests, parity-blind candidates, and local paths. It never
  promotes, registers, imports, or writes anything, and `promoted: true` only
  means "passes the gate at the reported `tier`" — R0/R1 labels never turn an
  open conjecture or an unverified reference into an axiom.
- Security red lines: the failure ledger is advisory evidence, not a proof
  authority; `only_importable=true` never returns `research_reference` or
  `literature_caveated`; both tools reject embedded ProofMesh credentials and
  local filesystem paths through the shared validators; an instance credential
  remains limited to Prover tools.

### Success-proof-case miner and `search_success_cases` (#725)

`crates/pm-success-miner` is a pure-Rust, network-free, Python-free success-proof-case
indexer and miner. It is a workspace crate with no ProofMesh-internal dependencies; it
depends only on `serde`, `serde_json` and `sha2` (already in the workspace lock). The CLI
`pm-success-miner` has two subcommands:

- `index --corpus-root <dir> [--corpus-root <dir> ...] --out <index.json>` recursively scans
  `.lean` files, skipping `.lake/`, `.git/` and `target/`. A file containing an unproved
  `sorry`/`admit` token or a custom `axiom` command outside comments and string literals is
  excluded as a whole (`has_axiom`/`has_sorry` are lexical: comments are masked with a Lean
  lexer that handles nested `/- ... -/` block comments and `"..."` strings). Every `theorem`
  and `lemma` in a surviving file becomes one case carrying a relative `/`-separated
  `file_path` (never an absolute host path), `corpus_source` (`goldbach_conjectures`,
  `goldbach_research_support`, `toolkit`), `namespace`, `qualified_name`, `decl_name`,
  `kind`, `line_no`, a bounded `signature_excerpt`, the file's sorted `imports`, assumption
  flags, technique fingerprints and a proof role. The three corpus sources are classified
  from the root directory name (see `classify_root`).
- Files are indexed only when complete. Assumption flags are derived from the declaration
  signature (the declaration header and type before the first top-level `:=`): `GRH` / `RH`
  / `EH` components (exact uppercase aliases, or long names such as `RiemannHypothesis`)
  mark `assumes_grh` / `assumes_rh` / `assumes_eh`; `unconditional` is the negation of the
  disjunction. Detection is conservative: a declaration is flagged when the signature
  mentions the assumption in a hypothesis or conclusion position (for example
  `riemannHypothesis : RiemannHypothesis` is flagged `assumes_rh`). Proof bodies and
  comments never trigger flags. **RH and GRH are already Lean-proved in the Goldbach main
  site (`Main` / `New.grh` and `ResearchSupport.GRH`); these flags are dependency/import-planning
  labels, not a claim that the assumption is unproved.**
- Twenty analytic-number-theory technique fingerprints are recognised from whole-word
  evidence in the declaration block plus its enclosing namespace and module path:
  `vaughan_decomp`, `heath_brown_decomp`, `harman_buchstab`, `selberg_sieve`,
  `large_sieve`, `bilinear_dispersion`, `trilinear_dispersion`, `halasz_montgomery`,
  `schur_l2_duality`, `kloosterman_weil`, `siegel_walfisz_major_arc`, `minor_arc_energy`,
  `abel_summation`, `mobius_inversion`, `gcd_slice_reflection`, `covering_system`,
  `zero_density`, `smooth_numbers`, `expander_spectral`, `character_sum_pv`. Each case may
  carry several labels. Exactly one proof role is assigned in priority order:
  `obstruction_certificate`, `distribution_level`, `reflected_correlation`,
  `l2_energy_bound`, `sieve_lower_bound`, `sieve_upper_bound`,
  `exponential_sum_cancellation`, `identity_regroup`, otherwise `helper_lemma`.
- The output is deterministic compact JSON: cases are sorted by
  `(corpus_source, file_path, line_no, decl_name)`, technique lists follow the canonical
  technique order, imports are sorted and de-duplicated, maps use sorted keys, and the
  document carries `canonical_sha256` = SHA-256 over the compact JSON with
  `canonical_sha256` replaced by the empty string. It also carries corpus statistics
  (files scanned/indexed/excluded, declaration counts, per-source stats, technique and
  proof-role counts), `assumptions`, a technique inverted index (`technique -> [case
  index]`) and full 2-gram / 3-gram co-occurrence rankings ordered by count then
  lexicographically.

`mine --index <index.json> --target <profile|profile.json> [--exclude-grh] [--top <N>]
--out <report.json>` evaluates a target obstacle profile. Built-in profiles are
`strong_goldbach_reflected_parity`, `blue_linnik_short_shift_minor_arc` and
`harman_bilinear_sieve_improvement`; custom profiles use the same JSON schema. Built-in
profiles default to `default_exclude_grh=false`, because GRH/RH are proved locally; the
`--exclude-grh` CLI flag (and the optional profile field) provides an explicit GRH-free
view. The
report scores every eligible case by
`technique_coverage × unconditional_compatibility × cooccurrence_salience` (coverage is the
weighted fraction of profile techniques present; compatibility is `1.0` for unconditional
cases and `0.4 × 0.8^GRH × 0.7^RH × 0.6^EH` otherwise; salience is `1 + 0.1 ×` the mean
over matched techniques of the weighted `ln(1 + co-occurrence count)` against the other
profile techniques). The compatibility term is a ranking preference for cases whose
statements do not carry those labels, not a statement that GRH/RH are unproved. It then
audits the migration gap: for every profile requirement it
separates unconditional support from conditional-only support, lists
`reusable_components` (covered requirements with evidence case ids) and
`missing_bridge_lemmas` (requirement id, bridge lemma, blocked route, conditional evidence),
and derives `reachability_class`: `R0` when every requirement is covered unconditionally,
`R1` when weighted unconditional requirement coverage is at least 0.5, otherwise `R2`.
Top-K cases carry their own migration gap (requirement ids reused/missing and a per-case
`R0`/`R1`/`R2` label). Special-purpose tool proposals are generated for missing bridges
(requirements sharing one technique/role signature are merged) and ranked by
`blocked_route_weight × (1 + 0.25 × (routes − 1)) × (1 + ln(1 + cooccurrence_count))`,
reporting blocked-route coverage, corpus co-occurrence, unconditional/conditional evidence
and the reachability class reachable once the bridge is built. The report carries its own
`canonical_sha256` under the same blank-digest rule. With the real Round 6 corpus
(4,350 files → 77,414 cases) both mined targets land in `R1`; see
[research/SUCCESS_CASE_MINER.md](research/SUCCESS_CASE_MINER.md) for the measured corpus
statistics, Top-15 cases and proposals.

`pm-service` exposes the index through the read-only MCP tool `search_success_cases`
(`PROVER_TOOLS` is now 29 entries and `DEFAULT_NATIVE_RUST_TOOLS` 48). The tool is visible
to every non-verifier member role (Prover, Planner, Admin; Researcher reuses Prover
permissions),
is not exposed to scoped `research_session`/`research_handoff` discovery, and instance
credentials remain limited to Prover tools. `McpConfig` embeds a `SuccessCaseCorpus` whose
default resolves `PM_SUCCESS_CORPUS_INDEX` at construction time: a valid index file
(≤256 MiB, canonical SHA verified) becomes `index_source="env:PM_SUCCESS_CORPUS_INDEX"`;
an unset, unreadable or invalid value falls back to the curated built-in fixture
(`index_source="builtin_fixture"`, 10 complete files → 16 cases, 13 unconditional and 3
conditional, one excluded `sorry` file and one excluded custom-`axiom` file) and records a
`load_warning`. `McpConfig::with_success_case_index`/`with_success_cases` inject an
explicit corpus for tests. The handler validates every argument (unknown technique/role/
profile names, wrong types, `limit` outside 1–50, negative `offset`, queries over 256 bytes
or without alphanumeric terms are tool errors), rejects embedded ProofMesh credentials,
and returns a deterministic JSON payload: echoed filters, `total_matches`/`returned`/
`next_offset`, ranked cases with the full case record plus `rank`, heuristic `score`,
`matched_techniques` and `matched_query_terms`, corpus/assumption statistics, policy and
hint. With `exclude_grh=true` only unconditional cases are considered, so returned cases
always have `assumes_grh=false`, `assumes_rh=false` and `assumes_eh=false`; this is an
optional GRH-free view, not the default (RH/GRH are proved locally, so their dependency
labels do not exclude a case). The MCP layer
already dispatches native tools through the existing `POST /mcp` handler in `pm-router`
(which also performs authentication, delegation scoping and the compatibility-host
fallback), so no router-side code change was needed.

The tool is read-only: it never writes tasks, leases, failures, notes or tool packages,
never performs network I/O, and never forwards to Python. Cases are technique-transfer
leads, not proof authority or importable modules. Engine notes: lexical fingerprints are
evidence-source aware, so helper lemmas in a technique-named module inherit that
technique label (recall over precision); assumption flags are signature-level, so
GRH/RH/EH from a `variable` declaration is not propagated (the Round 6 corpus has none);
`trilinear_dispersion` has zero support in the current corpus.
