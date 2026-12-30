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
- `task_catalog_pages` 为真时，`GET /api/tasks?view=catalog&page=1&limit=10` 返回 `{"items":[],"page":1,"limit":10,"total":0,"has_more":false}`。每项字段与完整目录一致。省略 `view` 的旧请求仍返回数组。页码从 1 开始，默认每页 10 项，可选 1–100 项。越界页返回空数组和实际筛选总数。
  - 先按原有 `managed_only=true` 权限范围选题（仅 planner/admin），再合并筛选条件，最后分页。支持原有 `ready_only=true`，以及工作台的 `attention=1`、`leased=1` 和 `status`（`ALL`、`ACTIVE`、`MERGED`、`MERGE_FAILED`、`ARCHIVED`、`NEEDS_REPLAN`、`PENDING_PROPOSALS`）。最后两项按节点和待审提案计数判断。
  - `q` 最多 512 字节，去除首尾空白后对任务 ID、模块名、负责人、标签和可解性标签做不区分大小写的字面子串匹配。可解性依赖运行中的导入环境，包含此类筛选时需要在切页前计算候选项。
  - 默认沿用工作台 `sort=recent` 的原目录顺序（`task_id` 升序）。`sort=leased-asc` 和 `sort=leased-desc` 按有效租约数排序，同值按 `task_id` 升序。单次请求内总数和条目共用数据库快照。跨请求数据变动可能改变页边界，筛选或排序变化时应回到第一页。私有 ETag 区分身份、角色、完整请求参数和返回内容。
- `GET /api/leaderboard` 每次鉴权后按 PostgreSQL 可见快照、当前在线成员、在线窗口和模型分级配置校验缓存。快照变更后重新计算，其他表的写入也可能导致未命中。数据库读取失败时不回退到过期积分。
- `task_editor_index` 和 `task_tree_pages` 为真时，`GET /api/tasks/{task_id}/tree?view=editor` 返回 `task_id`、`server_time` 和未剪枝节点的 `nodes` 数组，按权限附带 `pending_proposals`。节点包含 ID、版本、有效状态和必要时的暂停标志。仅有效租约附带租约字段和当前身份匹配结果。草稿页另取选中节点的详情并核对版本。
- `live_task_status_counts` 为真时，`GET /api/cluster/live?omit=tasks_summary,leaderboards` 仍在 `outcomes.task_status_counts` 返回按当前状态分组的任务数。已有 `tasks_merged` 的统计口径保持不变。仅在任务进度页请求逐题列表。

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
    - 按成员合计活跃租约，普通成员和实例认领默认上限为 4，每个实例仍限一份。非实例 Planner/Admin 认领默认上限为 16。指定领取、自动领取及强制接管达到上限均返回 `LEASE_LIMIT_REACHED` 冲突，强制接管失败时原租约不变。
    - 租约释放后，最近持有成员默认需等待 300 秒才能再领同一节点（`PROOFMESH_RUST_LEASE_RECLAIM_COOLDOWN_SECS=0` 关闭）。同一成员的不同实例共享冷却。其他合格成员可立即领取，原成员仍可领其他节点。新租约覆盖上一任记录。Planner 的指定领取沿用原有覆盖权限。
    - 主动释放、失败释放、强制释放从释放时起算，过期租约从 `lease_expires_at` 起算，无需等待后台回收。到期瞬间即可再领。续租、保留租约、重放释放回执均不会启动或延长冷却。成功证明仍返回 `VERIFIED`，原成功回执可照常重放。
    - 指定领取遇到冷却时沿用 `isError=true` 的冲突回复，文本含 `RECLAIM_COOLDOWN` 和向上取整的剩余秒数。自动派单跳过冷却节点。若没有领到节点且有符合其他条件的冷却候选，仍返回 `node_id=null`、`claimed=false`、`dispatched=false`，`reason` 含 `RECLAIM_COOLDOWN`，另附最早可重试的 `retry_after_seconds` 正整数。该提示不预留节点。普通空派单、调度暂停和成功领取不附此字段。
  - `manage_lease`：`action` 为 `renew` / `status` / `list` / `release_after_submit` / `request_preemption` / `execute_preemption`。提前归还须传 `job_id`，详见 §3.2.3。
    - 抢占默认关闭。启用 `PROOFMESH_RUST_LEASE_PREEMPTION_ENABLED` 后，实名 Prover 可对其他成员连续持有达到阈值的有效 `LEASED` 节点调用 `request_preemption`。同节点只允许一份活动请求。原持有 Agent 收到含节点 ID 和宽限截止时间的通知，申请者收到 `grace_until`、`claim_until`（Unix 秒）。申请不预留配额。
    - 两次调用都需传 `node_id`，并按 `claim_node` 提供当前 `model_id`、`model_family`、`harness` 和 `harness_version`。每次按当时的成员分级、C/U 骨架限制、全局调度、任务与节点派单状态、子节点、依赖、冷却、配额和实例槽位重新校验。省略模型按 U 处理。不能强制接管或绕过派单限制。
    - 同一成员和 Agent 在闭区间 `[grace_until, claim_until]` 内调用 `execute_preemption`。成功时回包的 `lease_epoch` 是原轮次，后续提交使用 `new_lease_epoch`。新租约与贡献会话采用执行时的模型和工具信息，沿用首次活动时限及可选 `available_minutes`、`max_verify_attempts`。原会话记为 `PREEMPTED`，从转让时开始冷却。
    - 停派或分级不符时不转让、不消费请求。原租约释放、到期、重规划、持有人或轮次变化后请求失效。`VERIFYING` 节点即使已提前归还配额也无法申请或执行抢占。超过确认窗口仅使请求过期，原租约不变。
  - `submit_proof`：`mode` 为 `final`（默认）或 `draft`，`draft` 禁止传 token 计数。
    - 外部验证器确认接收后才按原提交时间更新仍有效的租约、解除初始活动期限并记录活动。入队失败或接收状态未明时保留原期限，后续确认也不会恢复已过期的租约。
  - `get_verification_job`：按 `job_id` 轮询异步验证作业状态与结果，或按 `submission_id` + 六元组键纯只读回查提交状态（见 §3.2.2）。
  - `decompose_node`：`mode` 为 `skeleton` / `refinement`，仍受 `native_decomposition` 门控。`refinement` 可选传 `keep_child_id`，必须是本次 `child_specs` 新建子节点之一的 `node_id`，不得指向 `shared_child_ids` 或其他节点；成功时在同一事务内按拆分保留租约的资格、并发上限与租约治理，由原提交者为该新子节点取得租约，回包沿用 `kept_claim`（含新 `node_id` 与当前 `lease_epoch`），其他共享节点和他人租约不变。保留失败沿用默认 `rollback`，明确返回错误并回滚整个拆分；`keep_hole` 与 `keep_fallback` 仅属于 `skeleton`，`refinement` 明确拒绝 `keep_hole` 和非 `rollback` 的 `keep_fallback`（`"rollback"` 为默认值，可省略）；`skeleton` 传入 `keep_child_id` 也会被拒绝。`keep_child_id` 参与规范请求摘要。
  - `save_checkpoint`：保存纯文本或结构化断点并可选释放租约。
  - `report_failure`：上报结构化负缓存失败证据并默认释放租约。
  - `search_knowledge`：`scope` 仅保留 `lemmas`（对应 `search_verified_lemmas`，必填 `query`）；原 `signatures` / `imports` / `toolkit` 已退役，请改用 `GET /api/v4/projects/{project}/knowledge`。
