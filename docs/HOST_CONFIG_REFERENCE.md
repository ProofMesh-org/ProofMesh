# ProofMesh Rust Host 路由能力与环境变量参考

本文记录 `pm-host` 与 `pm-router` 的全部路由能力分类、默认暴露面、权限/维护模式边界，以及按**真实代码读取消费点**盘点的完整环境变量清单（关联清理单 `#880`）。

> [!IMPORTANT]
> - 敏感值（`PROOFMESH_DATABASE_URL`、`PROOFMESH_RUST_HOST_TOKEN`、`PROOFMESH_RUST_MEMBER_TOKENS`、`PROOFMESH_GITHUB_CLIENT_SECRET`、`PM_VERIFY_*SUBMIT_TOKEN`、`PM_VERIFY_*RECEIPT_*KEY*`、`PM_VERIFY_QUARANTINE_TOKEN` 等）已在 `HostConfig` 与 `StaticMemberToken` 的 `Debug` 实现中统一脱敏为 `[REDACTED]`，不得写入启动日志或错误回显。
> - Goldbach 外联适配与课题路由已随 Cutover-2B（`#1017`）完全从 `pm-host` 移出至独立适配器 `ProofMesh-Adapter-Goldbach`。Host 不再运行抓题、导入、状态轮询、上报、回流拥堵或任务熔断循环；已退役的 `/api/goldbach/*`、`/api/admin/goldbach*` 与 `/api/tasks/{task_id}/certificate` 统一返回 `404 route_retired` 并指引使用独立适配器（通用贡献署名路由 `GET /api/tasks/{task_id}/credits` 保留于 `planner` 组）。请从 `/etc/proofmesh/pm-host.env` 清理已退役的 `*GOLDBACH*` / `PROOFMESH_REPORT_SECRET` 环境变量与 `goldbach-ops` / `sync-health` / `reflux-congestion` / `task-breaker` 能力名。

---

## 一、12 组路由能力分类与安全边界

`pm-router` 将全部 12 个 `RouteGroup`（`pm-router/src/lib.rs` `RouteGroup::ALL`）划分为 4 个架构类别（`RouteCategory`），以 `PROOFMESH_CAPABILITIES` 统一配置。**未设置任何能力变量时，Host 默认仅开放 6 组只读核心路由（`core-read`），不会意外暴露写入口或管理台。**

| 能力类别 (`RouteCategory`) | 包含的 `RouteGroup`（共 12 组） | 预设包 / 开启方式 | 默认与访问控制说明 |
| --- | --- | --- | --- |
| **CoreRead（核心只读，6 组）** | `health`, `runtime`, `live`, `tiers`, `notices`, `tasks` | `core-read`（未配置时默认） | 公开大屏开启时 `runtime`/`live?public=1`/`tiers`/`notices` 支持匿名只读；`runtime` 同时挂载匿名只读的 `GET /api/web/bootstrap`（`no-store`）以及 `307` 重定向至 `/client/v3/*` 的 `/install.sh` 与 `/install.ps1`；`health` 与 `tasks` 始终要求已认证身份；Verifier 角色受限。 |
| **CoreControl（核心控制面，3 组）** | `metrics`, `mcp`, `planner` | 随 `core` 预设包一起启用（`core` = 6 CoreRead + 3 CoreControl = 9 组） | `metrics` 仅限 Admin；`mcp` 拒绝匿名和纯 Verifier；`planner` 写接口要求 Planner/Admin，并挂载通用的 `GET /api/tasks/{task_id}/credits`（任意已认证身份可读）。已退役的 `verifiers`、`goldbach-ops`、`sync-health`、`goldbach-sync`、`reflux-congestion`、`goldbach-reflux`、`task-breaker`、`goldbach-breaker` 在配置中将被告警忽略。 |
| **AccountAdminOptIn（账号与管理，2 组）** | `agents`, `admin-control` | **必须显式逐项 opt-in**，永不随 `core` 开启 | `admin-control` 挂载 `/api/admin/{tokens*,github,nodes/*,notices*,maintenance,settings,overview}`，仅限 Admin 或 Host 令牌（具名普通 Planner 403）；`agents` 要求登录成员（启用 GitHub 网页登录 `state.web` 时 `/api/me/tokens*` 也自动开放给已登录成员）。已退役的 `invites`、`github-device`、`auth-device`、`device` 在配置中将被告警忽略。 |
| **OptionalBusiness（可选业务模块，1 组）** | `projects` | **必须显式 opt-in** | `projects` 关闭时本地返回 `404 project_route_not_found`，开启后写接口需认证。已退役的 `patrol` 在配置中将被告警忽略。 |

