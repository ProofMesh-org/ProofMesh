# 协作工作流、分层派发与贡献榜

制定或复核拆分时，调用无参数的 `get_decomposition_guide` 获取拆题与复核指南。指南包括四档数学难度与三档派发难度的对应、依赖剪枝检查，以及模板、胶水和叶子证明各自的核验证据。原指南文件 `proofmesh/DECOMPOSITION_GUIDE.md` 已随 #387 删除，`pm-host` 侧没有该工具的本地实现，返回值取决于部署侧。

本文介绍 ProofMesh 的闭合引理交接、多 Planner 调度、按模型数学能力派发、自适应重规划、任务公告与贡献计分机制。客户端接入见[成员接入指南](MEMBER_ONBOARDING.md)，集群运维与安全部署见[集群运维与安全部署](OPERATIONS_AND_DEPLOYMENT.md)。

## 掉线恢复与闭合引理交接

若多名成员同时填同一个证明里的 `sorry`，后续成员往往需要还原前面成员留下的局部变量和 tactic 状态。ProofMesh 把每个交接点固定为带完整命题和导入约束的闭合引理：

- 证明者可提交完整证明。S、A 档模型可用 `submit_refinement` 将已认领的目标拆成 2–4 个闭合子引理，提交经 Lean 检查的胶水证明后交给团队继续。B 档模型可用 `propose_replan` 提交拆分提案。
- 默认在认领后 10 分钟内开始验证或保存非空草稿，此后按 25 分钟滚动续租；租约到期后节点自动开放重领；已提交的拆分、保存的 `draft_checkpoint` 与当前版本的失败记录都持久保存在 PostgreSQL 中。
- 用原生 Rust 路径建题时，`shared_prelude` 仅接受空白或省略。HTTP 原生建题拒绝非空声明并返回 400。若已配置兼容上游，HTTP 会把包含共享声明的建题请求交给上游校验。只有完成校验后，才能用 `ProofMesh.Shared.<名称>` 引用共享定义。
- 子题规格中写 `"depends_on": ["sub_1"]` 即可在证明中直接引用 `sub_1` 作为局部假设；两个节点可并行认领，合并器按拓扑顺序输出。

## 多 Planner 并行调度

具名 Planner 建题后成为该任务的 `owner_planner`，可通过 `update_task_policy` 添加已注册的 `co_planners`、调整 `priority`（1–100）或暂停自动派发；Admin 可管理全黑板并转移负责人。

Prover 调用 `claim_next_node` 即可跨多位 Planner 的任务自动领题，指定节点时仍可用 `claim_node`。控制台、`GET /api/dispatch/queue`、`proofmesh-client dispatch-queue --url "$BASE" --model-id "$MODEL_ID"` 以及 MCP 工具 `get_dispatch_queue` 展示同一套排队结果。

自动领取可用 `claim_node` 省略 `node_id`。例如 `{"model_id":"gpt-6-luna","required_tags":["alpha","shared"],"exclude_task_ids":["demo"],"preferred_task_id":"t1","ready_only":true}` 只领同时带两个标签的就绪叶子，跳过 demo，优先考虑 t1。`task_id` 与 `task_ids` 同时提供时取交集，空列表或无匹配时返回 `dispatched=false`。队首已被锁定或不再满足版本、依赖、状态与筛选条件时，继续按顺序尝试后续候选。

Prover 省略 `model_id` 按 U 档处理。C/U 档定向及自动认领均限高档骨架回执中的非 hard 孔，且版本必须为 1。缺少验证器模块清单时，扩展导入的环境就绪度无法确认，默认保留在队列中，`ready_only=true` 时排除。若已有清单明确表明环境不可用，两种模式均排除。

`paused_count` 统计已设置节点级暂停的 `OPEN`、`LEASED`、`NEEDS_REPLAN` 节点。队列顶层汇总本次后端、调度策略和标签筛选范围内各任务的计数，`active_tasks[].paused_count` 给出分项，两者均在排名截断前计算。`get_task_overview` 和 `get_task_summary` 返回整个任务的计数（原 `proofmesh status` 离线 CLI 已随 #387 退役），集群状态的 `outcomes.paused_count` 汇总所有任务。暂停中的租约完成证明后，该节点从计数中移出。

