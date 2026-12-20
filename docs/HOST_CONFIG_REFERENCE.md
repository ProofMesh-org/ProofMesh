# ProofMesh Rust Host 路由能力与环境变量参考

本文记录 `pm-host` 与 `pm-router` 的全部路由能力分类、默认暴露面、权限/维护模式边界，以及按**真实代码读取消费点**盘点的完整环境变量清单（关联清理单 `#880`）。

> [!IMPORTANT]
> - 敏感值（`PROOFMESH_DATABASE_URL`、`PROOFMESH_RUST_HOST_TOKEN`、`PROOFMESH_RUST_MEMBER_TOKENS`、`PROOFMESH_GITHUB_CLIENT_SECRET` 等）已在 `HostConfig` 与 `StaticMemberToken` 的 `Debug` 实现中统一脱敏为 `[REDACTED]`，不得写入启动日志或错误回显。
> - 课题适配器（Goldbach）相关的 15 个环境变量归属外部适配器解耦任务（`#877` / D 包）统一移出后再清理，本文单列但不提前删键。

---

## 一、19 组路由能力分类与安全边界

`pm-router` 将全部 19 个 `RouteGroup` 划分为 5 个架构类别（`RouteCategory`），以 `PROOFMESH_CAPABILITIES` 统一配置。**未设置任何能力变量时，Host 默认仅开放 6 组只读核心路由（`core-read`），不会意外暴露写入口、管理台或课题路由。**

| 能力类别 (`RouteCategory`) | 包含的 `RouteGroup`（共 19 组） | 预设包 / 开启方式 | 默认与访问控制说明 |
| --- | --- | --- | --- |
| **CoreRead（核心只读，6 组）** | `health`, `runtime`, `live`, `tiers`, `notices`, `tasks` | `core-read`（未配置时默认） | 公开大屏开启时 `runtime`/`live?public=1`/`tiers`/`notices` 支持匿名只读；`runtime` 同时挂载匿名只读的 `GET /api/web/bootstrap`（`no-store`）；`health` 与 `tasks` 始终要求已认证身份；Verifier 角色受限。 |
| **CoreControl（核心控制面，4 组）** | `metrics`, `verifiers`, `mcp`, `planner` | 随 `core` 预设包一起启用（`core` = 6 CoreRead + 4 CoreControl = 10 组） | `metrics` 仅限 Admin；`verifiers` 区分 Worker 与 Admin；`mcp` 拒绝匿名和纯 Verifier；`planner` 写接口要求 Planner/Admin。 |
| **AccountAdminOptIn（账号与管理，4 组）** | `invites`, `agents`, `admin-control`, `github-device` | **必须显式逐项 opt-in**，永不随 `core` 开启 | `admin-control` 仅限 Admin 或 Host 令牌（具名普通 Planner 403）；`agents` 要求登录成员；`github-device` 搭配 GitHub App 时要求同时开启 `PROOFMESH_RUST_GITHUB_LOGIN=1`。 |
| **OptionalBusiness（可选业务模块，2 组）** | `projects`, `patrol` | **必须显式 opt-in** | `projects` 关闭时本地返回 `404 project_route_not_found`，开启后写接口需认证；`patrol` 读需登录，写（`review`/`run`）限 Planner/Admin 且 Cookie 写校验同源。 |
| **TopicAdapter（课题适配器，3 组）** | `sync-health`, `reflux-congestion`, `task-breaker` | `goldbach-ops` 预设包或逐项 opt-in | 只读运营快照，要求已认证非 Verifier 身份；待 `#877` 外移至独立适配器后退役。 |

### 维护模式（`host_maintenance`）边界

- 开启维护模式后，**仅 `POST /api/admin/maintenance` 保持豁免**（且仍校验 Admin 权限，非 Admin 返回 `403`）。
- 其余所有路由——包括 `GET /api/health`、`GET /api/runtime`、`GET /api/cluster/live`、`POST /mcp`、`/api/v4/projects`、`/api/patrol/*`、`/api/goldbach/*`、`/api/admin/*`（含非 `POST` 访问 `/api/admin/maintenance`）——全部返回 `503 host_maintenance`。

---

## 二、从历史路由灰度配置迁移与回滚

### 优先级规则

```text
PROOFMESH_CAPABILITIES  >  PROOFMESH_RUST_ROUTES  >  PROOFMESH_RUST_TAKEOVER  >  默认 core-read
```