### 不受 `PROOFMESH_CAPABILITIES` 控制的条件与常驻路由

按 `rust/crates/pm-router/src/registration.rs` 真实挂载逻辑，以下入口不单独受 `PROOFMESH_CAPABILITIES` 开关控制：

- **GitHub Web 登录与账号入口（`/auth/github/*`）**：`/auth/github/start`、`/auth/github/callback`、`/auth/github/session`、`/auth/github/logout`、`/auth/github/account` 常驻挂载（未配置 `PROOFMESH_RUST_GITHUB_LOGIN` + OAuth 凭据即 `state.web` 为空时，登录流程接口返回 404）；当 `state.web` 启用时，额外挂载 `/auth/github/device/start`、`/auth/github/device/poll` 及 `/api/me/tokens`、`/api/me/tokens/{token_id}/revoke`。
- **内部 Verifier 隔离回调（`POST /internal/verifiers/quarantine`）**：当配置 `PM_VERIFY_QUARANTINE_TOKEN` 时自动挂载，供统一 `pm-verifier-server` 上报负向金丝雀异常时即时隔离对应 PAT。反向代理不得公网暴露 `/internal/*`。
- **根路径安装器跳转（`/install.sh`、`/install.ps1`）**：随 `runtime` 路由组（属 `core-read` 默认组）挂载，返回 HTTP `307` 重定向至 `/client/v3/install.sh` 与 `/client/v3/install.ps1`。

### 维护模式（`host_maintenance`）边界

- 开启维护模式后，**仅 `POST /api/admin/maintenance` 保持豁免**（且仍校验 Admin 权限，非 Admin 返回 `403`）。
- 其余所有路由——包括 `GET /api/health`、`GET /api/runtime`、`GET /api/cluster/live`、`POST /mcp`、`/api/v4/projects`、`/api/tasks/{task_id}/credits`、`/api/admin/*`（含非 `POST` 访问 `/api/admin/maintenance`）——全部返回 `503 host_maintenance`。

---

## 二、路由能力配置与旧键升级迁移

### 单一配置键与默认值

`pm-host` 只读取 `PROOFMESH_CAPABILITIES`，不再有旧键优先级：

- **未设置时默认开放 6 组 `core-read` 只读核心路由**（最小权限默认值，不会因旧键存在而静默回退到它）。
- **推荐写法**：
  - 最小只读验证：不设置 `PROOFMESH_CAPABILITIES`（仅 6 组只读）或显式设置 `PROOFMESH_CAPABILITIES=core-read`。
  - 标准生产控制面（对齐 `deploy/pm-host.env.example`）：`PROOFMESH_CAPABILITIES=core`。
  - 按需叠加可选能力：`PROOFMESH_CAPABILITIES=core,projects,admin-control,agents`。
  - 禁用全部路由组（空路由集合）：`PROOFMESH_CAPABILITIES=none`。

### 旧键退役与升级错误（#1194）

过渡期的 `PROOFMESH_CAPABILITIES > PROOFMESH_RUST_ROUTES > PROOFMESH_RUST_TAKEOVER` 优先级与 `PROOFMESH_DB_SCHEMA` 兜底已删除：