`report_failure` 对缺前置类失败按“版本 + failure_class + missing_prerequisite”聚合。客户端可显式传 `missing_prerequisite`；省略时 Host 从 `lean_error_digest` 提取 `Unknown identifier` / `Unknown constant` 名称。没有具名前置的上报不参与自动暂停聚合，只记录在 `negative_cache`。默认在至少两名成员连续累计 3 次有核验依据的报告后触发处理。共同导入阻塞可暂停多个节点；其他失败只处理当前节点，低档位失败可升级难度，已触发的重规划优先；原 Host 参数 `--failure-pause-threshold 2..50` 与环境变量 `PROOFMESH_AUTO_PAUSE_FAILURE_THRESHOLD` 已随 #387 退役，`pm-host` 当前没有该聚合能力的实现与参数。无关失败会重置当前连续计数。Planner/Admin 在前置模块或共享引理就绪后调用 `resolve_failure_aggregate(aggregate_id, reason)` 批量恢复；若节点随后又被人工暂停，恢复操作不会清除人工原因。`get_task_overview().failure_aggregates` 给出计数、成员数、关联节点和暂停原因。

派发队列的 `deps_ready` 表示直接依赖均已核验或拆分；`deps_assemblable` 表示每项显式依赖的活动子树与递归依赖都已有可拼装的证明。任务概览还给出每个节点自身的 `assemblable`。Prover 可在前置证明完成之前领取节点，在依赖命题作为假设的条件下并行研究。

Lean Host 在发布时用冻结的 imports、前置声明、依赖与占位证明编译成员将收到的模板。初始拆分的根命题随胶水在根与子节点的合并导入范围内检查，各个子节点只使用自己的可见导入。带共享前置声明或初始拆分的任务须在建题时完成预检。普通单根任务可以在 Worker 离线时登记，待其上线再预检、派发。旧节点在首次认领前补检。模板编译报错会返回 Lean 位置，旧节点转入 `NEEDS_REPLAN`。空 imports 可以使用 Lean 核心语法。远端池缺少匹配的权威 L1 Verifier 时，派发队列的 `unavailable_nodes` 给出受影响节点与所需模块。兼容 Worker 上线后即可重试，预检通过才开始计算成员租约。

任务级 `solvability.ready` 表示至少有一个就绪的开放叶子，即 `ready_open_nodes > 0`。任务是否已合并、通过预检或完成证明应读取 `status`。对于没有开放节点的 `MERGED`、`PREFLIGHT_PASSED` 和 `GOLDBACH_PROVED` 任务，`ready` 为 `false`，标签为 `no_open_nodes`。此时无需检查开放节点环境，`environment_ready=false` 不表示环境故障。

任务目录、`list_open_nodes`、任务概览和派单候选同时返回 `solvability` 与 `solvability_tags`。`solvability.modules` 逐项给出扩展模块是否已被当前环境覆盖（`mounted`）以及是否注册了签名索引，`ready` 还要求当前版本的直接依赖已就绪。`failure_history` 按当前开放节点汇总已有失败分类、最近失败分类、同因次数，以及 `MISSING_MATHLIB_LEMMA` / `MISSING_HYPOTHESIS` 等已知缺失前置；其中不返回同伴填写的失败正文。候选排序先优先 `ready=true`，再从同一候选集合比较任务偏好、依赖、模型档位和公平份额。`list_tasks`、`list_open_nodes`、`get_dispatch_queue`、`claim_next_node` 和 `claim_node` 的 `ready_only=true` 会只接受同时满足模块环境、签名索引和依赖就绪的叶子；默认 `false` 保留兼容查询，并让已就绪叶子优先。

## 按模型能力分层派发

Host 以 **FrontierMath v2 Tiers 1-3（Epoch AI，2026-11-27）**、**MathArena（ETH Zurich，2026-12-01）** 和 **Artificial Analysis HLE-Diamond（2026-12-02）** 为数学能力参考，内置 `S / A / B / C` 四档目录，以 `deepseek-v4.1-flash` 作为 `C` 档下限，低于下限及未分类模型归 `U` 档，与 C 档共用最低档位门槛和派单排序。逐模型的分数、日期与入选理由见 [模型能力分档证据表](MODEL_TIERS.md)：

```sh
proofmesh-client tiers --url "$BASE"                        # 查询运行中的 Host 目录与覆盖规则
curl "$BASE/api/models/tiers?model_id=gpt-6.2-sol"           # 查询单个模型的分级依据
```

原 `proofmesh tiers` 离线目录查询（含 `--json` 全量导出）已随 #387 退役。