- **共享读写与协作（5，Prover+，按视图/动作强制 RBAC）**：
  - `list_work`：`view` 为 `open_nodes`（Prover+，原 `list_open_nodes`，必填 `task_id`）、`tasks`（仅 Planner+，原 `list_tasks`）、`dispatch_queue`（仅 Planner+，原 `get_dispatch_queue`，支持 `required_tags` 全匹配筛选）。
  - `inspect_task`：`view` 为 `failures`（Prover+，原 `list_failure_history`）、`summary` / `overview` / `merged`（仅 Planner+，对应 `get_task_summary` / `get_task_overview` / `get_merged_proof`）。
  - `task_notes`：`action` 为 `list` / `post`（对应 `list_notes` / `post_note`；`kind="planner_broadcast"` 仍需 Planner+）。
  - `notices`：`action` 为 `list` / `ack`（对应 `list_global_notices` / `acknowledge_global_notice`）。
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

#### Lean 单文件容量预览（#1323）

`list_work(view="open_nodes", task_id=...)` 的非空页面和 `claim_node` 的成功回执尽量附带
`submission_capacity`。这里的 `used_bytes` 是冻结声明、共享前言和每个未裁剪的
`VERIFIED` / `DECOMPOSED` 节点的声明、正文（或拼接）、辅助代码的 UTF-8 字节总和。
另有 `limit_bytes`、`remaining_bytes`、`over_by_bytes`。这些数字只对应单文件片段预算，
不含本次输入或最终格式开销。它们与普通概览中含预留量的 `merge_capacity.estimated_source_bytes` 不同。
`advisory_only=true`。达到单文件阈值时会给出 `warning`，整题累计量不会拦截单节点提交。每份组装后的单节点请求
仍受 2 MiB 限制。`merge_mode` 是当前任务的合并模式，终局时可能从 `single_file` 提升为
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

Lean 重规划以实际片段用量为准。当前用量不超过 2,097,152 B 时，预计用量也必须在此限额内。
已经超限时，每次重规划必须严格减少字节数。例如 2,200,000 → 2,140,000 → 2,080,000 B 可分两步执行。
等量或增量替换会返回 `REPLAN_SOURCE_BUDGET_EXCEEDED`，附 `current_bytes`、`projected_bytes`、`limit_bytes`。
预检、作业预留和写入都会复核，写入时在任务锁内重新计算。重置节点也须满足该规则。
结构化重规划成功后可查看 `replan_budget`。新建的 OPEN 节点声明计入本次投影，尚未计入已存片段。

超限任务执行重规划后，`merge_capacity.single_file_recovery=true`，暂停自动切换到多文件核验。
片段用量回到限额内后即可按正常预算继续重规划。最终单文件仍须满足 UTF-8 源码上限并通过完整核验，
成功后才退出恢复状态。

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

`verify_draft`、`submit_skeleton` 与 `submit_refinement` 仍可作为数据库中的内部
`operation` 值，用于作业查询、回执和验证器调度。它们不代表可调用的 MCP 工具名。

#### 3.2.2 HTTP 与 MCP 共享强类型执行链（交付与验证作业）

对同时存在 HTTP 与 MCP 入口的**证明交付/验证作业**用例，两协议仅负责身份提取与线格式编解码，统一调用 `pm-service::mcp` 的强类型服务（不因对称性为单入口用例新增接口）：

- **Lean 叶节点导入**。省略 `imports` 或传 `null` 时，Host 优先采用非空节点导入，否则继承任务导入。显式数组替换这个基础集合，`[]` 表示只用隐式 Init 作为基础。两种方式都保留依赖节点的导入，按服务端许可校验后去重排序。
  - `submit_proof` 的草稿、正式提交和对应 HTTP 入队响应在直接导入 `Mathlib` 时附带 `import_hint`。Planner 也可用 `inspect_task(view="summary", task_id=…, node_id=…)` 查看单个叶节点的默认导入提示，此时尚未分析待提交的证明和辅助声明。示例为 `{"broad_mathlib_root":true,"suggested_imports":["Mathlib.Data.Nat.Prime.Basic"],"hint":"…"}`。建议只引用上下文中已有的模块。依赖要求根模块或无法判定时省略 `suggested_imports`。建议未经 Lean 验证，先用草稿检查。
  - 仅草稿（MCP `mode="draft"` 或 HTTP `operation="verify_draft"`）可在省略导入时显式传 `auto_narrow_init: true`。仅当继承的有效集合恰为 `["Mathlib"]`、无依赖、无共享前言或辅助声明、语句和证明都符合保守的 Init 词法检查时，Host 才用 `imports: []` 重新组装并计算源码摘要。此时响应包含 `import_hint.broad_mathlib_root=false` 和 `suggested_imports=[]`。未知语法保留原导入。草稿照常占用一次额度，失败不会自动换导入重试。
  - 该选项默认为 `false`。启用时纳入请求摘要，重放返回原提示。更改选项或显式导入须使用新的提交标识。正式提交如需复用已验证的精简导入，请显式传相同的数组。草稿结果不能替代正式验证。