| 已退役旧键 | 唯一现行键 | 当前行为与迁移对照 |
| --- | --- | --- |
| `PROOFMESH_RUST_ROUTES` | `PROOFMESH_CAPABILITIES` | 只要环境变量存在（包括空串、或与 `PROOFMESH_CAPABILITIES` 同时设置）即拒绝配置并报迁移错误；把原路由列表写入 `PROOFMESH_CAPABILITIES` 并删除旧键 |
| `PROOFMESH_RUST_TAKEOVER` | `PROOFMESH_CAPABILITIES` | 同上；旧空串表示空路由集合，须改写为 `PROOFMESH_CAPABILITIES=none`（`PROOFMESH_CAPABILITIES` 空串会报错，`none` 才表示空路由集合，二者均不会变成 `core-read`） |
| `PROOFMESH_DB_SCHEMA` | `PROOFMESH_RUST_PG_SCHEMA` | 只要环境变量存在（包括空串、与新键同值或不同值）即拒绝配置并报迁移错误；仅保留 `PROOFMESH_RUST_PG_SCHEMA` |

- 上述检查同时覆盖 `pm-host` 正常启动以及 `pm-host --migrate` / `pm-host --check-migrations`（其中 `PROOFMESH_DB_SCHEMA` 的拒绝也适用于 `--replay-events` 的池配置）。普通上传的 `--check-migrations` 是预发停服前预检；迁移窗口模式下 `--migrate` 内的配置拒绝发生在 `systemctl stop`、备份与 `.host-migration-pending` 生成之后、连接数据库与 DDL 之前，会保持停服并进入既有 pending 人工恢复流程（见[运维与部署手册](OPERATIONS_AND_DEPLOYMENT.md)与[回滚手册](host-rollback.md)）。触发拒绝时进程直接报错退出，不会带着旧键静默降级启动，也不会因 schema 回退连错数据库。
- 部署前请先修改 `/etc/proofmesh/server.env`、`/etc/proofmesh/pm-host.env`、systemd drop-in 或启动脚本，删除旧键后再上线包含本变更的二进制。
- **回滚方式**：禁止通过“删去 `PROOFMESH_CAPABILITIES`、恢复 `PROOFMESH_RUST_ROUTES`”回滚。回退到支持 `PROOFMESH_CAPABILITIES` 的 Host 版本时继续沿用 `PROOFMESH_CAPABILITIES` 与 `PROOFMESH_RUST_PG_SCHEMA`；更早不支持这些现行键的版本不能安全回退到本环境。

### 已退役路由 token 的迁移提示

`PROOFMESH_CAPABILITIES` 中若仍含已退役 token（`research-closeout` / `closeout` / `verifiers` / `patrol` / `invites` / `github-device` / `auth-device` / `device` / `goldbach-ops` / `sync-health` / `goldbach-sync` / `reflux-congestion` / `goldbach-reflux` / `task-breaker` / `goldbach-breaker`），Host 仍输出 `WARN` 迁移提示并仅忽略这些 token 本身：不会开启替代路由，也不会拉入 `core-read` 或 `core` 默认包。其他未识别的 token 仍会导致配置报错。运维应尽快把这些 token 从 `PROOFMESH_CAPABILITIES` 中清理。

---

## 三、环境变量清单（按 `pm-host/src` 真实消费点盘点）

### 3.1 通用启动项