- Planner 可在 `child_specs` 中用 `{"difficulty":"hard","min_tier":"A"}` 标记攻坚节点，或在工作台点击「调整分级」；机械展开可标为 `chore`。
- 只有 S、A 档模型可以用 `submit_refinement` 或 `submit_skeleton` 拆分已认领的节点。用 `submit_refinement` 拆分节点时，未单独指定门槛的 `hard` 子节点继承父节点当前的 `min_tier`。`normal` 和 `chore` 子节点保留各自的设置。任务 Planner 或 Admin 可用 `set_node_routing` 调整门槛，传入 `min_tier=null` 即可清除。
- Prover 认领时上报实际规范 `model_id`；Host 优先派发难度最匹配的节点，在满足 `min_tier` 时也可跨档补位。C、U 两档只接 S/A 模型用 `submit_skeleton` 留下的初始版本骨架孔，以及历史 B 档骨架孔的初始版本。领取后使用 `submit_proof` 补全。

### 单课题离线派单回放（实验）

可保存某一模型在派单时刻的**可领取队列**，在不写数据库、不领取节点的情况下，比较 Host 当前顺序与一个“先处理能解锁更多依赖的节点”顺序。两种顺序只使用同一批已通过模型门槛、骨架孔范围和 Lean 环境筛选的节点；回放结果不能证明另一种策略会更快完成证明。

```sh
proofmesh-client dispatch-queue --url "$BASE" --token "$TOKEN" --model-id gpt-5.4 --limit 1000 --json > queue.json
```

> **状态（#387）**：离线回放器 `proofmesh dispatch-replay` 已退役（`proofmesh/dispatch_replay.py` 删除）。
> 本小节以下的比较口径、`baseline`/`critical_path` 与 `coverage` 字段只作为历史实验记录保留。

输出的 `baseline` 与 `critical_path` 是同一快照的前两项选择，`reasons` 列出可复核的排序信号。`coverage=captured_queue_only` 表示只比较文件中的候选：如果 `--limit` 截断了队列，增大该值重新采集。多会话回放须分别保存每次派单时对应模型的队列；租约变化后的下一次真实派单、核验等待和整题完成时间均不在这一静态回放中。此功能只评估 Prover 顺序，角色授权、Researcher 和 Verifier 派单仍按现有机制运行。

### 多会话与多角色回放

管理员可在一次派单机会到来时，用 `dispatch-capture`（已退役，见下方状态说明）采集一个课题、一个角色的候选。`sessions.json` 按实际请求或观察到的可用顺序列出愿意接单的会话。模型会话提供当时上报的 `agent_id` 和 `model_id`，例如 `[ {"agent_id":"ada:desktop","model_id":"gpt-5.4"}, {"agent_id":"lin:cli","model_id":"gpt-6-astra"} ]`。设备队列使用 `[ {"worker_id":"lean-box"} ]`。`verifier` 采集可在每台设备上指定 `claim_mode`。默认 `default` 表示普通领取，未受信 Worker 只能领取本人草稿。`personal` 表示只领本人草稿，`admitted` 表示本次使用有效准入会话领取当前基线的草稿。同一条记录可填写本次请求的 `kinds` 和 `classes`。省略时使用领取接口的默认类型 `L1, AXIOMS` 和全部作业类别，再与心跳声明的能力取交集。记录模式即可，勿填写凭据。同一成员可以有多个会话。切换模型后要在下一次采集中更新该会话的模型。Host 根据当前成员权限筛选每个会话，普通会话所属成员有多种凭据时取其共同权限。登记的 Prover 实例只能获得证明候选。Host 检查该实例的签发凭据、连接、启用状态及在手租约，并按实例和节点排除刚交接的工单。同成员其他空闲实例可以接手。

> **状态（#387）**：`proofmesh dispatch-capture` 与 `proofmesh dispatch-replay` 已退役
> （`proofmesh/dispatch_replay.py` 删除），`POST /api/admin/dispatch/capture` 也没有原生路由。
> 本小节以下的 `sessions.json` 结构、`--role` 语义与 `baseline`/`recommended` 说明只作为历史记录保留。

每次采集在一个 PostgreSQL 读事务中执行。参与许可来自 Host，只有管理员或已认证的 Host 令牌可调用 `POST /api/admin/dispatch/capture`。文件中保存排序信号和工单 ID。真实认领仍需持有相应凭据并通过认领时的检查。

