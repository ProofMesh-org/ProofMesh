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
收到 HTTP 429 后，丢弃过期轮询，至少等到 `Retry-After` 指定的时间再查最新状态。
禁止据此自动重放认领、提交或续租。

## 2. REST 接口登记

可选路由组 `projects` 的 `/api/v4/projects` 接口、合成样例与回滚步骤见[项目与研究台试点](PROJECT_WORKBENCHES.md)。

### 2.1 浏览器与客户端入口
| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/`、`/api/runtime` | 无头引擎能力发现与通用端点清单；公开大屏开启时可匿名读取 |
| GET | `/api/health` | 健康与版本、`api_mode: "headless"`、`metacognition`、工具指纹、verifier 模式。受保护的 Host 需要凭据 |
| GET | `/api/cluster/live` | 公开大屏开启时可匿名读取脱敏快照；完整数据依赖调用身份 |
| GET | `/api/leaderboard` | 跨任务贡献榜；受保护的 Host 需要凭据 |
| GET | `/api/site-notices`、`/api/models/tiers` | 公开大屏开启时可匿名访问 |
| GET | `/install.sh`、`/install.ps1`、`/client.pyz`、`/client.pyz.sha256` | 独立 Client 发布的制品；`GET /api/runtime` 的 `client_artifacts_hosted` 字段指示是否配置目录（仅配置 `PROOFMESH_RUST_CLIENT_ARTIFACTS` 时提供，未配置返回 JSON 404） |
| GET | `/client-bundle.json` | 同一制品目录中的可选 Client 发布清单。存在时返回原始 JSON。目录未配置或文件缺失时返回 JSON 404，Client 随后尝试使用 `/client.pyz.sha256` 查更新。 |
| OPTIONS | `*` | 可选 CORS 预检（`--cors-origin` / `PROOFMESH_CORS_ORIGIN` 已随 #387 退役，`pm-host` 无该配置） |
| POST | `/mcp` | MCP over HTTP，受保护的 Host 需要凭据 |
| GET | `/api/github/join` | 启用 GitHub 登录的 Rust Host 返回布尔字段 `open_registration` |
| POST | `/api/github/join` | GitHub 网页或设备登录会话加入或追加身份，返回 `member_id` 和 `roles` |
| POST | `/api/invites/redeem` | 使用邀请码兑换；开始旧令牌迁移后停用 |

> 注：前端页面（`/live`、`/status`、`/admin`、`/join`、`/join/form`、`/static/workbench/*`）已从 Engine 移出至 `proofmesh-web`，直接请求 Engine 将返回 JSON 404；成员客户端与 stdio 代理移出至 `proofmesh-client`。`GET /auth/github/account` 在 Engine 侧返回 JSON 会话状态，`POST /auth/github/account` 返回账号详情（见 2.4）。

Rust 接管 `GET /api/health` 时，身份、角色和版本由 Rust Host 返回。配置了兼容服务时，Host 使用当前凭据查询该服务的生效策略。仅当成员和主角色一致时，才透传值为 `true` 的 `planner_configures_exploration`、`allow_planner_adopt` 和 `allow_agent_approve_replan`。由 Rust 接管 MCP 时，原生会话不开放重规划审批，省略 `allow_agent_approve_replan`。查询最多使用剩余请求时间的一半，上限 1 秒。兼容服务不可用或查询超时时省略这些字段。课题归属和写入权限仍由服务端校验。

### 2.2 成员（登录后）
| 方法 | 路径 |
|---|---|
| GET | `/api/tasks`、`/api/dispatch/queue`、`/api/notices`、`/api/toolkit/search` |
| GET | `/api/patrol/candidates`、`/api/patrol/digest`（#642 第三刀：成果巡检队列与摘要；opt-in `patrol` 路由组；响应只带 `has_merged_source` 摘要，不带证明源码） |
| POST | `/api/patrol/candidates/review`、`/api/patrol/run`（#642 第三刀：planner/admin；cookie 认证写要求同源 Origin；run 单飞且要求 `Content-Type: application/json`） |
| GET/POST | `/api/me/agents` |
| POST | `/api/me/agents/attach`、`/api/me/agents/revoke`；实例心跳与断开使用 `/api/me/agents/heartbeat`、`/api/me/agents/disconnect` |

### 2.3 管理（admin）
`/api/admin/` 族（需 admin）：`overview` `settings` `tokens` `reload` `dispatch/capture` `github`
`goldbach` `goldbach/catalogue` `goldbach/report` `invites` `modules` `notices` `notices/revoke`
`verifiers/cooldown` `verifiers/health-events` `verifiers/selfcheck-legacy`。

`POST /api/admin/github/promote-verifier` 由 Rust Host 的 `admin-control` 路由组处理。
请求携带 `github_id`、`member_id` 和按面板读取顺序传入的 `expected_roles` 数组。
Host 只允许将已有的 `draft_verifier` 提升为 `trusted_verifier`，返回 `promoted_devices` 设备数。
绑定不存在返回 404，角色变化或已提升返回 409。客户端应刷新成员列表，禁止自动重试为普通角色修改。

### 2.4 GitHub 网页与设备登录

Rust `pm-host` 原生处理下列网页和账号路由，无需 Python fallback 或 `github-device` 路由组。
启用需 PostgreSQL、`PROOFMESH_RUST_GITHUB_LOGIN=1`、`PROOFMESH_GITHUB_CLIENT_ID`、
`PROOFMESH_GITHUB_CLIENT_SECRET` 和规范 HTTPS `PROOFMESH_ORIGIN`（本地回环可用 HTTP）。
缺少 origin 时仅禁用网页登录。两种 Cookie 均使用 `Path=/; Secure; HttpOnly; SameSite=Lax`。

- `GET /auth/github/start` 设置 600 秒的 `__Host-proofmesh_state`，302 到 GitHub（PKCE S256）。可传 URL 编码的站内绝对路径 `next`，默认 `/`，非法路径返回 400。
- `GET /auth/github/callback` 一次性消费与 Cookie 匹配的 state，签发 8 小时的 `__Host-proofmesh_session`，302 回到原路径。MCP 客户端的 `/oauth/authorize?...` 查询串原样保留，仍需成员确认授权。状态不符、过期或重放返回 403，上游失败返回 503。
- `GET /auth/github/session` 接受网页 Cookie 或显式 Bearer（优先），返回 `{"login":"octo","bound":true}`。未绑定时保留用户名，未登录、过期或成员资格已移除时返回 `{"login":null,"bound":false}`。
- `POST /auth/github/logout` 接受 `{}`，Cookie 请求要求 Origin 匹配，失败返回 403。成功吊销当前网页会话，清除 Cookie 并返回 `{"ok":true}`。

- `GET /auth/github/account` 与 `GET /auth/github/session` 共用会话状态。
- `POST /auth/github/account` 使用网页 Cookie 或 Bearer（`pm_web_`、`pm_setup_`）。显式 Authorization 优先，失效时不回退到 Cookie。设备令牌不能充当账号会话。

账号和管理 POST 接受最多 4096 字节的 `application/json` 对象。带 Cookie 必须提供唯一且与规范来源相同的 Origin。纯 Bearer 可以省略 Origin，提供时也必须匹配。跨源、会话过期或成员已移除返回 403。非法参数返回 400，超限返回 413，媒体类型不符返回 415。账号和设备流共用邀请限流，超限返回 429。

| 账号请求体 | 行为 |
| --- | --- |
| `{}` | 读取当前账号 |
| `{"code":"…","member_id":"Ada","roles":["prover"]}` | 未绑定账号使用邀请码加入。三个键都必需，`roles: null` 继承邀请角色。重名返回 409，无效或耗尽的邀请返回 403 |
| `{"token":"…"}` | 未绑定账号在迁移窗口内凭有效的具名非管理员旧令牌申请绑定。验证角色降为 `draft_verifier`，重复申请替换旧申请 |
| `{"revoke_device":17}` | 仅已绑定网页会话可吊销自己的设备。ID 必须是整数，设备不存在或不属于当前账号返回 404 |

成功均返回 200 和操作后的 `github_id`、`login`、`member_id`、`roles`、`pending`、`devices`、`work`、`verifier_mode`、`verifier_history`。
`pending` 是待审成员名称或 null。设备仅含 `id/name/role`，按 ID 排序。`work.solved` 和 `work.active` 各含 `total` 与最多 20 个节点。仅 setup 会话可见本人 Worker 历史。

设备流由 `github-device` 路由组提供。先 POST `/auth/github/device/start` 和 `/auth/github/device/poll`，再用一次性 setup Bearer POST `/auth/github/device/activate`。
单个 `{"name":"desk","role":"prover"}` 返回 201 和 `token/member_id/role`，批量 `{"devices":[…]}` 返回按角色索引的对象。使用新 setup 重登同名同角色设备会轮换令牌，保留设备 ID。轮换和吊销均使旧令牌失效，释放关联 Prover 工作并清除实例会话。

管理员通过 `admin-control` 组的 `POST /api/admin/github` 管理迁移。`{}` 返回 `deadline/legacy/members/requests/audit`，审计按最新优先最多 50 条。写操作返回相同结构。
`{"action":"start_migration"}` 要求已批准的 GitHub 网页管理员并设置一次性的 30 天窗口。
`approve`、`reject` 需传 `github_id` 与当前 `request_id`，过期申请编号返回 404，批准时复核凭据和角色。
`roles` 需传 `github_id` 和 `roles`，`remove` 需传 `github_id`。两者均禁用该成员的旧凭据并撤销设备和实例会话，移除时同时删除 GitHub 会话。

### 2.5 实例 / Worker HTTP
- Worker/Verifier：`POST /api/verifiers/*`；`GET /api/verifiers/admission`；`POST /api/verifiers/heartbeat`、
  `jobs/claim`、`builds/claim`、`certificates/claim`。
- 验证作业：`POST /api/verification-jobs`；`GET /api/verification-jobs/<job_id>`。
- 模块：`GET /api/modules/<id>`。
- 凭据边界：instance credential 仅限其 Prover session；named Prover member token 必需；
  verifier role 可访问 Worker 端点及健康、节点池、公开快照等明确允许的查询；越权一律 403。

模块清单过大时，Worker 在每次心跳的 `capabilities.inventory_batch` 中携带同一 `id`（32 位小写十六进制）和 `total`，按从 0 开始的 `index` 顺序发送。Host 暂存中间页，响应顶层的 `inventory_batch` 为已接收的批次 ID；Worker 核对后再发送下一页。最后一页提交完整清单后返回正常心跳响应。上传期间继续使用上一次完整清单。单页心跳可省略批次字段。

心跳的 `capabilities` 必须是 JSON 对象，序列化后不超过 8 MiB（与 Worker 单次心跳的载荷预算一致）；超过返回 400。Host 只持久化自己认识的顶层 capability 字段，未知字段会被丢弃，已知字符串、嵌套对象与模块名均受独立上限约束。

#### 验证作业的丢包重试（迁移 0017）

- 每次新的 `jobs/claim` 生成一个非空 `claim_id`。未收到响应时，保留该 ID、Worker 身份、准入、实例、过滤和租约参数。只要原租约仍有效，同一 Worker 从任一已升级的 Host 重发都能取回相同作业和 epoch，即使当前槽位已满。返回的 `lease_ttl` 为剩余时间。空领单不占用该 ID。省略 ID 的旧客户端没有领单重放保证。
- 完成原租约时，向 `jobs/<id>/complete` 重发相同 Worker、epoch、结果和制品摘要。若首次事务已提交，精确重试返回相同的 `{"ok":true}`，不再释放槽位、累加统计或追加投票。任务重新排队或仍在等待其他副本时也能确认，直到新的 epoch 签发。相同的客户端 `completion_digest` 不能替代对报告的核对。
- 过期的未完成租约、过时的 epoch、已用领单 ID 对应的不同请求或已确认的不同报告返回 409。仍需通过身份、授权和输入校验。收到 409 后停止重发该操作。回执与尝试记录同寿命，不为旧记录猜测缺失的指纹。证书及模块构建沿用原协议。
- PostgreSQL Host 在心跳应答中声明 `verification_replay: true`。Python Worker 仅在收到明确支持后启用快速重试，下一次心跳应答缺少该字段时恢复兼容策略。单页常规心跳、验证领单、续租和完成使用带抖动的退避。库存分页、初始化自检和准入沿用原超时。HTTP 4xx、停止或能力撤回都会结束当前重试。
- 每个操作的快速重试预算为 4.5 秒，含第一次请求的网络耗时，最多发送 9 次。每次网络超时参数不超过 1.5 秒，首次领单额外保留调用者要求的长轮询等待。重试保留原 ID，轮询等待改为 0。预算限制下一次尝试的启动和超时参数，不能保证底层 DNS、分段读取或整次故障恢复的墙钟上限。
- 先运行新版 `pm-host --migrate`，再滚动更新所有 Host，最后升级 Worker。混合版本期间，同一请求可能命中不支持重放的旧实例。回退时先撤下新 Worker 的流量或回退 Worker，再退 Host，保留迁移和数据。

### 2.6 动态子路由（regex 全匹配）
- `GET /api/verification-jobs/(vj_[0-9a-f]{32})`
- `/api/admin/goldbach/<GAP>`、`/api/admin/goldbach/catalogue/<GAP>`
- `/api/admin/(invites|tokens)/<id>/revoke`、`/api/admin/tokens/<id>/trust`
- `/api/(admin/)?explorations/<n>/candidates/<n>/adopt`
- `/api/tasks/<task>/nodes/<node>/(replan|guidance|release|routing|review-count-counterexample)`
- `/api/tasks/<task>/policy`、`/proposals`、`/(replan-)?proposals/<id>/review`、`/notes`、`/certificate/retry`
- Worker：`/api/verifiers/certificates/<id>/(heartbeat|complete)`、`/api/verifiers/jobs/<id>/(heartbeat|complete)`、
  `/api/verifiers/builds/<32hex>/(heartbeat|complete)`

Rust 接管 `POST /api/tasks/<task>/policy` 时，任一探索字段（`exploration_enabled`、`exploration_active_limit`、`exploration_draft_limit`）有非 null 值就将整个请求转交兼容服务。未配置兼容服务时返回 HTTP 501 和 `exploration_policy_unsupported`，同一请求中的优先级、派题等字段也不会写入。

## 3. MCP 工具登记

角色裁剪与正交目录见 `rust/crates/pm-service/src/mcp/catalog.rs`（`CANONICAL_PROVER_TOOLS` /
`CANONICAL_PLANNER_TOOLS` 及一周期兼容别名表 `PROVER_TOOLS` / `PLANNER_TOOLS` / `ADMIN_TOOLS`）。
协议方法（非角色工具）：`initialize` `ping` `tools/list` `tools/call`。
`verifier` / `trusted_verifier` / `draft_verifier` 角色不可访问 MCP（JSON-RPC -32003）。

### 3.1 规范正交工具（`tools/list` 共 15 个，#876 / #975）

Prover / Researcher / Instance 可见 **13** 个，Planner / Admin 可见全部 **15** 个。共享工具在
`tools/list` 中按角色裁剪枚举并在 `tools/call` 中强制与原分拆工具等价的严格 RBAC（越权一律返回
JSON-RPC `-32003`，绝不放宽权限）。

- **Prover 核心（8，Prover+）**：
  - `claim_node`：传 `node_id` 认领指定节点；省略 `node_id` 自动认领下一可派发节点（原 `claim_next_node`）。
  - `manage_lease`：`action` 为 `renew` / `status` / `list`（对应 `renew_lease` / `get_lease_status` / `list_active_leases`）。
  - `submit_proof`：`mode` 为 `final`（默认，兼容旧调用）或 `draft`（原 `verify_draft`；`draft` 禁止传 token 计数）。
  - `get_verification_job`：轮询异步验证作业状态与结果。
  - `decompose_node`：`mode` 为 `skeleton` / `refinement`（对应 `submit_skeleton` / `submit_refinement`，仍受 `native_decomposition` 门控）。
  - `save_checkpoint`：保存纯文本或结构化断点并可选释放租约。
  - `report_failure`：上报结构化负缓存失败证据并默认释放租约。
  - `search_knowledge`：`scope` 为 `signatures` / `imports` / `toolkit` / `lemmas`（对应 `get_allowed_import_signatures` / `search_task_imports` / `search_toolkit_catalog` / `search_verified_lemmas`）。
- **共享读写与协作（5，Prover+，按视图/动作强制 RBAC）**：
  - `list_work`：`view` 为 `open_nodes`（Prover+，原 `list_open_nodes`）、`tasks`（仅 Planner+，原 `list_tasks`）、`dispatch_queue`（仅 Planner+，原 `get_dispatch_queue`，支持 `required_tags` 全匹配筛选）。
  - `inspect_task`：`view` 为 `failures`（Prover+，原 `list_failure_history`）、`summary` / `overview` / `merged`（仅 Planner+，对应 `get_task_summary` / `get_task_overview` / `get_merged_proof`）。
  - `task_notes`：`action` 为 `list` / `post`（对应 `list_notes` / `post_note`；`kind="planner_broadcast"` 仍需 Planner+）。
  - `notices`：`action` 为 `list` / `ack`（对应 `list_global_notices` / `acknowledge_global_notice`）。
  - `replan_node`：`action` 为 `propose` / `list`（Prover+，对应 `propose_replan` / `list_replan_proposals`）或 `execute`（仅 Planner+；省略 `action` 默认按 `execute` 分发以兼容旧 Planner 调用，Prover/Instance 省略 `action` 或传 `execute` 一律返回 `-32003`）。
- **Planner 控制（2，仅 Planner / Admin）**：
  - `manage_task`：`action` 为 `create` / `update_policy`（对应 `create_task` / `update_task_policy`）。
  - `update_node`：`action` 为 `guidance` / `routing` / `dispatch` / `force_release`（对应 `set_node_guidance` / `set_node_routing` / `set_node_dispatch` / `force_release_node`）。

### 3.2 一周期旧工具名兼容别名（仅 `tools/call`）

为保证现有 Prover/Planner 客户端、`ProofMesh-client`、`scripts/e2e_participant.py` 与
`check-summary-compat` 零破坏过渡，`tools/call` 仍保留原 47 个原生工具名的兼容路由并执行同等
RBAC（调用纯旧别名时记录 `tracing::debug!` 提示，但不改变 JSON-RPC 响应格式）；它们不再出现在
`tools/list` 中。已退役工具（如 `list_exploration`、`reflect_route`、`run_red_team_audit`）继续
返回 JSON-RPC `-32602`。

- **旧 PROVER_TOOLS 别名（27，含 5 个与规范同名的直通入口 + 22 个纯旧别名）**：get_decomposition_guide, list_global_notices, acknowledge_global_notice,
  report_presence, propose_replan, list_replan_proposals, get_model_tiers, post_note, list_notes,
  get_allowed_import_signatures, search_task_imports, search_toolkit_catalog,
  search_verified_lemmas, list_failure_history, list_open_nodes,
  list_active_leases, claim_next_node, claim_node, verify_draft, submit_proof, get_verification_job,
  submit_skeleton, submit_refinement, save_checkpoint, report_failure, renew_lease, get_lease_status
- **旧 PLANNER_TOOLS 别名（18，含 `replan_node` 同名入口 + 17 个纯旧别名）**：review_replan_proposal, set_node_dispatch, resolve_failure_aggregate,
  set_node_routing, get_cluster_verifiers, get_dispatch_queue, update_task_policy, get_task_summary,
  list_tasks, get_task_overview, create_task, review_count_counterexample, replan_node,
  force_release_node, set_node_guidance, get_merged_proof, get_leaderboard, get_task_credits
- **旧 ADMIN_TOOLS 别名（2 个纯旧别名）**：publish_global_notice, revoke_global_notice

#### 3.2.1 纯旧别名退役登记表（共 41 项，代码真源见 `catalog::LEGACY_TOOL_ALIASES`）

所有 41 项纯旧别名均计划在调用方完成迁移后于 **`v4.1`** 统一移除，移除前须确认所有已登记调用方不再依赖旧名；回归测试 `mcp_alias_and_error_boundary` 持续校验别名与规范动作同权、同拒绝、同幂等、不扩权：

| 类别与数量 | 旧别名 | 规范动作 / 替代入口 | 最低角色 | 已知调用方 | 计划退役版本 |
| --- | --- | --- | --- | --- | --- |
| Prover 映射（19） | `claim_next_node` | `claim_node`（省略 `node_id`） | `prover` | `proofmesh-client`, `e2e_participant.py`, 旧 Prover Agent | `v4.1` |
| Prover 映射 | `renew_lease` / `get_lease_status` / `list_active_leases` | `manage_lease(action="renew" \| "status" \| "list")` | `prover` | `proofmesh-client`, 旧 Prover/Planner 脚本 | `v4.1` |
| Prover 映射 | `verify_draft` | `submit_proof(mode="draft")` | `prover` | `proofmesh-client`, 旧 Prover Agent | `v4.1` |
| Prover 映射 | `submit_skeleton` / `submit_refinement` | `decompose_node(mode="skeleton" \| "refinement")` | `prover` | 旧 Prover/Planner Agent | `v4.1` |
| Prover 映射 | `get_allowed_import_signatures` / `search_task_imports` / `search_toolkit_catalog` / `search_verified_lemmas` | `search_knowledge(scope="signatures" \| "imports" \| "toolkit" \| "lemmas")` | `prover` | 旧 Prover/Planner Agent, `mcp_planner_pg` | `v4.1` |
| Prover 映射 | `list_open_nodes` | `list_work(view="open_nodes")` | `prover` | `proofmesh-client`, 旧 Prover Agent | `v4.1` |
| Prover 映射 | `list_failure_history` | `inspect_task(view="failures")` | `prover` | 旧 Prover/Planner Agent | `v4.1` |
| Prover 映射 | `list_notes` / `post_note` | `task_notes(action="list" \| "post")` | `prover` | 旧 Prover/Planner Agent | `v4.1` |
| Prover 映射 | `list_global_notices` / `acknowledge_global_notice` | `notices(action="list" \| "ack")` | `prover` | `proofmesh-client`, 旧 Prover Agent | `v4.1` |
| Prover 映射 | `propose_replan` / `list_replan_proposals` | `replan_node(action="propose" \| "list")` | `prover` | 旧 Prover/Planner Agent | `v4.1` |
| Prover 独立（3） | `get_decomposition_guide` / `report_presence` / `get_model_tiers` | `initialize.instructions` / `claim_node(model_id, harness)` / `GET /api/models/tiers` | `prover` | `proofmesh-client`, 旧 Prover 提示词与脚本 | `v4.1` |
| Planner 映射（11） | `list_tasks` / `get_dispatch_queue` | `list_work(view="tasks" \| "dispatch_queue")` | `planner` | 旧 Planner Agent | `v4.1` |
| Planner 映射 | `get_task_summary` / `get_task_overview` / `get_merged_proof` | `inspect_task(view="summary" \| "overview" \| "merged")` | `planner` | `check-summary-compat`, 旧 Planner Agent | `v4.1` |
| Planner 映射 | `create_task` / `update_task_policy` | `manage_task(action="create" \| "update_policy")` | `planner` | 旧 Planner Agent | `v4.1` |
| Planner 映射 | `set_node_guidance` / `set_node_routing` / `set_node_dispatch` / `force_release_node` | `update_node(action="guidance" \| "routing" \| "dispatch" \| "force_release")` | `planner` | 旧 Planner Agent | `v4.1` |
| Planner 独立（6） | `review_replan_proposal`, `resolve_failure_aggregate`, `get_cluster_verifiers`, `review_count_counterexample`, `get_leaderboard`, `get_task_credits` | 对应 Web 控制台 / HTTP 端点 | `planner` | 旧 Planner 运维脚本 | `v4.1` |
| Admin 独立（2） | `publish_global_notice` / `revoke_global_notice` | `POST /api/admin/notices` / `POST /api/admin/notices/revoke` | `admin` | 旧 Admin 运维脚本 | `v4.1` |

#### 3.2.2 HTTP 与 MCP 共享强类型执行链（交付与验证作业）

对同时存在 HTTP 与 MCP 入口的**证明交付/验证作业**用例，两协议仅负责身份提取与线格式编解码，统一调用 `pm-service::mcp` 的强类型服务（不因对称性为单入口用例新增接口）：

- **交付入队**：HTTP `POST /api/verification-jobs` 与 MCP `tools/call submit_proof`（含 `mode="draft"` 与旧别名 `verify_draft`）均解码为强类型 `ProofDeliveryCommand`，共同执行 `McpService::deliver_proof`，共享输入校验、摘要计算、同 `(lease_epoch, submission_id)` 重放幂等与异体冲突判定（HTTP 409 / MCP `isError=true`）。
- **作业回读**：HTTP `GET /api/verification-jobs/{job_id}` 与 MCP `tools/call get_verification_job` 共同执行 `McpService::read_verification_job`，共享所有权与角色隐私隔离（跨成员拒绝：HTTP 403 / MCP `-32003`；不存在统一返回 `"verification job not found"`）。

启用原生验证执行器时，`decompose_node`（及旧别名 `submit_skeleton` / `submit_refinement`）会向受信 Worker 提交 L1 胶水证明。入队事务提交后，监听队列的进程会收到 `verification_queued:<job_id>` 通知。Host 在等待期间释放数据库锁，只有静态检查、Lean 编译与公理检查通过，且父节点版本和租约仍有效时才写入拆解。

为便于断线恢复，首次提交就应同时传入 `lease_epoch` 与 `submission_id`，并保存完整请求。`decompose_node(mode="skeleton")`（`submit_skeleton`）必须提供这两个字段。若 20 秒后作业仍在排队或执行，Host 返回 `glue verification pending` 和内部作业编号。客户端应等待片刻，用原身份、原租约轮次、原提交 ID 和相同参数再次调用原工具。这个调用可能完成拆解。内部编号仅供诊断，不能传给公开证明作业查询接口。

同一提交复用已有执行及尝试次数，只有从未被领取就已过期的作业可以重新入队。成功回执可在租约释放后重放，并返回原子节点标识。同一提交 ID 搭配不同内容会返回冲突。若租约已失效且没有成功回执，请先查阅 `manage_lease(action="status")`（或旧别名 `get_lease_status`）。

实际可见工具由 `tools/list` 返回，受角色约束（Prover/Researcher/Instance 为 13 个，Planner/Admin 为 15 个）。`tools/list` 为每个工具返回非空的 `description` 和对象类型的 `inputSchema`，且 15 个正交工具均有明确参数声明。必填键必须在同层 `properties` 中声明，所有数组（包括嵌套数组）都要用 `items` 指明元素类型。

工具契约由 `rust/crates/pm-service/src/mcp/tool_schema.rs` 维护，正交分发路由由 `rust/crates/pm-service/src/mcp/orthogonal.rs` 维护。每个属性使用单一类型。跨字段约束见工具说明。服务端仍校验参数组合和 UTF-8 字节上限。修改工具时同步运行 `cargo test --manifest-path rust/Cargo.toml -p pm-service --test mcp_schema_contract`。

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
- `claim_node` / `claim_next_node` 在空 checkpoint 时附 `checkpoint_note`，表示没有可复用的 Lean 前缀；
  调用方应从命题/指引重推或向前任 Prover 索要导出。该字段与 `save_checkpoint` 的 `checkpoint_warning` 对齐。
- 原生 `save_checkpoint` 的空白输入会保留已有代码，并返回 `checkpoint_warning`；兼容服务收到仅含备注的结构化保存时，同样提示新检查点没有可复用的代码。
- `list_failure_history` 按 `task_id` 读取保留的失败记录，可用 `node_id`、`version`、`failure_class`、
  `strategy_fingerprint` 精确筛选。`entries` 按记录 ID 降序排列，包含旧版本与已剪枝节点，不按策略去重。
  `report_failure` 与 `list_failure_history` 对指纹使用相同规则。原始值最多 96 个 Unicode 标量，
  拒绝 NUL 及非字符串值（`null` 视为省略），去掉控制字符（保留换行、制表符）及不可见方向与零宽标记后
  按原大小写和空格精确匹配。省略指纹时上报存空串，查询不筛选。显式空串或清理后为空只匹配空串。
  `limit` 默认为 20，范围为 1–50。`next_before_id` 非空时，以它作为下一页的 `before_id`，仅返回 ID 更小的记录。
  `version` 与 `before_id` 须为正的 64 位有符号整数。各页独立读取，期间可能发生写入和淘汰。
  兼容字段 `failures` 仍按节点和类别汇总当前版本开放节点的失败，只受 `node_id` 和 `failure_class` 筛选，
  `next_cursor` 固定为 `null`。历史明细只供参考，不参与当前版本计数。
- `list_open_nodes`、`claim_node`、`claim_next_node` 与 `list_failure_history` 的交接记录，
  以及 `get_task_overview` 的 `failure_history` 与节点 `negative_cache`，在文本引用 `vj_*` 作业时返回
  `verification_job_refs`；其中 `caller_readable` 表示当前会话调用 `get_verification_job` 是否能通过
  既有调用者隔离校验。该字段只作提示，不授予额外访问权限；引用不存在或属于其他调用者时为 `false`。
  每条记录最多核验 32 个不同引用，每次响应最多 128 个。超过配额、明细未加载或查询不可用时，
  以 `verification_job_refs_truncated=true` 标记。未核验的引用不会标为 `false`。
  兼容服务仅为不超过 4 MiB 的未压缩 JSON 成功回包补充提示，超出范围的回包原样转发。
- `pending`：待与议题作者对齐所指（候选：摘要 `pending_proposals` 计数 / 重规划提案 pending 态 /
  配置重载 `reload_status:"pending"` / 验证作业排队态）。本契约暂不固定，避免误绑。

## 6. 错误映射

| 状态 | 触发 |
|---|---|
| 401 | bearer 缺失；研究委派过期或撤销 |
| 403 | 非同源 / origin 拒绝 / 角色越权（instance·verifier·admin·prover-token）/ GitHub cookie 无效 |
| 404 | 登录禁用；未找到 |
| 429 | 登录尝试过多，或 Host 开启查询限流后超额。查询限流返回整数秒 `Retry-After` 和 JSON 字段 `error`、`retry_after_seconds` |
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

### 8.2 成员端点（历史抓包，令牌已脱敏）

下面的兑换响应采自尚未开始旧令牌迁移的兼容 Host。开始迁移后，启用 GitHub 登录的成员通过团队邀请链接登录，在 `/account` 加入团队，再用发行版 Client 完成设备授权。详见[邀请与令牌运维说明](OPERATIONS_AND_DEPLOYMENT.md#两档自由组合邀请与令牌治理)。

- `POST /api/admin/invites` body `{"role":"prover"}` → `{"invite_id":"inv_<hex>","code":"pmi_<secret>","code_hint":"pmi_<prefix>…","role":"prover","roles":["prover"],"max_uses":1,"uses_count":0,"expires_at":<ts>,"created_by":null,"revoked_at":null,"note":""}`（完整 code 仅创建响应给出一次）
- `POST /api/github/join` 使用 JSON 字段 `member_id`、非空 `roles` 和可选 `code`。开放注册时，首次申请 Prover、Researcher 或个人 Verifier 中任一普通身份，即使不传邀请码，也会同时获得 `prover` 和 `draft_verifier`。Researcher 复用 Prover 权限。新增 `planner` 需要有效高级码，关闭开放注册时新增身份均需相应邀请。已有成员不自动补回之前被撤销的身份。重复申请已有身份不扣次数。禁止改变现有成员 ID 或申请可信验证及管理员权限。旧账号待审和重名返回 409，授权不足返回 403。
- `POST /api/invites/redeem` body `{"code":"pmi_<secret>","member_id":"<member>"}` → `{"ok":true,"token":"pm_<secret>","token_id":"tok_<hex>","token_hint":"pm_<prefix>…","member_id":"<member>","role":"prover","roles":["prover"],"invite_id":"inv_<hex>","trusted_verifier":…}`
- `GET /api/me/agents`（member bearer）→ `{"desired_count":1,"max_instances":32,"lease_limit":4,"active_leases":0,"agents":[{"slot":1,"agent_id":"<member>:prover-1-<hex>","enabled":true,"status":"offline","node_id":null,"last_seen_at":null}]}`
- `GET /api/tasks`（member bearer）→ `[]`

### 8.3 脱敏 CI 样例（供三仓 CI）
- 公开大屏启用时，匿名请求使用 `/api/cluster/live?public=1`。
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

Rust CI 还通过 `pm-tools` 的 `check-summary-compat` 启动本分支的 `pm-host`、固定版本的 Python 兼容 Host 和临时 PostgreSQL schema。该工具仅将 Python 兼容 Host 作为被测 HTTP fallback，不依赖 Python 驱动测试流程。它通过 `POST /mcp` 暂停一个开放节点，检查 `get_task_summary` 的开放数从 1 变为 0、暂停数从 0 变为 1，按节点 ID 查询仍返回 `OPEN`。

在仓库根目录运行以下命令复现。`PROOFMESH_DATABASE_URL` 指向可创建临时 schema 的 PG16 测试库。历史 Host 需要安装 `psycopg` 的 Python 3.11+ 环境，可通过 `PROOFMESH_TEST_PYTHON` 选择解释器。工具只向回环地址发送合成任务，并在正常结束和检查失败时清理子进程和临时 schema。

```sh
compat_checkout=$(mktemp -d)
git archive 5f9530f3eb5fd0ba2c94d26f1b7f4baf23afc8b8 proofmesh | tar -x -C "$compat_checkout"
cargo build --locked --manifest-path rust/Cargo.toml -p pm-host
cargo run --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-summary-compat -- \
  rust/target/debug/pm-host "$compat_checkout"
```

退出码 0 时输出 `PASS get_task_summary via pm-host and Python fallback`。工具对两个端点分别检查同一任务的计数和节点详情；缺字段、错误的开放或暂停数、HTTP 或 MCP 错误均使检查返回非零。

在 PG16 上以 `be73108` 的原驱动和此 Rust 驱动分别运行同一个 `5f9530f3` 测试 Host，两者均返回 0，且最后一行相同。对该历史源码的临时副本，将 `service.py` 中摘要返回值的 `paused_count=paused_node_count(totals)` 改名为 `changed_paused_count=paused_node_count(totals)`，两个驱动均返回 1。原驱动报告 `KeyError: 'paused_count'`，Rust 驱动报告 `Python fallback before dispatch pause: /paused_count: expected 0, got missing`。

## Goldbach 贡献分与到账记录（#507）

内部榜单的 `total_score` 仅计有效证明与拆分贡献，`effort_score` 为兼容保留为 0。时长和自报 token 仍作统计。分配时先归并同一成员的实例，以百万分之一贡献分为单位，非零贡献至少 1 单位。全簇权重包含离线贡献和未绑定成员，按 GitHub UID 逐人向上取整。

`GET /api/me/agents?activity=1` 在已有活动响应上增加可选 `goldbach_points`。仅当前成员经核验的 GitHub UID 可以看到对应回执。整数 `solve` 与 `heartbeat` 分别累计本站同步的过题分和保底分。可选 `last` 给出最近一次分配变动的 gap 和 points，`report` 给出最近报备的 desk、gap、next_bonus_at 或 error。到账数据来自同步回执，最终以主站个人榜为准。

网关从官方 status 首次观察到 accepted 且核对 verdict、提交编号与运行编号时，在写入 accepted 的同一 PostgreSQL 事务中冻结贡献输入。上传回执、kernel_verified 和他人过题均不触发。每个 desk 和 submission_id 对应唯一批次。同步进程先持久化权重再发送，不重算历史榜单。未绑定成员保留在分母，后续按 github_members 补领。主站自行确认首解、并发份额或共享奖池，未结算时延迟重试。等待结算期间保留已确认金额。posted 必须覆盖请求中的全部 UID，金额须为非负整数。no_credit 以空 awards 明确撤销。reversed 对本地已入账的该批次逐笔追加 reversal 事件使净额归零并保留上次结算金额作为历史；冲销只匹配该批次精确的 desk、submission_id 与成员结算键（含更正代次），不会命中 subject 恰好相同的其他 desk 手工确认批次。首次发送时固化 UID 到成员 ID 的映射，之后成员解绑或改名仍按该映射归属与冲销；之后如收到更正后的 posted，按新旧回执净差额重新结算该批次。

主站仅通过 HTTPS 接收两个服务端 POST。签名头为 X-PM-Time（Unix 秒）和 X-PM-Signature（对 POST、路径、时间和原始 JSON 正文以换行分隔的内容计算 HMAC-SHA256，十六进制）。普通成员不持有服务凭据。

- `/api/internal/proofmesh/heartbeat` 首次登记上传 start 数组，每项含 uid、handle、desk、gap，切换时携带旧 lease_id。稳定期仅上传 renew 租约编号数组。单批至多 100 人，响应仅含确认、变动及失效编号。
- `/api/internal/proofmesh/distributions` 上传 desk、gap、submission_id、run_id、version、total 和 members。members 为 UID、登录名、权重三元组列表。服务端返回 pending、no_credit 或 posted 和按 UID 归集的 awards。主站从权威记录获得分值，拒绝客户端指定金额。

## MCP OAuth 2.1

当 `mcp` Rust 路由组启用时，Engine 提供 RFC 9728 资源元数据（两个
`/.well-known/oauth-protected-resource` 路径）、RFC 8414 授权服务器元数据、
RFC 7591 动态客户端注册、强制 S256 PKCE 的 `/oauth/authorize` 与
`/oauth/token`，以及 RFC 7009 `/oauth/revoke`。`POST /mcp` 的未授权响应包含
`WWW-Authenticate` 资源元数据发现头，适配 ChatGPT Dot 与 Claude Web。

OAuth 授权关联现有 `__Host-proofmesh_session` 对应的成员身份。确认页允许成员
选择当前角色的降权子集，授权记录独立于 Agent 实例，因此一个客户端可并发多个
Agent。访问令牌校验时与成员当前角色求交集，成员角色变化会即时收紧权限。旧的
`PROOFMESH_TOKEN`、成员令牌和设备流路径保持原有鉴权入口。

OAuth 相关表由追加迁移 0011 `mcp-oauth` 引入，迁移只允许追加，不能修改历史版本。

部署时设置对外 HTTPS 地址 `PROOFMESH_ORIGIN`，启用 `PROOFMESH_RUST_GITHUB_LOGIN`
和 `mcp` 路由组，并确保已有 GitHub Web 登录入口可用。未登录时跳转到
`/auth/github/start`，通过 `next` 保留授权请求。确认表单的 CSRF 签名绑定
当前会话、成员和授权参数，10 分钟有效。公开客户端使用 `none`，回调地址须为
HTTPS 或回环 HTTP，换码时须匹配注册的回调和授权时提供的 `resource`。

授权码有效期为 5 分钟，访问令牌为 1 小时，刷新令牌为 30 天。数据库只保存
授权码和令牌的 SHA-256 摘要。刷新后重用旧刷新令牌或向 `POST /oauth/revoke`
提交任一令牌会撤销该授权族。成员可使用 Web 会话通过 `GET /api/me/oauth-tokens`
查看记录，使用 `DELETE /api/me/oauth-tokens/{id}` 撤销对应授权族。