- **交付入队与显式/隐式 `submission_id` 语义**：HTTP `POST /api/verification-jobs` 与 MCP `tools/call submit_proof`（含 `mode="draft"`）均解码为强类型 `ProofDeliveryCommand`，共同执行 `McpService::deliver_proof`。当未配置外部 `ProofMesh-Verifier` 时入队失败关闭（HTTP `503` / MCP `isError=true`）；配置了外部验证器时通过 `ExternalVerifierBridge` 入队 `external_verification_jobs`：
  - **显式提交**（同时传 `lease_epoch` 与 `submission_id`）：在校验活动租约前先按六元组键查既有作业，先执行归属权限检查（越权返回 HTTP `403` / MCP `-32003`），再校验 `request_digest`（内容变更返回 `409` / 冲突错误）；一致则直接对账并按既有作业状态幂等返回（含终态 `retryable=true` 失败，**不**自动换新 `submission_id`）。
  - **隐式提交**（省略 `submission_id`）首次使用 `auto_<digest[..24]>`。同一操作、成员、代理、节点和租约代次下，完整请求摘要相同的重发会复用在途作业或不可重试的终态结果。仅当原租约仍具备提交资格且上一次尝试以可重试基础设施故障（`!pending && !ok && retryable`）结束时，Host 才按首次作业编号和重试序号生成新的 `auto_<24hex>` 键。并发重发共享该键，只有成功预留新作业的请求会入队并计入草稿额度。
- **作业回读**：HTTP `GET /api/verification-jobs/{job_id}` 与 MCP `tools/call get_verification_job` 共同执行 `McpService::read_verification_job`，共享所有权与角色隐私隔离（跨成员拒绝：HTTP 403 / MCP `-32003`；查无记录返回 `"verification job not found"` / HTTP `404`）。

**按原 `submission_id` 只读回查提交状态（`#870`）**：MCP `get_verification_job` 支持两种互斥调用方式（HTTP `GET /api/verification-jobs/{job_id}` 保持按 `job_id` 回读不变）：
- 传 `job_id`（原有用法，不同时传 `submission_id`）：按内部作业编号回读，返回 `status`（`external_verification_jobs` 的 `QUEUED` / `DONE`）与 `result`；作业仍 `pending` 且配置了外部验证器时会触发 `poll_mcp_job` 同步外部状态并可能结算分解/证明（含写租约与贡献副作用）。跨成员拒绝 `-32003`，不存在返回 `"verification job not found"`。
- 传 `submission_id`（非 `null`，不可同时传 `job_id`），并附 `operation`、`node_id`、原 `lease_epoch`（正整数）和可选 `agent_id`（规则同 `decompose_node(mode="refinement")`，默认取当前成员 ID；实例凭据强制为其绑定 Agent）。注意 `agent_id` 属于六元组键的一部分：若原提交省略 `agent_id`（默认解析为成员 ID），查询也可省略；若原提交显式传了非默认 `agent_id`（如 `Ada:1`），查询须传同一 `agent_id` 才会命中，否则按默认成员 ID 查询会返回 `not_found`。该调用走**独立纯只读分支**，按现有六元组回执关联键 `(operation, member_id, agent_id, node_id, lease_epoch, submission_id)` 在单个只读事务中查询 `external_verification_jobs` 与 `submission_receipts`。客户端断线后无需重发 `glue_proof` / `child_specs` 或写请求，也无需已知 `job_id`，即可区分原提交结果。

**`operation` 参数映射（必须传入库内部操作名，不传规范工具名，也不增加 `mode` 参数）**：

`operation` 的合法枚举固定为 `submit_proof` / `verify_draft` / `submit_refinement` / `submit_skeleton`，对应 `external_verification_jobs.operation` 与 `submission_receipts.operation` 中存储的内部操作名。原提交入口到 `operation` 的映射如下（与 `submit_proof` / `decompose_node` 的正交分发规则一致）：

| 原提交调用方式 | 入库内部操作名（本查询 `operation` 应传值） |
| --- | --- |
| `submit_proof`（`mode` 省略、为 `null` 或为 `"final"`，默认） | `submit_proof` |
| `submit_proof(mode="draft")` | `verify_draft` |
| `decompose_node(mode="refinement")` | `submit_refinement` |
| `decompose_node(mode="skeleton")` | `submit_skeleton` |

防误用注意：若把草稿检查（`submit_proof(mode="draft")`）误用 `operation="submit_proof"` 查询，因 `"submit_proof"` 本身也是合法枚举，参数校验会通过，但按六元组匹配不到 `verify_draft` 作业，从而返回假阴性 `not_found`。反之，传 `"decompose_node"` 等规范工具名会作为非法 `operation` 被参数校验拒绝。另外，`verify_draft`（草稿检查）只写 `external_verification_jobs` 作业行（不提交证明、不写 `submission_receipts`），其成功通过无回执作业分支判定（`result_json.ok == true`）。

该只读模式的正常返回与错误通道区分如下（不要混淆 `isError=true` 工具错误与 JSON-RPC `error`）：

- 正常返回（含 `not_found`）：工具结果 `isError=false`，文本内容为下述字段的 JSON 对象。
- 参数错误（缺少 `operation` / `node_id` / `lease_epoch` / `submission_id`、`operation` 不在上述四个枚举内、`lease_epoch` 非正整数、`submission_id` 格式非法等）或同时传 `job_id`：返回**工具错误** `isError=true`，错误说明在文本内容中（无 JSON-RPC `error` 对象）。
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
- `result`：对应回执或作业的证据载荷（原始 JSON 解析值），**只是证据参考；客户端判断成败与恢复子节点必须以顶层 `status` / `pending` / `child_node_ids` 为准，不要依赖 `result.ok`**。其结构按证据来源固定：
  - **存在回执时（`succeeded` 命中回执）**：`result` **始终**为 `submission_receipts.result_json` 的解析值——拆分为 `CommitDecompositionOutcome`（含 `status="DECOMPOSED"`、`node_id`、`children`、`shared_child_ids`、`replayed` 等），证明提交为 `CommitVerifiedProofOutcome`（含 `status="VERIFIED"`、`node_id`、`task_ready_for_merge`、`replayed` 等），**不含 `ok` 字段**（也不包在 `decomposition` 键下）。只要回执存在，即使同时有作业行（无论作业仍 `pending` 还是 `result_json` 为滞后/冲突的失败 JSON），`result` 也绝不混入作业 `result_json`，因此 **receipt-only 与 receipt+job 的成功 `result` 形状完全一致**（仅回执 JSON 文本本身损坏无法解析的极端兜底为 `null`）。
  - **无回执时**：`succeeded`（作业 `!pending` 且 `result_json.ok == true`）与 `failed` 返回作业 `result_json` 的解析值（含 `ok` 布尔字段；`failed` 时含 `execution_class` / `error` / `diagnostic` / `errors` / `retryable` 等终态证据；`result_json` 缺失/损坏时 `result` 为 `null` 但 `status` 仍为 `failed`）；`queued` / `running` / `not_found` 均为 `null`。
  - 注意 `result.retryable=true`（如 `ENV_FAULT` / `TRANSPORT`）表示基础设施类故障，但对**当前显式 `submission_id`** 已是终态失败（显式同键重放不会自动重新入队），须排除故障后换用新 `submission_id` 重试。