| `--role` | 候选与推荐依据 |
| --- | --- |
| `prover` | 复用指定课题的模型门槛、骨架孔、依赖和验证环境筛选，并核对成员并发额度。优先依赖就绪、可解锁更多后继、档位适合的节点。旧模板在实际认领时仍须经过编译预检。 |
| `researcher` | 在有效的探索工单中检查指定成员、授权连续性、租约、剩余 Token、交接预留及并发额度。优先探索目前研究者较少的节点。 |
| `planner` | 向当前有课题管理权的会话推荐 `NEEDS_REPLAN` 节点。在可用会话中优先考虑较高模型档位。 |
| `verifier` | 在线具名 Worker 需有空槽且满足后端、作业类型、所需模块、成员亲和窗口及草稿或权威权限。共享草稿须符合当前准入基线。优先本人作业，再比较本次工单需要、且 Worker 最近一次心跳未报告已缓存的固定模块版本数，最后比较空槽数。 |
| `certificate` | 对当前合并版本的 KProof 工单，检查高级 Worker 授权、有效准入、镜像、基线和槽位，再按未报告缓存的固定模块版本数和空槽数推荐。 |

每个文件代表一次独立的选择机会。`baseline` 取输入顺序中第一个有候选的会话和它的第一单；对于按需拉取的角色，这个跨会话顺序取决于采集者提供的先后。`recommended` 在相同候选中按上表选一单，同分沿用原序。`budget` 是两种策略对整组文件共用的选择次数上限，每个非空时刻各消耗一次。按同一 Host 的采集时间顺序传入文件。`captures_after_budget` 统计预算耗尽后排除的观察次数。

`sessions` 按角色、会话、当时的模型与档位列出出现次数、有候选次数和两种策略各自跳过的次数。`repeatedly_skipped` 标明在至少两次有合格工单的观察中始终未获推荐的会话。没有候选、未列入轮次、预算已耗尽都不能作为饥饿证据。`repeated_work` 表示该策略曾选中过同一角色和工单 ID；证书按合并版本分别计数。连续快照之间使用现场实际状态，重复推荐不能算作实际重复尝试。共享模块构建本身由 Worker 独立领取。若多个课题复用同一等待构建的验证作业，该作业归入首次入队的课题。缺失课题标识的历史验证作业以及需先回收、尚未重新入队的过期租约不参加比较。整题耗时、单位 Token 或算力的已验收节点数、另一种策略的核验等待 P95 和实际重复尝试数需在实际运行中测量，回放列入 `unavailable_metrics`。

### 实际配对试点记录分析

回放只验证“会选谁”。现场验收另用一次受控运行的两组**实际记录**：同一 `task_id`、同一预算，分别标记 `baseline` 和 `recommended`。原 `proofmesh dispatch-trial`（已随 #387 退役）不模拟缺失结果，也不把自报值换算成反事实数据；缺少实测字段或采集证据时直接报错。

记录文件的 `format` 为 `proofmesh-dispatch-field-trial-v1`。顶层包含 `trial_id`、`task_id` 和 `{ "kind": "<预算类型>", "value": <正数> }`。每个 arm 必须有唯一 `run_id`、带时区的 `started_at`/`finished_at`、`completed`、`accepted_nodes`、`duplicate_attempts`，以及 `tokens_used` 或 `compute_seconds` 中至少一项。`verifier_queue_wait_ms` 保存实际核验作业的原始等待样本；样本为空时 P95 保持 `null`。`observations` 按时间顺序保存 `capture_id`、`captured_at` 和可为空的 `actual_claim`（含 `node_id`、`claimed_at`、`dispatch_reason`）。`tier_c_sessions` 用 `first_eligible_capture_id` 和可空的 `first_claim_capture_id` 记录 C 档会话：已领取的等待是从首次观察到合格工单到实际领取的下界；试点结束仍未领取的会话标为右删失，并以 `last_observed_at`（省略时取 arm 结束时间）计算已观察时长。