| 环境变量 | 默认值 | 敏感值 | 真实消费点 (`pm-host/src`) | 说明 |
| --- | --- | --- | --- | --- |
| `PROOFMESH_DATABASE_URL` | 无（必填，除非 `ALLOW_UNWIRED=1`） | 是（已脱敏） | `config.rs`, `migrate_cli.rs` | PostgreSQL 16 连接串 |
| `PROOFMESH_RUST_PG_SCHEMA` | 无（使用库默认 search_path） | 否 | `config.rs`, `migrate_cli.rs` | 独立 PG schema 隔离（Host、`--migrate`、`--check-migrations` 共用；旧键 `PROOFMESH_DB_SCHEMA` 已退役，设置即报错） |
| `PROOFMESH_RUST_BIND` | `127.0.0.1:8787`（模板 `8788`） | 否 | `config.rs` | Host 监听地址 |
| `PROOFMESH_RUST_ALLOW_PUBLIC_BIND` | `false` | 否 | `config.rs` | 允许监听非回环网卡的安全确认开关 |
| `PROOFMESH_CAPABILITIES` | 未设=`core-read`（模板=`core`） | 否 | `config/parsing.rs` | 统一路由能力配置（支持 `core`/`core-read`/`none` 及单项；已退役的 `goldbach-ops` 等令牌告警忽略） |
| `PROOFMESH_RUST_HOST_TOKEN` | 无 | 是（已脱敏） | `config.rs` | Host 级静态管理/Planner 令牌 |
| `PROOFMESH_RUST_MEMBER_TOKENS` | 无 | 是（已脱敏） | `config.rs`, `config/parsing.rs` | 静态成员令牌 `member_id:token:role[,role];...` |
| `PROOFMESH_ORIGIN` | 无 | 否 | `config.rs` | 浏览器访问来源（OAuth 回调与 Cookie CSRF 校验） |
| `PROOFMESH_RUST_GITHUB_LOGIN` | `false` | 否 | `config.rs` | 启用 GitHub 登录与会话读取 |
| `PROOFMESH_GITHUB_CLIENT_ID` | 无 | 否 | `config.rs` | GitHub App Client ID（须与 Secret 成对配置） |
| `PROOFMESH_GITHUB_CLIENT_SECRET` | 无 | 是（已脱敏） | `config.rs` | GitHub App Client Secret（成对配置） |
| `PROOFMESH_OPEN_REGISTRATION` | 除历史官方域名回退外默认 `false` | 否 | `config.rs` | 是否开放 GitHub 自助注册；未显式设置时仅对 `proofmesh.atan2.cc` 与 `proofmesh.goldbach.tech` 触发兼容回退并输出 `WARN`（运维应显式设置 `PROOFMESH_OPEN_REGISTRATION=1`） |
| `PROOFMESH_TRUST_PROXY_HOPS` | `0`（模板 `1`） | 否 | `config.rs` | 反向代理可信跳数（限流与来源 IP 解析） |
| `PROOFMESH_RUST_BACKEND` | `lean` | 否 | `config.rs` | 验证后端标识（`lean` 或 `mock`） |
| `PROOFMESH_RUST_BACKGROUND_TASKS` | 见右侧公式 | 否 | `config.rs` | 默认值为 `database_url.is_some() && (routes.contains(Mcp) \|\| (routes.contains(Projects) && (external_verifier.is_some() \|\| !delivery_verifiers.is_empty())))`；启停后台租约回收与外部 Verifier 对账（MCP、整题预检与 v4 交付） |
| `PROOFMESH_RUST_PUBLIC_DASHBOARD` | `true` | 否 | `config.rs` | 是否允许匿名访问公开大屏只读接口 |
| `PROOFMESH_RUST_PLANNER_CAN_CREATE_TASKS` | `true` | 否 | `config.rs` | 具名 Planner 建题启动默认值（支持在线覆盖） |

### 3.2 运维、流量、归档、诊断与调优项