- **推荐写法**：
  - 最小只读验证：不设置 `PROOFMESH_CAPABILITIES`（仅 6 组只读）或显式设置 `PROOFMESH_CAPABILITIES=core-read`。
  - 标准生产控制面（对齐 `deploy/pm-host.env.example`）：`PROOFMESH_CAPABILITIES=core`。
  - 按需叠加可选能力：`PROOFMESH_CAPABILITIES=core,projects,patrol,admin-control,agents,github-device`。
  - 禁用全部可选路由组：`PROOFMESH_CAPABILITIES=none`。
- **兼容与告警**：仍设置 `PROOFMESH_RUST_ROUTES` 或 `PROOFMESH_RUST_TAKEOVER` 时，Host 会继续按旧语义解析并在启动日志输出 `WARN` 迁移提示；若同时设置了 `PROOFMESH_CAPABILITIES`，旧变量将被忽略并输出告警。已退役的 `research-closeout` / `closeout` 仍以告警方式忽略，不会放开其他默认路由。
- **回滚方式**：如部署脚本暂未切换，可将 `PROOFMESH_CAPABILITIES` 删去并恢复原 `PROOFMESH_RUST_ROUTES=...` 重启 `pm-host`，行为与旧版完全等价。

---

## 三、完整环境变量清单（共 78 项真实消费点）

按 `rust/crates/pm-host/src`（排除测试代码）实际读取点逐键盘点：

- **通用启动项（Core Startup）**：**19 项**（满足 ≤ 20 目标）
- **运维、流量、归档、诊断与调优项**：**36 项**
- **课题适配器项（Goldbach，归属 D 包 / `#877`）**：**15 项**
- **历史兼容与迁移过渡项**：**8 项**

### 3.1 通用启动项（19 项，目标 ≤ 20）

| 环境变量 | 默认值 | 敏感值 | 真实消费点 (`pm-host/src`) | 说明与保留去向 |
| --- | --- | --- | --- | --- |
| `PROOFMESH_DATABASE_URL` | 无（必填，除非 `ALLOW_UNWIRED=1`） | 是（已脱敏） | `config.rs`, `migrate_cli.rs` | PostgreSQL 16 连接串；保留 |
| `PROOFMESH_RUST_PG_SCHEMA` | 无（使用库默认） | 否 | `config.rs`, `migrate_cli.rs` | 独立 PG schema 隔离；保留 |
| `PROOFMESH_RUST_BIND` | `127.0.0.1:8787`（模板 `8788`） | 否 | `config.rs` | Host 监听地址；保留 |
| `PROOFMESH_RUST_ALLOW_PUBLIC_BIND` | `false` | 否 | `config.rs` | 允许监听非回环网卡的安全确认开关；保留 |
| `PROOFMESH_CAPABILITIES` | 未设=`core-read`（模板=`core`） | 否 | `config/parsing.rs` | 统一路由能力配置（支持 `core`/`core-read`/`goldbach-ops`/`none` 及单项）；保留 |
| `PROOFMESH_RUST_HOST_TOKEN` | 无 | 是（已脱敏） | `config.rs` | Host 级静态管理/Planner 令牌；保留 |
| `PROOFMESH_RUST_MEMBER_TOKENS` | 无 | 是（已脱敏） | `config.rs`, `config/parsing.rs` | 静态成员令牌 `member_id:token:role[,role];...`；保留 |
| `PROOFMESH_ORIGIN` | 无 | 否 | `config.rs` | 浏览器访问来源（OAuth 回调与 Cookie CSRF 校验）；保留 |
| `PROOFMESH_RUST_GITHUB_LOGIN` | `false` | 否 | `config.rs` | 启用 GitHub 登录与会话读取；保留 |
| `PROOFMESH_GITHUB_CLIENT_ID` | 无 | 否 | `config.rs` | GitHub App Client ID（须与 Secret 成对配置）；保留 |
| `PROOFMESH_GITHUB_CLIENT_SECRET` | 无 | 是（已脱敏） | `config.rs` | GitHub App Client Secret（成对配置）；保留 |
| `PROOFMESH_OPEN_REGISTRATION` | 除官方双域名外默认 `false` | 否 | `config.rs` | 是否开放 GitHub 自助注册；保留 |
| `PROOFMESH_TRUST_PROXY_HOPS` | `0` | 否 | `config.rs` | 反向代理可信跳数（限流与来源 IP 解析）；保留 |
| `PROOFMESH_RUST_BACKEND` | `lean` | 否 | `config.rs` | 验证后端标识（`lean` 或 `mock`）；保留 |
| `PROOFMESH_RUST_BACKGROUND_TASKS` | 有库且含 `verifiers` 时为 `true` | 否 | `config.rs` | 启停 Host 后台租约回收与原生验证队列循环；保留 |
| `PROOFMESH_RUST_PUBLIC_DASHBOARD` | `true` | 否 | `config.rs` | 是否允许匿名访问公开大屏只读接口；保留 |
| `PROOFMESH_RUST_PLANNER_CAN_CREATE_TASKS` | `true` | 否 | `config.rs` | 具名 Planner 建题启动默认值（支持在线覆盖）；保留 |
| `PROOFMESH_TOOLKIT_CATALOG` | 无 | 否 | `config.rs` | 受控工具库目录快照路径（供 MCP/HTTP 检索）；保留 |
| `PROOFMESH_IMPORT_SIGNATURE_INDEX` | 无 | 否 | `config.rs` | 导入签名索引文件路径；保留 |

