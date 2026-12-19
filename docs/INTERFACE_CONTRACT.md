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

`jobs/claim` 的 `claim_id` 是幂等键：响应丢失后带同一 `claim_id` 重试返回已租出的同一作业，不重复占用槽位、不增加尝试次数、也不延长租约；租约已过期则不再重放。

模块清单过大时，Worker 在每次心跳的 `capabilities.inventory_batch` 中携带同一 `id`（32 位小写十六进制）和 `total`，按从 0 开始的 `index` 顺序发送。Host 暂存中间页，响应顶层的 `inventory_batch` 为已接收的批次 ID；Worker 核对后再发送下一页。最后一页提交完整清单后返回正常心跳响应。上传期间继续使用上一次完整清单。单页心跳可省略批次字段。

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

角色裁剪见 `rust/crates/pm-service/src/mcp/catalog.rs`（`PROVER_TOOLS` / `PLANNER_TOOLS` /
`RESEARCH_TOOLS` 等常量）。协议方法（非角色工具）：`initialize` `ping` `tools/list` `tools/call`。
`verifier` / `trusted_verifier` / `draft_verifier` 角色不可访问 MCP（JSON-RPC -32003）。

- **PROVER_TOOLS（29）**：get_decomposition_guide, list_global_notices, acknowledge_global_notice,
  report_presence, propose_replan, list_replan_proposals, get_model_tiers, post_note, list_notes,
  get_allowed_import_signatures, search_task_imports, search_toolkit_catalog, search_success_cases,
  check_route_barriers, search_verified_lemmas, list_failure_history, list_open_nodes,
  list_active_leases, claim_next_node, claim_node, verify_draft, submit_proof, get_verification_job,
  submit_skeleton, submit_refinement, save_checkpoint, report_failure, renew_lease, get_lease_status
- **PLANNER_TOOLS（22）**：run_red_team_audit, get_metacognition_report, reflect_route,
  review_replan_proposal, set_node_dispatch, resolve_failure_aggregate, set_node_routing,
  get_cluster_verifiers, get_dispatch_queue, update_task_policy, get_task_summary, list_tasks,
  get_task_overview, create_task, review_count_counterexample, replan_node, force_release_node,
  set_node_guidance, get_merged_proof, get_leaderboard, get_task_credits, validate_parity_promotion
- **RESEARCH_TOOLS（10）**：list_exploration, claim_next_exploration, claim_exploration,
  read_exploration_context, guide_exploration_node, renew_exploration, publish_exploration,
  check_exploration, submit_exploration_candidate, apply_exploration_candidate
- **RESEARCH_PLANNER（5）**：resume_exploration, close_exploration, delegate_exploration,
  review_exploration_candidate, resolve_exploration
- **SCOPED_TOOLS（8）** = RESEARCH_TOOLS − {claim_exploration, claim_next_exploration}
- **ADMIN_TOOLS（2）**：publish_global_notice, revoke_global_notice

启用原生验证执行器时，`submit_skeleton` 和 `submit_refinement` 会向受信 Worker 提交 L1 胶水证明，等待期间释放数据库锁。只有静态检查、Lean 编译与公理检查通过，且父节点版本和租约仍有效时，Host 才写入拆解。等待超过 20 秒会返回 `glue verification pending`，客户端可使用相同参数和提交 ID 重试，复用已入队的作业。正式提交前可用 `tools/list` 查看当前路由支持的参数。

实际可见工具由 `tools/list` 返回，受角色、任务创建策略和探索范围约束。受限研究会话还可读取 `get_decomposition_guide`，仅移交会话只列出 `list_exploration` 和 `publish_exploration`。

`tools/list` 为每个工具返回非空的 `description` 和对象类型的 `inputSchema`。仅 `get_decomposition_guide`、`get_leaderboard`、`get_cluster_verifiers` 没有参数。必填键必须在同层 `properties` 中声明，所有数组（包括嵌套数组）都要用 `items` 指明元素类型。`propose_replan.child_specs` 与 `submit_exploration_candidate.child_specs` 共用子节点结构，`keep_children` 和 `shared_child_ids` 均填写字符串节点 ID。

工具契约由 `rust/crates/pm-service/src/mcp/tool_schema.rs` 及其 `research` 子模块维护。兼容服务决定可见的探索工具，Rust 保留其有效声明并补齐缺失或无效的元数据。每个属性使用单一类型。跨字段约束见工具说明，例如 `check_route_barriers` 需要路线描述或 ID，`validate_parity_promotion` 的对象 `candidate` 和文本 `candidate_json` 二选一。服务端仍校验参数组合和 UTF-8 字节上限。修改工具时同步运行 `cargo test --manifest-path rust/Cargo.toml -p pm-service --test mcp_schema_contract`。

### 只读成功证明案例检索（`search_success_cases`）

