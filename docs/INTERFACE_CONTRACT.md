# ProofMesh Host 接口契约

> 本文登记 Engine 仓对 Web / 成员客户端 / Verifier Worker 暴露的接口基线，供三仓拆分
> （proofmesh-web / proofmesh-client / Engine）后各端独立验证字段语义。
> 归属总议题 #271、本契约 #273（PM-SPLIT-2）。基线提交：main 706419e。

## 1. 鉴权层级与分发

- 层级：**公开** / **成员（member token）** / **管理（admin）** / **实例（Prover session）** / **Worker（verifier）**。
- 分发：`proofmesh/server.py` 以 `urlsplit(self.path).path` 在 `do_GET`/`do_POST` 显式匹配；
  `/mcp`、`/api/`、`/auth/github/session` 经统一分流入口。
- REST 路由通常返回 `{"error": <string>}`，部分附 `retry` / `reload_status` 等附加字段；状态码见 §6。

## 2. REST 接口登记

### 2.1 浏览器与客户端入口
| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/health` | 健康与版本、工具指纹、verifier 模式。受保护的 Host 需要凭据 |
| GET | `/api/cluster/live` | 公开大屏开启时可匿名读取脱敏快照；完整数据依赖调用身份 |
| GET | `/api/leaderboard` | 跨任务贡献榜；受保护的 Host 需要凭据 |
| GET | `/api/site-notices`、`/api/models/tiers` | 公开大屏开启时可匿名访问 |
| GET | `/client.pyz`、`/client.pyz.sha256` | 成员客户端包与校验和 |
| POST | `/mcp` | MCP over HTTP，受保护的 Host 需要凭据 |
| POST | `/api/invites/redeem` | 使用邀请码兑换；开始旧令牌迁移后停用 |

### 2.2 成员（登录后）
| 方法 | 路径 |
|---|---|
| GET | `/api/tasks`、`/api/dispatch/queue`、`/api/notices`、`/api/toolkit/search` |
| GET/POST | `/api/me/agents` |
| POST | `/api/me/agents/attach`、`/api/me/agents/revoke`；实例心跳与断开使用 `/api/me/agents/heartbeat`、`/api/me/agents/disconnect` |

### 2.3 管理（admin）
`/api/admin/` 族（需 admin）：`overview` `settings` `tokens` `reload` `dispatch/capture` `github`
`goldbach` `goldbach/catalogue` `goldbach/report` `invites` `modules` `notices` `notices/revoke`
`verifiers/cooldown` `verifiers/health-events` `verifiers/selfcheck-legacy`。

### 2.4 设备登录（GitHub OAuth）
`/auth/github/`：`start` `callback` `session` `account` `logout`；设备流 `device/start` `device/poll`
`device/activate`。登录限流 429；cookie 无效 403；登录禁用 404。

### 2.5 实例 / Worker HTTP
- Worker/Verifier：`POST /api/verifiers/*`；`GET /api/verifiers/admission`；`POST /api/verifiers/heartbeat`、
  `jobs/claim`、`builds/claim`、`certificates/claim`。
- 验证作业：`POST /api/verification-jobs`；`GET /api/verification-jobs/<job_id>`。
- 模块：`GET /api/modules/<id>`。
- 凭据边界：instance credential 仅限其 Prover session；named Prover member token 必需；
  verifier role 可访问 Worker 端点及健康、节点池、公开快照等明确允许的查询；越权一律 403。

### 2.6 动态子路由（regex 全匹配）
- `GET /api/verification-jobs/(vj_[0-9a-f]{32})`
- `/api/admin/goldbach/<GAP>`、`/api/admin/goldbach/catalogue/<GAP>`
- `/api/admin/(invites|tokens)/<id>/revoke`、`/api/admin/tokens/<id>/trust`
- `/api/(admin/)?explorations/<n>/candidates/<n>/adopt`
- `/api/tasks/<task>/nodes/<node>/(replan|guidance|release|routing|review-count-counterexample)`
- `/api/tasks/<task>/policy`、`/proposals`、`/(replan-)?proposals/<id>/review`、`/notes`、`/certificate/retry`
- Worker：`/api/verifiers/certificates/<id>/(heartbeat|complete)`、`/api/verifiers/jobs/<id>/(heartbeat|complete)`、
  `/api/verifiers/builds/<32hex>/(heartbeat|complete)`

## 3. MCP 工具登记

角色裁剪见 `rpc.py:tools_for_role`。协议方法（非角色工具）：`initialize` `ping` `tools/list` `tools/call`。
`verifier` / `trusted_verifier` / `draft_verifier` 角色不可访问 MCP（JSON-RPC -32003）。

- **PROVER_TOOLS（26）**：get_decomposition_guide, list_global_notices, acknowledge_global_notice,
  report_presence, propose_replan, list_replan_proposals, get_model_tiers, post_note, list_notes,
  get_allowed_import_signatures, search_task_imports, search_toolkit_catalog, list_failure_history,
  list_open_nodes, list_active_leases, claim_next_node, claim_node, verify_draft, submit_proof,
  get_verification_job, submit_skeleton, submit_refinement, save_checkpoint, report_failure,
  renew_lease, get_lease_status
- **PLANNER_TOOLS（21）**：run_red_team_audit, get_metacognition_report, reflect_route,
  review_replan_proposal, set_node_dispatch, resolve_failure_aggregate, set_node_routing,
  get_cluster_verifiers, get_dispatch_queue, update_task_policy, get_task_summary, list_tasks,
  get_task_overview, create_task, review_count_counterexample, replan_node, force_release_node,
  set_node_guidance, get_merged_proof, get_leaderboard, get_task_credits
- **RESEARCH_TOOLS（10）**：list_exploration, claim_next_exploration, claim_exploration,
  read_exploration_context, guide_exploration_node, renew_exploration, publish_exploration,
  check_exploration, submit_exploration_candidate, apply_exploration_candidate
- **RESEARCH_PLANNER（5）**：resume_exploration, close_exploration, delegate_exploration,
  review_exploration_candidate, resolve_exploration
- **SCOPED_TOOLS（8）** = RESEARCH_TOOLS − {claim_exploration, claim_next_exploration}
- **ADMIN_TOOLS（2）**：publish_global_notice, revoke_global_notice

实际可见工具由 `tools/list` 返回，受角色、任务创建策略和探索范围约束。受限研究会话还可读取 `get_decomposition_guide`，仅移交会话只列出 `list_exploration` 和 `publish_exploration`。

## 4. 计数语义

- `get_task_summary` 的 `counts` 为 per-status 总数（GROUP BY status）并附 `sum(dispatch_paused)`。
- **摘要 OPEN 计数**额外排除：`dispatch_paused=1` 的节点；「是活跃子节点之父」的父节点；
  并要求 task 为 ACTIVE 且 `dispatch_enabled=1`、非 `goldbach:catalogue-paused`。
  因此同一节点可在详情显示 OPEN 而摘要 OPEN 计数不计——此为刻意语义，非缺陷。
- `paused_count` 为暂停派发节点数；分页游标 `change_cursor` / `since_change` / `has_more` / `next_offset`。

## 5. 标识语义

- `lease_epoch`：租约轮次标识。回执按 operation、member_id、agent_id、node_id、lease_epoch 和 submission_id 联合标识
  （submission_receipts / verifications 按 submission_lease_epoch＋submission_id 关联），
  支撑断线重连与重试幂等；亦写入 verifications 与变更快照比对。
- `submission_id`：显式提交标识；仅显式提交（explicit_submission）时返回，否则从响应中省略。
- `job_id`：`public_verification_jobs` 的异步验证作业标识；作业持有判定用
  job_id＋runner＋`runner_expires_at > now`；`wait_seconds=0` 时入队即返 job。
- `pending`：待与议题作者对齐所指（候选：摘要 `pending_proposals` 计数 / 重规划提案 pending 态 /
  配置重载 `reload_status:"pending"` / 验证作业排队态）。本契约暂不固定，避免误绑。

## 6. 错误映射

| 状态 | 触发 |
|---|---|
| 401 | bearer 缺失；研究委派过期或撤销 |
| 403 | 非同源 / origin 拒绝 / 角色越权（instance·verifier·admin·prover-token）/ GitHub cookie 无效 |
| 404 | 登录禁用；未找到 |
| 429 | 登录尝试过多 |
| 503 | 数据库不可用、维护、配置重载 pending、连接上限或 Host 升级；响应细节依路由而定 |

MCP 侧：-32600 Invalid Request；-32602 参数错误；-32003 verifier 角色不可用 MCP。

## 7. 兼容规则

- 前端同域部署、可独立构建/发布/回滚；客户端经 MCP＋HTTP 连 Host。
- 新增 dispatch-condition 计数不得改动既有 `counts` / `paused_count` 键义（兼容已有字段）。
- 跨版本：新 Host 须能配上一版受支持 Web/Client（#277 验证）；本契约即其接口基线。

## 8. 示例响应节选（采自 43385e7 的本机 Host，已省略部分字段）

- `GET /api/health` → `{"ok":true,"backend":"lean","version":"2.14.0","tools_fingerprint":"<16hex>",
  "l1_sandbox":"none","unsafe_host_l1":false,"verifier_mode":"local","role":"planner",
  "roles":["planner"],"member_id":null}`
- `GET /api/leaderboard` → `{"tasks_total":0,"tasks_merged":0,"members":[],
  "totals":{<计数键>},"scoring_formula":"<text>"}`
- `GET /api/cluster/live` → `{"model_tiers_summary":{"sources":[…],"labels":{…},"descriptions":{…}},…}`

### 8.1 管理端点（真实抓包，admin bearer；token 已脱敏）
- `GET /api/admin/overview` → `{"gateway":null,"config":{"goldbach_focus":{"editable":true,"registered":false,…},"metacognition":false,"persistent":false,"advanced_worker_authorization":false,"controls":[{"key":"max_connections","label":"HTTP 客户端连接上限",…},…]},…}`
- `GET /api/admin/tokens` → `[{"source":"static","member_id":null,"role":"planner","roles":["planner"],"active":true,"token_id":null,"token_hint":"static"}]`
- 配置了 host token 时 `GET /api/health` 亦 gate bearer：`{"error":"bearer token required"}`（无 token 配置时 health 公开，见上）。

### 8.2 成员端点（真实抓包，邀请流：admin 建 invite → redeem 得 member token；token 已脱敏）
- `POST /api/admin/invites` body `{"role":"prover"}` → `{"invite_id":"inv_<hex>","code":"pmi_<secret>","code_hint":"pmi_<prefix>…","role":"prover","roles":["prover"],"max_uses":1,"uses_count":0,"expires_at":<ts>,"created_by":null,"revoked_at":null,"note":""}`（完整 code 仅创建响应给出一次）
- `POST /api/invites/redeem` body `{"code":"pmi_<secret>","member_id":"<member>"}` → `{"ok":true,"token":"pm_<secret>","token_id":"tok_<hex>","token_hint":"pm_<prefix>…","member_id":"<member>","role":"prover","roles":["prover"],"invite_id":"inv_<hex>","trusted_verifier":…}`
- `GET /api/me/agents`（member bearer）→ `{"desired_count":1,"max_instances":32,"lease_limit":4,"active_leases":0,"agents":[{"slot":1,"agent_id":"<member>:prover-1-<hex>","enabled":true,"status":"offline","node_id":null,"last_seen_at":null}]}`
- `GET /api/tasks`（member bearer）→ `[]`

### 8.3 脱敏 CI 样例（供三仓 CI）
- 公开：`/api/health`、`/api/leaderboard`、`/api/cluster/live`（见上）。
- 管理：`/api/admin/overview`、`/api/admin/tokens`（admin bearer）。
- 成员：`/api/me/agents`、`/api/tasks`（member bearer，经邀请流获取）。
- Worker/Verifier 端点样例待补（需 verifier 凭据）。
- 所有样例中 token/code 以 `<secret>`/`<prefix>…` 占位，不落真实凭据。