| 环境变量 | 默认值 | 真实消费点 (`pm-host/src`) | 用途 |
| --- | --- | --- | --- |
| `PROOFMESH_RUST_PG_MAX_CONNECTIONS` | `8`（模板 `16`） | `config.rs`, `migrate_cli.rs` | PG 连接池上限 |
| `PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS` | 无（库默认） | `config.rs`, `migrate_cli.rs` | PG 语句超时毫秒数（`0` 禁用） |
| `PROOFMESH_MIGRATION_LOCK_TIMEOUT_MS` | `5000` | `migrate_cli.rs` | 仅迁移和只读清单检查，每次等待锁的上限为 1–2147483647 毫秒，见[停服窗口](host-rollback.md) |
| `PROOFMESH_RUST_TIMEOUT_SECS` | `30` | `config.rs` | HTTP 请求硬超时秒数 |
| `PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS` | `2` | `config.rs` | 匿名大屏快照缓存秒数（`0..=3600`） |
| `PROOFMESH_RUST_ALLOW_UNWIRED` | `false` | `config.rs` | 无数据库演示/只读启动开关（须配合静态凭据或 GitHub 登录） |
| `PROOFMESH_RUST_L1_SANDBOX` | `remote` | `config.rs` | `/api/health` 上报的 L1 沙箱模式（`auto`/`docker`/`bwrap`/`none`/`remote`） |
| `PROOFMESH_RUST_UNSAFE_HOST_L1` | `false` | `config.rs` | `/api/health` 上报的非安全本机 L1 标志 |
| `PROOFMESH_RUST_METACOGNITION` | `false` | `config.rs` | `/api/runtime`、`/api/web/bootstrap` 与 `/api/health` 暴露的元认知标志 |
| `PROOFMESH_RUST_CLIENT_ARTIFACTS` | `false` | `config.rs` | `/api/runtime` 暴露的客户端制品托管标志 |
| `PROOFMESH_INSTALLER_ORIGIN` | 无（托管制品时回退 `PROOFMESH_ORIGIN`） | `config.rs` | `/api/web/bootstrap` 暴露的客户端安装源 `http(s)://host[:port]`（严格白名单校验，丢弃含凭据/路径/超长值） |
| `PROOFMESH_BUILD_COMMIT` | 无（回退编译期内嵌 commit / 发布标记） | `config.rs`, `config/release.rs` | `/api/runtime` 与 `/api/web/bootstrap` 暴露的 7–40 位十六进制提交 SHA（严格白名单校验） |
| `PROOFMESH_DEPLOYED_AT` | 无（回退发布标记或版本化文件名） | `config.rs`, `config/release.rs` | `/api/runtime` 与 `/api/web/bootstrap` 暴露的 UTC 部署时间（接受 RFC 3339 或 `YYYYMMDDTHHMMSSZ`） |
| `PROOFMESH_RELEASE_FILE` | 无（自动探测同目录 `pm-host.release` / 上级 `release.json`） | `config.rs`, `config/release.rs` | 显式发布元数据文件绝对路径（上限 16 KiB，仅在显式环境变量未设时补齐 `commit`/`deployed_at`） |
| `PROOFMESH_RUST_TIER_OVERRIDES` | 无 | `config.rs`, `config/parsing.rs` | 全局模型分级覆盖规则 |
| `PROOFMESH_RUST_MEMBER_TIER_OVERRIDES` | 无 | `config.rs`, `config/parsing.rs` | 按成员模型分级覆盖规则 |
| `PROOFMESH_RUST_RECLAIM_INTERVAL_SECS` | `5` | `config.rs` | 过期租约回收周期（`1..=300` 秒） |
| `PROOFMESH_RUST_MCP_LEASE_TTL_SECS` | `1800` | `config.rs` | MCP 节点认领租约 TTL（`60..=86400` 秒） |
| `PROOFMESH_RUST_MAX_ACTIVE_LEASES_PER_MEMBER` | 无上限 | `config.rs` | 单成员活跃租约硬上限 |
| `PROOFMESH_TRAFFIC_MODE` | `observe` | `config/parsing.rs` | 查询限流模式（`off` / `observe` / `enforce`） |
| `PROOFMESH_TRAFFIC_MEMBER_BPS` | `262144` | `config/parsing.rs` | 单成员每秒字节配额 |
| `PROOFMESH_TRAFFIC_GLOBAL_BPS` | `4194304` | `config/parsing.rs` | 进程全局每秒字节配额 |
| `PROOFMESH_TRAFFIC_REQUEST_UNITS_PER_SEC` | `4` | `config/parsing.rs` | 查询单位每秒补充速率 |
| `PROOFMESH_TRAFFIC_BURST_SECONDS` | `8` | `config/parsing.rs` | 令牌桶突发容忍秒数 |
| `PROOFMESH_TRAFFIC_DAILY_BYTES` | `0`（关闭） | `config/parsing.rs` | 可选 UTC 每日查询字节上限 |
| `PROOFMESH_EVENT_CONSUMER` | `0` | `main.rs` | 启用事件外发归档消费者（`0`/`1`，开启须配 `PROOFMESH_ARCHIVE_DIR`） |
| `PROOFMESH_ARCHIVE_DIR` | 无 | `checkpoint_sink.rs` | 本地持久化事件归档目录（Unix，须 `0700`） |
| `PROOFMESH_ARCHIVE_BUDGET_BYTES` | `4 GiB`（`4294967296`） | `checkpoint_sink.rs` | 事件归档磁盘预算字节上限 |
| `PROOFMESH_CHECKPOINT_LOG` | `false` | `checkpoint_sink.rs`（经 `pm_domain` 常量） | 启用 JSONL 检查点诊断日志 |
| `PROOFMESH_CHECKPOINT_LOG_PATH` | stderr | `checkpoint_sink.rs`（经 `pm_domain` 常量） | 检查点日志输出文件路径 |
| `PROOFMESH_CHECKPOINT_SLOW_MS` | `250` | `checkpoint_sink.rs`（经 `pm_domain` 常量） | 慢阶段标记阈值（毫秒） |

