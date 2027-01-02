# ProofMesh Host 接口契约

> 本文登记 Engine 仓对 Web / 成员客户端 / Verifier Worker 暴露的接口基线，供三仓拆分
> （proofmesh-web / proofmesh-client / Engine）后各端独立验证字段语义。
> 归属总议题 #271、本契约 #273（PM-SPLIT-2）。本页记录 dev 的无头 Host 契约。

## 1. 鉴权层级与分发

- 层级：**公开** / **成员（member token）** / **管理（admin）** / **实例（Prover session）** / **Worker（verifier）**。
- 分发：`rust/crates/pm-router` 用 Axum 路由显式匹配（`routes/` 按域拆分）；
  `/mcp`、`/api/`、`/auth/github/*` 经统一鉴权与提取层。原 `proofmesh/server.py` 的
  `do_GET`/`do_POST` 分发已随 #387 删除。
- REST 路由通常返回 `{"error": <string>}`，部分附 `retry` / `reload_status` 等附加字段；状态码见 §6。

任务列表和任务详情的 GET 支持 `ETag`。缓存按请求 URL 和身份隔离，每次携带
`If-None-Match` 重新鉴权。命中时返回 304 和空正文，客户端沿用对应缓存。
[查询限流](OPERATIONS_AND_DEPLOYMENT.md#查询流量与限流)也适用于部分 MCP 只读工具。
查询限流返回 HTTP 429 时，丢弃过期轮询，至少等到 `Retry-After` 指定的时间再查最新状态。
若正式站网关返回 `429 compression required`，请先检查 `Accept-Encoding: gzip` 与响应解压能力，见[成员接入与升级](MEMBER_ONBOARDING.md)。
禁止据此自动重放认领、提交或续租。

## 2. REST 接口登记

可选路由组 `projects` 的 `/api/v4/projects` 接口、合成样例与回滚步骤见[项目与研究台试点](PROJECT_WORKBENCHES.md)。

### 2.1 浏览器与客户端入口
| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/runtime` | 无头引擎能力发现与通用端点清单（`Runtime` 组）；公开大屏开启时可匿名读取；含可核验版本元数据 `commit`（7–40 位小写十六进制或 `null`）、`deployed_at`（规范化 UTC 时间戳或 `null`）、已启用能力组 `capabilities`（按字母排序的 `RouteGroup` 列表）、`client_artifacts_hosted`（布尔值）与 `endpoints` |
| GET | `/api/web/bootstrap` | 浏览器前端启动发现端点（随 `Runtime` 组挂载，始终支持匿名只读，`Cache-Control: no-store`、`Vary: Authorization, Cookie`）；一次返回 `github_enabled`、`github_device_pat`、`github_username`、`github_bound`、`installer_origin`、`version`、`commit`、`deployed_at`、`remote_verifier`、`tokenless_workbench`、`task_tree_pages`、`metacognition`、`project_api`（`projects` 启用时为 `"v4"`，否则 `"legacy"`）、`public_dashboard`、`open_registration` 与 `capabilities` |
| GET | `/api/health` | 健康与版本、`api_mode: "headless"`、`database_backend`、`backend`、`verifier_mode`、`roles`/`role`/`member_id`（`planner`/`admin` 另附 `planner_can_approve_replan: true`）。始终需要凭据 |
| GET | `/api/cluster/live` | 公开大屏开启时可匿名读取脱敏快照，完整数据依赖调用身份（`ClusterLive` 组）。无凭据且未自带请求 ID 的匿名快照允许短时共享缓存，详见[流量说明](OPERATIONS_AND_DEPLOYMENT.md)。 |
| GET | `/api/leaderboard` | 跨任务贡献榜；受保护的 Host 需要凭据（`ClusterLive` 组） |
| GET | `/api/site-notices`、`/api/models/tiers` | 公开大屏开启时可匿名访问（分别为 `SiteNotices`、`ModelsTiers` 组） |
| GET | `/install.sh`、`/install.ps1` | 随 `Runtime` 组挂载，返回 `307 Temporary Redirect` 分别指向 `/client/v3/install.sh`、`/client/v3/install.ps1`。`PROOFMESH_RUST_CLIENT_ARTIFACTS` 为布尔开关，仅控制 `/api/runtime` 的 `client_artifacts_hosted` 标志（反向代理同域托管客户端制品，Engine 不直接提供 `/client.pyz*` 或 `/client-bundle.json`） |
| POST | `/mcp` | MCP over HTTP，受保护的 Host 需要凭据（支持 `pmt_` PAT、GitHub 网页会话、静态令牌与 Prover 实例凭据；`Mcp` 组） |
| GET | `/metrics` | Prometheus 指标输出（`Metrics` 组） |

> 注：前端页面（`/live`、`/status`、`/admin`、`/join`、`/join/form`、`/static/workbench/*`）已从 Engine 移出至 `proofmesh-web`，直接请求 Engine（含 `/`）将返回 JSON 404；成员客户端与 stdio 代理移出至 `proofmesh-client`。`GET /auth/github/account` 在 Engine 侧返回 JSON 会话状态，`POST /auth/github/account` 返回账号详情（见 2.4）。`--cors-origin` / `PROOFMESH_CORS_ORIGIN` 已随 #387 退役，`pm-host` 无该配置。

Rust Host 原生提供 `GET /api/health` 的身份、角色、版本与策略声明：对具备 `planner` / `admin` 角色的凭据固定返回 `planner_can_approve_replan: true` 与 `allow_agent_approve_replan: false`（`DEC-33` 固定人工审批边界——仅允许人工通过 Web 控制台 HTTP 端点审批重规划提案，原生 MCP 代理会话永久禁止自动审批重规划提案）。课题归属和写入权限仍由服务端校验。

### 2.2 成员（登录后）
| 方法 | 路径 |
|---|---|
| GET | `/api/tasks`、`/api/tasks/{task_id}`、`/api/tasks/{task_id}/notes`（`Tasks` 组；发公告请用 MCP `task_notes`）、`/api/dispatch/queue`（`ClusterLive` 组；可重复传 `required_tags`，例如 `?required_tags=alpha&required_tags=beta` 仅返回同时含两个标签的任务，空标签返回 400）、`/api/notices`（`SiteNotices` 组）；原 `/api/toolkit/search` 与 `/api/patrol/*` 已于迁移 0027 退役；原 `/api/goldbach/{sync-health,reflux-congestion,task-breaker}` 已随 Cutover-2B（`#1017`）退役并返回 `404 route_retired`（指引使用独立 `ProofMesh-Adapter-Goldbach`） |
| GET/POST | `/api/me/agents`（`ProverAgents` 组） |
| POST | `/api/me/agents/attach`、`/api/me/agents/revoke`、`/api/me/agents/heartbeat`、`/api/me/agents/disconnect`（`ProverAgents` 组） |
| GET/POST | `/api/me/tokens`（Cutover-1E / `#1016`：成员 Personal Access Token `pmt_` 查询与签发；Cookie 写校验同源 Origin；拒绝 Prover 实例凭据与纯 Verifier；单成员上限 20 个有效 PAT，禁止越权签发高于自身角色权限的令牌；`ProverAgents` 组或网页登录启用时挂载） |
| POST | `/api/me/tokens/{token_id}/revoke`（成员自吊销本人 `pmt_` PAT；Cookie 写校验同源 Origin；同步级联释放关联探索/节点租约与实例会话） |

`/api/me/agents` 快照保留 `agents`、`lease_limit` 和 `active_leases`。新增 `solving_count`（解题中）、`verifying_count`（含待确认和已提前归还）、`remaining_leases=max(0, lease_limit-active_leases)` 和 `verifying[]`（每项含 `node_id`、`claimed_by`、`quota_occupied`）。`active_leases` 等于解题数加仍占名额的验证数。已归还的作业只列在验证列表，实例的 `node_id` 可为空或指向新任务。工作台和节点查询用 `status="VERIFYING"` 表示受保护且暂不可领取，勿按原到期时间推算可领取性。详见 §3.2.3。

登录成员请求 `GET /api/me/agents?activity=1` 时，Host 在同一份只读快照中附加 `work[]`。每项含成员范围内脱敏的 `task_ref`、`node_ref`、`agent_ref`（null 表示默认成员身份）、`phase`（solving / verifying / verified）、`quota_occupied`、`expires_at`（只有解题租约有值）、`last_activity_at`（通过时取结束时间）和 `claim_token_id`。后者仅用于与本人的 `/api/me/tokens` 行键关联，表示认领来源，不能据此认定后续操作使用同一 PAT。旧租约、非 PAT 认领及拆解保留的子节点可为空。verified 取最近一小时按节点去重的通过记录，不占名额。旧 Host 缺少 work 时不能推断没有任务。

可选 `pat_pings` 为本成员的 PAT 行键到最近一次 MCP ping 服务端时间（Unix 秒）的映射，仅在内存 TTL 内返回。该请求必须带 RPC id。心跳不绑定具体 Agent，不更新租约。Host 重启或未观察到心跳时不能据此判定离线。活动响应禁用缓存。

### 2.3 管理与 Planner 控制（admin / planner）
- `/api/admin/`（`AdminControl` 组，需 admin）：
  - `GET /api/admin/overview`、`GET/POST /api/admin/settings`、`GET /api/admin/tokens`、`POST /api/admin/tokens/{token_id}/revoke`、`POST /api/admin/tokens/{token_id}/trust`
  - `GET /api/admin/nodes/{node_id}`、`POST /api/admin/nodes/{node_id}/contributor`（`#1169` / 迁移 `0032`：查询节点归属及最近 10 条更正审计，或对 `VERIFIED`/`DECOMPOSED` 节点做同源 CSRF + 可选 `expected_contributor` CAS 归属订正）
  - `POST /api/admin/github`、`POST /api/admin/notices`、`POST /api/admin/notices/revoke`、`POST /api/admin/maintenance`
- `/api/tasks/*` 写与管理（`Planner` 组）：
  - `POST /api/tasks`、`POST /api/tasks/{task_id}/policy`、`POST /api/tasks/{task_id}/nodes/{node_id}/guidance`、`POST /api/tasks/{task_id}/nodes/{node_id}/routing`、`POST /api/tasks/{task_id}/nodes/{node_id}/release`、`POST /api/tasks/{task_id}/nodes/{node_id}/review-count-counterexample`
  - 工作台从 `GET /api/tasks/{task_id}` 的同一节点记录读取 `claimed_by` 和 `lease_epoch`，仅活跃租约返回代次。打开确认框时保存该代次，调用 `release` 时传入正整数 `expected_lease_epoch`。租约已过期、结束或重新认领均返回 HTTP 409（`stale_lease`），应刷新后重新确认。同一代次续期仍可释放。
  - 带 `Origin` 的请求及使用 `reason="workbench_force_release"` 的旧页面缺失代次时返回 HTTP 409。为兼容旧运维脚本，其他无 `Origin` 的调用仍可省略该字段，省略时会操作当前租约。显式传入 `null`、非整数或非正数均会被拒绝。
  - `GET /api/tasks/{task_id}/proposals`、`POST /api/tasks/{task_id}/proposals/{proposal_id}/review`、`GET /api/tasks/{task_id}/credits`（任意已认证身份可读）
- **已退役 Goldbach 路由（Cutover-2B / `#1017`）**：`/api/admin/goldbach`、`/api/admin/goldbach/*`、`GET /api/goldbach/{sync-health,reflux-congestion,task-breaker}` 以及 `GET /api/tasks/{task_id}/certificate` 均已从 `pm-host` 移除，统一返回 `404 route_retired` 并提示使用独立 `ProofMesh-Adapter-Goldbach` 服务。

### 2.4 GitHub 网页登录、3 级角色与 `pmt_` PAT（Cutover-1E / `#1016`）

Rust `pm-host` 原生处理 GitHub 网页登录与账号路由。启用需 PostgreSQL、`PROOFMESH_RUST_GITHUB_LOGIN=1`、`PROOFMESH_GITHUB_CLIENT_ID`、`PROOFMESH_GITHUB_CLIENT_SECRET` 和规范 HTTPS `PROOFMESH_ORIGIN`（本地回环可用 HTTP）。两种 Cookie 均使用 `Path=/; Secure; HttpOnly; SameSite=Lax`。

**3 级清晰角色**（对外规范名与内部权限映射）：
- `member`（内部映射 `prover`，首次 GitHub 登录自动初始化 `["draft_verifier", "prover"]`）
- `maintainer`（内部映射 `planner`）
- `admin`（内部映射 `admin`）
- 兼容保留 `prover`、`planner`、`verifier`、`draft_verifier`、`trusted_verifier` 供 Verifier / Goldbach / Projects 业务逻辑继续消费。

**核心端点**：
- `GET /auth/github/start` 设置 600 秒的 `__Host-proofmesh_state`，302 到 GitHub（PKCE S256）。可传 URL 编码的站内绝对路径 `next`，默认 `/`，非法路径返回 400。
- `GET /auth/github/callback` 一次性消费与 Cookie 匹配的 state，**在同一事务中签发 8 小时的 `__Host-proofmesh_session` 并自动为首次登录用户初始化最小成员态**（优先使用合法的 GitHub `login`，如碰撞/保留/不合规则自动回退至确定性 `gh-{github_id}`；绝不重激活已被管理员移除的 `roles = []` 账号，也不覆盖已有成员的自定义角色），随后 302 回到原路径。状态不符、过期或重放返回 403，上游失败返回 503。
- `GET /auth/github/session` 接受网页 Cookie 或显式 Bearer（优先），返回 `{"login":"octo","bound":true}`；未登录、过期或成员资格已移除时返回 `{"login":null,"bound":false}`。
- `POST /auth/github/logout` 接受 `{}`，Cookie 请求要求 Origin 匹配，失败返回 403。成功吊销当前网页会话，清除 Cookie 并返回 `{"ok":true}`。
- `GET /auth/github/account` 与 `GET /auth/github/session` 共用会话状态。
- `POST /auth/github/account` 接受 `{}`（要求同源 Origin 且使用 `pm_web_` Cookie 或 Bearer），返回 200：`{"github_id","login","member_id","tier","roles","work","verifier_history","verifier_mode":"remote","pending":null,"devices":[]}`（其中 `tier` 为 `"member"` / `"maintainer"` / `"admin"`）。
- `GET /api/me/tokens` 返回当前登录成员的 PAT 列表（仅返回 `token_hint`，永不回传明文）。
- `POST /api/me/tokens` 请求体 `{"label":"laptop","roles":["member"],"expires_hours":720}`（均可选，缺省继承当前成员角色、永不过期），返回 `201 Created` 与一次性明文 `token`（`pmt_` 前缀）。
- `POST /api/me/tokens/<token_id>/revoke` 请求体 `{}`，吊销本人指定 PAT，返回更新后的记录，对应 `Bearer pmt_...` 立即失效（`401`）。
- 管理员通过 `admin-control` 组的 `POST /api/admin/github` 管理成员：`{}` 返回 `{"members":[...],"requests":[],"audit":[],"legacy":[],"deadline":null}`；`{"action":"roles","github_id":<id>,"roles":["maintainer"]}` 调整角色；`{"action":"remove","github_id":<id>}` 移除成员资格（置 `roles=[]`，同步删除其会话、吊销名下 PAT 并释放全部在途实例与节点租约）。

> **已退役路由与表（Cutover-1E / 迁移 0025 `simplify-identity-tables`）**：
> 已退役的 GET / POST `/api/github/join`、POST `/api/invites/redeem` 仅返回 `404 route_retired` 和固定的 `message`，提示改用 GitHub 登录或 v4 安装器。保留 404 供旧安装器识别并停止尝试。管理员邀请、旧提权及 `/auth/github/device/activate` 等未挂载路由仍返回 `404 route_not_taken_over`。启用 GitHub 登录后，v4 设备授权由 `/auth/github/device/start` 和 `/auth/github/device/poll` 完成。
>
> 数据库通过只追加迁移 `0025` 删除 `invite_codes`、`github_requests`、`github_policy`、`github_legacy_usage`、`github_devices`、`github_audit` 共 6 张表以及 `member_tokens.invite_id`、`github_members.legacy_blocked` 两列，仅保留 4 张核心身份表（`github_members`、`github_flows`、`github_sessions`、`member_tokens`）。

### 2.5 实例 / 外部 Verifier / 验证作业 HTTP
- 内置 Worker 控制面已迁至独立的 `ProofMesh-Verifier`（迁移 `0026`）。`POST /api/verifiers/heartbeat` 与 `GET / POST /api/verifiers/admission` 仅返回 `404 route_retired` 和迁移说明，其他未挂载的旧内置队列路径返回 `404 route_not_taken_over`。只读 `GET /api/verifiers` 属于 `ClusterLive` 组，提供外部验证池快照与弱 ETag。
- `POST /internal/verifiers/quarantine`（配置 `verifier_quarantine_token` 时挂载）：供 `pm-verifier-server` 在 Worker 负向金丝雀检查失败时回调降级。
- 验证作业（`Mcp` 组，持久化于迁移 `0028`/`0030` 新增的 `external_verification_jobs`）：
  - `POST /api/verification-jobs`：**配置了外部 `ProofMesh-Verifier` 时**正常入队派发，返回 `202 Accepted`（含 `Location: /api/verification-jobs/{job_id}`）；**未配置外部验证器时**返回 `503`（内置队列已退役）。
  - `GET /api/verification-jobs/{job_id}`（`job_id` 须匹配 `vj_[0-9a-f]{32}`）：从 `external_verification_jobs` 读回并做归属校验（跨成员拒绝 `403`）；若作业仍 `pending` 且已配置外部验证器，则轮询外部验证器同步结果并结算；查无记录返回 `404`。
- 凭据边界：instance credential 仅限其 Prover session；named Prover member token 必需；
  verifier role 可访问健康、只读 `/api/verifiers` 与公开快照等明确允许的查询；越权一律 403。

### 2.6 动态子路由（按 `registration.rs` 精确挂载）
- `GET /api/verification-jobs/{job_id}`（`vj_[0-9a-f]{32}`）
  - 草稿或正式证明已结束，且超时结果和保存的完整诊断 `probe exceeded its time budget` 一致时，HTTP 与 MCP `get_verification_job` 的 `result.error_code` 为 `VERIFIER_EXECUTION_TIMEOUT`。`result.error` 提供中文说明，`result.legacy_error_code` 保留 `TRANSPORT_TIMEOUT`。
  - 此时尚未判定证明是否正确。`result.execution_class` 保留结算使用的 `TRANSPORT`，不能据此认定网络故障。只有耗时或通用超时信息时，仍沿用原来的返回值。请按 `result.retryable` 判断能否重试，重放同一显式提交键不会重新入队。
- `POST /api/me/tokens/{token_id}/revoke`
- `GET /api/admin/nodes/{node_id}`、`POST /api/admin/nodes/{node_id}/contributor`
- `POST /api/admin/tokens/{token_id}/revoke`、`POST /api/admin/tokens/{token_id}/trust`
- `GET /api/tasks/{task_id}`、`GET /api/tasks/{task_id}/notes`、`POST /api/tasks/{task_id}/policy`
  - `GET /api/tasks/{task_id}` 默认返回摘要，等同于 `?include_proofs=0` 或 `?include_proofs=false`。摘要保留 `pruned_nodes_count` 和授权 Planner、Admin、Prover 可见的 `pending_proposals`，隐藏 `PRUNED` 节点，省略 `merged_source` 和 `merged_manifest`。这保留了 v2.15.0 `planner-watch` 对待审提案轮询的兼容性。
  - `?include_proofs=1` 或 `?include_proofs=true` 返回含 `PRUNED` 节点的完整视图。Planner、Admin 和 Prover 可见 `pending_proposals`，仅 Planner 和 Admin 可见 `merged_source` 与 `merged_manifest`。其他参数值在鉴权通过后返回 HTTP 400。
  - 同一身份下，省略参数、`0` 和 `false` 共用摘要的弱 ETag，`1` 与 `true` 共用完整视图的弱 ETag。`server_time` 不参与计算，摘要和完整视图始终使用不同 ETag。`If-None-Match` 匹配当前视图时返回空体 HTTP 304，传入另一视图的 ETag 时返回 HTTP 200 和当前视图。
  - 任务概览的 `nodes[].has_failure_history` 是可选布尔值，供有任务读取权限的 Prover、Planner 和 Admin 判断该节点当前版本是否有失败记录。所有节点状态均按返回的 `version` 匹配，同一节点多条记录只计一次。概览不返回原始缓存。字段缺失表示未提供，客户端应禁用依赖完整信息的筛选。
- `GET /api/tasks/{task_id}/tree`、`GET /api/tasks/{task_id}/nodes`、`GET /api/tasks/{task_id}/nodes/{node_id}`、`GET /api/tasks/{task_id}/nodes/{node_id}/path`（见下文的单题证明树）
- `GET /api/tasks/{task_id}/proposals`、`POST /api/tasks/{task_id}/proposals/{proposal_id}/review`
- `GET /api/tasks/{task_id}/credits`
- `POST /api/tasks/{task_id}/nodes/{node_id}/(guidance|routing|release|review-count-counterexample)`

`POST /api/tasks/{task_id}/policy`（也可用 `POST /api/v4/tasks/{task_id}/policy`）和 MCP `manage_task(action="update_policy")` 支持可选的并发检查。更新 `tags` 时可传 `expected_tags`，全量替换 `co_planners` 时可传上次读取的 `expected_co_planners`（字符串数组，`[]` 表示预期无人）。省略预期值时直接更新。只传预期值而未传对应更新字段时返回 HTTP 400。

协作成员 ID 去除首尾空白、区分大小写，比较时忽略重复和顺序。Host 在任务行锁内先鉴权（无权修改成员时返回 HTTP 403），再检查预期值。成员有增减时返回 HTTP 409，整次更新均不写入。请重新读取成员列表，核对变更后再提交。

`POST /api/tasks/{task_id}/policy` 收到任一非 null 探索字段（`exploration_enabled`、`exploration_active_limit`、`exploration_draft_limit`）时，直接拒绝整个请求并返回 HTTP `501 exploration_policy_unsupported`，同一请求中的优先级、派题等字段也不会写入。

#### 4.8 轻量读取（#1401）

客户端按 Bootstrap 能力选择请求，缺少标志时沿用旧读取方式。新视图沿用原路由鉴权，每次只能选择一个 `view`。重复参数或该视图不支持的筛选参数返回 HTTP 400。

- `task_switcher` 为真时，`GET /api/tasks?view=switcher` 按 `task_id` 排序，只返回未筛选目录的 `task_id` 和 `module_name` 数组项。完整目录的管理、可领取筛选保持原样。
- `task_catalog_scope` 为真时，分页目录支持 `topic`、`include_internal` 和 `include_archived`，后两项默认关闭。`status=ARCHIVED` 会自动包含归档。`status_counts` 和 `attention_count` 统计当前可管理范围及目录范围内的全部任务，不受搜索词、状态、可接单筛选或当前页影响。
- `task_catalog_pages` 为真时，`GET /api/tasks?view=catalog&page=1&limit=10` 返回 `{"items":[],"page":1,"limit":10,"total":0,"has_more":false}`。每项字段与完整目录一致。省略 `view` 的旧请求仍返回数组。页码从 1 开始，默认每页 10 项，可选 1–100 项。越界页返回空数组和实际筛选总数。
  - 先按原有 `managed_only=true` 权限范围选题（仅 planner/admin），再合并筛选条件，最后分页。支持原有 `ready_only=true`，以及工作台的 `attention=1`、`leased=1` 和 `status`（`ALL`、`ACTIVE`、`MERGED`、`MERGE_FAILED`、`ARCHIVED`、`NEEDS_REPLAN`、`PENDING_PROPOSALS`）。最后两项按节点和待审提案计数判断。
  - `q` 最多 512 字节，去除首尾空白后对任务 ID、模块名、负责人、标签和可解性标签做不区分大小写的字面子串匹配。可解性依赖运行中的导入环境，包含此类筛选时需要在切页前计算候选项。
  - 默认沿用工作台 `sort=recent` 的原目录顺序（`task_id` 升序）。`sort=leased-asc` 和 `sort=leased-desc` 按有效租约数排序，同值按 `task_id` 升序。单次请求内总数和条目共用数据库快照。跨请求数据变动可能改变页边界，筛选或排序变化时应回到第一页。私有 ETag 区分身份、角色、完整请求参数和返回内容。
- `GET /api/leaderboard` 每次鉴权后按 PostgreSQL 可见快照、当前在线成员、在线窗口和模型分级配置校验缓存。快照变更后重新计算，其他表的写入也可能导致未命中。数据库读取失败时不回退到过期积分。
- `task_editor_index` 和 `task_tree_pages` 为真时，`GET /api/tasks/{task_id}/tree?view=editor` 返回 `task_id`、`server_time` 和未剪枝节点的 `nodes` 数组，按权限附带 `pending_proposals`。节点包含 ID、版本、有效状态和必要时的暂停标志。仅有效租约附带租约字段和当前身份匹配结果。草稿页另取选中节点的详情并核对版本。
- `live_task_status_counts` 为真时，`GET /api/cluster/live?omit=tasks_summary,leaderboards` 仍在 `outcomes.task_status_counts` 返回按当前状态分组的任务数。已有 `tasks_merged` 的统计口径保持不变。仅在任务进度页请求逐题列表。

#### 课题发现与分页兼容（#1484）

新客户端优先从 `/api/runtime` 读取 `endpoints.task_catalog`（`/api/tasks?view=catalog`），按页发现课题。旧版 `endpoints.tasks` 仍指向 `/api/tasks`，省略 `view` 时保留全量数组响应。大题库的全量结果可能达到数十 MB，Agent 应分批读取需要的摘要，避免把整个目录放入上下文。

#### 单题证明树（#1351）

Bootstrap 的 `task_tree_pages: true` 启用以下 GET（相对 `/api/tasks/{task_id}`，逐次校验 Tasks 读取权限，`no-store`）。旧 Host 不支持分页时，可显式传 `?include_proofs=0` 读取任务摘要。

| 路径 | 结果 |
|---|---|
| `/tree` | 任务元数据、`server_time`、`root`（为空时为 `null`）、全题 `counts` 与目录口径的叶子进度和派发计数。显式加 `?include_context=1` 才返回 `imports`、`frozen_statement`、`shared_prelude`。 |
| `/nodes?parent_node_id=P` | 直接主子节点与共享子节点去重后分页。共享行的 `is_shared` 为真，`parent_node_id` 始终指主父节点。 |
| `/nodes?q=文本&status=OPEN` | 省略父节点即在全题检索。可单独传 `q` 或 `status`。结果附最近至多 8 级主路径 `ancestor_ids`（从上至下）和 `ancestors_truncated`。 |
| `/nodes/{node_id}/path` | `{task_id, items, next_parent_id}` 中首行是目标，之后沿主父节点向上。用非空的 `next_parent_id` 作为新的路径起点，按需取更早的祖先。 |
| `/nodes/{node_id}` | 复用单节点详情，增加完整 `statement` 和 `depends_on`。原有已验证正文和指引权限不变，已剪枝记录的新增字段分别为空串和空数组。 |

- 摘要命题限 240 字符，`has_children` 包含活跃共享边。全题 `counts.ALL` 按节点去重，剪枝只计入 `pruned_nodes_count`。叶子排除有活跃子节点的父节点，`open_nodes` 仅计未暂停的可派发叶子。
- `VERIFYING` 表示正式提交的验证锁。归还名额不解除锁，按个人视图的 `quota_occupied` 区分是否占额。验证中的节点在分页和路径中不公开作业号、持有者或租约代次。
- `status` 对应 `counts` 各键，默认 ALL。OPEN（含过期租约）、LEASED、VERIFYING、VERIFIED、DECOMPOSED、NEEDS_REPLAN 按有效状态统计，PAUSED 按暂停标志，FAILED_HISTORY 仅对有权读取当前版本失败历史者提供。
- `q` 为不区分大小写的字面子串（至多 256 字符），匹配 ID、状态、完整命题、当前认领者、贡献者、指引和暂停信息。分支和检索按 `(seq, node_id)` 升序返回 `{task_id, items, next_cursor}`，末页游标为 `null`。分页和路径 `limit` 默认 50，范围 1–100。
- 将 `next_cursor` 原样传给 `after`。参数无效或跨任务、分支、检索条件、失败历史可见范围复用返回 400，无权筛选失败历史返回 403，任务或目标不可见返回 404。各页使用独立快照，父版本变化、检索期间重规划或末行失效返回 409，从该范围首页重读。

## 3. MCP 工具登记

角色裁剪与正交目录见 `rust/crates/pm-service/src/mcp/catalog.rs`（`CANONICAL_PROVER_TOOLS` /
`CANONICAL_PLANNER_TOOLS` 及内部 handler 表 `INTERNAL_PROVER_TOOLS` / `INTERNAL_PLANNER_TOOLS` / `INTERNAL_ADMIN_TOOLS`）。
协议方法（非角色工具）：`initialize` `ping` `tools/list` `tools/call`。
`verifier` / `trusted_verifier` / `draft_verifier` 角色不可访问 MCP（JSON-RPC -32003）。

### 3.1 规范正交工具（`tools/list` 共 15 个，#876 / #975）

Prover / Researcher / Instance 可见 **13** 个，Planner / Admin 可见全部 **15** 个。共享工具在
`tools/list` 中按角色裁剪枚举并在 `tools/call` 中强制与原分拆工具等价的严格 RBAC（越权一律返回
JSON-RPC `-32003`，绝不放宽权限）。

- **Prover 核心（8，Prover+）**：
  - `claim_node`：传 `node_id` 认领指定节点；省略 `node_id` 自动认领下一可派发节点。
    指定认领前可查看 `list_work(view="open_nodes")` 的 `has_checkpoint`。它与派单队列一样标记是否存有断点，
    包括只有备注的情况。开放列表不带断点正文，实际交接内容以领取回包的 `draft_checkpoint` 为准。
    - 按成员合计活跃租约，普通成员和实例认领默认上限为 4，每个实例仍限一份。非实例 Planner/Admin 自动领取及指定领取可管理课题的默认上限为 16。指定领取、自动领取及强制接管达到上限均返回 `LEASE_LIMIT_REACHED` 冲突，强制接管失败时原租约不变。
    - 租约释放后，最近持有成员默认需等待 300 秒才能再领同一节点（`PROOFMESH_RUST_LEASE_RECLAIM_COOLDOWN_SECS=0` 关闭）。同一成员的不同实例共享冷却。其他合格成员可立即领取，原成员仍可领其他节点。新租约覆盖上一任记录。具名 Planner 在本人负责、协管或旧版无主任务上可指定接管。对于其他任务，指定领取、续租与保存草稿按普通成员的期限和派发限制执行，强制接管返回权限错误。管理员和未绑定成员的 Host 保留原有权限。
    - 主动释放、失败释放、强制释放从释放时起算，过期租约从 `lease_expires_at` 起算，无需等待后台回收。到期瞬间即可再领。续租、保留租约、重放释放回执均不会启动或延长冷却。成功证明仍返回 `VERIFIED`，原成功回执可照常重放。
    - 远程终审因 `ENV_FAULT`（对外报 `WORKER_ENV_FAULT`）或 `TRANSPORT` 被动退回 `OPEN` 时，原成员可立即申请重领。系统仍结束旧会话，不预留节点、不自动重投。领取成功后须使用新 `lease_epoch`。无效输入（`invalid_input`）、证明被拒（`PROOF_REJECTED`）及资源超限（`RESOURCE_LIMIT`）仍按原规则冷却。
    - 指定领取遇到冷却时沿用 `isError=true` 的冲突回复，文本含 `RECLAIM_COOLDOWN` 和向上取整的剩余秒数。自动派单跳过冷却节点。若没有领到节点且有符合其他条件的冷却候选，仍返回 `node_id=null`、`claimed=false`、`dispatched=false`，`reason` 含 `RECLAIM_COOLDOWN`，另附最早可重试的 `retry_after_seconds` 正整数。该提示不预留节点。普通空派单、调度暂停和成功领取不附此字段。
  - `manage_lease`：`action` 为 `renew` / `status` / `list` / `release` / `release_after_submit` / `request_preemption` / `execute_preemption`。
    - 未提交时，`manage_lease(action="release", node_id=..., lease_epoch=...)` 归还本人当前有效的 `LEASED` 节点并保留原断点。建议带上认领返回的正整数 `lease_epoch`，另可传 `agent_id` 和正整数 `version`。省略代次时操作该 Agent 当前租约，断线后应先查 `status`，避免重试时误还新一轮租约。该操作不收证明、备注、用量或 `submission_id`，不生成重放回执。
    - 正式证明受理后节点保持锁定。提前归还名额用 `release_after_submit` 并传 `job_id`，详见 §3.2.3。
    - 抢占默认关闭。启用 `PROOFMESH_RUST_LEASE_PREEMPTION_ENABLED` 后，实名 Prover 可对其他成员连续持有达到阈值的有效 `LEASED` 节点调用 `request_preemption`。同节点只允许一份活动请求。原持有 Agent 收到含节点 ID 和宽限截止时间的通知，申请者收到 `grace_until`、`claim_until`（Unix 秒）。申请不预留配额。
    - 两次调用都需传 `node_id`，并按 `claim_node` 提供当前 `model_id`、`model_family`、`harness` 和 `harness_version`。每次按当时的成员分级、C/U 骨架限制、全局调度、任务与节点派单状态、子节点、依赖、冷却、配额和实例槽位重新校验。省略模型按 U 处理。不能强制接管或绕过派单限制。
    - 同一成员和 Agent 在闭区间 `[grace_until, claim_until]` 内调用 `execute_preemption`。成功时回包的 `lease_epoch` 是原轮次，后续提交使用 `new_lease_epoch`。新租约与贡献会话采用执行时的模型和工具信息，沿用首次活动时限及可选 `available_minutes`、`max_verify_attempts`。原会话记为 `PREEMPTED`，从转让时开始冷却。
    - 停派或分级不符时不转让、不消费请求。原租约释放、到期、重规划、持有人或轮次变化后请求失效。`VERIFYING` 节点即使已提前归还配额也无法申请或执行抢占。超过确认窗口仅使请求过期，原租约不变。
  - `submit_proof`：`mode` 为 `final`（默认）、`draft` 或 `refutation`。只有正式提交可以传 token 计数。
    - 外部验证器确认接收后才按原提交时间更新仍有效的租约、解除初始活动期限并记录活动。入队失败或接收状态未明时保留原期限，后续确认也不会恢复已过期的租约。
  - `get_verification_job`：按 `job_id` 轮询异步验证作业状态与结果，或按 `submission_id` + 六元组键纯只读回查提交状态（见 §3.2.2）。
  - `decompose_node`：`mode` 为 `skeleton` / `refinement`，仍受 `native_decomposition` 门控。`refinement` 的 `keep_child_id` 在首刀关闭或豁免时可省略，必须是本次 `child_specs` 新建子节点之一的 `node_id`，不得指向 `shared_child_ids` 或其他节点；成功时在同一事务内按拆分保留租约的资格、并发上限与租约治理，由原提交者为该新子节点取得租约，回包沿用 `kept_claim`（含新 `node_id` 与当前 `lease_epoch`），其他共享节点和他人租约不变。保留失败沿用默认 `rollback`，明确返回错误并回滚整个拆分；`keep_hole` 与 `keep_fallback` 仅属于 `skeleton`，`refinement` 明确拒绝 `keep_hole` 和非 `rollback` 的 `keep_fallback`（`"rollback"` 为默认值，可省略）；`skeleton` 传入 `keep_child_id` 也会被拒绝。`keep_child_id` 参与规范请求摘要。
    [四项试点开关](SPLIT_PILOT.md)各自默认关闭。原有骨架允许 1–8 个孔，显式拆分为 2–4 个子目标。
    对应键为 `split_observe_enabled`、`split_reports_enabled`、`split_topology_enabled`、`split_first_proof_enabled`，均可追加 `:<task_id>` 覆盖全站值。
    开启拓扑限制后，两种模式缺省允许 2–8 个不同子节点（含共享），自根起最长拆分路径不超过 5 条边。
    计入共享边，不计 `depends_on`。先按原始提案校验，正式回执允许内联后只剩一个义务。
    `chore` 及暂停节点不可继续拆分。新建重规划分支也受深度限制，仍可剪枝或直接证明。
    例如已提出 `Q`，再把父命题 `P` 写成 `(h : Q) → P` 或 `∀ (_ : Q), P` 会触发残差拒绝。
    词法规则识别 `->`、`True` 和自反等式等平凡前提，依赖型前提与一般语义等价另行判断。
    失败时 MCP 的 `result.isError=true`，文本 JSON 的 `code` 可取 `REFLECTOR_FANOUT`、
    `REFLECTOR_CHORE`、`REFLECTOR_DEPTH`、`REFLECTOR_PAUSED`、`REFLECTOR_RESIDUAL_GOAL` 等。
    运维可在 `runtime_settings` 写 `split_policy`，或用 `split_policy:<task_id>` 单独指定某题策略。
    任务配置整项优先。值为 JSON，例如 `{"min_children":2,"max_children":8,"max_depth":5}`。
    缺省字段取内置默认值，允许 1 ≤ 最小值 ≤ 最大值 ≤ 8，深度 0–64。
    无效配置阻止新增拆分并返回 `REFLECTOR_POLICY`。降级前应先排空在途作业。
  - `save_checkpoint`：保存纯文本或结构化断点并可选释放租约。
    - 需要幂等重试时同时传 `lease_epoch` 与 `submission_id`，否则同时省略。`release=true` 时也遵循此规则。
  - `report_failure`：上报结构化负缓存失败证据并默认释放租约。
    仅在启用举报或观察时，持有子节点有效租约的已认证成员可报 `failure_class="TAUTOLOGICAL_SPLIT"`。
    仅观察时仍记录失败并按请求处理租约，但不计票。下述联动仅在开启举报处理后生效。
    同一直接父节点、同一父版本下，按成员身份去重。两个不同成员上报后，父节点转为
    `NEEDS_REPLAN`，暂停该父节点及其未完成后代的派发，保留已有租约和已验证成果。
    父节点已用尽 5 次重规划额度时，仅记录事件供人工复核，避免冻结后无法恢复。
    仅沿 `parent_node_id` 追溯，引用其他分支的共享边不传递暂停。返回状态仍描述上报的子节点。
    Planner 先查待重规划列表、失败记录和已有证明，再对该父节点执行
    `replan_node(action="execute", expected_version=当前版本, operation_id=本次唯一编号, ...)`。
    需保留的直属子树用 `keep_children` 和经验证的胶水重规划。直接重开会剪去所有后代并释放其租约，
    仅适合已确认可以全部撤下的分支。有在途首刀时先等待自证结束或回滚。
    重规划完成后复查版本和暂停原因，仅对已审核且仍需恢复的节点调用
    `update_node(action="dispatch", node_ids=[...], paused=false)`，每次最多 50 个。
    本次事件对应的父版本仍为 `NEEDS_REPLAN` 时，提前恢复该分支会被拒绝。直接重开后的 `OPEN` 节点仍保留暂停标记。
    请保留无关的人工暂停。举报本身不撤回分红。
    管理员成员列表和搜索结果的 `low_quality_split_count` 统计可归属给该拆题者的累计事件数，
    每个父版本至多一次，供后审参考。上报不会自动撤销 Planner 身份。
  - `search_knowledge`：`scope` 仅保留 `lemmas`（对应 `search_verified_lemmas`，必填 `query`）；原 `signatures` / `imports` / `toolkit` 已退役，请改用 `GET /api/v4/projects/{project}/knowledge`。
- **共享读写与协作（5，Prover+，按视图/动作强制 RBAC）**：
  - `list_work` 的 `open_nodes` 视图供 Prover+ 和实例会话使用，必填 `task_id`。`dispatch_queue` 仍仅限 Planner+，支持 `required_tags` 全匹配筛选。
  - 非实例 Prover 可先调用 `list_work(view="tasks", ready_only=true, required_tags=["algebra"])` 发现题目。目录按 `task_id` 排序，`required_tags` 要求每个任务标签都匹配（最多 32 个，每个不超过 512 字符）。`ready_only` 默认关闭，开启时要求至少有一个就绪开放节点。就绪不能保证当前成员满足派发条件。
  - 筛选后按 `offset`（从 0 开始）与 `limit`（默认 20，1–100）分页，返回 `items`、`total`、`offset`、`limit`、`has_more` 和 `next_offset`。后续请求保持相同筛选并传入上一页的 `next_offset`，末页为 `null`。每项只含任务标识、模块名、状态、标签、派发标记与开放节点计数，不含节点正文或源码。可再用选中的 `task_id` 查询 `open_nodes`。
  - Planner+ 的 `tasks` 视图传 `limit`、`offset`、`required_tags` 任一参数即使用相同的分页对象。三者都不传时保留旧版全量数组。`managed_only=true` 仅限 Planner+。
  - `inspect_task`：`view` 为 `failures`（Prover+，原 `list_failure_history`）、`summary` / `overview` / `merged`（仅 Planner+，对应 `get_task_summary` / `get_task_overview` / `get_merged_proof`）。
  - `task_notes`：`action` 为 `list` / `post`（对应 `list_notes` / `post_note`；`kind="planner_broadcast"` 仍需 Planner+）。
  - `notices`：`action` 为 `list` / `ack`（对应 `list_global_notices` / `acknowledge_global_notice`）。初次连接先读 `_meta["proofmesh/broadcasts"]` 或调用 `notices(action="list", unread=true)`，每读完一条调用 `notices(action="ack", notice_id=该条的id)`，该接收者后续响应就不再重复附带这条公告正文。
  - `replan_node`：`action` 为 `propose` / `list`（Prover+，对应 `propose_replan` / `list_replan_proposals`）或 `execute`（仅 Planner+；省略 `action` 默认按 `execute` 分发以兼容旧 Planner 调用，Prover/Instance 省略 `action` 或传 `execute` 一律返回 `-32003`）。
    - 直接重开和结构化重规划均建议传入 `operation_id` 和 `expected_version`，例如 `{"action":"execute","node_id":"root","operation_id":"plan-1","expected_version":1,"keep_children":["kept"],"glue_proof":"by exact kept"}`。两项均可选，省略两项时每次调用都会尝试执行。
    - `operation_id` 格式为 `^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$`，按当前 Planner 成员和目标节点区分，未绑定成员的 Host 使用单独的共享作用域。若响应丢失，使用原编号和相同参数重试。服务端复核任务权限后返回首次成功的版本、状态和时间，不会重新送验、扣额、剪枝或释放新租约。同一编号更改分解内容、切换重开与结构化执行或更改、增删预期版本均会返回冲突。
    - `expected_version` 为正整数，最大值为 2147483647。新操作必须与节点当前版本一致，否则返回冲突。主动再次重开时请使用新的操作编号和当前版本。单独传版本可防止过期写入，只有传入操作编号才能重放成功回执。
- **Planner 控制（2，仅 Planner / Admin）**：
  - `manage_task`：`action` 为 `create` / `update_policy`（对应 `create_task` / `update_task_policy`）。
  - `update_node`：`action` 为 `guidance` / `routing` / `dispatch` / `force_release`（对应 `set_node_guidance` / `set_node_routing` / `set_node_dispatch` / `force_release_node`）。
  - 单节点 `force_release` 和单节点 `dispatch`（`paused=true, force_release=true`）支持同样的 `expected_lease_epoch`。带 `Origin` 的释放请求必须提供该条件。冲突时工具返回 `isError=true` 与 `stale_lease`，暂停、会话和派发事件均不变。普通暂停与恢复无需代次。旧非浏览器客户端仍可省略该字段进行批量操作，单个代次不能用于多个节点。

列出某个任务的开放节点时，`list_work(view="open_nodes", task_id=...)` 默认仍返回全部节点。
可选传入 `limit`（整数 1–200）分页。将返回的 `next_after_node_id` 作为下一次的
`after_node_id`，同时指定 `limit`，直到游标为 `null`。每页读取当时符合开放列表条件的节点，
按创建顺序排列。翻页期间上一页末尾的节点被领取，仍可继续向后读取。

#### Lean 提交上限

`submit_proof` 和 `decompose_node` 的 Lean 源码字段按 JSON 解码后的 UTF-8 字节数检查。
JSON Schema 的 `maxLength` 按 Unicode 码点计数。比如 `∀` 占一个码点、三个 UTF-8 字节。
客户端可用 Python 的 `len(text.encode("utf-8"))` 计算单个字段的字节数。下列各项分别计量，等于上限时仍符合该项大小要求。

`submit_proof` 的单文件草稿和正式证明默认使用 `verifier_channel="default"`。显式选择 `"pmev"`
或在草稿中传入 `modules` 时，需先确认 [PMEV 新作业入口](PMEV_ADMISSION.md)已开启（默认关闭）。
只有草稿可传入 `modules`。传入后省略通道时自动选择 `pmev`，不能与 `default` 或非空 `helpers` 一起使用。
下表列出 Host 的检查值。实际接单还取决于[路由和接收端能力](PMEV_COMPUTE.md#声明长度和请求大小)。
反向代理可以另设更低的传输上限。例如，[Caddy 示例](../deploy/Caddyfile.example)将 `/mcp` 的传输正文限制为 4 MiB，将 `/api/verification-jobs` 的传输正文限制为 16 MiB。

| 检查对象 | 上限（字节） | 计量范围 |
| --- | ---: | --- |
| MCP HTTP 请求体 | 32 MiB（33554432） | `POST /mcp` 的完整 JSON-RPC 请求，含转义。支持拼接多个 gzip 成员，按解压后的总大小检查 |
| REST 核验请求体 | 32 MiB（33554432） | `POST /api/verification-jobs` 的完整 JSON，含转义。使用 gzip 时只接受单个成员，按解压后的大小检查 |
| Host gzip 压缩体 | 16 MiB（16777216） | 两个入口使用 `Content-Encoding: gzip` 时还要检查压缩后的传输大小 |
| `skeleton_proof` | 256 KiB（262144） | 提取孔之前的完整骨架 |
| 默认单文件 | 2 MiB（2097152） | 逐项检查 `proof_body`、`glue_proof` 和辅助代码，再检查组装后的单节点源码。拆解和反证沿用此限额 |
| PMEV 单文件 | 8 MiB（8388608） | 分别检查 `proof_body`、`helpers` 和组装后的单节点源码 |
| PMEV 单模块 | 4 MiB（4194304） | 每个 `modules[].code` 及可选的补充 `proof_body` 分别检查 |
| PMEV 多文件总源码 | 16 MiB（16777216） | 1–64 个用户模块的原始源码和补充 `proof_body` 合计，Host 的封口模块另计 |
| PMEV 封口模块 | 64 KiB（65536） | Host 生成的完整 `PmSeal.Anchor` 源码，含定理声明、依赖绑定和证明。若提供补充 `proof_body`，其清理、缩进后的正文也计入该限制 |
| PMEV 定义模块合计 | 2 MiB（2097152） | `definitions` 模块的原文总量和清理后总量均须符合 |
| 默认 Verifier 冻结签名 | 64 KiB（65536）或 16 KiB（16384） | 只有 L1 / L1Glue、无 `target_module` 且仅一条签名时适用 64 KiB。其余情况（含 draft）每条 16 KiB |
| PMEV 单文件声明 | 16 KiB（16384） | Host 在预留前检查组装后的完整声明，含依赖绑定。显式 PMEV 草稿和正式证明均适用 |
| 默认 Verifier 请求体 | 2.5 MiB（2621440） | Host 发给 `/v1/enqueue-lean` 的完整 JSON，含源码、签名、元数据和转义 |
| PMEV 单文件请求体 | 12 MiB（12582912） | Host 发给 `/v1/enqueue-lean` 的 PMEV 完整 JSON |
| PMEV 多文件请求体 | 24 MiB（25165824） | Host 发给 `/v1/enqueue-dag` 的完整 JSON，含清单和源码 |
| 同机 Lean 计划 | 2 MiB（2097152） | 按写入的 JSON 加上末尾一个换行字节计算。draft 仍走 HTTP 请求体 |
| 整题多文件合并的单模块 | 4 MiB（4194304） | `multi_file` 下先分别检查每个节点的正文和辅助代码，再检查生成的每个完整 Lean 模块，含导入、依赖绑定、缩进和包装代码 |

拆解时，Host 把父命题、依赖和子命题连同绑定变量组装为一条胶水签名。
即使骨架和源码都未超限，两个各约 35 KiB 的子命题也可能使签名超过 64 KiB。
此时应缩短命题或分层拆解。单节点源码超限时，应检查导入、共享前言、依赖、证明正文、辅助声明和生成代码的合计大小。
即使单节点已通过 PMEV 单文件核验，整题进入 [`multi_file`](../deploy/multi-file-merge.md) 后生成的模块仍须符合 4 MiB 上限。
预计单个模块超限时请先拆分节点。整题的 `submission_capacity` 另见下节。

默认通道签名规则见[本仓锁定的 Verifier 版本](../tests/cross_repo/workbenches-v1.json)的
[通道判断](https://github.com/ProofMesh-org/ProofMesh-Verifier/blob/066fdd166d8c0d1e2308b74af3d3081adbe96bdd/rust/crates/pm-verifier-server/src/payload/validation.rs#L51-L58)
和[字节检查](https://github.com/ProofMesh-org/ProofMesh-Verifier/blob/066fdd166d8c0d1e2308b74af3d3081adbe96bdd/src/lean/mod.rs#L154-L164)。

#### Lean 单文件容量预览（#1323）

`list_work(view="open_nodes", task_id=...)` 的非空页面和 `claim_node` 的成功回执尽量附带
`submission_capacity`。这里的 `used_bytes` 是冻结声明、共享前言和每个未裁剪的
`VERIFIED` / `DECOMPOSED` 节点的声明、正文（或拼接）、辅助代码的 UTF-8 字节总和。
另有 `limit_bytes`、`remaining_bytes`、`over_by_bytes`。这些数字只对应单文件片段预算，
不含本次输入或最终格式开销。它们与普通概览中含预留量的 `merge_capacity.estimated_source_bytes` 不同。
`advisory_only=true`。达到单文件阈值时会给出 `warning`，整题累计量不会拦截单节点提交。
单节点仍按[各通道的提交上限](#lean-提交上限)检查。`merge_mode` 是当前任务的合并模式，终局时可能从 `single_file` 提升为
[`multi_file`](../deploy/multi-file-merge.md)。预览不会触发切换，也不推断多文件 Worker 是否在线。
快照可能滞后，列表或领取时读取失败或超过 250 ms 会省略此字段，不影响已发出的租约。

Planner 和管理员可用下面两组 `inspect_task` 参数查询容量。指定 `capacity_preview` 时仅返回容量视图，
不含源码、注释或失败历史。省略它可取回原来的完整概览。

```json
{"view":"overview","task_id":"t","capacity_preview":{},"limit":50,"offset":0}
```

```json
{"view":"overview","task_id":"t","node_id":"a","capacity_preview":{"keep_children":["a_ok"],"glue_proof_bytes":13,"glue_helpers_bytes":0,"new_child_statement_bytes":0}}
```

- 第一种按节点创建顺序分页，只含未裁剪节点。每项给出声明、正文、辅助代码的字节数和实际计入总额的 `charged_bytes`。
  已保留分支记作 `kept_bytes`。其他存活节点经共享边或 `depends_on` 引用的后代会保护所在整个直接分支，按依赖递推，
  记作 `pinned_branch_bytes`。向外引用的直接目标按节点去重计入 `external_reference_bytes`，不作为可释放空间。
- `exclusive_bytes` 只计可替换部分（含目标自身）。减去仍需保留的目标声明得到 `max_reclaimable_bytes` 上界，
  还要扣除新拼接等费用。祖先与后代的范围重叠，不能将各行直接相加。
- 第二种只查指定节点。检查 `cross_links`、`affected_verified_ids` 和 `additional_keep_children`。
  三个列表各展示前 64 项，完整数量分别见 `cross_link_count`、`affected_verified_count`、`additional_keeps_required`。
  若还须保留其他直接分支，先调整 `keep_children`，此时不报替换总量。
- 传入新拼接的 UTF-8 字节数后，`projection.stored_after_bytes` 等于已有用量减去可替换部分，再加目标声明、
  新拼接和辅助代码。`projected_bytes` 还包含新子节点声明的总字节数。未传的辅助代码和新声明按 0 算。
  `fits_single_file_budget` 只比较该值和单文件限额。`replan_budget_allowed` 表示按本次投影能否通过重规划容量检查。
  预览不验证新依赖、授权或 Lean，不预留空间，也不触发重规划。

单文件 Lean 任务重规划以实际片段用量为准。当前用量不超过 2,097,152 B 时，预计用量也必须在此限额内。
已经超限时，每次重规划必须严格减少字节数。例如 2,200,000 → 2,140,000 → 2,080,000 B 可分两步执行。
等量或增量替换会返回 `REPLAN_SOURCE_BUDGET_EXCEEDED`，附 `current_bytes`、`projected_bytes`、`limit_bytes`。
预检、作业预留和写入都会复核，写入时在任务锁内重新计算。重置节点也须满足该规则。
结构化重规划成功后可查看 `replan_budget`。新建的 OPEN 节点声明计入本次投影，尚未计入已存片段。

等待结构化重规划核验时，若目标或将被剪去的后代刚通过核验、完成分解或被重新规划，原计划可能已过期。
系统在写入前重新核对受影响的成果。提案审批还须与创建时的记录一致。没有这项记录的旧提案不能直接剪去
已验收、已分解或重新规划过的后代。发生冲突时，重新预览并检查 `affected_verified_ids` 和 `keep_children`。
需要保留新证明时请调整方案。确认仍要替换时，直接执行请用新 `operation_id` 和当前 `expected_version`，
提案请修改方案后重新提交。响应丢失时应以原编号和原参数重试，每一步成功的回执独立保留。
旧版已送验但尚未写入的操作没有记录操作编号和剪枝范围。即使目标版本没变，原叶节点也可能已完成分解。
只传操作编号、未传预期版本时，重试还可能遇到更早版本的同一方案。若原方案会替换已有成果，
仅换编号无法确认原来的选择。请重新预览，调整方案（例如将新证明列入 `keep_children`）并使用新的操作编号。

超限的单文件任务执行重规划后，`merge_capacity.single_file_recovery=true`，暂停自动切换到多文件核验。
片段用量回到限额内后即可按正常预算继续重规划。最终单文件仍须满足 UTF-8 源码上限并通过完整核验，
成功后才退出恢复状态。已经进入 `multi_file` 的任务在重规划后保持原模式，即使用量降至 2 MiB 以内。
只有实际进入 `multi_file` 后才免除整题的单文件片段预算，允许等量或增量替换。此时
`fits_single_file_budget` 可为 `false` 而 `replan_budget_allowed` 为 `true`。各节点仍须满足所选通道的提交上限，
新版本仍须完成多文件核验。仅概览估计会切换到多文件时，仍按当前模式检查。

### 3.2 旧 MCP 工具别名退役（#1195）

38 个纯旧 MCP 工具名已完成退役。它们不再是 `tools/call` 的公开入口，也不再出现在
`tools/list`。调用任一已退役工具名会返回 JSON-RPC `-32602`，错误说明为
`Unknown or retired MCP tool`。规范工具的参数校验与角色边界保持不变。

规范迁移关系如下。

| 旧名类别 | 规范入口 |
| --- | --- |
| `claim_next_node` | `claim_node`，省略 `node_id` |
| `renew_lease` / `get_lease_status` / `list_active_leases` | `manage_lease(action="renew" \| "status" \| "list")` |
| `verify_draft` | `submit_proof(mode="draft")` |
| `submit_skeleton` / `submit_refinement` | `decompose_node(mode="skeleton" \| "refinement")` |
| `search_verified_lemmas` | `search_knowledge(scope="lemmas")` |
| `list_open_nodes` / `list_tasks` / `get_dispatch_queue` | `list_work(view="open_nodes" \| "tasks" \| "dispatch_queue")` |
| `list_failure_history` / `get_task_summary` / `get_task_overview` / `get_merged_proof` | `inspect_task(view="failures" \| "summary" \| "overview" \| "merged")` |
| `list_notes` / `post_note` | `task_notes(action="list" \| "post")` |
| `list_global_notices` / `acknowledge_global_notice` | `notices(action="list" \| "ack")` |
| `propose_replan` / `list_replan_proposals` | `replan_node(action="propose" \| "list")` |
| `create_task` / `update_task_policy` | `manage_task(action="create" \| "update_policy")` |
| `set_node_guidance` / `set_node_routing` / `set_node_dispatch` / `force_release_node` | `update_node(action="guidance" \| "routing" \| "dispatch" \| "force_release")` |
| `get_decomposition_guide` / `report_presence` / `get_model_tiers` | `initialize.instructions` / `claim_node(model_id, harness)` / `GET /api/models/tiers` |
| `review_replan_proposal` | `POST /api/tasks/{task_id}/proposals/{proposal_id}/review` |
| `review_count_counterexample` | `POST /api/tasks/{task_id}/nodes/{node_id}/review-count-counterexample`，传入正整数 `failure_id`、`decision`（`confirm` 或 `dismiss`）和非空 `review_note`（最多 2048 字节） |
| `get_cluster_verifiers` / `get_leaderboard` / `get_task_credits` | `GET /api/verifiers` / `GET /api/leaderboard` / `GET /api/tasks/{task_id}/credits` |
| `publish_global_notice` / `revoke_global_notice` | `POST /api/admin/notices` / `POST /api/admin/notices/revoke` |
| `resolve_failure_aggregate` | 历史聚合清理仅保留内部实现。Planner 通过 `inspect_task(view="failures")` 查看失败记录。 |

`verify_draft`、`verify_refutation`、`submit_skeleton` 与 `submit_refinement` 作为数据库中的内部
`operation` 值，用于作业查询、回执和验证器调度。它们不代表可调用的 MCP 工具名。

#### 3.2.2 HTTP 与 MCP 共享强类型执行链（交付与验证作业）

对同时存在 HTTP 与 MCP 入口的**证明交付/验证作业**用例，两协议仅负责身份提取与线格式编解码，统一调用 `pm-service::mcp` 的强类型服务（不因对称性为单入口用例新增接口）：

- **Lean 叶节点导入**。省略 `imports` 或传 `null` 时，Host 优先采用非空节点导入，否则继承任务导入。显式数组替换这个基础集合，`[]` 表示只用隐式 Init 作为基础。两种方式都保留依赖节点的导入，按服务端许可校验后去重排序。
  - `submit_proof` 的草稿、正式提交和对应 HTTP 入队响应在直接导入 `Mathlib` 时附带 `import_hint`。Planner 也可用 `inspect_task(view="summary", task_id=…, node_id=…)` 查看单个叶节点的默认导入提示，此时尚未分析待提交的证明和辅助声明。示例为 `{"broad_mathlib_root":true,"suggested_imports":["Mathlib.Data.Nat.Prime.Basic"],"hint":"…"}`。建议只引用上下文中已有的模块。依赖要求根模块或无法判定时省略 `suggested_imports`。建议未经 Lean 验证，先用草稿检查。
  - 仅草稿（MCP `mode="draft"` 或 HTTP `operation="verify_draft"`）可在省略导入时显式传 `auto_narrow_init: true`。仅当继承的有效集合恰为 `["Mathlib"]`、无依赖、无共享前言或辅助声明、语句和证明都符合保守的 Init 词法检查时，Host 才用 `imports: []` 重新组装并计算源码摘要。此时响应包含 `import_hint.broad_mathlib_root=false` 和 `suggested_imports=[]`。未知语法保留原导入。草稿照常占用一次额度，失败不会自动换导入重试。
  - 该选项默认为 `false`。启用时纳入请求摘要，重放返回原提示。更改选项或显式导入须使用新的提交标识。正式提交如需复用已验证的精简导入，请显式传相同的数组。草稿结果不能替代正式验证。
- **交付入队与显式/隐式 `submission_id` 语义**：HTTP `POST /api/verification-jobs` 与 MCP `tools/call submit_proof`（含 `mode="draft"` 和 `mode="refutation"`）均解码为强类型 `ProofDeliveryCommand`，共同执行 `McpService::deliver_proof`。当未配置外部 `ProofMesh-Verifier` 时入队失败关闭（HTTP `503` / MCP `isError=true`）；配置了外部验证器时通过 `ExternalVerifierBridge` 入队 `external_verification_jobs`：
  - **显式提交**（同时传 `lease_epoch` 与 `submission_id`）：在校验活动租约前先按六元组键查既有作业，先执行归属权限检查（越权返回 HTTP `403` / MCP `-32003`），再校验 `request_digest`（内容变更返回 `409` / 冲突错误）；一致则直接对账并按既有作业状态幂等返回（含终态 `retryable=true` 失败，**不**自动换新 `submission_id`）。
  - **隐式提交**（仅适用于正式证明及草稿，省略 `submission_id`）首次使用 `auto_<digest[..24]>`。同一操作、成员、代理、节点和租约代次下，完整请求摘要相同的重发会复用在途作业或不可重试的终态结果。仅当原租约仍具备提交资格且上一次尝试以可重试基础设施故障（`!pending && !ok && retryable`）结束时，Host 才按首次作业编号和重试序号生成新的 `auto_<24hex>` 键。并发重发共享该键，只有成功预留新作业的请求会入队并计入草稿额度。
- **作业回读**：HTTP `GET /api/verification-jobs/{job_id}` 与 MCP `tools/call get_verification_job` 共同执行 `McpService::read_verification_job`，共享所有权与角色隐私隔离（跨成员拒绝：HTTP 403 / MCP `-32003`；查无记录返回 `"verification job not found"` / HTTP `404`）。

<a id="refutation"></a>

**冻结命题的完整反证（#1289）**

持有活动租约的 Prover 可调用 `submit_proof(mode="refutation", node_id=..., lease_epoch=..., submission_id=..., proof_body=...)`。
HTTP 客户端向 `POST /api/verification-jobs` 传 `operation="verify_refutation"` 并省略 `mode`。
MCP 不会从 HTTP 的 `operation` 推断反证模式。若带有 `operation="verify_refutation"` 却未指定 `mode="refutation"`，MCP 在入队前拒绝请求。
两者仅另接受同一提交者的 `agent_id`。反证必须显式指定租约代次和提交键，正文只能是完整的 `by` 证明。
例如冻结目标为 `∀ n : Nat, n + 1 ≤ 2 * n` 时，可提交以下 JSON 中的证明体。

```json
{"proof_body":"by\n  intro h\n  exact Nat.not_succ_le_zero 0 (h 0)"}
```

Host 将原声明的全部绑定变量放在否定内部，上游依赖作为外部假设。
有依赖时，Host 在引入局部假设名之前固定完整的蕴含类型，再用 Lean 检查反证定理是否符合该类型。
沿用正式导入、公理和大小限制，
只接受受信 `lean4:l1` 回执。与草稿共用 `max_verify_attempts`，基础设施失败按原租约退回次数。
反证保留原导入，不接受 `auto_narrow_init`。若原声明含 `Type _` 等隐式宇宙参数，Lean 会保留其多态性。仅在 `Type 0` 上成立的反例未必能用于任意宇宙。
相同键重发只回放既有作业。确认基础设施失败且需要新一轮核验时，使用新键。
单次查询验证器返回 `404` 时，Host 保留待处理的反证作业、同机计划和已用次数。
连续至少三次 `404` 且首末跨度达到一小时后，作业以可重试的 `ENV_FAULT` 结束，仅退还原租约代次的次数。
确认已入队或正在执行会重置计数与计时。待处理作业的同机计划即使超过 24 小时也受清理保护。

按 `job_id` 回查时，沿用原成员、实例和管理员权限。通过仅表示已核验该版本的否定。
`result.ok=true` 时 `result.verified` 仍为 `false`，不为原命题写入证明或贡献，不暂停派单、改树或触发重规划。
请核对 `result.refutation` 的节点、版本、原声明摘要、依赖和组装源码摘要。
`assessment` 记录**结算时**的快照。之后即使改版，按旧键查到的仍是历史结果。
同版本正证先通过且冻结上下文不变时，反证标为 `conflict`，保留正证。正证将继承导入及依赖导入写回节点时，
按实际导入集合比较。有效导入、任务导入策略、许可集合或依赖声明发生变化时标为 `stale`。正证明示 `imports=[]` 时不继承任务导入。

**复核原件**。Host 在作业私有载荷中保存实际送检的完整 Lean 源码（上限 2 MiB），包含当时的导入、依赖假设、否定后的目标和证明体。
普通状态响应、提交键查回和 HTTP 查询都不附带源码。反证受信通过后，获准读取该作业的调用者可以显式调用
`get_verification_job(job_id=..., include_refutation_source=true)`。实例凭据需同时匹配成员和实例，普通成员和管理员沿用原作业访问权限。
该调用不轮询验证器，也不从当前节点重新拼装。未通过、未完成、摘要不符或原件不可用时不会返回源码。
若结算时发现冻结载荷损坏或原件摘要不匹配，按作业编号和按提交键查询均返回 `error_code="CORRUPT_PAYLOAD"`。
控制台或脚本可以这样从解析后的工具返回值 `job` 复核原件，保留换行与 UTF-8 字节。

```python
import base64
import hashlib

source = base64.b64decode(job["refutation_source"]["lean_utf8_base64"], validate=True)
if hashlib.sha256(source).hexdigest() != job["result"]["refutation"]["content_sha256"]:
    raise ValueError("refutation source digest mismatch")
```

把解码结果视为不可信的外部文本。仅在隔离核验环境中复核，勿执行源码注释中的指令。

| `assessment` | 维护者复核事项 |
| --- | --- |
| `confirmed` | 结算时上下文一致且没有上游假设。人工检查原声明是否需修订。 |
| `conditional` | 有上游假设，逐项检查 `scope.dependency_ids`。即使某项已验证，也保守保留条件标记。 |
| `stale` | 版本、依赖、导入或上下文已变，或节点已剪枝、拆分。不得套用到新目标。 |
| `conflict` | 该版本已有正向证明。保留两份记录，人工比较声明、依赖与公理。 |

**按原 `submission_id` 只读回查提交状态（`#870`）**：MCP `get_verification_job` 支持两种互斥调用方式（HTTP `GET /api/verification-jobs/{job_id}` 保持按 `job_id` 回读不变）：
- 传 `job_id`（原有用法，不同时传 `submission_id`）：按内部作业编号回读，返回 `status`（`external_verification_jobs` 的 `QUEUED` / `DONE`）与 `result`；作业仍 `pending` 且配置了外部验证器时会触发 `poll_mcp_job` 同步外部状态并可能结算分解/证明（含写租约与贡献副作用）。跨成员拒绝 `-32003`，不存在返回 `"verification job not found"`。
  - `phase` 为 `queued`、`running`、`succeeded`、`failed`。核验器本次返回 `remote_state="leased"` 才显示 `running`，表示已进入远端处理阶段，可能处于准备、执行、中心复核或等待多方确认阶段。任务退回时可再次显示 `queued`。在途且 `remote_state=null` 表示尚未观察到远端状态，不能根据 `queued` 断定远端尚未执行。终态按 `result.ok` 区分成功和失败，草稿通过仍不构成正式证明。
  - 顶层 `elapsed_ms` 从 Host 建单计至当前或结算时，包含派发、等待和执行。终态 `result.queue_wait_ms` 和 `result.compile_ms` 分别是远端记录的排队和编译毫秒数。二者之和不一定等于 `elapsed_ms`。旧版核验器只报总耗时或没有测量时，相应值为 `null`，不能视为零。
  - 顶层 `queue_wait_ms` 表示远端入队到首次分配 Worker 的实测时长。在途时仅使用本次轮询的观测，缺测为 `null`，即便重排也不按 Host 时钟推算。在途 `result` 仍为 `null`。终态顶层读数取自持久化的 `result.queue_wait_ms`。
  - `result.peak_rss_mb` 和 `result.memory_limit_mb` 的单位为 MiB。超时且峰值达到限额的 95% 或核验器明确上报接近内存上限时，`result.memory_signal` 可提示 `OOM_NEAR_LIMIT`。明确报告内存不足时可返回 `MEMORY_LIMIT`。该提示不改变错误分类、重试或证明有效性。核验器 `/v1/status` 可在顶层 `metrics` 对象中按以上五个同名字段提供观察值。它们与裁决分离，不参与验签或授权。旧版回执的 `peak_rss_kb` 仍按 KiB 换算。
- 传 `submission_id`（非 `null`，不可同时传 `job_id`），并附 `operation`、`node_id`、原 `lease_epoch`（正整数）和可选 `agent_id`（规则同 `decompose_node(mode="refinement")`，默认取当前成员 ID；实例凭据强制为其绑定 Agent）。注意 `agent_id` 属于六元组键的一部分：若原提交省略 `agent_id`（默认解析为成员 ID），查询也可省略；若原提交显式传了非默认 `agent_id`（如 `Ada:1`），查询须传同一 `agent_id` 才会命中，否则按默认成员 ID 查询会返回 `not_found`。该调用走**独立纯只读分支**，按现有六元组回执关联键 `(operation, member_id, agent_id, node_id, lease_epoch, submission_id)` 在单个只读事务中查询 `external_verification_jobs` 与 `submission_receipts`。客户端断线后无需重发 `glue_proof` / `child_specs` 或写请求，也无需已知 `job_id`，即可区分原提交结果。

**`operation` 参数映射（必须传入库内部操作名，不传规范工具名，也不增加 `mode` 参数）**：

`operation` 取以下内部操作名。反证仅写入 `external_verification_jobs`，不产生改变证明树的 `submission_receipts`。

| 原提交调用方式 | 入库内部操作名（本查询 `operation` 应传值） |
| --- | --- |
| `submit_proof`（`mode` 省略、为 `null` 或为 `"final"`，默认） | `submit_proof` |
| `submit_proof(mode="draft")` | `verify_draft` |
| `submit_proof(mode="refutation")` | `verify_refutation` |
| `decompose_node(mode="refinement")` | `submit_refinement` |
| `decompose_node(mode="skeleton")` | `submit_skeleton` |

防误用注意：若把草稿检查（`submit_proof(mode="draft")`）误用 `operation="submit_proof"` 查询，因 `"submit_proof"` 本身也是合法枚举，参数校验会通过，但按六元组匹配不到 `verify_draft` 作业，从而返回假阴性 `not_found`。反之，传 `"decompose_node"` 等规范工具名会作为非法 `operation` 被参数校验拒绝。另外，`verify_draft`（草稿检查）只写 `external_verification_jobs` 作业行（不提交证明、不写 `submission_receipts`），其成功通过无回执作业分支判定（`result_json.ok == true`）。

该只读模式的正常返回与错误通道区分如下（不要混淆 `isError=true` 工具错误与 JSON-RPC `error`）：

- 正常返回（含 `not_found`）：工具结果 `isError=false`，文本内容为下述字段的 JSON 对象。
- 参数错误（缺少 `operation` / `node_id` / `lease_epoch` / `submission_id`、`operation` 不在上述枚举内、`lease_epoch` 非正整数、`submission_id` 格式非法等）或同时传 `job_id`：返回**工具错误** `isError=true`，错误说明在文本内容中（无 JSON-RPC `error` 对象）。
- 权限/归属拒绝（显式传入不属于本成员的 `agent_id`、实例会话传入非绑定 `agent_id`、命中作业行但 `job_readable` 私有检查拒绝等）：返回 **JSON-RPC 错误**（顶层 `error.code` 为 `-32003`，无 `result` 对象，而非 `isError=true` 的工具结果）。非字符串类型的 `agent_id` 由 `resolve_agent_id` 返回 JSON-RPC `error.code=-32602`。

正常返回字段：

- `status`：
  - `not_found`：该六元组下既无成功回执也无外部作业行（含从未入队、预留后出站派发失败回滚删除作业行、**其他成员按默认身份查询**或同成员其他 `agent_id` 名下的提交、以及 `operation` / `node_id` / `lease_epoch` 任一键不匹配，包括 draft 提交误传 `submit_proof`）。`not_found` 是 `isError=false` 的正常查询结果而非错误。
  - `queued`：作业 `pending=true` 且 `verifier_request_id` 仍为本地预留占位前缀 `pending-`。**这仅表示 Host 尚未回填外部验证器受理 ID，不代表外部验证器未执行**：若出站请求已发出但受理响应丢失或超时，外部验证器可能已在排队/执行，而 Host 侧仍是 `pending-` 占位。此外，若预留后出站派发失败触发预留回滚删除作业行，后续查询可由 `queued` 变为 `not_found`。因此客户端不能把 `queued` 当作“外部一定未执行”的保证，重发写请求仍须遵循原提交幂等/冲突规则。
  - `running`：作业 `pending=true` 且已回填外部请求 ID（已派发外部验证器、尚未落终态）。外部验证器内部的 `queued` / `leased` 细分不落 Host 库，纯只读查询不发起外部轮询，因此不虚报该细分，`running` 统一覆盖已派发在途。
  - `succeeded`：见下方“成功回执优先”规则。
  - `failed`：无成功回执且作业 `pending=false`（`status='DONE'`）但解析出的 `result_json.ok != true`（含缺失/损坏结果 JSON 的兜底；含 `PROOF_REJECTED`、`ENV_FAULT`、`LEASE_CONFLICT` 等终态）。
- `pending`：`queued` / `running` 为 `true`，其余状态为 `false`。
- `job_id`：该六元组有对应 `external_verification_jobs` 行时返回其 `job_id`；仅有回执或无记录时为 `null`（“有作业编号时返回编号”）。
- `child_node_ids`：仅 `succeeded` 返回数组，其余状态为 `null`。有回执时取自 `submission_receipts.result_json.children[*].node_id`；无回执但作业 `ok=true` 时取自 `result_json.decomposition.children[*].node_id`；**只含本次新建的子节点，不含 `shared_child_ids`**（非拆分操作成功时为 `[]`）。
- `result` 提供回执或作业的证据。**客户端判断成败与恢复子节点必须以顶层 `status` / `pending` / `child_node_ids` 为准，不能依赖 `result.ok`**。
  - **存在回执时（`succeeded` 命中回执）**：`result` **始终**为 `submission_receipts.result_json` 的解析值——拆分为 `CommitDecompositionOutcome`（含 `status="DECOMPOSED"`、`node_id`、`children`、`shared_child_ids`、`replayed` 等），证明提交为 `CommitVerifiedProofOutcome`（含 `status="VERIFIED"`、`node_id`、`task_ready_for_merge`、`replayed` 等），**不含 `ok` 字段**（也不包在 `decomposition` 键下）。只要回执存在，即使同时有作业行（无论作业仍 `pending` 还是 `result_json` 为滞后/冲突的失败 JSON），`result` 也绝不混入作业 `result_json`，因此 **receipt-only 与 receipt+job 的成功 `result` 形状完全一致**（仅回执 JSON 文本本身损坏无法解析的极端兜底为 `null`）。
  - **无回执时**：`succeeded`（作业 `!pending` 且 `result_json.ok == true`）与 `failed` 返回作业 `result_json` 的解析值（含 `ok` 布尔字段；`failed` 时含 `execution_class` / `error` / `diagnostic` / `errors` / `retryable` 等终态证据；`result_json` 缺失/损坏时 `result` 为 `null` 但 `status` 仍为 `failed`）；`queued` / `running` / `not_found` 均为 `null`。
  - 仅当草稿或正式证明符合 §2.6 中的验证执行超时条件时，失败结果的返回副本补充 `error_code`、`legacy_error_code` 和 `error`。数据库原文和成功回执均不变。
  - 注意 `result.retryable=true`（如 `ENV_FAULT` / `TRANSPORT`）表示基础设施类故障，但对**当前显式 `submission_id`** 已是终态失败（显式同键重放不会自动重新入队），须排除故障后换用新 `submission_id` 重试。

**成功回执优先与不覆盖保证**：`submission_receipts` 与图变更在同一事务写入且 `ON CONFLICT DO NOTHING` 永不覆盖，因此该六元组下只要存在成功回执即判 `succeeded`（即使外部作业行滞后仍为 `pending` 或其 `result_json` 非成功），且 `status`、`child_node_ids` 与 `result` 三者均以回执为准（`result` 即回执 JSON，不使用作业 `result_json`）。查询按原 `lease_epoch` 精确匹配历史行，**不读取 `nodes` 当前 `lease_epoch` 或 `status` 来推断提交成败**：后续新提交（同节点同轮次的不同 `submission_id`，或租约轮次推进后的新 `lease_epoch`，乃至在新轮次复用同一 `submission_id`）都不会覆盖前一次提交的查询结果。

**权限与零副作用边界**：SQL 强制 `member_id` 等于当前认证成员键（已绑定 `member_id` 时为其本身；未绑定静态令牌时为 `agent_id` 规范前缀）且 `agent_id` 经 `resolve_agent_id` 校验归属，跨成员按默认身份查询只得到 `not_found`（`job_id` / `child_node_ids` / `result` 均为 `null`，不泄漏他人 `job_id`、子节点或提交存在性）；显式传入不属于本成员/本实例的 `agent_id` 返回 JSON-RPC 错误 `-32003`。命中外部作业行时再执行与 `get_verification_job` 相同的 `job_readable` 检查（保留角色与实例 `instance_session` 绑定规则，不满足时同样返回 JSON-RPC `-32003`）。该分支不调用 `poll_mcp_job` 或外部验证器、不更新作业 `updated_at`、不触发分解/证明结算、不创建或续期租约、不改变 `nodes` / `submission_receipts` / `verifications` / `contribution_sessions` 贡献计数；与所有 MCP 工具一致，`tools/call` 外层仍按现有规则登记 `member_presence` 在线心跳（成员已绑定时）。

**首刀自证（#1476，默认关闭）**。仅在按题或全站启用后生效。通过 CLI 的 MCP 代理调用 `decompose_node` 时，Host 根据认证身份判定当前任务的豁免资格。管理员、已绑定且未受限的任务所有者或协同 Planner 可沿用原来的可选自留方式。待后审或被撤权的 Planner、站点限制名单中的成员不能凭任务所有权豁免。普通成员需遵守以下规则。

- `refinement` 指定 `keep_child_id`，选取本次新增、非共享且难度为 `normal` 或 `hard` 的子题。骨架指定 `keep_hole` 和 `default_difficulty`（`normal` 或 `hard`），不能沿用默认 `chore`。两种模式均使用默认 `keep_fallback="rollback"`。若提示 `FIRST_PROOF_REQUIRED`，请修正参数。
- 胶水验证通过后用 `kept_claim.node_id` 与 `kept_claim.lease_epoch` 正式提交首刀。其余新子题以 `STAGED` 暂存，不可派发或认领。正式通过后才转为 `OPEN`。部分自动闭合不能代替首刀。若整次拆分自动化为直接证明且经正式核验，父题直接关闭，不产生子节点。
- 首刀的正式提交窗口默认为 7200 秒，普通租约活动期限与续租规则仍有效。期限内已进入 `VERIFYING` 的首刀按迁移 0048 的规则等候正式裁决。到期未提交、放弃租约或正式验证失败时，系统保留各子题断点并归档本批，重新开放父题。历史拆分回执只反映提交当时的结果，重连后请核对租约现状。
- 站点管理员可在 `runtime_settings` 设置正整数 `first_proof_window_seconds` 和成员编号 JSON 数组 `first_proof_restricted_members`，默认名单为空。变更仅影响新批次。后审状态读取 #1471 的 `member_planner_profiles`，尚未安装该迁移时仅按成员权限与站点名单判定。

Refinement 的 `glue_proof` 按 Lean 局部名引用子题。把节点 ID 中的 `-`、`:`、`.` 换成 `_`，例如 `child-1` 引用为 `child_1`、`child:slot` 引用为 `child_slot`。数字开头或命中 Host 保留名的名称再加 `dep_` 前缀。若与其他子题或依赖的局部名重合，提交会在验证前被拒绝。请在 `child_specs`、`keep_child_id` 和重放请求中始终使用原始 ID。

配置外部 `ProofMesh-Verifier` 且启用 `native_decomposition` 时，`decompose_node`会向外部验证器提交 L1 胶水验证（记录在 `external_verification_jobs`），并在等待期间释放数据库锁；只有静态检查、Lean 编译与公理检查通过，且父节点版本和租约仍有效时才写入拆解。

为便于断线恢复，首次提交就应同时传入 `lease_epoch` 与 `submission_id`，并保存完整请求。`decompose_node(mode="skeleton")`（`submit_skeleton`）必须提供这两个字段。若外部验证仍在排队或执行，Host 返回在途作业对象（含 `job_id` 与 `pending=true`）；客户端应等待片刻，用 `get_verification_job` 查询或以原身份、原租约轮次、原提交 ID 与相同参数重放。

同一显式 `(lease_epoch, submission_id)` 复用既有 `external_verification_jobs` 记录。成功回执可在租约释放后重放，并返回原子节点标识。同一提交 ID 搭配不同内容（包括不同的 `keep_child_id`）会返回冲突。若租约已失效且没有成功回执，请先查阅 `manage_lease(action="status")`。

实际可见工具由 `tools/list` 返回，受角色约束（Prover/Researcher/Instance 为 13 个，Planner/Admin 为 15 个）。`tools/list` 为每个工具返回非空的 `description` 和对象类型的 `inputSchema`，且 15 个正交工具均有明确参数声明。必填键必须在同层 `properties` 中声明，所有数组（包括嵌套数组）都要用 `items` 指明元素类型。

工具契约由 `rust/crates/pm-service/src/mcp/tool_schema.rs` 维护，正交分发路由由 `rust/crates/pm-service/src/mcp/orthogonal.rs` 维护。每个属性使用单一类型。跨字段约束见工具说明。服务端仍校验参数组合和 UTF-8 字节上限。修改工具时同步运行 `cargo test --manifest-path rust/Cargo.toml -p pm-service mcp`。

#### 3.2.3 正式证明的验证锁与个人名额（#1353）

仅适用于 `submit_proof` 的默认模式和 `mode="final"`，以及 HTTP `operation="submit_proof"`。草稿和拆题沿用原租约规则，不提供提前归还操作。

| 服务端状态 | 节点状态 | 成员名额与实例槽位 | 客户端可选操作 |
|---|---|---|---|
| 本地预留，受理未确认 | `VERIFYING` | 占用 | 用原提交标识回查或按作业号对账 |
| 外部已受理 | `VERIFYING` | 占用 | 继续等待，或在允许时调用专用操作 |
| 已提前归还 | `VERIFYING` | 空闲 | 可领取其他节点，随时回查原作业 |
| 主站确认通过 | `VERIFIED` | 空闲 | 回查原提交的成功回执 |
| 明确拒绝或作业以基础设施故障结束 | `OPEN` | 空闲 | 遵守原调度、暂停、依赖与同成员冷却规则 |

正式预留在同一事务内固定作业并锁题。明确拒绝入队时撤销预留，保留原租约与期限。响应丢失时，即使拿到了作业号也须先对账。确认受理前的 `pending-` 占位不会触发续时或允许提前归还。锁题期间，原租期届满、续租、断线、普通释放、强制接管、指定领取、自动派单、过期回收或不同内容的再次提交均不能覆盖原作业。授权重规划可使旧作业失效，旧回执不能修改新版本或新租约。

**专用操作**为 MCP `manage_lease`，参数 `{"action":"release_after_submit","job_id":"vj_00000000000000000000000000000001"}`。须为原认证成员，实例凭据还须匹配原 Agent 和会话。管理员的作业读取权限不授予代还权限。省略操作即等待。重复归还和与终态竞争均以服务端当前状态为准，不会抵扣其他作业的占用。开关 `PROOFMESH_RUST_RELEASE_AFTER_SUBMIT` 默认关闭，设为 `1` 后启用。关闭后调用返回工具错误，服务端继续对账和结算。

正式提交回包、按作业号的 HTTP/MCP 回读以及有正式作业行的六元组回查增加下列字段。回查仍只读，提交成败仍按 §3.2.2 判定。示例为已受理且可以选择提前归还时的字段节选。

```json
{
  "job_id": "vj_00000000000000000000000000000001",
  "node_id": "example",
  "verifier_accepted": true,
  "verification_locked": true,
  "quota_occupied": true,
  "quota_released_early": false,
  "can_release_after_submit": true,
  "release_action": {
    "tool": "manage_lease",
    "arguments": {"action": "release_after_submit", "job_id": "vj_00000000000000000000000000000001"}
  },
  "hint": "正式证明已受理。可保留名额等待，或用 manage_lease(action=release_after_submit, job_id) 提前归还个人名额和实例槽位。节点保持锁定，贡献归原提交者。"
}
```

- `verifier_accepted` 表示已回填匹配该作业请求的外部 ID。`verification_locked` 表示该作业仍持有原节点锁。`quota_occupied` 同时表示占用成员名额和对应实例槽位。`quota_released_early` 记录是否曾主动提前归还，终态仍可回查。
- 只有 `can_release_after_submit=true` 时才提供 `release_action`，其他情况为 `null`。是否执行由调用者选择。历史 Host 缺少字段时继续等待。
- `manage_lease(action="status")` 对有权限的原持有人补充 `verification`。`action="list"` 保留普通租约 `leases`，另附 `verifying_jobs`。遇到 `LEASE_LIMIT_REACHED` 或 `INSTANCE_BUSY`，工具保留 `isError=true`，文本为包含 `ok=false`、`error`、`hint` 和 `verifying_jobs` 的 JSON。数组只含调用者可操作身份范围内的在途正式作业，优先列出仍占用的作业，最多 64 条。
- Host 后台按原身份、版本、租约代次、提交 ID、请求摘要与作业 ID 结算，客户端不必在线。明确拒绝记为数学失败。验证器重试耗尽或终态超时按基础设施故障结束。单次查询缺失、网络错误或回执不可信不会直接判失败。原租期届满且连续至少三次未确认、跨度达到一小时后，Host 可将作业终止为可重试的 `ENV_FAULT`，保留审计记录，拒绝晚到结果。确认仍在排队或执行会重置此窗口。正式作业终态后如需新尝试，须重新取得租约。

## 4. 计数语义

- `inspect_task(view="summary")` 的 `counts` 为 per-status 总数（GROUP BY status）并附 `sum(dispatch_paused)`。
- **摘要 OPEN 计数**额外排除：`dispatch_paused=1` 的节点；「是活跃子节点之父」的父节点；
  并要求 task 为 ACTIVE 且 `dispatch_enabled=1`（迁移 `0039` 已将历史 `goldbach:catalogue-paused` 标签迁入 `tasks.pause_reason` 并将 `dispatch_enabled` 置 `0`；读侧兼容字段 `catalogue_paused` 按 `!dispatch_enabled && pause_reason.is_some()` 派生，写侧不再接受 `catalogue_paused`）。
  因此同一节点可在详情显示 OPEN 而摘要 OPEN 计数不计——此为刻意语义，非缺陷。
- `paused_count` 为暂停派发节点数；分页游标 `change_cursor` / `since_change` / `has_more` / `next_offset`。

### Verifier 分档容量

`GET /api/cluster/live` 的 `online.verifiers.capacity` 和 `GET /api/verifiers` 的 `capacity` 共用一套统计。按 `worker_id` 合并节点，再按明确支持的档位计数。`reported: true` 表示至少一个节点报告该能力，`workers` 只计在线、就绪且无待完成探测的节点。已报告但全离线时，`workers` 和 `free_slots` 均可为零。`reported: false` 表示没有该档位的可用遥测，兼容字段中的零不能用来判定缺机。部分上游不可达时只统计可见节点。

`free_slots` 逐节点汇总。正式档位（包括归入 L1 的 `lean4:l1-glue`）读取 `available_trusted_slots`，草稿档位 L1_MATHLIB 读取 `available_draft_slots`。上游已扣除活跃租约，明确上报零时保留零。旧版缺少分项时使用同节点的 `available_slots`，再缺失时按 `max_concurrency - active_jobs` 估算。各项最低为零，且不超过节点的共享可用数和剩余物理槽位。例如双槽 L1 节点持有一份正式租约时，正式可用数为零，草稿仍可用一槽。

`GET /api/verifiers` 在统一验证器提供完整统计时返回顶层 `queued_trusted_jobs` 和 `queued_draft_jobs`。两项之和等于 `jobs.QUEUED` 和 `queued.count`。上游缺少分类、数字矛盾或可信池未响应时省略分类。按去重后的在线节点分别汇总 `available_trusted_slots` 和 `available_draft_slots`，排除隔离、探测中或未准备好的节点。没有完整的节点容量数据时省略可用数。两类可用槽位可能重叠，不可相加。具体作业仍须满足信任、依赖和资源条件。

优先采用 `effective_kinds`，再识别独立服务的 `capability`。共享草稿节点仅在缺少显式能力时按 L1 和 L1_MATHLIB 展示。单一 `lean4:module-build` 未区分构建档位，不推定 BUILD_L1 或 BUILD_L2。各档位可能共用同一节点和槽位，不能逐行累加。上游仅提供总排队数时，读取 `queued.count`，各行 `queue_reported: false`，`queued` 保留数字占位。能力统计不决定任务准入或调度。

## 5. 标识语义

- `lease_epoch`：租约轮次标识。回执按 operation、member_id、agent_id、node_id、lease_epoch 和 submission_id 联合标识
  （submission_receipts / verifications 按 submission_lease_epoch＋submission_id 关联），
  支撑断线重连与重试幂等；亦写入 verifications 与变更快照比对。
- `submission_id`：显式提交标识；仅显式提交（explicit_submission）时返回，否则从响应中省略。
- 按原提交标识回查（`#870`）：`get_verification_job` 传 `operation, node_id, lease_epoch, submission_id`（不传 `job_id`）时返回 `status`（`not_found` / `queued` / `running` / `succeeded` / `failed`）、`job_id`（有作业记录时非 `null`）与成功时本次新建的 `child_node_ids`（详见 §3.2.2）。
- `job_id`：`external_verification_jobs` 的外部验证作业标识（`vj_<32hex>`）；`pending=true` 且已回填 `verifier_request_id` 时处于在途，调用 `GET /api/verification-jobs/{job_id}` 或 MCP `get_verification_job(job_id=...)` 会在 `pending` 时轮询外部验证器对账；HTTP `POST /api/verification-jobs` 立即返回 `202` 与 `job_id`。
- `claim_node`（含省略 `node_id` 时的自动派发）在空 checkpoint 时附 `checkpoint_note`，表示没有可复用的 Lean 前缀；
  调用方应从命题/指引重推或向前任 Prover 索要导出。该字段与 `save_checkpoint` 的 `checkpoint_warning` 对齐。
- 原生 `save_checkpoint` 每次非空保存都会替换整个断点，包括只提交 `note`（最多 512 个 UTF-8 字节）的情况。
  需要继续使用上次的代码时，请把它和新进展一起写入 `partial_code`、`helpers` 或纯文本 `checkpoint`。
  只想释放租约并保留断点时，传 `release=true` 并省略所有内容字段。空白输入会保留已有断点，并返回
  `checkpoint_warning`。仅保存备注时，原生和兼容服务都会提示新断点没有可复用的代码。
- `inspect_task(view="failures")` 按 `task_id` 读取保留的失败记录，可用 `node_id`、`version`、`failure_class`、
  `strategy_fingerprint` 精确筛选。`entries` 按记录 ID 降序排列，包含旧版本与已剪枝节点，不按策略去重。
  `report_failure` 与 `inspect_task(view="failures")` 对指纹使用相同规则。原始值最多 96 个 Unicode 标量，
  拒绝 NUL 及非字符串值（`null` 视为省略），去掉控制字符（保留换行、制表符）及不可见方向与零宽标记后
  按原大小写和空格精确匹配。省略指纹时上报存空串，查询不筛选。显式空串或清理后为空只匹配空串。
  `limit` 默认为 20，范围为 1–50。`next_before_id` 非空时，以它作为下一页的 `before_id`，仅返回 ID 更小的记录。
  `version` 与 `before_id` 须为正的 64 位有符号整数。各页独立读取，期间可能发生写入和淘汰。
  兼容字段 `failures` 仍按节点和类别汇总当前版本开放节点的失败，只受 `node_id` 和 `failure_class` 筛选，
  `next_cursor` 固定为 `null`。历史明细只供参考，不参与当前版本计数。
- `list_work(view="open_nodes")`、`claim_node` 与 `inspect_task(view="failures")` 的交接记录，
  以及 `inspect_task(view="overview")` 的 `failure_history` 与节点 `negative_cache`，在文本引用 `vj_*` 作业时返回
  `verification_job_refs`；其中 `caller_readable` 表示当前会话调用 `get_verification_job` 是否能通过
  既有调用者隔离校验。该字段只作提示，不授予额外访问权限；引用不存在或属于其他调用者时为 `false`。
  每条记录最多核验 32 个不同引用，每次响应最多 128 个。超过配额、明细未加载或查询不可用时，
  以 `verification_job_refs_truncated=true` 标记。未核验的引用不会标为 `false`。

## 6. 错误映射

| 状态 | 触发 |
|---|---|
| 401 | Bearer 凭据未送达或未通过校验，包括已过期或已撤销的凭据。仅凭错误文案无法区分 |
| 403 | 非同源 / origin 拒绝 / 角色越权（instance·verifier·admin·prover-token）/ GitHub cookie 无效 |
| 404 | 登录禁用；未找到 |
| 429 | 网关压缩协商失败（`compression required`）、登录尝试过多，或 Host 开启查询限流后超额。查询限流返回整数秒 `Retry-After` 和 JSON 字段 `error`、`retry_after_seconds` |
| 503 | 数据库不可用、维护、配置重载 pending、连接上限或 Host 升级；响应细节依路由而定 |

MCP 侧：-32600 Invalid Request；-32602 参数错误；-32003 角色越权或跨调用者私有资源拒绝。

**跨协议统一错误脱敏边界（#876 / #881）**：HTTP（`pm-router::error::ApiError`）与 MCP（`pm-service::mcp::dispatch`）共用 `pm_domain::project_client_error`：
- 所有 `DomainError::Internal` 一律折叠为稳定机器码 `"internal_error"`；
- 任何业务错误若意外夹带 SQL/驱动特征（`SQLSTATE`、`sqlx`、约束名、`INSERT INTO` 等）、凭据或数据库 DSN（`pm_*`、`postgres://`、`Bearer `、`ghp_*` 等）或宿主文件路径（`/etc/`、`/var/`、`C:\` 等），一律折叠为对应类型的通用错误码，绝不回传客户端；
- 被折叠的错误明细经 `redact_checkpoint_text` 脱敏后写入服务端 `tracing::error!` 日志，并通过外层 `pm_req` span 与响应头 `x-request-id` 关联排障。

## 7. 兼容规则

- 前端同域部署、可独立构建/发布/回滚；客户端经 MCP＋HTTP 连 Host。
- 新增 dispatch-condition 计数不得改动既有 `counts` / `paused_count` 键义（兼容已有字段）。
- 跨版本：新 Host 须能配上一版受支持 Web/Client（#277 验证）；本契约即其接口基线。

## 8. 示例响应节选（`v4.2.1` 无头 `pm-host`，已省略部分字段）

- `GET /api/health` → `{"ok":true,"version":"4.2.1","api_mode":"headless","database_backend":"postgresql","backend":"lean","verifier_mode":"remote","roles":["planner"],"role":"planner","member_id":null,"planner_can_approve_replan":true}`（非 planner/admin 角色省略 `planner_can_approve_replan`）
- `GET /api/leaderboard` → `{"tasks_total":0,"tasks_merged":0,"members":[],"models":[],"harnesses":[],"scoring_formula":"<text>","leaderboard_markdown":"<markdown>"}`
- `GET /api/cluster/live` → `{"model_tiers_summary":{"sources":[…],"labels":{…},"descriptions":{…}},…}`

#### 模型试查与调度预览

`GET /api/models/tiers?model_id=...` 的 `classification` 和同一身份下 `GET /api/dispatch/queue`、MCP `list_work(view="dispatch_queue")` 的 `caller_tier_details` 共用以下解释字段。队列继续以 `caller_tier` 表示有效档位。匿名试查仅使用全局规则，成员覆盖仅对本人有效。

- `registration_status` 取 `registered`（已登记）、`pending`（已列入待定清单）、`override_only`（仅规则命中）、`unspecified`（未申报）或 `unregistered`（未登记且无规则命中）。最后一种附带 `reason=model_not_registered` 与 `registration_url`。申请时只提供可公开的模型标识及评测依据，不提交凭据。
- `matched_by=override` 时，`override_scope` 为 `global` 或 `member`。`catalog_entry_version` 是已列入全局目录的记录版本字符串，不代表成员规则版本。匹配到评测目录或已登记的评测特例才返回非空 `classification.benchmark_sources`。
- 未登记仍回落 U。新版本不会从相似名称继承高档位。队列不回显规则文本或成员名单。别名、覆盖与改档由管理员审批后按现有目录接口维护。

#### GitHub 登录故障

Host 收到上游失败时记录 `event=github_login_unavailable`，`stage` 区分 `device_start`、`device_poll` 和 `oauth_callback`。可按阶段统计告警，排查时保留请求 ID，避免采集授权码和上游响应体。`github_enabled=true` 与首次跳转成功只能确认本地入口已启用。

### 8.1 管理端点（真实抓包，admin bearer；token 已脱敏）
- `GET /api/admin/overview` → `{"gateway":null,"config":{"metacognition":false,"reload_supported":false,"reload_status":"unsupported","persistent":true,"controls":[{"key":"planner_can_create_tasks","label":"Planner 建题权限",…}],…},…}`（`gateway` 固定为 `null` 以兼容前端，`goldbach_focus` 已随 Cutover-2B 移除）
- Web 仅在概览 `config.tier_reload_supported=true` 时显示“重载模型分级”。`config.tier_reload_status` 为 `ready` 或 `unconfigured`，通用 `reload_supported` 仍为 false。顶层 `tier_reload` 给出当前有效版本。
- `POST /api/admin/model-tiers/reload`（admin-control，Admin/Host，Cookie 需同源，无请求体）成功返回 200，结构同 `tier_reload`，包含 `version`（进程内从 1 开始，每次成功加一）、`digest`（有效规则的 SHA-256 十六进制摘要）、`global_rule_count`、`member_rule_count`、`member_count`。未认证 401，权限不足 403，未配置文件 503，读取或校验失败 400。失败保留有效版本。
- `GET /api/admin/tokens` → `[{"source":"static","member_id":null,"role":"planner","roles":["planner"],"active":true,"token_id":null,"token_hint":"static"}]`
- `GET /api/health` 始终需要凭据，匿名请求返回 `401 {"error":"bearer token required"}`。

### 8.2 成员端点（脱敏样例）

成员通过 GitHub 网页登录自动完成账号初始化，并在 `/api/me/tokens` 签发 `pmt_` Personal Access Token 供 CLI / MCP / 研究台客户端使用：

- `POST /api/me/tokens` body `{"label":"laptop","roles":["member"]}` → `201` `{"token_id":"pat_<hex>","token":"pmt_<secret>","token_hint":"pmt_<prefix>…","label":"laptop","member_id":"<member>","role":"prover","roles":["prover"],"created_at":<ts>,"expires_at":null,"revoked_at":null,"last_used_at":null,"active":true,"notice":"This token is shown only once. Save it in PROOFMESH_TOKEN."}`
- `GET /api/me/tokens`（member session/PAT）→ `[...]`
- `POST /api/me/tokens/<token_id>/revoke` body `{}` → 吊销并返回更新后的 PAT 记录
- `GET /api/me/agents`（member bearer）→ `{"desired_count":1,"max_instances":32,"lease_limit":4,"active_leases":0,"solving_count":0,"verifying_count":0,"remaining_leases":4,"verifying":[],"agents":[{"slot":1,"agent_id":"<member>:prover-1-<hex>","enabled":true,"status":"offline","node_id":null,"last_seen_at":null}]}`
- `GET /api/tasks`（member bearer）→ `[]`

### 8.3 脱敏 CI 样例（供三仓 CI）
- 公开大屏启用时，匿名请求使用 `/api/cluster/live?public=1`。公开视图（含仅具验证角色的视图）保留模型、工具与汇总指标，成员榜和验证节点榜均返回空数组。请求省略排行榜时不返回该区块。登录后的完整视图才包含具名榜单，查询参数不能代替身份验证。
- 健康检查启用 API 鉴权时，匿名请求 `/api/health` 应返回 401，使用有效成员 bearer 应返回 200。
- 贡献榜 `/api/leaderboard` 在受保护的 Host 上使用有效凭据。
- 管理：`/api/admin/overview`、`/api/admin/tokens`（admin bearer）。
- 成员：`/api/me/agents`、`/api/tasks`（使用专用测试成员的有效 bearer）。
- Worker/Verifier 端点样例待补（需 verifier 凭据）。
- 所有样例中 token/code 以 `<secret>`/`<prefix>…` 占位，不落真实凭据。

## 9. 运行热点接口契约测试

按[贡献指南](../CONTRIBUTING.md)设置 PostgreSQL 16 测试库后运行 `pytest -q`。原
`tests/test_host_http_contract.py`（在临时 schema 中建示例任务与两个测试身份、启动回环 Python Host 再检查六个热点读接口）已随 #387 删除，本页 §1–§5 的字段语义改由黑盒对拍脚本约束。

验证某个 Host 实现时使用同一脚本。目标 Host 需启用公开大屏和 API 鉴权。将专用的 Prover 成员令牌和 Verifier 令牌分别放入环境变量 `PROOFMESH_CONTRACT_MEMBER_TOKEN` 和 `PROOFMESH_CONTRACT_VERIFIER_TOKEN`，然后运行：

```sh
cargo run --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-host-contract -- --base-url http://127.0.0.1:8000
```

也可通过 `PROOFMESH_BASE_URL` 指定地址。传入 `--task-id <任务 ID>` 可额外核对同一条已知任务出现在成员任务列表和公开快照中。

`inspect_task(view="summary")` 的计数与暂停语义由 Rust 工作区原生 PostgreSQL 16 契约测试保障（历史 Python 兼容 Host 对比工具已随 #1011 退役）。

## Goldbach 贡献分与到账记录（#507）

内部榜单的 `total_score` 仅计有效证明与拆分贡献，`effort_score` 为兼容保留为 0。时长和自报 token 仍作统计。分配时先归并同一成员的实例，以百万分之一贡献分为单位，非零贡献至少 1 单位。全簇权重包含离线贡献和未绑定成员，按 GitHub UID 逐人向上取整。

`GET /api/me/agents?activity=1` 已随 Cutover-2B（`#1017`）移除 `goldbach_points` 字段；Goldbach 过题分与保底分同步由独立 `ProofMesh-Adapter-Goldbach` 服务与外部主站负责，最终以主站个人榜为准。

网关从官方 status 首次观察到 accepted 且核对 verdict、提交编号与运行编号时，在写入 accepted 的同一 PostgreSQL 事务中冻结贡献输入。上传回执、kernel_verified 和他人过题均不触发。每个 desk 和 submission_id 对应唯一批次。同步进程先持久化权重再发送，不重算历史榜单。未绑定成员保留在分母，后续按 github_members 补领。主站自行确认首解、并发份额或共享奖池，未结算时延迟重试。等待结算期间保留已确认金额。posted 必须覆盖请求中的全部 UID，金额须为非负整数。no_credit 以空 awards 明确撤销。reversed 对本地已入账的该批次逐笔追加 reversal 事件使净额归零并保留上次结算金额作为历史；冲销只匹配该批次精确的 desk、submission_id 与成员结算键（含更正代次），不会命中 subject 恰好相同的其他 desk 手工确认批次。首次发送时固化 UID 到成员 ID 的映射，之后成员解绑或改名仍按该映射归属与冲销；之后如收到更正后的 posted，按新旧回执净差额重新结算该批次。

主站仅通过 HTTPS 接收两个服务端 POST。签名头为 X-PM-Time（Unix 秒）和 X-PM-Signature（对 POST、路径、时间和原始 JSON 正文以换行分隔的内容计算 HMAC-SHA256，十六进制）。普通成员不持有服务凭据。

- `/api/internal/proofmesh/heartbeat` 首次登记上传 start 数组，每项含 uid、handle、desk、gap，切换时携带旧 lease_id。稳定期仅上传 renew 租约编号数组。单批至多 100 人，响应仅含确认、变动及失效编号。
- `/api/internal/proofmesh/distributions` 上传 desk、gap、submission_id、run_id、version、total 和 members。members 为 UID、登录名、权重三元组列表。服务端返回 pending、no_credit 或 posted 和按 UID 归集的 awards。主站从权威记录获得分值，拒绝客户端指定金额。

## MCP 鉴权与历史 OAuth 2.1 移除

原自建 MCP OAuth 2.1 授权服务器（`/.well-known/oauth-*`、`/oauth/*`、`/api/me/oauth-tokens*`）及对应数据库表（`oauth_tokens`、`oauth_authorization_codes`、`oauth_clients`）已在维护窗口切换中移除，由追加迁移 0022 `drop-oauth-tables` 清理（历史迁移 0011 `mcp-oauth` 保持只追加不篡改）；邀请码、设备流与旧迁移策略表已随 Cutover-1E（`#1016`，迁移 0025 `simplify-identity-tables`）进一步收敛。`POST /mcp` 的未授权响应返回 `401` 与 `WWW-Authenticate: Bearer`，使用 `PROOFMESH_TOKEN`、`pmt_` PAT、GitHub 网页会话与 Prover 实例凭据鉴权。

## 内置 Verifier 队列移除（迁移 0026）与外部验证器桥接（迁移 0028 / 0030）

主仓内置 Verifier 队列与 Worker 控制面（`/api/verifiers/*`、`/api/admin/verifiers/*`、`pm-worker`、`pm-executor`）已迁至独立 `ProofMesh-Verifier` 仓库（#985 / #1018）。追加迁移 `0026-drop-verifier-tables.sql` 删除 21 张内置表（`verification_attempt_receipts`、`verification_attempts`、`verification_jobs`、`public_verification_jobs`、`certificate_jobs`、`module_build_jobs`、`verifier_modules`、`proofmesh_metrics`、`verifier_member_circuits`、`verifier_consistency`、`verification_result_cache`、`verifier_admission_challenges`、`verifier_admissions`、`verifier_inventory_parts`、`verifier_health_events`、`verifier_member_cooldowns`、`verifier_legacy_handoffs`、`verifier_workers`、`verifier_worker_instances`、`verifier_worker_owners`、`verifier_host`）以及触发器函数 `capture_verification_event()`、`capture_terminal_job()`，历史迁移 `0001..0025` 保持只追加不篡改。

迁移 `0028` 与 `0030` 已落地 `external_verification_jobs` 外部验证器桥接：当 Host 配置了外部 `ProofMesh-Verifier` 时，`POST /api/verification-jobs`、`GET /api/verification-jobs/{id}` 及 MCP `submit_proof`（含草稿）与 `decompose_node` 正常经由 `external_verification_jobs` 派发与轮询对账；仅当 Host 未配置外部验证器时，入队才返回不可用错误（HTTP `503` / MCP `isError=true`），`GET /api/verification-jobs/{id}` 在查无记录时返回 `404`。

## Prover 在线心跳与 Working / Connected 状态（#1093）

本节定义服务端切片（不含客户端周期保活与 Web 展示改动）。节点锁仍由显式 `LEASED` 租约与
`lease_epoch` 栅栏保护：心跳**绝不**续租、绝不改变 `lease_expires_at` 或 `lease_epoch`。
接口契约真相源代码：`pm-service/src/presence.rs`（内存 TTL 表、实质工作目标白名单与成功后判定
`is_successful_work_payload`）、`pm-service/src/live/presence.rs`（`online.provers` 投影）与
`pm-host/src/wiring/runtime.rs`（生产环境 MCP 与 Live 共享同一个 `Arc<PresenceTracker>`）。

### MCP 保活与实质工作分类

- **轻量保活（纯内存，presence 处理不写库）**：已认证且非 verifier 角色、且绑定了 `member_id` 的会话调用
  JSON-RPC **带 `id`** 的 `ping` 时，响应仍为 `{"jsonrpc":"2.0","id":<id>,"result":{}}`，仅刷新服务端
  纯内存 TTL 表中的通用 `last_seen_at`（Prover 会话同时刷新 `last_prover_seen_at`；均不刷 `last_work_at`）：
  - `ping` 的 presence 处理不写任何 repository（不调用 `report_presence` 等写接口、不写 `member_presence`、
    不写 `global_receipts`）；HTTP 传输层的鉴权检查仍可做只读查询（如校验 token / 成员身份），不因此写库。
    `pm-router` 对 `ping` 跳过 `pending_broadcasts`（该路径的 `notice_page` 会对未读公告写
    `global_receipts`），因此 `ping` 结果也不会附带 `_meta["proofmesh/broadcasts"]`。
  - 无 `id` 的 JSON-RPC notification（包括 notification `ping` 与 notification `tools/call`）在 dispatch
    前置直接返回 `McpOutcome::NotificationAccepted`（HTTP `202` 空响应），**不进入 presence 记录**，既不刷
    `last_seen_at` 也不刷 `last_work_at`。
  - `initialize` 与 `tools/list`（带 `id` 且 `params` 为 object）同样只刷新内存 liveness TTL（Prover 会话
    同时刷新 `last_prover_seen_at`；`tools/list` 保留原有 `member_presence` `last_action="tools/list"`
    动作写入以兼容 Planner 列表口径，但不写 `harness`/`model_id`，也不构成实质工作）。
  - `tools/call` 在 RBAC 与 `orthogonal::resolve` 均通过后、执行 `execute_native_tool` **之前**只记活跃/动作：
    刷新内存 `last_seen_at`（只记 `connected`，此时 `target=None` 不记 `last_work_at`），PG 仅更新
    `last_action` 等活跃字段，**不写**调用参数中的 `harness`/`model_id`。
  - **元数据与活跃时间分离（身份只由验证后的成功更新）**：`ping`/`initialize`/`tools/list` 与
    `tools/call` 的 pre-execute 均不读取、不保存参数/argument 中的 `harness`/`model_id`；`ping` 附带这些
    字段被忽略，不改变模型、Harness、档位或 ETag，只刷新 `last_seen_at`。`member_presence` 与内存 tracker
    的 `harness`/`model_id` 仅在执行及校验成功后更新：
    - 成功的实质工作（下列 `is_successful_work_payload` 通过者）保留成功后路径，可在成功返回后记录自报的
      `harness`/`model_id`；
    - 任何失败的 `tools/call`（`NativeToolError`）、`ok:false` 载荷（如拆解被拒）、`claimed:false` 空轮询
      与非实质工具都不更新身份元数据。
  - 以下情况在到达 presence 记录之前就返回，**既不写 `last_seen_at` 也不写 `last_work_at`**（也不写 PG
    `member_presence`）：verifier 角色（认证 403 或 dispatch `-32003`）、`member_id=None`、RBAC 拒绝
    （`-32003`，含 canonical Planner 前置 RBAC 与 resolve 后 native target RBAC）、未知工具或非法工具参数
    形态（`-32602`）、非 object 的顶层 `params` 或 `arguments`（`-32602`），以及 `orthogonal::resolve`
    失败（返回 `isError:true` 的 `tool_error`）。纯 `planner`/`admin` 角色会话的活动（含 `ping`）以
    `is_prover=false` 进入 tracker：只刷通用 `last_seen_at`，不刷 `last_prover_seen_at` 或
    `last_work_at`（也不写身份元数据），不会仅凭 planner/admin 心跳混入 `online.provers`。
- **实质工作目标白名单 + 成功后判定**：`is_substantive_work_target` 对 `orthogonal::resolve` 后的
  **`resolved.target`** 做正向白名单匹配（`SUBSTANTIVE_WORK_TARGETS`，共 13 项）：
  `claim_node`、`claim_next_node`、`submit_proof`、`verify_draft`、`verify_refutation`、`submit_skeleton`、
  `submit_refinement`、`save_checkpoint`、`report_failure`、`search_verified_lemmas`、`renew_lease`、`request_preemption`、`execute_preemption`。
  - 因此 `manage_lease(action="renew")` 映射为 `renew_lease`；`claim_node` 不带 `node_id` 映射为 `claim_next_node`，`decompose_node` `mode="skeleton"|"refinement"`
    映射为 `submit_skeleton` / `submit_refinement`，`search_knowledge(scope="lemmas")` 映射为
    `search_verified_lemmas`；
  - 而 `manage_lease(action="status"|"list")`（target 为 `get_lease_status` / `list_active_leases`）、
    `get_verification_job`、`list_work`、`inspect_task`、`initialize`、`tools/list`、
    `ping` 均**不算**实质工作（即使调用成功也只刷新 liveness，不刷 `last_work_at`）。
  - 白名单命中只是必要条件；**`execute_native_tool` 成功执行后**还须通过集中判定
    `is_successful_work_payload(target, Some(payload))` 才补记 `last_work_at`：
    - 任何 `NativeToolError`（`execute_native_tool` 返回 `Err`，对外为 JSON-RPC `error` 或 `isError:true`）
      都不刷 `last_work_at`——例如失败 `renew`（节点不存在 `NotFound`、租约冲突/过期 `Conflict`）和不存在节点
      的 `claim_node` 只保留执行前已记录的 `connected`；
    - payload `ok:false`（与 `tool_ok` 输出 `isError:true` 的条件完全一致）不算成功；`submit_skeleton` /
      `submit_refinement` 的 `McpDecompositionOutcome::Rejected` 自带既有 `"ok": false`（及 `"verified": false`），
      故 glue 被拒**不刷** `working`；`Committed` 返回 `CommitDecompositionOutcome`（无 `ok:false`），正常算成功
      （协议无 `accepted` 字段，不臆造新字段）；
    - `claim_next_node`（以及 `claim_node` 若返回同形态字段）的 `claimed:false` 空轮询即使 `isError:false` 也
      **不算**实际工作（保持 `connected`）；成功领到节点才记 `last_work_at`；
    - `search_knowledge`（target `search_verified_lemmas`）即使搜索结果为空（`results: []`）只要调用成功
      仍算实质研究；`report_failure` 工具调用成功（成功记录失败报告）也算实际工作。

### `working` 与 `connected` 判定

- `working`：满足任一条件，且**优先于 `connected`**（两者互斥）：
  1. 持有未过期的有效 `LEASED` 租约（`status='LEASED'` 且 `lease_expires_at > now`，来自现有
     `ACTIVE_LEASES` 查询）——即使超过 300s（如 `now+310s`）没有任何 MCP 调用也保持 `working`；
  2. 内存 tracker 中 `last_work_at` 距 `now` 小于工作窗口 `W`（默认 `W=300s`，
     `DEFAULT_WORK_WINDOW_SECONDS`，即 `S_W` / `work_recent`）。`last_work_at` 只由 `is_prover=true` 的上述
     实质工作 target 在**执行成功后**刷新；planner/admin 活动、失败调用、`claimed:false` 空轮询、`tools/list`、
     只读调用均不刷新它；后续只读调用覆盖 PG `last_action` 或 planner-only `ping` 也不会提前清除 `S_W`。
- tracker 维护两类内存活跃时间戳，**不使用只升不降的 sticky `is_prover` 标志**：
  - 通用 `last_seen_at`（快照 `connected`）：任意已认证活动（含 planner/admin `ping`）刷新，距 `now` 小于
    `TTL` 时 `connected=true`。tracker 条目的存活与物理清理由 `connected || work_recent` 维持
    （惰性清理：写入时按 TTL 间隔摊销扫描 + 读取快照时清理，无后台任务；条目过期即物理回收）。因此
    纯 planner 心跳可让条目继续留在内存 tracker 中，但纯 planner 条目不会进入 `online.provers`。
  - Prover 活跃时间 `last_prover_seen_at`（快照 `prover_connected`）：只在 `is_prover=true` 的活动时按 `max`
    更新，planner/admin 活动**不**刷新它；`last_prover_seen_at` 在 Prover TTL（默认 `TTL=180s`，
    `DEFAULT_PRESENCE_TTL_SECONDS`，`now - last_prover_seen_at < TTL`）内且不属于 `working` 时，该成员在
    `online.provers` 中的 `state` 为 `connected`（即 `H`）。
  - TTL 过期与 `members` 去留：停止 Prover 活动后至多 1 个 TTL 周期即退出 `H`。Prover 心跳 TTL 过期时，
    **仅当没有有效租约且 `S_W` 也已过期时才从 `online.provers.members` 移除，否则仅以 `working` 留在榜内**
    （若 Prover 心跳 TTL 未过期，则因仍在 `H` 中而留作 `connected`）。Host 重启会清空内存 `last_seen_at`、
    `last_prover_seen_at` 与 `last_work_at`，但未过期租约持有者仍由 PG 租约恢复 `working`。
    tracker 条目在生命周期内对乱序时间戳不回退 `last_seen_at`/`last_prover_seen_at`/`last_action`/`last_work_at`，
    且 `now < last_sweep_at` 不触发误清理。
- **`online.provers` 集合驱动规则**：成员集合 = 有效租约持有者 `L` ∪ 内存近期实质工作者 `S_W` ∪
  存活内存心跳 Prover `H`（`S_W` 取 tracker `work_recent`，`H` 取 tracker `prover_connected`）。
  对无有效租约成员，收录条件为 `entry.work_recent || entry.prover_connected`（另有有效租约者总在 `L` 中）。
  因此同一成员先 Prover 活动、随后只用 planner-only token 持续 `ping` 时：planner `ping` 在 `W` 内不隐藏
  `S_W`；`W` 过后若 `last_prover_seen_at` 已超 TTL 且只有 planner 心跳，则从 `provers` 移除；随后一次
  Prover 活动（如 Prover `ping`）刷新 `last_prover_seen_at` 即重新以 `connected` 进入 `H`。
  PG `member_presence`（`raw.presence`）只用于补充展示字段
  （`last_action`/`harness`/`model_id`），不单独决定 `provers` 成员资格，因此残留的
  `last_action='tools/list'` 行不会在 TTL 过期后继续把成员留在 `provers`。

### `GET /api/cluster/live` 兼容扩展

在保留 `online.provers` 原有字段的前提下新增字段（无新增 HTTP 路由、无新增 canonical MCP 工具名）：

- `online.provers` 对象：保留 `count`、`members`、`active_leased_nodes`（原有总租约计数，口径不变），
  新增整数 `working_count` 与 `connected_count`。恒等式：
  `count == members.length == working_count + connected_count`。
- 成员条目保留 `member`、`last_seen_at`、`last_action`、`harness`、`model_id`、`leased_nodes`、
  `model_tier`，新增：
  - `state`：`"working"` 或 `"connected"`；
  - `active_leased_nodes`：非负整数，该成员当前未过期 `LEASED` 租约按 `node_id` **去重**后的数量，
    只来自 `ACTIVE_LEASES` 租约聚合，不由心跳合成（成员 `leased_nodes` 保留按租约行计数的原口径，
    故重复 `node_id` 行会使 `leased_nodes` 大于 `active_leased_nodes`；`online.provers.active_leased_nodes`
    顶层字段同样保留 `raw.active_leases` 总行数原口径）。
  - `last_seen_at` 取 PG `member_presence`、tracker 与**该成员全部未过期租约** `last_seen_at` 的最大非空值
    （租约按成员聚合所有未过期行的 `Option<last_seen_at>` 最大值，与租约行/node_id 顺序无关，首条为 `NULL`
    不会遮蔽后续非空列；`lease_fallback` 仍只负责展示 `last_action`/`model_id`/`harness`）；当所有来源均
    无时间戳（例如仅有 `last_seen_at IS NULL` 租约行的成员）时保留原字段 `null`，不伪造成 `now`。
  - `last_action` 展示优先级：PG `member_presence`（SQL 在线窗口内的行）第一优先；PG 无行时，tracker 非
    `ping` 的实际工具动作优先于租约动作，而 tracker 动作为 `ping`（或无 tracker 条目）时优先取租约的非空
    `last_action`，租约也无非空动作时纯 `ping` 仍显示 `ping`。因此有效租约但 PG presence 已超 300s 的
    lease-only 成员在 tracker 新建 `ping` 条目后，`last_action` 仍为租约动作而非 `ping`。
- 覆盖视图：`cluster_live`（完整/私有）、公开脱敏视图（`?public=1` 匿名或 verifier 视角）、
  `omit=tasks_summary` / `omit=leaderboards` 等 Dashboard section 视图，以及
  `?view=online`（`LiveSections::Online`）。`?view=online` 保留原有 `online.total_nodes` 和
  `online.window_seconds`，并新增同一投影产出的 `online.provers`。匿名公开快照仍按
  `PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS`（默认 2s）按 section 缓存，缓存键与隐私边界不变。
- 与 `total_nodes` / 排行榜 `online` 的一致性：完整快照与 `?view=online` 的 `online.total_nodes`、
  `GET /api/leaderboard` 的 `members[].online` 标记及 `/api/cluster/live` 内部 `leaderboards.members[].online`
  标记共用 `planners ∪ online.provers members ∪ researchers` 成员并集，避免出现成员在 `provers` 为
  `connected` 却在同视图 `total_nodes` / `online` 中被算作离线的分裂。`online.role_counts` 原有分桶优先级不变。
  **只有 `online.total_nodes` 在成员并集数量上额外加上 `verifier_count`（在线 Verifier Worker 数）**；
  排行榜成员行的 `online` 是布尔标记（`true`/`false`），不加 `verifier_count`，排行榜也不新增 `online` 计数。
- 隐私与脱敏：公开快照保持原有 `model_tier` personal override 规则（仅 `!public` 且本人或 admin
  可见成员级例外），所有字符串经既有 `scrub`/`redact` 脱敏，公开 `recent_notes` 仍为 `[]`，
  `recent_completions` 不含 `member_key`，公开告警不泄漏内部 `node_id`，成员条目也不新增
  `agent_id` 或节点 ID。
- ETag / 缓存验证：`ping` 不修改展示用 `last_action`（tracker 不以 ping 覆盖已有非空动作，PG
  `last_action` 不被 ping 写入；lease-only 成员即使由纯 `ping` 新建 tracker 条目，展示 `last_action`
  仍优先取租约非空动作而非 tracker `ping`），也不修改 `harness`/`model_id`/`model_tier`（心跳参数里的
  身份字段被忽略），且 `snapshot_etag` 忽略成员 `last_seen_at`，因此纯心跳刷新不会改变 ETag（客户端
  `If-None-Match` 仍得到 `304`）；而 `state`、`working_count`、`connected_count`、
  `active_leased_nodes` 或成员进出变化会改变 ETag。

示例节选：

- MCP 带 `id` 请求 `{"jsonrpc":"2.0","id":9,"method":"ping"}` → `{"jsonrpc":"2.0","id":9,"result":{}}`（刷新 `last_seen_at`）。
- 无 `id` 通知 `{"jsonrpc":"2.0","method":"ping"}` → HTTP `202` 空响应体，不刷新 `last_seen_at` / `last_work_at`。
- `online.provers`（成员与数值仅为示意）：

```json
{
  "count": 2,
  "members": [
    {
      "member": "Ada",
      "last_seen_at": 1700000100.0,
      "last_action": "claim_node",
      "harness": "cli",
      "model_id": "model-a",
      "leased_nodes": 1,
      "model_tier": "U",
      "state": "working",
      "active_leased_nodes": 1
    },
    {
      "member": "Bob",
      "last_seen_at": 1700000120.0,
      "last_action": "ping",
      "harness": "unknown",
      "model_id": "unknown",
      "leased_nodes": 0,
      "model_tier": "U",
      "state": "connected",
      "active_leased_nodes": 0
    }
  ],
  "active_leased_nodes": 1,
  "working_count": 1,
  "connected_count": 1
}
```