**成功回执优先与不覆盖保证**：`submission_receipts` 与图变更在同一事务写入且 `ON CONFLICT DO NOTHING` 永不覆盖，因此该六元组下只要存在成功回执即判 `succeeded`（即使外部作业行滞后仍为 `pending` 或其 `result_json` 非成功），且 `status`、`child_node_ids` 与 `result` 三者均以回执为准（`result` 即回执 JSON，不使用作业 `result_json`）。查询按原 `lease_epoch` 精确匹配历史行，**不读取 `nodes` 当前 `lease_epoch` 或 `status` 来推断提交成败**：后续新提交（同节点同轮次的不同 `submission_id`，或租约轮次推进后的新 `lease_epoch`，乃至在新轮次复用同一 `submission_id`）都不会覆盖前一次提交的查询结果。

**权限与零副作用边界**：SQL 强制 `member_id` 等于当前认证成员键（已绑定 `member_id` 时为其本身；未绑定静态令牌时为 `agent_id` 规范前缀）且 `agent_id` 经 `resolve_agent_id` 校验归属，跨成员按默认身份查询只得到 `not_found`（`job_id` / `child_node_ids` / `result` 均为 `null`，不泄漏他人 `job_id`、子节点或提交存在性）；显式传入不属于本成员/本实例的 `agent_id` 返回 JSON-RPC 错误 `-32003`。命中外部作业行时再执行与 `get_verification_job` 相同的 `job_readable` 检查（保留角色与实例 `instance_session` 绑定规则，不满足时同样返回 JSON-RPC `-32003`）。该分支不调用 `poll_mcp_job` 或外部验证器、不更新作业 `updated_at`、不触发分解/证明结算、不创建或续期租约、不改变 `nodes` / `submission_receipts` / `verifications` / `contribution_sessions` 贡献计数；与所有 MCP 工具一致，`tools/call` 外层仍按现有规则登记 `member_presence` 在线心跳（成员已绑定时）。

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

`GET /api/cluster/live` 的 `online.verifiers.capacity`、`GET /api/verifiers` 的 `capacity` 与 `GET /api/admin/overview` 的 `live.online.verifiers.capacity` 共用同一套 `capacity::project` 投影（#1383 / #1384），三处 `capacity`、同级 `capacity_status` 以及 `online.verifiers` 与 `/api/verifiers` 共有的 `jobs`、`jobs_reported`、`online_workers`、`total_workers`、`busy_slots`、`total_slots` 对同一池样本完全一致（契约测试直接对真实投影与真实 `LiveService` 三个端点输出断言相等，不做覆盖替换）。跨仓共享夹具见 [contracts/verifier-capacity-v1.json](../contracts/verifier-capacity-v1.json)（`schema_version: 1`，**29 个场景**均保留独立硬编码语义断言，再逐场景比对 `expected`；`expected.verifiers`、`expected.cluster_live_online_verifiers`、`expected.admin_online_verifiers`、`expected.admin_workers` 可直接供 Web 测试 mock）。模块布局遵循 dev #1426（`live/verifiers/{mod,client,jobs,worker,capacity}.rs` 与子模块，无 `live/verifiers.rs`，`normalize_worker_row` 与 client 各只有一份实现）。

`capacity` 只含 7 个容量档位键（`L1`、`L2`、`AXIOMS`、`L1_MATHLIB`、`BUILD_L1`、`BUILD_L2`、`CERTIFICATE`）。每行保留原有 5 个兼容字段 `reported`、`workers`、`free_slots`、`queue_reported`、`queued`（数字字段始终为数字，不为 `null`），并带两个布尔字段 `partial`、`free_slots_reported`：

- `reported`：至少一个带非空 `worker_id` 的非隔离节点支持该档位能力，或上游 `capacity_by_lane` 汇总显式报告该档位。`reported: false` 表示未上报该档位能力，行内 `workers: 0`、`free_slots: 0` 是兼容占位，不能用来判定缺机；健康完整池上未上报档位 `partial: false`。隔离节点（`quarantined: true` 或 `status == "QUARANTINED"`）既不设置 `reported` 也不贡献容量。缺失或空字符串 `worker_id` 的匿名行保留在 `pool.workers` / `workers` 中，但不设置任何档位 `reported`，也不计入档位 `workers`/`free_slots`。
- `workers` / `free_slots`（节点行推导时）：`workers` 只计在线、`ready != false`、非 `probe_pending`、容量租约未过期（显式 `capacity_expires_at <= now` 不计；未上报 `capacity_expires_at` 不代表过期）且不在未来冷静期（`cooldown_until > now` 不计）的支持该档位节点。`free_slots` 中正式档位（含映射到 L1 的 `lean4:l1-glue`）读取 `available_trusted_slots`，草稿档位 `L1_MATHLIB` 读取 `available_draft_slots`；上游已扣除活跃租约，Host 不二次扣减；缺分项时回退同节点 `available_slots`，再缺时按 `max_concurrency - active_jobs` 估算。当上游报告了数值 `max_concurrency`（见 `max_concurrency_reported`）时夹在共享可用数与剩余物理槽位之间（下限 0）；上游未报告 `max_concurrency` 时显式 `available_*`/`available_slots` 不被 Host 合成默认 `1` 槽误夹。例如共享 4 槽节点持有一份正式租约时，若上报正式可接 0、草稿可接 3，则正式 `free_slots` 为 0、草稿为 3。
- `free_slots_reported`：仅当 `reported == true`、`partial == false` 且 `free_slots` 有完整显式上游依据时为 `true`——来自完整且覆盖完整的独立组件求和 `capacity_by_lane` 汇总 `free_slots`，或所有计入槽位的贡献节点（`workers > 0`）均使用了显式 `available_*`/`available_slots` 而非估算值。**估算出的 `0`（`free_slots: 0, free_slots_reported: false`）、显式实测 `0`（`free_slots: 0, free_slots_reported: true`）与未上报档位（`reported: false, free_slots_reported: false`）三者可区分**；只要混有一个估算槽位的贡献节点，`free_slots_reported` 即为 `false`。
- `partial`：该档位数字是否不完整。行 `partial: true` 蕴含 `free_slots_reported: false`。无该档位汇总时，`details_truncated`、`sources_unavailable > 0`、池级 `telemetry_partial` 或上游 `capacity_partial: true` 均为 `true`。上游 `capacity_partial` 是全池就绪节点容量报告缺失/过期的池级标志，因此 `capacity_partial: true` 会传导到**所有 7 个档位**的 `partial: true` 与 `capacity_status.partial: true`（避免上游 `partial: true` 而 Host 误报 `complete: true`）。
- `queue_reported` / `queued`：节点行推导默认 `queue_reported: false`、`queued: 0`。上游仅提供池级或全 lane 队列时，池级排队数放 `queued.count` 与 `jobs.QUEUED`，绝不乘到各容量档位，也不把 PMEV #45 `lanes[]` 的 `formal_queued`/`draft_queued` 填进容量档位 `queued`。仅当一致的 Host 可选 `capacity_by_lane` 汇总显式给出 `queue_reported: true` 且带数值 `queued` 时透传（独立组件间求和；不确定跨组件组合时不标 `queue_reported`）。
- `max_concurrency` 与 `max_concurrency_reported`：规范化节点行的 `max_concurrency` 在缺省时仍填默认数字 `1`（wire 兼容），同时新增行级附加布尔字段 `max_concurrency_reported`（原始行含数值 `max_concurrency` 时为 `true`，否则 `false`），供容量计算区分真实物理上限与默认填充值。该标志不进入管理员摘要白名单。