### 3.3 外部 Verifier 与多档派发

以下环境变量由 `rust/crates/pm-host/src/config/verifier.rs` 解析消费。

#### 主外部 Verifier 通道（`PM_VERIFY_*`）

任意设置以下变量之一时，`PM_VERIFY_URL`、`PM_VERIFY_SUBMIT_TOKEN`、`PM_VERIFY_RECEIPT_KEY`、`PM_VERIFY_WORKER_ID` 均必填（fail-closed 校验）。

| 环境变量 | 默认值 | 敏感值 | 用途与约束 |
| --- | --- | --- | --- |
| `PM_VERIFY_URL` | 无 | 否 | 统一 `pm-verifier-server` 内部队列地址（HTTPS 或回环 HTTP origin） |
| `PM_VERIFY_SUBMIT_TOKEN` | 无 | 是 | 提交鉴权令牌（`>= 32` 个 ASCII 可打印非空白字符） |
| `PM_VERIFY_RECEIPT_KEY` | 无 | 是 | 回执 HMAC-SHA256 验签主密钥（`>= 32` 字符，且须与 `PM_VERIFY_SUBMIT_TOKEN` 不同） |
| `PM_VERIFY_RECEIPT_FALLBACK_KEYS` | 无 | 是 | 逗号分隔的轮换回执备用密钥（每项 `>= 32` 字符且与提交令牌不同） |
| `PM_VERIFY_WORKER_ID` | 无 | 否 | 目标 Worker ID；仅 `lean4:l1` 或 `lean4:l1-glue` 池模式下可设为 `*` |
| `PM_VERIFY_CAPABILITY` | `lean4:l1` | 否 | 主通道能力标识（项目专用能力须改用 `PM_VERIFY_DELIVERY_LANES`） |
| `PM_VERIFY_ENVIRONMENT` | `lean436` | 否 | 绑定的验证环境 ID |
| `PM_VERIFY_REQUIRED_MODULES` | 无 | 否 | 逗号分隔的必检 Lean 模块名（最多 128 项、8192 字节）；仅支持纯数据 `lean4:l1` 且与 `PM_VERIFY_PLANS` 互斥 |
| `PM_VERIFY_RECONCILE_INTERVAL_MS` | `2000` | 否 | 后台对账轮询周期（`100..=60000` 毫秒；未配置 `PM_VERIFY_*` 时禁止单独设置） |

#### 同主机计划目录模式（`PM_VERIFY_PLANS` 等）

仅当 `PM_VERIFY_CAPABILITY` 为 `lean4:l1` 或 `lean4:l1-glue` 时可用；任设其中一项即进入同主机计划模式，路径均须为不含 `..` 的绝对路径。