`search_success_cases` 属于 `PROVER_TOOLS`，因此所有非验证者成员角色（Prover / Planner / Admin）均可见；Researcher 复用 Prover 权限，因此同样可用；实例凭据按既有规则只能调用 Prover 工具，因此也可调用；受限研究会话（`research_session`）与移交会话（`research_handoff`）不暴露该工具。工具只读：不写任务、租约、失败记录、笔记或工具包，也不执行任何网络请求或 Python 回退。参数：

- `query`（可选字符串，≤256 UTF-8 字节）：按字母数字切词后全部词都须命中（子串、大小写不敏感），匹配 `decl_name` / `qualified_name` / `namespace` / `file_path` / `signature_excerpt` / 技法标签 / `proof_role` / `corpus_source` / `imports`；空串表示不按关键词过滤。非字母数字组成的非空查询返回 400。
- `techniques`（可选数组，≤20 项）：每项必须是 20 个技法指纹之一，语义为“同时具备全部列出技法”；未知技法返回 400。
- `exclude_grh`（可选布尔，默认 `false`）：为 `true` 时只返回 `unconditional=true` 的案例；这些案例的 `assumes_grh`、`assumes_rh`、`assumes_eh` 必为 `false`（零泄漏）。RH/GRH 已在 Goldbach 主干完成 Lean 证明，因此默认不排除 GRH 案例；该参数只用于显式请求 GRH-free 视角。
- `proof_role`（可选）：9 类证明角色之一（`identity_regroup` / `l2_energy_bound` / `sieve_lower_bound` / `sieve_upper_bound` / `exponential_sum_cancellation` / `reflected_correlation` / `distribution_level` / `obstruction_certificate` / `helper_lemma`）。
- `target_profile`（可选）：`strong_goldbach_reflected_parity` / `blue_linnik_short_shift_minor_arc` / `harman_bilinear_sieve_improvement` 之一。给出后只保留至少命中一个画像技法（coverage > 0）的案例，并按画像分数（技法覆盖 × 无条件兼容性 × 跨题共现显著度）降序排列；其余情况按关键词名命中、技法数、案例 ID 稳定排序。
- `limit`（默认 10，允许 1–50）、`offset`（默认 0，非负 63 位整数）。`next_offset` 在还有下一页时给出下一页偏移，否则为 `null`。

响应为 JSON 对象：`available: true`、`read_only: true`、`index_source`（`builtin_fixture` 或 `env:PM_SUCCESS_CORPUS_INDEX`）、`using_builtin_fixture`、`load_warning`、`index_sha256`（索引规范 SHA-256）、`schema_version`、`generator`、`generator_version`、`corpus`（全部语料统计）、`assumptions`、`filters`（含 `query` / `techniques` / `exclude_grh` / `proof_role` / `target_profile` 回显）、`target_profile`、`total_matches`、`returned`、`next_offset`、`limit`、`offset`、`cases`、`policy`、`hint`。`cases` 每项是案例字段（`id` / `file_path`（相对路径）/ `corpus_source` / `namespace` / `decl_name` / `qualified_name` / `kind` / `line_no` / `signature_excerpt` / `imports` / `unconditional` / `assumes_grh` / `assumes_rh` / `assumes_eh` / `techniques` / `proof_role`）加上 `rank`、`score`（仅排序启发式，不是证明质量分）、`matched_techniques` 与 `matched_query_terms`。

索引来源：Host 构造 `McpConfig` 时读取环境变量 `PM_SUCCESS_CORPUS_INDEX`（由 `pm-success-miner index` 生成的规范 JSON，≤256 MiB，加载时校验 `canonical_sha256` 与 `schema_version`）；未设置或加载失败时回退到内置精选夹具索引（10 个成功文件、16 条案例，其中 13 条无条件、3 条条件；1 个 `sorry` 文件与 1 个自定义 `axiom` 文件被排除），加载失败时响应带 `load_warning`。内置夹具的 `index_source` 为 `builtin_fixture`，Env 加载为 `env:PM_SUCCESS_CORPUS_INDEX`。返回的案例只是技法迁移线索，永远不是证明权威或可导入模块；在目标题中复用前必须在 Lean 中重新验证。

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

网关从官方 status 首次观察到 accepted 且核对 verdict、提交编号与运行编号时，在写入 accepted 的同一 PostgreSQL 事务中冻结贡献输入。上传回执、kernel_verified 和他人过题均不触发。每个 desk 和 submission_id 对应唯一批次。同步进程先持久化权重再发送，不重算历史榜单。未绑定成员保留在分母，后续按 github_members 补领。主站自行确认首解、并发份额或共享奖池，未结算时延迟重试。等待结算期间保留已确认金额。posted 必须覆盖请求中的全部 UID，金额须为非负整数。no_credit 以空 awards 明确撤销。主站撤销或更正后按新旧回执差额更新个人记录。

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