### 3.2 运维、流量、归档、诊断与调优项（36 项）

| 环境变量 | 默认值 | 真实消费点 (`pm-host/src`) | 用途与去向 |
| --- | --- | --- | --- |
| `PROOFMESH_RUST_PG_MAX_CONNECTIONS` | `8`（模板 `16`） | `config.rs`, `migrate_cli.rs` | PG 连接池上限；保留（运维） |
| `PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS` | 无（库默认） | `config.rs`, `migrate_cli.rs` | PG 语句超时毫秒数（`0` 禁用）；保留（运维） |
| `PROOFMESH_RUST_TIMEOUT_SECS` | `30` | `config.rs` | HTTP 请求硬超时秒数；保留（运维） |
| `PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS` | `2` | `config.rs` | 匿名大屏快照缓存秒数（`0..=3600`）；保留（运维） |
| `PROOFMESH_RUST_ALLOW_UNWIRED` | `false` | `config.rs` | 无数据库演示/只读启动开关（须配合静态凭据或 GitHub 登录）；保留（运维） |
| `PROOFMESH_RUST_GITHUB_ENFORCED` | `false` | `config.rs` | 强制旧令牌白名单策略；保留（运维） |
| `PROOFMESH_RUST_L1_SANDBOX` | `remote` | `config.rs` | `/api/health` 上报的 L1 沙箱模式；保留（运维） |
| `PROOFMESH_RUST_UNSAFE_HOST_L1` | `false` | `config.rs` | `/api/health` 上报的非安全本机 L1 标志；保留（运维） |
| `PROOFMESH_RUST_METACOGNITION` | `false` | `config.rs` | `/api/runtime` 与 `/api/web/bootstrap` 暴露的元认知标志；保留（运维） |
| `PROOFMESH_RUST_CLIENT_ARTIFACTS` | `false` | `config.rs` | `/api/runtime` 暴露的客户端制品托管标志；保留（运维） |
| `PROOFMESH_INSTALLER_ORIGIN` | 无（托管制品时回退 `PROOFMESH_ORIGIN`） | `config.rs` | `/api/web/bootstrap` 暴露的客户端安装源 `http(s)://host[:port]`（严格白名单校验，丢弃含凭据/路径/超长值）；保留（运维） |
| `PROOFMESH_BUILD_COMMIT` | 无（回退编译期内嵌 commit / 发布标记） | `config.rs`, `build.rs` | `/api/runtime` 与 `/api/web/bootstrap` 暴露的 7–40 位十六进制提交 SHA（严格白名单校验，绝不回显非法值或秘钥）；保留（诊断） |
| `PROOFMESH_DEPLOYED_AT` | 无（回退发布标记或版本化文件名） | `config.rs` | `/api/runtime` 与 `/api/web/bootstrap` 暴露的 UTC 部署时间（接受 RFC 3339 或 `YYYYMMDDTHHMMSSZ` 并规范化）；保留（诊断） |
| `PROOFMESH_RELEASE_FILE` | 无（自动探测同目录 `pm-host.release` / 上级 `release.json`） | `config.rs`, `config/release.rs` | 显式发布元数据文件绝对路径（上限 16 KiB，仅在显式环境变量未设时补齐 `commit`/`deployed_at`）；保留（诊断） |
| `PROOFMESH_RUST_TIER_OVERRIDES` | 无 | `config.rs` | 全局模型分级覆盖规则；保留（运维） |
| `PROOFMESH_RUST_MEMBER_TIER_OVERRIDES` | 无 | `config.rs`, `config/parsing.rs` | 按成员模型分级覆盖规则；保留（运维） |
| `PROOFMESH_VERIFIER_BASELINE_POLICY` | 无 | `config.rs` | 验证基线准入策略 JSON 路径；保留（运维） |
| `PROOFMESH_RUST_RECLAIM_INTERVAL_SECS` | `5` | `config.rs` | 过期租约回收周期（`1..=300` 秒）；保留（运维） |
| `PROOFMESH_RUST_QUEUE_POLL_MS` | `1000` | `config.rs` | 队列唤醒兜底轮询周期（`50..=30000` 毫秒）；保留（运维） |
| `PROOFMESH_RUST_WORKER_STALE_SECS` | `90` | `config.rs` | Worker 离线判定窗口（`1..=3600` 秒）；保留（运维） |
| `PROOFMESH_RUST_JOB_LEASE_TTL_SECS` | `60` | `config.rs` | 验证作业租约 TTL（`1..=3600` 秒）；保留（运维） |
| `PROOFMESH_RUST_MCP_LEASE_TTL_SECS` | `1800` | `config.rs` | MCP 节点认领租约 TTL（`60..=86400` 秒）；保留（运维） |
| `PROOFMESH_RUST_MAX_ACTIVE_LEASES_PER_MEMBER` | 无上限 | `config.rs` | 单成员活跃租约硬上限；保留（运维） |
| `PROOFMESH_RUST_PATROL_INTERVAL_SECS` | 无（不启动） | `config.rs` | 结果巡检后台周期（`1..=86400` 秒，单副本启用）；保留（运维） |
| `PROOFMESH_TRAFFIC_MODE` | `observe` | `config/parsing.rs` | 查询限流模式（`off` / `observe` / `enforce`）；保留（流量） |
| `PROOFMESH_TRAFFIC_MEMBER_BPS` | `262144` | `config/parsing.rs` | 单成员每秒字节配额；保留（流量） |
| `PROOFMESH_TRAFFIC_GLOBAL_BPS` | `4194304` | `config/parsing.rs` | 进程全局每秒字节配额；保留（流量） |
| `PROOFMESH_TRAFFIC_REQUEST_UNITS_PER_SEC` | `4` | `config/parsing.rs` | 查询单位每秒补充速率；保留（流量） |
| `PROOFMESH_TRAFFIC_BURST_SECONDS` | `8` | `config/parsing.rs` | 令牌桶突发容忍秒数；保留（流量） |
| `PROOFMESH_TRAFFIC_DAILY_BYTES` | `0`（关闭） | `config/parsing.rs` | 可选 UTC 每日查询字节上限；保留（流量） |
| `PROOFMESH_EVENT_CONSUMER` | `0` | `main.rs` | 启用事件外发归档消费者（须配 `PROOFMESH_ARCHIVE_DIR`）；保留（归档） |
| `PROOFMESH_ARCHIVE_DIR` | 无 | `checkpoint_sink.rs` | 本地持久化事件归档目录（Unix）；保留（归档） |
| `PROOFMESH_ARCHIVE_BUDGET_BYTES` | 内置默认 | `checkpoint_sink.rs` | 事件归档磁盘预算字节上限；保留（归档） |
| `PROOFMESH_CHECKPOINT_LOG` | `false` | `checkpoint_sink.rs`（经 `pm_domain` 常量） | 启用 JSONL 检查点诊断日志；保留（诊断） |
| `PROOFMESH_CHECKPOINT_LOG_PATH` | stderr | `checkpoint_sink.rs`（经 `pm_domain` 常量） | 检查点日志输出文件路径；保留（诊断） |
| `PROOFMESH_CHECKPOINT_SLOW_MS` | `200` | `checkpoint_sink.rs`（经 `pm_domain` 常量） | 慢阶段标记阈值（毫秒）；保留（诊断） |