| 环境变量 | 默认值 | 用途与约束 |
| --- | --- | --- |
| `PM_VERIFY_PLANS` | 无 | 启用同主机模式必填；Host 以 `0640` 原子写入执行计划 JSON 的共享目录 |
| `PM_VERIFY_LEAN_BIN` | 无 | 启用时必填；`lean` 可执行文件绝对路径 |
| `PM_VERIFY_LAKE_BIN` | 无 | 可选；`lake` 可执行文件绝对路径 |
| `PM_VERIFY_LEAN_DIR` | 无 | 启用时必填；受控 Lean 项目目录绝对路径 |
| `PM_VERIFY_LEAN_TOOLCHAIN` | 无 | 启用时必填；须匹配 `leanprover/lean4:v<major>.<minor>.<patch>[-rc<n>]` |
| `PM_VERIFY_LAKE_MANIFEST_SHA256` | 无 | 启用时必填；64 位小写十六进制 `lake-manifest.json` 摘要 |
| `PM_VERIFY_PROJECT_REVISION` | 无 | 启用时必填；40 位小写十六进制项目提交 SHA |
| `PM_VERIFY_LEAN_TIMEOUT_SECS` | `60` | Lean 编译超时秒数（`1..=600`） |
| `PM_VERIFY_LEAN_MEMORY_MB` | `1024` | Lean 编译内存上限 MiB（`256..=32768`） |

#### 负向金丝雀隔离回调

| 环境变量 | 默认值 | 敏感值 | 用途与约束 |
| --- | --- | --- | --- |
| `PM_VERIFY_QUARANTINE_TOKEN` | 无 | 是 | 配置后自动挂载 `POST /internal/verifiers/quarantine`；须 `>= 32` 字符、不得以 `pmt_` 开头，且不得与 `PM_VERIFY_*` 秘钥重复 |

#### v4 项目多档派发（`PM_VERIFY_DELIVERY_LANES` 及 `PM_VERIFY_<LANE>_*`）

`PM_VERIFY_DELIVERY_LANES` 接受逗号分隔的档位名：`L1`（`lean4:l1`）、`AXIOMS`（`lean4:axioms`）、`L2`（`lean4:l2`）、`BUILD_L1`（`lean4:module-build`）、`BUILD_L2`（`lean4:module-build`）、`CERTIFICATE`（`lean4:certificate`）。各档能力由档位名固定，不得与主通道 `PM_VERIFY_CAPABILITY` 冲突；仅支持纯数据载荷（全档禁止 `PLANS` 与 `*` Worker；5 个专用档位另禁止 `REQUIRED_MODULES`）。

| 环境变量（`<LANE>` 为已启用档位名） | 默认值 | 敏感值 | 用途与约束 |
| --- | --- | --- | --- |
| `PM_VERIFY_DELIVERY_LANES` | 无 | 否 | 逗号分隔的启用档位列表 |
| `PM_VERIFY_<LANE>_PROJECT_ID` | 无（必填） | 否 | 该档位绑定的单一目标项目 ID（禁止通配） |
| `PM_VERIFY_<LANE>_ENVIRONMENT` | 无（必填） | 否 | 该档位环境 ID（`BUILD_L1`/`BUILD_L2` 须分别以 `:build-l1` / `:build-l2` 结尾） |
| `PM_VERIFY_<LANE>_URL` | 无（必填） | 否 | 独立队列地址（HTTPS 或回环 HTTP origin，不得与其他档位或主通道复用） |
| `PM_VERIFY_<LANE>_WORKER_ID` | 无（必填） | 否 | 固定 Worker ID（禁止 `*`，且不得与其他档位或主通道复用） |
| `PM_VERIFY_<LANE>_SUBMIT_TOKEN` | 无（必填） | 是 | 独立提交令牌（`>= 32` 字符、非 `pmt_` 前缀且不得复用） |
| `PM_VERIFY_<LANE>_RECEIPT_KEY` | 无（必填） | 是 | 独立回执验签主密钥（`>= 32` 字符、非 `pmt_` 前缀且不得复用） |
| `PM_VERIFY_<LANE>_RECEIPT_FALLBACK_KEYS` | 无 | 是 | 可选；逗号分隔的轮换备用回执密钥（非 `pmt_` 前缀且不得复用） |
| `PM_VERIFY_<LANE>_RECONCILE_INTERVAL_MS` | `2000` | 否 | 该档位后台对账轮询周期（`100..=60000` 毫秒） |

