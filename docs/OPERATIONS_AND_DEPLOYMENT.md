# 集群运维、安全边界与团队部署

本文汇总 Rust Host（`pm-host`）的查询限流、GitHub 登录与管理员控制、同域 Caddy 部署、外部独立 Verifier 对接与排障、预发健康检查、独立 Goldbach 适配器边界以及紧急关站与停服切换。日常证明与调度工作流见[协作工作流与分层派发](WORKFLOW_AND_DISPATCH.md)，角色上手见[五分钟角色指南](ROLE_GUIDES.md)，完整路由能力与环境变量定义见[Host 配置参考](HOST_CONFIG_REFERENCE.md)与 [Host 环境样例](../deploy/pm-host.env.example)。

## 查询流量与限流

Rust Host 默认使用 `PROOFMESH_TRAFFIC_MODE=observe`。先在 staging 观察一个覆盖峰值和空闲的周期，再按正常成员的流量和突发需求调整[环境变量](../deploy/pm-host.env.example)。配置随 Host 启动读取。`enforce` 会对超额查询返回 HTTP 429，`off` 关闭计量和限流。切回 `observe` 可恢复放行并继续观察。

管理员通过 `GET /metrics` 查看 `proofmesh_query_{requests,body_bytes,over_limit,rejected}_total`。按 `kind`、`member` 和 `route` 分组，依次记录查询次数、放行正文大小、超额次数、实际拒绝次数。观察模式下，模拟被拒的请求照常返回并统计正文，模拟余额只扣除本应放行的请求。用 `sum by (route) (rate(proofmesh_query_body_bytes_total[5m]))` 查看近五分钟各接口的平均字节率，确认正常查询、续租和提交都不受影响后再开启拦截。

计量范围是查询在 Host 发给代理时的响应正文，统计 HTTP 200 和 304。HEAD 和 304 只消耗查询单位；即使之前的响应造成字节桶欠费或超出每日字节预算，仍可在查询次数额度内访问。反向代理还可压缩正文，核对公网费用时应同时看云厂商的公网出站统计。

- 每个成员的所有实例共用一个查询次数桶和一个字节桶。匿名大屏共用公开桶，无成员标识的已认证身份另计。最多单列 4096 个身份，后续新成员共用溢出桶。
- 每秒默认增加 4 个查询单位。任务详情和 `inspect_task(view="overview")` 每次扣 8 个，集群大屏、排行榜和 `GET /api/verifiers` 扣 4 个，任务列表、调度队列、`list_work(view="tasks")` 和 `list_work(view="dispatch_queue")` 扣 2 个，`inspect_task(view="summary")` 扣 1 个。支持增量摘要的 Planner 优先传 `since_change`。
- 成员字节桶每秒补充 256 KiB，所有查询共用的全局桶每秒补充 4 MiB。各桶默认可累积 8 秒额度。单次响应超过容量时，满桶允许通过一次，之后补足所欠额度再放行。
- 可选的每日查询预算以 UTC 零点为界，默认关闭。预算和指标只在单个 Host 进程内累计，重启清零。认领、续租、验证、提交、心跳和结果回传均不进入上述桶。

### 核对数据库等待与已取消的看板读取

在隔离 PG16 中运行 `cargo test --locked --manifest-path rust/Cargo.toml -p pm-data --lib cancelled_begin_does_not_leave`（设置 `PROOFMESH_DATABASE_URL` 与 `PROOFMESH_REQUIRE_PG_TEST=1`）。测试只配置一个池连接，确认读请求到达 PostgreSQL 后取消，再在原后端进程执行写操作并核对后续读取仍为只读的可重复读事务。

如果上报偶发 500，按 PostgreSQL 后端 PID 对齐 `there is already a transaction in progress`、`cannot execute SELECT FOR UPDATE in a read-only transaction` 与请求时刻；应用切换时排空旧进程及连接池，让新进程建立干净连接。短期采样可在 `RUST_LOG` 中追加 `sqlx::pool::acquire=debug`，配合 `pg_stat_activity`（`wait_event_type='Lock'`）与 `pg_stat_statements` 核查，采样后移除。

## GitHub 登录、个人令牌与管理员控制