### 3.3 课题适配器项（Goldbach，15 项 — 归属 D 包 / `#877`）

> 下列键当前仍由 `pm-host` 读取以保持 Goldbach 线上同步兼容；待 D 包将 Goldbach 同步逻辑迁入独立外部适配器后，再由适配器统一接管并从核心移除。**不配置这些键时，平台不触发任何 Goldbach 外连或后台轮询。**

| 环境变量 | 默认值 | 敏感值 | 真实消费点 (`pm-host/src`) | 迁移去向 |
| --- | --- | --- | --- | --- |
| `GOLDBACH_SITE` | `https://www.goldbach.tech` | 否 | `config.rs`, `gateway_dispatch.rs`, `gateway_status.rs`, `sync_cli.rs`, `upload_recovery.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_GOLDBACH_SENDER` | 无 | 否 | `gateway_dispatch.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_REPORT_SECRET` | 无 | 是 | `proofmesh_report.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_RUST_GOLDBACH_CLI` | 无 | 否 | `config.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_RUST_GOLDBACH_STATE_DIR` | 无 | 否 | `config.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS` | 无（关闭） | 否 | `config.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_RUST_GOLDBACH_SYNC_STAGING_ALLOW` | 空 | 否 | `config.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_RUST_GOLDBACH_ACCEPT_INTERVAL_SECS` | 无（关闭） | 否 | `config.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_RUST_GOLDBACH_GAPS_FILE` | 无 | 否 | `config.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_RUST_GOLDBACH_GAPS_REVISION` | 无 | 否 | `config.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_RUST_GOLDBACH_IMPORT_INTERVAL_SECS` | 无（关闭） | 否 | `config.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_RUST_GOLDBACH_IMPORT_PROGRAMS` | 空 | 否 | `config.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_RUST_GOLDBACH_IMPORT_TRACKS` | 空 | 否 | `config.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_RUST_GOLDBACH_IMPORT_MIN_POINTS` | `0` | 否 | `config.rs` | 随 D 包迁入 Goldbach 外部适配器 |
| `PROOFMESH_RUST_GOLDBACH_IMPORT_MAX` | `25` | 否 | `config.rs` | 随 D 包迁入 Goldbach 外部适配器 |