能力优先级与 `mathlib` 证据（含 PMEV #45 `mathlib: false` 说明）：

1. 单行 `supports` 规则中显式 `effective_kinds`（顶层或 `capabilities.effective_kinds`）最优先：数组（含 `[]`）按成员判定（非草稿档仍要求该行 `trusted == true`）；显式 `null` 或非数组值被尊重、不映射任何档位，也不回退到 `capability`/共享标记。这是**单行**判定优先级：非空数组不阻断 capacity-only 旁路并集（同一非空 `worker_id` 的其它在线、就绪、非探测、非隔离、未过期观测行的显式非空 `effective_kinds` 仍可并入该行的档位集合）；只有显式空数组/`null`/非数组才同时阻断旁路合并。
2. 缺少 `effective_kinds` 且有字符串 `capability`：按注册表映射到唯一档位时支持该档位（`lean4:l1-glue` 映射到 `L1` 且仅 `L1`；`lean4:module-build`/`unknown` 不映射；非草稿档位要求 `trusted == true`），不凭单个归属 `capability` 推断 L2/AXIOMS 等其它档位。显式 `capability: null` 或非字符串 `capability` 与基线一致不映射任何档位、也不回退共享标记；仅当 `capability` 键完全缺失时，旧共享草稿行按 `participant_shared_drafts == true` 回退支持 `L1` 与 `L1_MATHLIB`。
3. 有 `capability` 但无 `effective_kinds` 时，`L1_MATHLIB` 扩展必须同时满足三条件：`participant_shared_drafts == true`、`capability == "lean4:l1"`（排除 `lean4:l1-glue` 及非 L1 归属能力）、正向 mathlib 证据。正向 mathlib 证据与 `import_evidence` 口径一致：显式 `mathlib` 布尔优先（`true` 算、`false` 永不算，即使 `verified_modules` 含 Mathlib）；`mathlib` 缺失或非布尔（如 `null`）时看 `verified_modules` 是否含精确 `"Mathlib"`。
4. **PMEV #45 的 `mathlib: false` 与 `effective_kinds` 关系（文档明确）**：PMEV #45 源码注明 "PMEV does not attest that Mathlib is available to a host worker"，因此固定样本 `docs/stats-v1.json` 中节点行 `mathlib` 恒为 `false`，而协商心跳上报的 `effective_kinds` 可为 `["L1", "L1_MATHLIB", "L1_DRAFT"]`。Host 保留**显式 `effective_kinds` 优先**的单行容量规则：容量投影 `capacity.L1_MATHLIB` 因 `effective_kinds` 含 `L1_MATHLIB` 而 `reported: true` 并统计其 `available_draft_slots`（数组中 `L1_DRAFT` 等非 7 容量档位名不映射额外档位）；与此同时 `/api/verifiers` `workers` 行原样保留 `mathlib: false` 与原始 `effective_kinds`，`import_evidence`（`claim_next_node` 环境准入与 `for_pool_sample`）只读取 `pool.workers` 首行原样，`mathlib: false` 使 Mathlib 导入准入保持不可用；capacity 旁路合并也绝不向 `mathlib: false` 的主行借入 `L1_MATHLIB`，主行 `trusted != true` 时绝不借入 `L1`/`L1_MATHLIB` 以外的档位。分档能力仅反映遥测，不决定任务准入或调度。

#### PMEV #45 真实上游契约与可选扩展（merge `ba581fae`）

上游依据为 `ProofMesh-org/ProofMesh-Edge-Verifier#45`（对应 `Edge-Verifier#30`），合入 `dev` 的 merge 提交为 **`ba581fae8259fbb7e7720a3c20a291b982c2e8ba`**，其提交的固定契约样本为 `docs/stats-v1.json`（夹具场景 `pmev_45_stats_v1_real_sample` 逐字段嵌入同一 JSON 并在 Rust 测试中做完整字面量比对）。

**已由 PMEV #45 发布的字段（Host 宽松读取）**：