Rust Host 原生提供 GitHub Web 与设备登录（[接口契约](INTERFACE_CONTRACT.md#24-github-网页登录3-级角色与-pmt_-patcutover-1e--1016)）。在环境中设置 `PROOFMESH_RUST_GITHUB_LOGIN=1`、`PROOFMESH_ORIGIN`、`PROOFMESH_GITHUB_CLIENT_ID` 与 `PROOFMESH_GITHUB_CLIENT_SECRET`（回调 URL 设为 `<PROOFMESH_ORIGIN>/auth/github/callback`；仅读取 GitHub 数字 ID 和用户名，不请求仓库读写权限）。各配置变量定义见[Host 配置参考](HOST_CONFIG_REFERENCE.md)。

- Host 使用一次性 `state` 和 PKCE 完成授权，读取用户资料后即丢弃 GitHub access token，通过 `Secure; HttpOnly; SameSite=Lax` 的 `__Host-` 会话 Cookie 保存 8 小时网页会话，数据库仅保存摘要。通过 Cookie 发起的写请求须匹配 `PROOFMESH_ORIGIN`。
- 已登录成员可通过 `/auth/github/account` 与 `/api/me/tokens*` 管理个人 `pmt_` PAT（设备登录使用 `/auth/github/device/{start,poll}`，详见[成员接入与 v4 升级](MEMBER_ONBOARDING.md)）。静态凭据部署可通过 `PROOFMESH_RUST_MEMBER_TOKENS`（或兼容兜底 `PROOFMESH_TOKENS_FILE`，权限 `0600`）配置静态成员名册。
- 管理员管理面由 `admin-control` 路由组提供（须显式加入 `PROOFMESH_CAPABILITIES`，永不随 `core` 开启）：
  - **成员、令牌与归属治理**：`POST /api/admin/github`、`GET /api/admin/tokens`、`POST /api/admin/tokens/{token_id}/revoke`、`POST /api/admin/tokens/{token_id}/trust`，以及已验收节点归属审计与纠偏 `GET /api/admin/nodes/{node_id}`、`POST /api/admin/nodes/{node_id}/contributor`。
  - **只读总览与在线设置**：`GET /api/admin/overview`、`GET /api/admin/settings`、`POST /api/admin/settings`。当前在线设置仅开放 `planner_can_create_tasks`（布尔值，启动默认值来自 `PROOFMESH_RUST_PLANNER_CAN_CREATE_TASKS=true`；写入需带乐观锁版本 `expected`，传 `null` 恢复启动值，冲突返回 HTTP `409`）。其余 Host 配置均为启动时只读解析，变更需重启 `pm-host`。
  - **匿名大屏与公开只读**：`PROOFMESH_RUST_PUBLIC_DASHBOARD`（默认 `true`）控制是否开放匿名实时大屏，`PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS`（默认 `2`）控制匿名快照缓存秒数。

### 全站公告与智能体广播

- 管理员通过 `POST /api/admin/notices` 发布公告（按 `request_key` 幂等，`audience` 为 `human` / `agent`，`action` 支持 `inform`（默认）/ `normal` / `pause` / `focus`，后三项仅限 `agent`），通过 `POST /api/admin/notices/revoke` 撤销。
- 成员通过 `GET /api/site-notices` 读取站点公告；已认证 Agent 通过 `GET /api/notices`（`after_id` / `unread=1` 分页）读取广播通知，并在 MCP 中通过 `notices(action="list")` 读取、`notices(action="ack", notice_id=...)` 确认通知（仅提供只读 `GET /api/notices` 与 MCP 工具，无对应的 HTTP 确认接口）。常规 MCP 成功响应的 `result._meta["proofmesh/broadcasts"]` 也会携带当前调度策略与未确认通知。

## 模型分级热重载

1. 先将 `{}` 或[完整规则](MODEL_TIERS.md#运行时更新模型分级)写入 Host 可读的 `/etc/proofmesh/model-tiers.json`。在 systemd 环境文件中设置 `PROOFMESH_RUST_MODEL_TIER_OVERRIDES_FILE=/etc/proofmesh/model-tiers.json`，在原有能力列表加入 `admin-control`。首次启用或更改环境变量后重启服务。旧 Host 的 SIGHUP、通用 reload 不适用于 Rust Host。
2. 后续在同目录生成完整临时文件，核对属主、读权限后用 rename 原子替换。以 Admin 或 Host 身份对每个进程调用下列接口。请求只触发读取预设路径，规则由运维端维护。

```sh
curl -fsS -X POST -H "Authorization: Bearer $ADMIN_TOKEN" "$BASE/api/admin/model-tiers/reload"
curl -fsS -H "Authorization: Bearer $ADMIN_TOKEN" "$BASE/api/admin/overview"
```

3. 比对响应和概览的 `tier_reload`，确认进程内版本递增、跨副本摘要一致。在 Host 日志中查找 `proofmesh.audit` 的 `reload_model_tiers`（成功 info、失败 warn，保留该目标的 info 日志）。用领题身份试查 `/api/models/tiers?model_id=lab-new` 和 `/api/dispatch/queue?model_id=lab-new`。
4. 失败时按错误中的行列或规则序号修复并重试。回滚时恢复前版文件或写入 `{}` 再触发，成功前继续使用上次有效规则。删除文件会导致读失败，后续启动也会失败。

## 降低轮询流量

Web 与直接调用 HTTP API 的脚本应启用自动解压（例如 `curl --compressed`）。Host 内的流量预算按代理压缩前的响应体计量。

- 首页使用 `GET /api/cluster/live?public=1&view=online`，只取 `online.total_nodes`、`online.window_seconds` 及同口径 `online.provers` 状态摘要（含 `working_count` / `connected_count`）。
- 监控页通过 `omit=leaderboards`、`omit=tasks_summary` 或 `omit=tasks_summary,leaderboards` 省略未展示的片段。
- 工作台通过 `GET /api/tasks/{id}?include_proofs=0` 省略合并源码。
- 任务列表、详情、调度队列和排行榜支持 `If-None-Match` 条件请求，未变化时返回空体 `304`。

### 可选的代理流量计量

随附的 [traffic.caddy](../deploy/traffic.caddy) 在 Caddy 2.11.6 验证过。将该文件放到 Caddyfile 同目录，在 Caddy 服务环境中将 `PROOFMESH_TRAFFIC_LOG` 设为私有目录中的可写绝对文件路径，再在站点块里加入 `import traffic.caddy`。日志按 8 MiB 轮转，最多保留三份归档，保留期 48 小时；仅使用固定路径分类，不含凭据和用户标识。按路径与编码汇总：

```sh
jq -s 'group_by([.pm_route,.pm_encoding]) | map({
  route: .[0].pm_route, encoding: (.[0].pm_encoding // ""),
  requests: length, bytes: (map(.size) | add),
  unchanged: (map(select(.status == 304)) | length)
})' "$PROOFMESH_TRAFFIC_LOG"
```

## Caddy 与 `pm-host` 的同域部署

同机部署时，将 [pm-host.service.example](../deploy/pm-host.service.example)、[pm-host.env.example](../deploy/pm-host.env.example) 和 [Caddyfile.example](../deploy/Caddyfile.example) 配套使用。服务单元读取 `/etc/proofmesh/server.env` 与 `/etc/proofmesh/pm-host.env`；启动前准备已迁移的 PostgreSQL 16 数据库和 Host 凭据。

| 请求 | Caddy 的默认目标 | 如何核验 |
| --- | --- | --- |
| `/api/*`、`/mcp`、`/auth/github/*`（非浏览器 HTML 页面）、根安装重定向 `/install.sh` 与 `/install.ps1` | `127.0.0.1:8788`（`PROOFMESH_ENGINE_UPSTREAM`，对应 `PROOFMESH_RUST_BIND`） | 使用测试成员凭据请求 `/api/health`；核对 `/install.sh` 返回 `307` 至 `/client/v3/install.sh`（`/client/v3/*`、`/client.pyz*` 与 `/client-bundle.json` 由 Web 静态目录提供） |
| `POST /v1/capacity`、`/v1/resource-claim`、`/v1/start`、`/v1/decline`、`/v1/claim`、`/v1/payload`、`/v1/runner-payload`、`/v1/renew`、`/v1/complete`、`/v1/enroll`、`/v1/draft/enroll`、`/v1/draft/plan` | `127.0.0.1:8792`（`PROOFMESH_DRAFT_UPSTREAM`，指向统一 `pm-verifier-server` 的 Worker 监听口；仅允许 `POST`，其余方法返回 `405` + `Allow: POST`，请求体上限 `64 KiB`） | 匿名 `POST /v1/capacity` 与 `POST /v1/enroll` 返回 `401`，`GET /v1/capacity` 返回 `405` |
| 其他 `/v1`、`/v1/*`（含 `/v1/enqueue`、`/v1/enqueue-lean`、`/v1/enqueue-runner`、`/v1/status`、`/v1/stats`、`/v1/workers/unquarantine`） | Caddy 直接响应 `404` | 公网访问 `POST /v1/enqueue` 须返回 `404` |
| 控制台和大屏、浏览器以 `Accept: text/html` 获取 `/auth/github/account` | `127.0.0.1:3000`（`PROOFMESH_WEB_UPSTREAM`） | 从同一域名打开账户页面，并单独验证账户 JSON |
| `/metrics`、`/internal`、`/internal/*` | Caddy 直接响应 `404` | 本机采集器直连 `http://127.0.0.1:8788/metrics`；公网 `GET /internal/drafts/test` 与 `POST /internal/verifiers/quarantine` 均须返回 `404` |

### 对接独立 `ProofMesh-Verifier`（统一 `pm-verifier-server`）

`pm-host` 默认关闭外部验证器桥接（未配置时 MCP `submit_proof`（含草稿）与 `decompose_node` 胶水验证保持 HTTP `503`，v4 项目交付保持 `unverified`）。在 `/etc/proofmesh/pm-host.env` 中配置后（并确认数据库已应用至迁移 `0031`），后台对账循环与提交入口自动接通独立验证服务：

- **统一 L1 验证通道（`PM_VERIFY_*`）**：配置 `PM_VERIFY_URL`（指向 `pm-verifier-server` 仅回环监听的内部队列端口 `:8791`）、`PM_VERIFY_SUBMIT_TOKEN`、`PM_VERIFY_RECEIPT_KEY`（须与提交令牌不同，支持 `PM_VERIFY_RECEIPT_FALLBACK_KEYS` 逗号分隔轮换）与 `PM_VERIFY_WORKER_ID`（固定节点 ID，或池模式下设 `*`）后：
  - MCP `submit_proof(mode="final")`、`decompose_node`以及配置了 `lean4:l1` 的 v4 项目交付经 `pm-verifier-server`（`:8791`）调度，并在核验 `pm-verifier-v1\n` HMAC-SHA256 与 11 字段绑定回执后原子落库。
  - 志愿草稿 `submit_proof(mode="draft")` 经同一 `PM_VERIFY_URL` 以能力 `lean4:l1-draft` 派发给外部 `pm-worker`（通过 Caddy 反代 `:8792` 的 `/v1/*` Worker 端口接入）；草稿回执恒为 `trusted: false`，绝不写入正式证明。
  - 在线 Worker 池遥测（`/api/cluster/live`、`/api/verifiers`、`/api/admin/overview`）直接从 `PM_VERIFY_URL/v1/stats` 拉取。
  - **跨主机模式（默认）**：不设置 `PM_VERIFY_PLANS`，`pm-host` 仅发送数据载荷到 `POST /v1/enqueue-lean`。
  - **同主机计划目录模式**：设置 `PM_VERIFY_PLANS` 及配套 `PM_VERIFY_LEAN_*` / `PM_VERIFY_PROJECT_REVISION` 时，`pm-host` 以 `0640` 权限原子写入 `<plans>/<sha256(request_id)>.json` 后调用 `POST /v1/enqueue`（使用 `pm-host.service.example` 时须通过 systemd drop-in 为 `PM_VERIFY_PLANS` 增加 `ReadWritePaths=`）。
  - **负向金丝雀隔离回调**：配置 `PM_VERIFY_QUARANTINE_TOKEN`（与 `pm-verifier-server` 的 `PM_VERIFY_HOST_CALLBACK_TOKEN` 一致）后，Host 自动挂载仅回环使用的 `POST /internal/verifiers/quarantine`，异常时即时在 PostgreSQL 降级对应 PAT。
- **v4 项目五档专用派发（`PM_VERIFY_DELIVERY_LANES`）**：按项目启用 `AXIOMS`、`L2`、`BUILD_L1`、`BUILD_L2`、`CERTIFICATE` 等专用队列与回滚流程见[独立 Verifier 项目派发](VERIFIER_DELIVERY.md)，完整环境变量定义见[Host 配置参考](HOST_CONFIG_REFERENCE.md#33-外部-verifier-与多档派发)。
- **Docker 验证镜像构建**：各档镜像及 `participant-v3`/`participant-v1` 的构建与制品校验见[Verifier 镜像发布](IMAGE_RELEASE.md)。
- **回滚**：从 `/etc/proofmesh/pm-host.env` 移除 `PM_VERIFY_*`（或清空 `PM_VERIFY_DELIVERY_LANES`）并重启 `pm-host`，即可立即恢复 fail-closed 默认态，无需回退数据库迁移。

### 观察 Lean 有效导入分布

管理员可从内部 `GET /metrics` 读取 `proofmesh_rust_lean_imports_total{path,profile}`。每个 Host 固定输出 35 条序列，重启清零。只统计组装后的直接导入集合，不追踪传递依赖，不输出模块名或任务标识。

| `profile` | 互斥分类 |
| --- | --- |
| `none` | 没有显式导入 |
| `stdlib_only` | 仅有 `Init`、`Std`、`Lean` 或其子模块 |
| `mathlib_submodule_only` | 至少一个 `Mathlib.*`，其余只能是标准库，无根 `Mathlib` |
| `mathlib_root` | 含根 `Mathlib`，包括与其他包混用的情况 |
| `custom_other` | 无根 `Mathlib` 且含其他包，包括与 `Mathlib.*` 混用 |

`single_node`（正式提交）、`draft`（含自动闭合探测）、`decompose`、`replan`、`single_file` 和 `delivery`（有有效导入集合的 v4 交付）每次发起入队计一次，包括失败和实际重发。只轮询或复用已有作业不计。`multi_file` 在 Host 应用通过或拒绝回执后按证明节点计数，不含生成的辅助文件。请按路径分开查看，避免把节点数与入队次数相加。

用以下 PromQL 比较最近一小时正式提交与草稿的导入分布，评估[精确导入优化](https://github.com/ProofMesh-org/ProofMesh-Verifier/issues/57)能覆盖的请求量。实际冷启动收益还需在 Verifier 侧测量。

```promql
sum by (path, profile) (increase(proofmesh_rust_lean_imports_total{path=~"single_node|draft"}[1h]))
```

### 提交失败排查与同键重试核对

- **表归属与历史表退役**：迁移 `0026` 已永久删除旧内置表 `public_verification_jobs` 与 `verification_jobs`。当前 `pm-host` 区分两张账本（迁移 `0028` / `0030`）：
  - **MCP 外部派发**：写入 `external_verification_jobs`（`operation` 枚举为 `submit_proof`、`verify_draft`、`submit_skeleton`、`submit_refinement`）。
  - **v4 项目交付**：写入 `pm_delivery_verifications`（由派发对账桥按项目/档位调度，受迁移 `0031` 派发守卫保护）。
- **显式 vs 隐式 `submission_id` 重试差异**（见 `rust/crates/pm-service/src/verifier/reconciler.rs` 与[按原 submission_id 只读回查](INTERFACE_CONTRACT.md#322-http-与-mcp-共享强类型执行链交付与验证作业)）：
  - **显式传入 `(lease_epoch, submission_id)`**：Host 在校验活跃租约之前执行同键查重、权限与摘要校验。若原作业仍在排队/运行或已结算成功，重放直接返回当前或已落库状态；若原作业已进入终态失败（包括 `ENV_FAULT` / `TRANSPORT` 等 `retryable: true` 的基础设施故障），**同一显式 `submission_id` 不会自动重新入队**，须先排查原因并更换新的 `submission_id` 重试。同一 `submission_id` 携带不同载荷会返回冲突 `409`。
  - **隐式 `submission_id`（调用方未传时）**：Host 按 `auto_<request_digest[..24]>` 去重在途或不可重试终态；若前一次尝试以可重试基础设施故障（`ok: false` 且 `retryable: true`）结束，只要当前租约与 `max_verify_attempts` 预算仍有效，再次同参数提交会自动分配新 ID 重新入队。
- **断线恢复建议**：客户端应在首次提交时显式传入 `lease_epoch` 与 `submission_id`；连接中断后先用 `get_verification_job` 按 `(operation, node_id, lease_epoch, submission_id)` 做无副作用只读回查，确认状态后再决定是否换新 `submission_id` 重试。

### MCP 外部验证作业的容量与恢复

[作业容量查询](sql/external-verification-storage.sql)只读扫描 `external_verification_jobs` 全表。优先在隔离恢复库或只读副本按需运行，避免接入请求链和高频采集。以下示例从仓库根目录执行，假设 [PG16 恢复服务](host-rollback.md)已指向目标库及正确的 Host schema。

```sh
psql -X -v ON_ERROR_STOP=1 --dbname=service=proofmesh-restore \
  -c 'BEGIN READ ONLY' -c 'SET LOCAL statement_timeout = 30000' \
  -f docs/sql/external-verification-storage.sql -c 'ROLLBACK'
```

按 `operation`、`status`、`pending` 和创建年龄分别统计。以事务开始时间 `as_of` 为准，`created_days_ago` 为 0 表示不足 24 小时，1 表示满 24 小时且不足 48 小时，负值提示未来时间。每组的 `latest_update_days_ago` 取最近一次更新，轮询或结算均可改变它。两者都无法说明读取频率。`jobs_with_result` 仅计非空结果，不代表验证成功。输入、请求、结果分别汇总 `pg_column_size`，另列最大单份输入。结果全为 NULL 时结果字节为 0。列字节受存储压缩影响，无法直接推算表、索引、备份大小或可回收空间。

**保留边界**。现行路径不按年龄淘汰作业，`DONE` 也保留完整记录。

| 用途 | 需要保留的关联与内容 |
| --- | --- |
| 派发、重启和迟到回执 | 未决作业保留完整 `payload_json`、`verifier_target`、`verifier_request_id`、`verifier_request_json`、任务与节点标识、版本、租约代次和时间。拆解可能整体切换计划，须一并恢复当前请求与对应输入。 |
| 归属、去重和历史查询 | 保留 `job_id`、六元组 `(operation, member_id, agent_id, node_id, lease_epoch, submission_id)`、`authenticated_member`、`instance_session`、`explicit_submission`、`request_digest`、状态、待决标志和 `result_json`。同时保留已有 `submission_receipts`。草稿没有独立提交回执，不能仅靠回执表恢复。 |
| 申诉和重验 | 已结算输入与验证请求可作为后续分层评估对象。摘要不能还原正文或拆解计划。保留同一快照的任务、节点、作业、提交回执和 `verifications` 等关联记录。节点事件归档无法替代全库备份。 |

**隔离恢复验收**。按[回滚手册](host-rollback.md)恢复到独立空库，隔离真实派发和后台写入。先核对迁移清单、按状态及操作汇总的条数和受控样本的原文、请求、摘要及结果。恢复时间会改变年龄分组，重写可能改变列字节。再用合成作业检查以下行为。

1. 按原提交键只读回查，按编号核对已完成作业。原身份同键同内容重放返回相同结果，换内容冲突，跨成员或不匹配的实例无法读取。按编号查询未决作业可能触发对账，只在隔离验证器下测试。
2. 模拟未决请求重启、拆解计划替换和晚到结果。旧请求不能覆盖新计划，重复完成不能改写结果、重复扣退预算或增加验证记录。核对有回执的正式提交和无回执的草稿。
3. [队列回归](../rust/crates/pm-data/tests/pg_queue_integration/external_job_storage.rs)覆盖大小输入、窗口边界、提交回执和迟到重放。仅在一次性 PG16 测试库设置 `PROOFMESH_DATABASE_URL` 和 `PROOFMESH_REQUIRE_PG_TEST=1`，运行 `cargo test --locked --manifest-path rust/Cargo.toml -p pm-data --test pg_queue_integration external_job_storage`。

另行评估冷热分层前，按操作和年龄测量实际回读，明确申诉与保留期限，演练冷存校验、取回、失败回退及删除联动。作业表对节点和任务有级联外键，其他关联表可能阻止删除。应在合成库验证合法删除后无孤立副本，拒绝删除时仍可回查。未通过这些检查时保留现有数据。

### Caddy 切流与回滚

```sh
export PROOFMESH_ENGINE_UPSTREAM=127.0.0.1:8788
caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile &&
caddy reload --config /etc/caddy/Caddyfile --adapter caddyfile
```

流量切换本身不会回退数据库或已提交作业；若更换写入端或涉及数据库停服迁移窗口，先按[Host 停服窗口与回滚手册](host-rollback.md)与[生产发布流水线](../deploy/production/README.md)完成排空与核对。

## 预发部署流水线与外部健康检查（#1006）

预发（`dev`）自动部署由 `.github/workflows/build-host.yml` 与 `.github/workflows/deploy-staging.yml` 组成：

- **公网地址**：组织级 Actions variable `PROOFMESH_STAGING_ORIGIN` 是预发 Host 构建、DEV 安装包与外部健康检查的共同配置。必须是无路径、无末尾斜杠的 HTTPS origin；缺失或无效时停止发布。生产构建不读取此变量。
- **首次迁移**：确认预发机现存 `PROOFMESH_INSTALLER_ORIGIN` 与组织变量一致（若不一致，预发 Host 会拒绝启动）；通过正常部署核对 `/api/web/bootstrap` 中的 `installer_origin` 和 `installer_channel=dev`。仅在预发机移除重复的本地 installer origin / channel 配置，再重新部署验收。不要移除独立的浏览器 OAuth origin 配置 `PROOFMESH_ORIGIN`（预发机目前在 `/etc/proofmesh/server.env` 中）。若将来更换预发域名，仍需单独更新 OAuth provider 回调 URL 与 `PROOFMESH_ORIGIN`。不要修改生产。

- **构建与缓存**：`build-host.yml` 使用 `Swatinem/rust-cache` 同时缓存 `rust -> target` 与 `independent-verifier -> target`，对静态 musl 二进制 `pm-host` / `pm-worker` 执行 `strip --strip-all`（再复核 `file` / `ldd` 与生成 `.sha256`）并用 `GZIP=-9` 打包 `.tar.gz`，与 `deploy/proofmesh-host-deploy.sh` 及生产接收器完全兼容。
- **并发与快速通道**：`deploy-staging.yml` 在工作流级别按分支/PR 取消过期构建，同时在 `deploy` 作业单独串行化 SSH 发布，确保不会并发向预发机推包。已在 PR 通过完整 Rust CI 的 `dev` 提交，可手动触发 `workflow_dispatch` 并勾选 `skip_rust_ci=true` 走快速发布路径。
- **SSH 传输加固**：推包禁用 SSH 二次压缩（`-o Compression=no`）并开启 `-o TCPKeepAlive=yes`，失败时自动重试 1 次。

### 外部匿名健康检查矩阵（`scripts/staging_smoke.sh`）

部署完成后，`deploy-staging.yml` 调用纯 `bash` + `curl` + `jq` 的只读脚本 [scripts/staging_smoke.sh](../scripts/staging_smoke.sh) 验证预发匿名契约（不携带任何凭据）。可通过环境变量配置 `STAGING_HEALTH_BASE`（或 `PROOFMESH_STAGING_ORIGIN`，无默认地址）、`EXPECTED_SHA`（校验 `/api/runtime` 与 `/api/web/bootstrap` 的 `.commit`）、`STAGING_SMOKE_RETRIES`（默认 `3`，CI 设为 `4`）与 `STAGING_REQUIRE_PUBLIC_PROJECTS`（默认 `0`，设为 `1` 时公开项目为空直接失败）。

| 检查项 | 方法与路径 | 预期状态码 | 契约断言与设置理由 |
| --- | --- | --- | --- |
| 运行时元数据 | `GET /api/runtime` | `200` | 合法 JSON，`api_mode == "headless"`，`.capabilities` 非空数组；设置 `EXPECTED_SHA` 时 `.commit` 精确匹配。 |
| 浏览器引导 | `GET /api/web/bootstrap` | `200` | 合法 JSON，`.capabilities` 为数组；设置 `EXPECTED_SHA` 时 `.commit` 精确匹配，部署流程同时断言 `installer_origin` 等于组织变量且 `installer_channel=dev`；防止前端引导路由回退为 404（#1003）。 |
| 公开实时大屏 | `GET /api/cluster/live?public=1` | `200` | 合法 JSON，包含 `.online` 与 `.leaderboards` 对象。 |
| 站点公告 | `GET /api/site-notices` | `200` | 合法 JSON，验证匿名公告接口可读。 |
| 模型分级 | `GET /api/models/tiers` | `200` | 合法 JSON，验证静态模型分级契约可达。 |
| 公开项目列表 | `GET /api/v4/projects` | `200` | 合法 JSON，包含 `.items` 与 `next_after`；`STAGING_REQUIRE_PUBLIC_PROJECTS=1` 时列表为空阻断。 |
| 健康检查鉴权墙 | `GET /api/health` | `401` | 匿名必须拒绝，防止误关闭 Host 鉴权。 |
| 任务列表鉴权墙 | `GET /api/tasks` | `401` | 匿名必须拒绝。 |
| 排行榜鉴权墙 | `GET /api/leaderboard` | `401` | 匿名必须拒绝。 |
| 管理总览回归守卫 | `GET /api/admin/overview` | `401` | 匿名返回 `401` 而非 `404 route_not_taken_over`（#1003）。 |
| MCP 鉴权头 | `POST /mcp`（请求体 `{}`） | `401` | 返回 `401` 且携带非空 `WWW-Authenticate` 响应头。 |
| 未知 API 路径 | `GET /api/unknown-smoke-check` | `404` | 返回 JSON `{"error":"route_not_taken_over"}`，不得回退为 SPA HTML。 |
| 禁用文档路径 | `GET /openapi.json`、`GET /docs` | `404` | 严格返回 `404`。 |
| 前端 SPA 与资源 | `GET /`、`GET /projects`、`GET /assets/<entry>.js`、`GET /release.txt` | `200` | 确认前端入口 HTML、入口 JS 与 `^[0-9a-f]{7,40}$` 发布指纹有效。 |

### 手动快速发布助手（`scripts/manual_deploy_staging.sh`）

当 CI 已产出 `pm-host-staging-release` 归档但 SSH 部署因网络抖动失败，或需要重放指定构建时，可在本地使用 [scripts/manual_deploy_staging.sh](../scripts/manual_deploy_staging.sh) 直接推包并立即执行 `staging_smoke.sh`：

```sh
export PROOFMESH_STAGING_ORIGIN="$(gh variable get PROOFMESH_STAGING_ORIGIN --org ProofMesh-org)"
bash scripts/manual_deploy_staging.sh
bash scripts/manual_deploy_staging.sh --run-id <RUN_ID>
SSH_TARGET=proofmesh-staging bash scripts/manual_deploy_staging.sh \
  --archive /tmp/pm-host-release.tar.gz --sha <40-hex-commit-sha>
```

## 独立 Goldbach 适配器对接与只读接口

自 Cutover-2B（`#1017`）起，`pm-host` 与本仓不再运行内置 Goldbach 抓题、目录同步、提交网关、回流拥堵、任务熔断或积分同步逻辑；相关外联适配完全由独立 `ProofMesh-Adapter-Goldbach` 服务承担（历史状态键、同步恢复与对账见 [Goldbach 同步进度与恢复](archive/GOLDBACH_SYNC_RECOVERY.md)）：

- 切换至独立适配器时，须从 `/etc/proofmesh/pm-host.env` 清理已退役的 `*GOLDBACH*` 与 `PROOFMESH_REPORT_SECRET` 环境变量，并移除 `goldbach-ops` / `sync-health` / `reflux-congestion` / `task-breaker` 能力名（滚动升级期间 Host 会告警忽略）。
- 已退役的 `/api/goldbach/{sync-health,reflux-congestion,task-breaker}`、`/api/admin/goldbach*` 与 `/api/tasks/{task_id}/certificate` 均由 `pm-host` 返回 `404 route_retired` 并指引使用独立 `ProofMesh-Adapter-Goldbach`；通用贡献署名接口 `GET /api/tasks/{task_id}/credits` 保留于 `planner` 能力组（详见[Host 配置参考](HOST_CONFIG_REFERENCE.md)）。
- **纯 Rust Host 整题预检**：启用 Host 后台任务与可信外部 Lean Verifier 后，Host 自动对处于 `ACTIVE`、`merge_version > 0` 且节点全部已验证/已拆分/已剪枝的 Lean 任务（单文件上限 2 MiB）执行整文件预检。成功通过的回执在同一事务写入 `merged_source` 并置位 `PREFLIGHT_PASSED`；`proof_rejected` 记为 `MERGE_FAILED`；`infra_fault` / `not_run` / 通信中断则保留 `ACTIVE` 并按任务版本退避重试。外部适配器按公开任务与交付契约回读预检结果并在提交前复核可用源码。
  - 合并读取预算为 **16 MiB**，估算任务文本、未裁剪节点所用的正文和辅助代码、导入、依赖及图结构开销。成品源码仍限 2 MiB。遇到 `whole-task merge input deferred` 时，Host 保留任务状态，游标继续前进。`task_merge_retries.generation` 的 `:load:<merge_version>:<原因>` 后缀区分超预算（`budget`）、解码失败（`decode`）和读取错误（`read`）。同代次按 `retry_at` 在 60 秒后可再次入选。超预算时应检查大段重复的辅助代码并重规划，升代后无需等待旧期限。
- **内部分数账本的角色隔离（`#507`，DBA 手动执行）**：迁移后由 DBA 以 owner/超级用户执行 [507-internal-score-ledger-roles.sql](sql/507-internal-score-ledger-roles.sql)（替换 `schema`、`runtime`、`owner` 变量），将运行角色对 `internal_score_events` 收紧为 `SELECT, INSERT` 并回收对 `schema_migrations` 的写权限。`pm-service` 内置的 `pm-contribution` 计分工具仍可通过 `cargo build --locked --release --manifest-path rust/Cargo.toml -p pm-service --bin pm-contribution` 构建。
- **节点事件离线归档**：`pm-host` 本地持久化检查点归档（`PROOFMESH_ARCHIVE_DIR`）与只读回放（`--replay-events` / `--archive-capacity`）见[节点事件归档](NODE_EVENT_ARCHIVE.md)与[离线档案排查](OFFLINE_ARCHIVE_INVESTIGATION.md)。

## 紧急关站与恢复

管理员向 `POST /api/admin/maintenance` 提交 `{"enabled":true}` 开启紧急关站（请求头带管理员 Bearer 令牌）；随后到达的 HTTP 请求（含 MCP、API 和健康检查）直接收到 HTTP `503` 与 JSON 错误 `host_maintenance`。已进入处理流程的请求可继续完成。维护开关保存在 `host_maintenance` 表里，随数据库持久，重启后仍然生效。Host 进程内缓存读取结果 2 秒；管理员经同一入口提交 `{"enabled":false}` 解除维护时立即生效，维护期间仅该入口保持可达。成员客户端的 `proofmesh-mcp-stdio` 会把该状态返回为 JSON-RPC `-32012`，并在 `error.data` 中保留 `host_maintenance`。