### 3.4 历史兼容与迁移过渡项（8 项）

| 环境变量 | 替代配置 | 兼容行为与告警 | 计划退役窗口 |
| --- | --- | --- | --- |
| `PROOFMESH_RUST_ROUTES` | `PROOFMESH_CAPABILITIES` | 继续支持，启动输出 `WARN` 提示迁移；被 `PROOFMESH_CAPABILITIES` 覆盖 | 完成线上环境文件迁移后的下一小版本 |
| `PROOFMESH_RUST_TAKEOVER` | `PROOFMESH_CAPABILITIES` | 继续支持（允许空串），启动输出 `WARN` 提示迁移 | 同上 |
| `PROOFMESH_RUST_NATIVE_VERIFICATION` | 已默认内置（用 `PROOFMESH_RUST_BACKGROUND_TASKS=0` 关后台） | 设为 `1/true` 时输出 `WARN`；设为 `0/false` 直接拒绝启动 | 完成部署清理后移除 |
| `PROOFMESH_DB_SCHEMA` | `PROOFMESH_RUST_PG_SCHEMA` | 未设新键时兜底并输出 `WARN`；两键冲突直接拒绝启动 | 兼容旧迁移工具过渡期结束 |
| `PROOFMESH_TOKEN` | `PROOFMESH_RUST_HOST_TOKEN` | 未设新键时作为 Host 令牌兜底（注意勿与 Worker 环境混用） | Python 旧脚本退役后移除 |
| `PROOFMESH_TOKENS` | `PROOFMESH_RUST_MEMBER_TOKENS` | JSON 名册兜底（当 `PROOFMESH_RUST_MEMBER_TOKENS` 未设） | 同上 |
| `PROOFMESH_TOKENS_FILE` | `PROOFMESH_RUST_MEMBER_TOKENS` 或数据库成员表 | 0600 JSON 名册文件兜底 | 同上 |
| `DATABASE_URL` | `PROOFMESH_DATABASE_URL` | 仅 `pm-host --migrate` / `--replay-events` 兜底 | 长期低成本兼容（标准 PG 习惯） |