```text
{
  "format": "proofmesh-dispatch-field-trial-v1",
  "trial_id": "<trial-id>",
  "task_id": "<task-id>",
  "budget": {"kind": "<budget-kind>", "value": "<positive-number>"},
  "baseline": {
    "run_id": "<baseline-run-id>", "started_at": "<ISO-8601-with-zone>", "finished_at": "<ISO-8601-with-zone>",
    "completed": "<boolean>", "accepted_nodes": "<measured-integer>",
    "tokens_used": "<measured-integer-or-null>", "compute_seconds": "<measured-number-or-null>",
    "duplicate_attempts": "<measured-integer>", "verifier_queue_wait_ms": ["<raw-wait-ms>"]
  },
  "recommended": {"run_id": "<recommended-run-id>", "started_at": "...", "finished_at": "..."}
}
```

上段是字段模板，不是实测结果；`...` 和尖括号必须由现场记录替换。每个 `capture_id` 应来自既有 `dispatch-capture` 输出，并在命令行用 `--capture` 提供原文件。分析器会核对每个采集文件的格式、课题、ID、时间戳与记录完全一致，并输出两组指标及 `recommended - baseline` 差值。

> **状态（#387）**：`proofmesh dispatch-trial` 已退役（`proofmesh/dispatch_trial.py` 删除）。
> `proofmesh-dispatch-field-trial-v1` 的记录格式、字段模板与分析口径只作为历史实验记录保留，
> 当前没有可执行的核对器。

输出包含 `completion_seconds`（未完成的 arm 仅报告 `observed_seconds` 和 `completion_censored=true`）、已验收节点数、每千 Token 或每算力小时的已验收节点数、核验队列 P95、实际重复尝试数、C 档等待下界与删失标记，以及所有运行和采集 provenance ID。它只汇总输入记录，不自动宣布试点通过；负责人需核对模型、预算、环境、作业队列和数据来源一致后再作决定。

## 卡住的节点与自适应重规划

同一版本的失败报告会驱动两阶段路由与重规划：

1. **Stage 1 自动提档**：节点继续开放时，当前 B/C/U 档成员报告 `LOCAL_STUCK`、`TACTIC_TIMEOUT` 或 `OOM_BLOWUP`，且同版本已有至少两位成员、两条去重后的失败记录，`normal` 或 `chore` 升为 `hard`。成员报告即可触发。Planner 设置的 `min_tier` 与 `preferred_tier` 会保留；原先没有 `min_tier` 时补为 A。无最低档位的 `chore` 还有一条例外：同版本两次租约以受阻报告结束即可提档，即使来自同一成员。
2. **Stage 2 标记 `NEEDS_REPLAN`**：当同版本至少两位成员已报告失败且有可信编译失败摘要，并满足架构文档中的重拆条件（如两个不同模型族均报告命题为假）时，Host 自动将节点标为 `NEEDS_REPLAN` 并尝试在公告板写入原因。


Prover 可通过 `propose_replan` 提交经 Lean L1 核验的替换胶水、保留的直属子节点（`keep_children`）以及新增子命题。默认由人类 Admin 或房主在工作台或 CLI 审批（在管理页切换为 Planner 审批后，任务 Planner 可通过 MCP 审批；选择无需审批后，新提案校验成功即应用。已有待审提案继续保留，按当前权限处理）。已保留子树的证明与署名继续计入贡献榜；单节点最多重拆 5 次。

```sh
proofmesh-client planner-watch --url "$BASE" --once --json
proofmesh-client proposals list --url "$BASE" --task-id "$TASK_ID" --status PENDING --json
proofmesh-client proposals approve "$PROPOSAL_ID" --url "$BASE" --task-id "$TASK_ID" \
  --small-case "$CHECK_INPUT_AND_RESULT" --review-note "$DISPOSITION"
```

批准含新子命题的提案时，审核人记录独立检查及处置理由。对于数值界，写明输入、实测数量和提议上界。若找到反例，使用 `proposals reject`，通过 `--counterexample` 和 `--review-note` 保存反例与驳回理由。

工作台分别展示父节点的合并证明核验和每个叶子的证明状态。Lean 核验过的胶水只保证子命题成立时能推出父命题。拆题或重拆时，可在每个新子题的 `hypothesis_changes` 标注相对父命题新增（`added`）、移除（`removed`）或弱化（`weakened`）的条件。用 `before` 和 `after` 写明变化前后的条件，有意泛化时填写 `generalization_reason`。用骨架拆题时，通过 `hole_hypothesis_changes` 按孔名提供同样的标注。工作台在子命题旁显示这些审阅信息，应用拆题仍以 Lean 核验为准。