- `workers_truncated`（池级布尔）：明细行被行数或字节裁剪时为 `true`。`false` 与计数启发式一致时不裁剪；显式 `false` 与 `total_workers`/`worker_details_total > workers.len()` 矛盾时按矛盾保守标 `detail_truncated` 与 `telemetry_partial`。
- `jobs_reported`（池级与节点行布尔）：PMEV #45 **已发布该字段**，当前恒为 `false`；`historical_counters` 同为已发布字段，当前恒为 `"uncollected"`。`historical_counters == "uncollected"` 在池级或节点行**强制 `jobs_reported = false`**（即使出现其它计数也不把 `canary_passed: 0`/`canary_failed: 0` 当历史采集结果），并阻止慢性病环境故障降级推断误用未采集计数。Host 自身响应里的规范化 `worker.jobs_reported`、池级 `jobs_reported`（位于 `jobs` 同级）由 Host 生成；`jobs.DONE`/`jobs.FAILED` 仍是数值兼容字段，调用方必须结合 `jobs_reported` 区分实测 0 与未知。
- `capacity_partial`（池级布尔）：池内任一就绪节点（跨全部 lane，不只该 URL 归属节点）缺少有效容量报告或报告已过期时为 `true`。Host 将其存入内部 `capacity_partial` 并传导到全部档位 `partial`、池级 `capacity_status.partial` 与 `available_by_queue`（后者返回 `None`），保证上游部分容量未知时 Host 绝不输出 `capacity_status.complete: true`。
- `worker_details_total` / `worker_details_returned` / `worker_details_truncated` / `worker_details_truncation_reason`：PMEV #45 的明细行数/字节裁剪元数据（`worker_details_truncation_reason` 在裁剪时为 `"row_limit"` 或 `"byte_limit"`；注意 PMEV 的 `workers`/`worker_details_total` 是按 lane 归属统计的明细，非归属 lane 的 worker 行可不在本 URL `workers` 中）。Host 宽松读取并与 `workers_truncated`、`total_workers`、实际 `workers.len()` 交叉校验：`worker_details_returned != workers.len()`、`worker_details_total` 与 `total_workers` 不等、`worker_details_total < workers.len()`、`workers_truncated` 与 `worker_details_truncated` 一真一假、或显式 `false` 标志与 `total > workers.len()` 矛盾时，均保守标 `telemetry_partial`（矛盾时也保守标 `detail_truncated`），**绝不拒掉整个来源，绝不清空该来源的 `import_evidence`**。
- `lanes[]`：**队列租约摘要，不是容量分档汇总**。每项只有 `lane_id`、`formal_queued`、`formal_leased`、`draft_queued`、`draft_leased`、`active_jobs`（包含池内全部 lane 的稳定列表，每个 lane URL 返回相同的全 lane 列表；PMEV 保证顶层 `queued_trusted_jobs = sum(formal_queued)`、`queued_draft_jobs = sum(draft_queued)`、`queued_jobs = 两者之和`）。Host 仅用它做队列一致性交叉校验（当 `lanes[]` 为非空合法数组时，若上述合计与上报的 `queued_*`/`jobs.QUEUED` 矛盾则 `queue_split = None` 并保守标 `telemetry_partial`），**绝不**把 `lanes[]` 当作 `capacity_by_lane` 或写入 `lane_summaries`，也绝不据此把 `AXIOMS` 等 lane 标成容量 `reported: true` 或设置档位 `queue_reported`。
- 非布尔/异常类型扩展的宽松原则：`workers_truncated`、`worker_details_truncated`、`capacity_partial`、`jobs_reported` 出现非布尔非 `null` 值时忽略其标志值并保守标 `telemetry_partial`（裁剪计数启发式兜底）；`worker_details_*` 数值字段出现负数/非数值、或 `worker_details_truncation_reason` 非字符串、`lanes` 非数组或元素缺少数值队列字段时同样**绝不拒掉整个来源**，保守标 `telemetry_partial`。显式 JSON `null` 视为未上报。Host 自身响应上限 `MAX_POOL_RESPONSE_BYTES = 1,048,576`（1 MiB）不变：恰好 1 MiB 接受，`1 MiB + 1` 拒绝并计为来源不可用（`unavailable` 区分于实测 0 与 `partial`）。

**仍未发布的 Host 可选兼容扩展**：`capacity_by_lane` 仍是 Host 读取端保留的**可选兼容扩展，PMEV #45 尚未发布 `capacity_by_lane`**，也不存在把 PMEV `lanes[]` 重命名成 `capacity_by_lane` 的行为。其条目规则：`reported` 缺省 `true`；`reported: false` 可不带 `free_slots`（输出 `reported: false, workers: 0, free_slots: 0, free_slots_reported: false`）；`reported != false` 时要求显式数值 `free_slots`（或条目内档位 `available_trusted_slots`/`available_draft_slots`/`available_slots`），缺失视为该源未提供有效档位汇总并保守 partial。条目 `partial: true` 或 `complete: false` 使该组件汇总带 partial；汇总缺 `workers` 本身不把完整 `free_slots` 拖成 `partial`，也绝不把裁剪样本行数混进 `partial: false` 的完整行（仅当 `details_truncated == false` 且池非 partial 时用完整明细行数兜底，否则兼容占位 `0`）。

`capacity_status` 与来源计数不变量：

- `complete` / `partial` / `unavailable`：三者互斥。`unavailable` 表示配置了外部池但全部来源失败；`partial` 表示有可用遥测但不完整（任一 lane `partial`、`sources_unavailable > 0`、`telemetry_partial` 或 `capacity_partial`）；`complete` 表示完整覆盖（`details_truncated: true` 但全部 7 档均被完整汇总覆盖时 `complete` 可为 `true`）。`jobs_reported`（历史计数是否完整实测）与 `capacity_status` 正交（如 `multi_source_order_ab` 池计数/容量完整而 `jobs_reported: false`）。未配置外部池时三者均为 `false`，`sources_total` 为 0。
- `sources_total` / `sources_reported` / `sources_unavailable`：恒满足 `sources_total >= sources_reported >= 0` 且 `sources_unavailable == sources_total - sources_reported`。`sources_reported` 计所有成功响应的来源（含被去重的副本）。

#### 组件身份、跨池/跨组件汇总、多 lane 防双计与导入证据隔离