### 3.4 历史兼容与迁移过渡项

以下 3 个配置别名已退役，**不再兜底或告警忽略**，只要存在于环境中即返回升级错误（详见第二节）：

| 已退役环境变量 | 现行替代配置 | 拒绝与迁移行为 |
| --- | --- | --- |
| `PROOFMESH_RUST_ROUTES` | `PROOFMESH_CAPABILITIES` | 单独设置、为空或与新键同设均拒绝启动，并拒绝 `--migrate` / `--check-migrations` |
| `PROOFMESH_RUST_TAKEOVER` | `PROOFMESH_CAPABILITIES` | 同上；旧空串（空路由集合）须迁移为 `PROOFMESH_CAPABILITIES=none` |
| `PROOFMESH_DB_SCHEMA` | `PROOFMESH_RUST_PG_SCHEMA` | 同上；Host 与迁移/预检查工具都只读取 `PROOFMESH_RUST_PG_SCHEMA` |

以下凭证与 DSN 输入仍保留兼容回退：

| 环境变量 | 首选配置 | 回退行为 |
| --- | --- | --- |
| `PROOFMESH_TOKEN` | `PROOFMESH_RUST_HOST_TOKEN` | `PROOFMESH_RUST_HOST_TOKEN` 未设置或去除空白后为空时，作为 Host 令牌兜底 |
| `PROOFMESH_TOKENS` | `PROOFMESH_RUST_MEMBER_TOKENS` | 仅当 `PROOFMESH_RUST_MEMBER_TOKENS` 未设置时读取 JSON 名册 |
| `PROOFMESH_TOKENS_FILE` | `PROOFMESH_RUST_MEMBER_TOKENS` 或数据库成员表 | 仅当 `PROOFMESH_RUST_MEMBER_TOKENS` 与 `PROOFMESH_TOKENS` 均未设置时读取 0600 JSON 名册文件 |
| `DATABASE_URL` | `PROOFMESH_DATABASE_URL` | 仅当 `PROOFMESH_DATABASE_URL` 未设置时由 `pm-host --migrate` / `--check-migrations` / `--replay-events` 兜底 |

### 3.5 其他已退役环境变量（不再读取）

以下变量已随内置验证队列、巡检、签名索引、独立草稿/池服务退役。`pm-host` 现在**完全不读取也不解析这些变量**（不再输出 `WARN`，也不存在对应配置逻辑），请从 `/etc/proofmesh/pm-host.env` 与部署环境中直接删除：

- `PROOFMESH_RUST_PATROL_INTERVAL_SECS`（巡检退役，`#1019`）
- `PROOFMESH_IMPORT_SIGNATURE_INDEX`、`PROOFMESH_TOOLKIT_CATALOG`（改用 `/api/v4/projects/{project}/knowledge`，`#1019`）
- `PROOFMESH_VERIFIER_BASELINE_POLICY`、`PROOFMESH_RUST_QUEUE_POLL_MS`、`PROOFMESH_RUST_WORKER_STALE_SECS`、`PROOFMESH_RUST_JOB_LEASE_TTL_SECS`、`PROOFMESH_RUST_NATIVE_VERIFICATION`（内置验证队列与 Worker 池迁出，`#1018` / `#1051`）
- `PM_DRAFT_URL`、`PM_DRAFT_SUBMIT_TOKEN`（草稿与正式 L1 统一经 `PM_VERIFY_URL` 对接 `pm-verifier-server`）
- `PM_VERIFIER_POOL_URL`、`PM_VERIFIER_POOL_TOKEN`（池遥测统一从 `PM_VERIFY_URL/v1/stats` 读取）