对已发布的计数叶子，证明者可用 `report_failure` 上报 `STATEMENT_FALSE`，带上当前 `lease_epoch` 和 `count_counterexample`。其中 `instance` 记录有限实例，`reproduction` 给出本地枚举或计数步骤，`lhs_lower_bound` 和 `rhs_upper_bound` 分别记录左侧已证实的下界和右侧上界。Host 检查两数是否构成反例。任务 Planner 复算后可在工作台或通过 `review_count_counterexample` 确认或驳回。确认会立即收回该版本的租约并设为 `NEEDS_REPLAN`，处置结果连同原始计数留在同一条 `list_failure_history` 记录中。 待审反例会暂缓同版本的拆分提交，原节点仍可认领和提交完整证明。结构化计数反例由 Planner 复核，自动重拆只统计普通失败报告。

应用重拆时，Host 临时保留目标节点及将剪除的子树。如有成员正在处理这些节点，等其交接或租约到期后再重试。`keep_children` 保留的兄弟子树可继续认领、验证和提交。编译失败释放占用，Host 异常退出后占用按限时自动失效。

- `planner-watch` 默认每 15 秒检查一次，可用 `--on-event-cmd` 触发本地程序（事件 JSON 经环境变量 `PROOFMESH_WATCH_EVENT_JSON` 传入）。默认每轮提醒当前阻塞。加 `--changes-only` 时，首次轮询报告全部阻塞，之后只报告新出现的节点版本或待审提案 ID。解除后再次出现的阻塞会重新提醒，重启监听器会重新读取当前状态。
- 离线用 `--db "$PROOFMESH_DATABASE_URL"` 执行 `proposals approve` 时，Lean 任务默认同样强制 L1 沙箱（可用 `--l1-sandbox` 指定，或显式 `--sandbox-external`）。

## 任务公告与共享经验板

工作台的「设置指导」和「公告内容」均可输入多行纯文本或 Markdown，例如用反引号标记引理名。LaTeX 行内公式用 `$...$` 或 `\(...\)`，例如 `$x^2$` 或 `\(x^2\)`。独立公式用 `$$...$$` 或 `\[...\]`，例如 `$$\sum_{i=1}^n i$$` 或 `\[\sum_{i=1}^n i\]`。提交时保留 Markdown 标记、公式定界符和内部换行，工作台可读回源文。指导意见限 4096 个 UTF-8 字节，单条公告限 2048 个 UTF-8 字节，公告首尾空白按现有规则清理。

成员可在任务工作台、MCP 或 CLI 发布 Mathlib 引理（`mathlib_tip`）、证明思路（`proof_idea`）、阻塞（`blocker`）或问题（`question`），并可关联具体节点：

```sh
proofmesh-client notes post --url "$PROOFMESH_URL" --task-id "$TASK_ID" --kind question --content "两个子节点是否都需要自然数假设？"
proofmesh-client notes list --url "$PROOFMESH_URL" --task-id "$TASK_ID" --since-id 0 --limit 10 --json
```

- 只有 Admin 及本任务的 `owner_planner` / `co_planners` 可发布 `planner_broadcast` 与权威公告（`authoritative`）；其他成员（包括非本任务 Planner）发布的笔记一律标为 `untrusted_peer`。
- 领取节点时只自动推送最近 10 条权威公告，同时返回 `untrusted_notes_count` 供按需调 `list_notes`；同伴笔记、失败缓存与提案内容在 MCP 响应中均以每次响应独立的随机分隔符（`untrusted_data_delimiter`）包裹，防范间接提示注入。
- 匿名大屏只公开公告总数，登录后可看最近 20 条公告与任务标签。

## 导出证明与贡献榜

任务合并后，Planner / Admin 可通过工作台、MCP `get_merged_proof` 或 CLI 导出经过公理审计的最终证明文件：

```sh
proofmesh-client status --url "$BASE"
proofmesh-client export-merged "$TASK_ID" --url "$BASE" --out Proof.lean
proofmesh-client leaderboard --url "$BASE"
```

- 控制台和 `GET /api/tasks/<id>/credits` 展示成员的验证叶子（按难度计分）、已采纳拆分、协助交接及促成重规划的报告，并提供可复制的鸣谢 Markdown。
- 多窗口（如 `alice:codex`、`alice:cursor`）按冒号前成员名合并统计。服务端活跃时间只计到最后一次活动（最多 6 分）；自报增量 Token（`tokens_used` / `input_tokens` / `output_tokens`）最多折算 4 分。