- **副本识别**：比较完整原始 JSON `Value`（包含 `pool_id` 与任何未知扩展字段），仅剔除易变轮询字段：顶层 `queue_wait_ms`、`queued.max_wait_ms`（保留并比较 `queued.count`）、节点 `last_seen`/`last_heartbeat_at`/`seen_at_ms`。仅这些字段不同视为同一池观测的副本，绝不按 URL 猜影子；`pool_id` 或任何未知字段不同则不视为副本。副本计入 `sources_reported`，但不重复累加池统计、节点列表或档位汇总。影子只反映主池，绝不把候选池并入主池。
- **连通分量（merge components）**：非副本来源按共享非空 `worker_id` 或相同非空显式 `pool_id` 求连通分量（图连通性与来源顺序无关）。跨源去重只认同非空字符串 `worker_id`（缺失与空串互不合并且各在 `pool.workers` 保留一次）。`pool.workers` 对重复 `worker_id` 始终保留**配置优先级首行规范化结果**（trusted `/v1/stats` 按配置顺序优先于 summary 桥接），能力并集只放内部 `#[serde(skip)]` 旁路 map 供 `capacity::project` 使用；`import_evidence` 始终从未改写的 `pool.workers` 提取，契约测试断言投影前后 `extract_worker_import_states(&pool.workers)` 完全相等且低优先级副本的 `mathlib: true` 不会打开主行 `mathlib: false` 的准入。
- **组件内合并**：单源干净组件直接用上报池计数；完整自洽重叠组件用去重行并集推 `online_workers`/`total_workers`/`busy_slots`/`total_slots`，`queued`/`leased_jobs`/`DONE`/`FAILED` 与 `jobs` 其它项、`attempt_classes` 取 `max` 而非相加（`jobs.CLAIMED = max(leased_jobs, busy_slots)` 与 `busy_slots` 自洽）；截断或自相矛盾总数（如 `total_workers < workers.len()`，含 `total_workers == 0` 有行）对上报总数与去重可见行和取保守 `max` 并标 `partial`/`telemetry_partial`，绝不把重叠截断源的全窗口 `total_*` 相加。重叠非副本来源池级 `jobs_reported` 保守为 `false`。
- **档位汇总（`lane_summaries`）保留组件身份（维护者 P0 修复）**：不再把所有源的 `lane_summaries` 扁平收集后按数值折叠。
  - **同一组件内**：按 `(reported, workers, free_slots, partial)` 去重（队列字段宽松合并不制造假冲突），内容一致只算该组件的一份（两个源都报 L1=`2/4` 且在同一组件时输出 `2/4`，不翻倍）；同组件不同源汇总冲突时取保守 `max` 并强制 `partial: true`、`free_slots_reported: false`（不求和）。同组件内只要还有源未报该档位汇总（`observations` 条数少于参与源数）或某组件整体缺该档汇总（`coverage_incomplete`），也保守标 `partial: true`。
  - **已证明独立的组件之间（saturating 求和）**：仅当各组件的非空显式 `pool_id` 集合两两不相交（典型为不同的非空 `pool_id`）时，证明这些组件互相独立。此时 `workers` 与 `free_slots` 跨组件用 `saturating_add` 求和（`reported: true` 的组件参与槽位/人数求和）：两个不同 `pool_id` 都完整上报 L1=`2 workers / 4 free_slots` 时输出 **`4 workers / 8 free_slots`**（`partial: false`、`free_slots_reported: true`、覆盖完整时 `capacity_status.complete: true`）；异值独立池（如 `3/7` 与 `1/5`）求和为 `4/12` 且 `partial: false`，**绝不**退化为 `max + partial`。
  - **不能确认独立关系时绝不标 complete**：任一待合并组件缺非空 `pool_id`（空 `pool_ids` 集合）或 `pool_id` 集合存在交集等无法证明独立的情形，跨组件组合**一律** `partial: true`、`free_slots_reported: false`、`capacity_status.partial: true`、`complete: false`，数值采用保守 `max`（不求和、不凭同值去重为完整）。`queue_reported` 在此不确定跨组件组合下保守输出 `false`、`queued: 0`。
- **多 lane 真实 PMEV 防双计（全局池计数合并）**：PMEV #45 **没有 `pool_id`**；同一 PMEV 的多个 lane `/v1/stats` URL 上 `workers[]` 是按 lane `owned` 归属过滤的明细（不同 lane URL 的 `worker_id` 可能互不重叠），而顶层 `busy_slots`、`total_slots`、`max_concurrency`、`available_slots`/`available_trusted_slots`/`available_draft_slots`、`queued_jobs`、`queued_trusted_jobs`、`queued_draft_jobs`、`leased_jobs` 以及 `lanes[]` 都是**全池口径的重复值**。因此 **worker_id 无交集不等于独立池**。Host 全局池计数规则：
  - **证明独立才相加全局计数**：两个 `/v1/stats` 组件各自带有互不相交的非空显式 `pool_id` 集合时证明独立，跨组对 `online_workers`、`total_workers`、`busy_slots`、`total_slots`、`queued`、`leased_jobs`、历史计数等做饱和求和（独立池各自 DONE/FAILED 齐全且其余条件满足时 `jobs_reported` 可为 `true`）。
  - **无 `pool_id` 等证据未证明独立的多个 `/v1/stats` 组件防双计**：所有互相未被 `pool_id` 证明独立的 `/v1/stats` 组件合并进同一个不确定组，组内对上报 `busy_slots`/`total_slots`/`queued`/`leased_jobs` 等用保守 `max` 并以组内去重可见行合计兜底（`online_workers`/`total_workers` 在明细未裁剪时可由去重行并集恢复完整归属并集），绝不直接相加可能为全池重复的字段。因此 `QUEUED`（`jobs.QUEUED` 与 `queued.count`）、`busy_slots`、`total_slots` **不随配置的 lane URL 数量翻倍**。此时标记 `telemetry_partial: true`（`capacity_status.partial: true, complete: false`），`queue_split = None`（省略 `queued_trusted_jobs`/`queued_draft_jobs`），`available_by_queue = None`（省略 `available_*`），池级 `jobs_reported: false`；档位 `workers`/`free_slots` 仍由去重后的可见 owned 行并集投影并标 `partial: true`、`free_slots_reported: false`。
  - **旧 bridge 与单源兼容**：纯 summary 桥接（`/internal/pool/summary`，组件内无 `/v1/stats` 来源）组件保持基线行为，与 `/v1/stats` 组及彼此间跨组求和（保留 dev 中 legacy draft 池 + trusted `/v1/stats` 池相加语义；共享 `worker_id`/`pool_id` 时先按组件内去重合并）；正常单源行为不变。顺序不变性：组件划分、组件内 max/并集与不确定组 max/行兜底均满足交换律/结合律，AB/BA 反向顺序下 `capacity`、`capacity_status`、`jobs`、池计数与排序后的 `workers`/`admin_workers` 一致（前提是主行能力门输入无冲突；若交换配置优先级改变了首行显式空 `effective_kinds`/`mathlib`/`trusted` 等冲突输入，则各自按首行规则计算）。

池级 `jobs_reported`（S1）：`sources_reported > 0`、`sources_unavailable == 0`（部分来源失败即使存活来源报了 DONE/FAILED 也输出 `jobs_reported: false`）、无重叠非副本组件合并、无不确定多 `/v1/stats` 组件合并、无 `telemetry_partial`、所有非副本 distinct 源均上报成对 `DONE`+`FAILED`（`done_jobs`/`jobs.DONE` 与 `failed_jobs`/`jobs.FAILED` 成对，或完整未裁剪明细全部节点行同时带 `jobs_completed`/`jobs_failed`），且上游显式布尔 `jobs_reported` 存在时须为 `true`（非布尔标志保守为 `false`），同时任一 `historical_counters == "uncollected"` 都强制 `false`。

管理员摘要与成员行：`/api/admin/overview` 的 `live.workers` 在原有字段基础上仅增加 `ready`、`available_slots`、`available_trusted_slots`、`available_draft_slots`、`capacity_reason`、`capacity_expires_at`（Web `AdminWorker` 已声明字段），继续排除 `hardware`、`hardware_at`、`effective_kinds`、`max_concurrency_reported` 与 `jobs_completed`/`jobs_failed`/`jobs_reported`。成员维度的 `project_member_workers` 同样带这些容量字段，并在 `jobs_completed`/`jobs_failed` 旁附带 `jobs_reported`。

#### `/api/verifiers` 队列分类与可用槽位（#1404 保留与收紧）

- Snapshot 内部保留 `queued_jobs: i64` 与 `queue_split: Option<(i64, i64)>`；上游 `UpstreamPoolReply` 的 `queued_trusted_jobs`、`queued_draft_jobs`、`queued_jobs` 均为 `Option<i64>`，区分“未上报”和“实测 0”（`queued_trusted_jobs: 0, queued_draft_jobs: 0, queued_jobs: 0` 可产生 `Some((0, 0))`，只报 `queued_draft_jobs: 5` 不会伪造 `(0, 5)`）。
- **硬不变量**：`GET /api/verifiers` 只有在能同时保证 `t >= 0`、`d >= 0`、`t + d == jobs.QUEUED == queued.count`（内部即 `p.queued_jobs`）时才在顶层输出 `queued_trusted_jobs = t` 与 `queued_draft_jobs = d`。投影边界再次校验 `checked_add(t, d) == Some(p.queued_jobs)`，因此手造不一致快照也不会破坏该不变量。缺分类（任一 `t`/`d` 未上报）、负数/溢出、`t+d` 与 `queued_jobs`/`jobs.QUEUED`/`queued.count` 矛盾、或与 `lanes[]` 队列合计矛盾时一律省略分类（`queue_split = None`），绝不输出假 0。数值矛盾额外标 `telemetry_partial`；仅缺少分类维度本身不标 `telemetry_partial`。
- **重叠来源不混用 max 与相加**：组件内只有所有源都上报完全相同的有效 `(t, d)` 时才去重保留该组件 `(t, d)`（此时组件 `queued` 亦等于 `t+d`）；重叠组件内各源有效 `(t, d)` 不一致时该组件 `queue_split` 置 `None` 并标 `queue_split_unsafe` 与 `telemetry_partial`（`queued` 按组件规则保守取 `max` 合并，绝不出现一份 `queued` 取 max 而 split 仍相加）。跨组全局 `queue_split` 只有在每个组件组都有有效 split、`sources_unavailable == 0`、无 `queue_split_unsafe` 且求和后满足 `t+d == queued_jobs` 时才为 `Some`，否则为 `None`。
- **顶层 `available_trusted_slots` / `available_draft_slots`**：在有效 `queue_split` 存在的前提下，由 `capacity::available_by_queue` 按去重后的 `worker_id` 在线节点行分别汇总（排除隔离、`ready == false`、探测中 `probe_pending` 节点；正式加总受 `trusted_dispatch != false` 约束；两类槽位可能共享同一物理槽，不可相加）。`available_by_queue` 在以下任一情况返回 `None` 从而**省略可用数而非输出部分和或假 0**：`sources_unavailable > 0`（部分来源失败）、`details_truncated`（明细行/字节裁剪）、`telemetry_partial`（遥测 partial/矛盾）、`capacity_partial`（PMEV 容量报告部分未知）、节点清单不完整（`pool.workers` 为空或 `len() < max(total_workers, online_workers)`）、或任一在线节点缺少非负数值 `available_trusted_slots`/`available_draft_slots`。仅 `available_by_queue` 为 `None` 而队列分类本身完整一致时（如字节裁剪但池级 `queued_*` 完整自洽），`queued_trusted_jobs`/`queued_draft_jobs` 仍正常输出并满足 `t+d == jobs.QUEUED == queued.count`（#1404“缺少节点清单时仍可读取队列明细”）。具体作业仍须满足信任、依赖和资源条件，容量统计不决定任务准入或调度。

ETag 行为保持不变：`GET /api/verifiers` 弱 ETag（`verifiers_etag`）继续剔除节点 `last_heartbeat_at`/`last_seen`/`capacity_expires_at`/`hardware_at`/`last_selfcheck`/`selfcheck_due_at`/`cooldown_until` 与 `queued.max_wait_ms`，保留 `queued.count` 和 `capacity`/`capacity_status`/`jobs`/`jobs_reported` 以及输出时的 `queued_trusted_jobs`/`queued_draft_jobs`/`available_*`（队列拆分或可用槽位变化会刷新 ETag，单纯心跳时间戳变化不刷新）；`/api/cluster/live` 的 `snapshot_etag` 规则不变。

未覆盖范围与未验证声明：本契约、夹具与 Host Rust 测试只验证 Host 侧投影与进程内 `LiveService` 端点契约。`proofmesh-web` 组件适配与 vitest 属于 `proofmesh-web#292`（独立仓库），本仓不声称 Web 测试已通过；本返工未在 PostgreSQL 16 实例上执行集成测试（`PROOFMESH_DATABASE_URL` 未配置时 `--all-targets` 中的 `pg_*` 用例按既有约定自行跳过），未部署 staging，未执行真实租约 ↔ PMEV stats ↔ Host API ↔ Web 页面四方灰度联验，不作上述任何已验证声明。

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
  **`resolved.target`** 做正向白名单匹配（`SUBSTANTIVE_WORK_TARGETS`，共 12 项）：
  `claim_node`、`claim_next_node`、`submit_proof`、`verify_draft`、`submit_skeleton`、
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
