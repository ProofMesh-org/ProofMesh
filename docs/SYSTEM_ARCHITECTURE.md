# 系统架构真相源（四仓边界 · 冷热分界 · 数据与门禁）

> 本文只写**跨仓刚性边界与已定决策**，不写实现细节。黑板状态机、租约、MCP 工具与
> 验证/合并契约见 [ARCHITECTURE.md](ARCHITECTURE.md)（保留原有契约细节，仅把已随 #387
> 删除的命令与模块改标为退役）。
> 路线图编号以 #312 当前正文为准；本文对应 `dev`，改动需随中控地图同步。

## 1. 拓扑

```text
浏览器 React 19 静态产物 / 成员 CLI / MCP stdio / 独立 pm-worker
        │  前两者经 Nginx/Caddy；pm-worker 连接独立 ProofMesh-Verifier 服务
        ▼
ProofMesh Host = rust/crates/pm-host（唯一装配点）
     ├── pm-router   Axum 路由、鉴权提取、ETag、错误映射
     ├── pm-service  分域业务编排、权限守卫、MCP 状态机（零入站 HTTP 框架 / 零 SQL 驱动，出站适配器经 trait 隔离）
     └── pm-data     sqlx 0.8 连接池、Repository、SKIP LOCKED 队列
        │
        ├──► PostgreSQL 16（唯一 Schema 真相源）
        └──► goldbach_gateway.py（出站提交网关，Python 运行时）→ 官方平台
```

`proofmesh/server.py`、`service.py` 等 Python 控制面及旧版上游 fallback 代理均已随 #387 退役，控制面只有 `pm-host` 一套原生实现，
不存在与 Python Host 并行的第二条写入路径。所有在线 HTTP/MCP 与 GitHub OAuth 路由均由 `pm-host` 按 `PROOFMESH_CAPABILITIES` 原生承接，未挂载的能力组返回 HTTP 404 `route_not_taken_over`，已退役的旧入口返回 HTTP 404 `route_retired`（见 `deploy/pm-host.env.example`）。
对外 HTTP/MCP 契约由 `check-host-contract` 黑盒对拍与工作区 PG16 契约测试保障（#326）。

## 2. 四仓职责

| 仓 | 承担 | 明确不做 |
| :--- | :--- | :--- |
| `ProofMesh`（本仓） | 无头控制面：HTTP/MCP、鉴权、租约、验证队列与合并，实现为 `rust/crates/pm-host`（Python Host 已于 #387 删除）；按锁定的 ProofMesh-Verifier 提交打包 `pm-worker` 发布物，维护 Verifier 镜像契约与 `goldbach-gateway` | 页面渲染；成员安装器；不得把冷域分析塞进热路径 |
| `proofmesh-web` | React 19 + TypeScript，构建为**纯静态产物**，由 Nginx/Caddy 托管 | 不做 BFF/SSR，不持有会话真相，不直连数据库 |
| `proofmesh-client` | 成员 CLI、MCP stdio 代理、安装器、本机 Worker 服务编排 | 不实现业务状态机，不自行发放租约，不绕过 `/mcp` 直连 DB |
| `proofmesh-daemon` | 服务端部署与打包：`db`+`host`+`web` 的 Compose 编排与 entrypoint/bootstrap、Host 与控制台镜像配方；用户端 verifier 的部署定义在 `proofmesh-client` 的 `deploy/verifier/` | 不实现引擎、前端或客户端代码；不生成成员/verifier 凭据（只打印 Host 管理令牌） |

## 3. Rust / Python 冷热分界

Rust `pm-host` 提供 HTTP 和 MCP 控制面。#387 删除了本仓的 Python HTTP Host 源码。
仍需转发的请求由部署方提供的独立兼容服务处理。路由是否启用取决于
[`HostConfig`](../rust/crates/pm-host/src/config.rs) 和 [Host 装配](../rust/crates/pm-host/src/wiring.rs)。

| 阶段 | 迁入 Rust 的热面 | 中控单号 |
| :--- | :--- | :--- |
| Phase 0 | 5-crate 底座、分层门禁、`ci-rust.yml`（已完成） | #313 |
| Phase 1 | 6 条只读热路由 `/api/health`、`/api/runtime`、`/api/cluster/live`、`/api/models/tiers`、`/api/site-notices`、`/api/tasks` + 统一鉴权/ETag，其余透明 fallback（#316 实现已由 #357 合入 `dev`；#317 闭环验收进行中）；独立 `pm-bench` 黑盒压测/对拍 crate（#317，见 §5） | #316 / #317 |
| Phase 2 | Verifier 写热面：`/api/verifiers/*`、`/metrics`、`SKIP LOCKED` 队列、`LISTEN/NOTIFY`、单活回收（原 #285 已关闭并收编至此） | #346 / #347 |
| Phase 3 | MCP 核心状态机：`/mcp` 按工具粒度路由/Fallback、`lease_epoch` 乐观锁 CAS、升序行锁 | #348 |
| Phase 4 | GitHub Web、设备授权、账号管理、邀请和管理员接口均有原生实现。Schema 迁移由 `pm-host --migrate` 执行 | #349 / #387 |

### 原生路由与独立组件职责

- HTTP 路由按 `PROOFMESH_CAPABILITIES`（兼容旧 `PROOFMESH_RUST_ROUTES`）分能力组在 `pm-router` 原生挂载，GitHub 登录、账号与管理员接口配置见[部署指南](OPERATIONS_AND_DEPLOYMENT.md#github-登录与旧-token-迁移)；未挂载的能力组返回 HTTP 404 `route_not_taken_over`，已退役路由返回 `404 route_retired`。
- MCP 先按角色和权限列出 15 个规范正交工具（`pm-service/src/mcp/catalog.rs`），再按 [Host 路由配置](../rust/crates/pm-host/src/wiring.rs) 和[分派器](../rust/crates/pm-service/src/mcp/mod.rs)原生执行（`inspect_task` / `get_task_overview`、`save_checkpoint`、`decompose_node` 等均由 Rust 原生处理）；已退役的探索、反思、红队与离线工具库工具不再提供。
- 发布工作流的 [Participant 集成脚本](../scripts/e2e_participant.py) 直接运行原生 `pm-host --migrate` 与独立 `pm-verifier-server` + `pm-worker` 完成端到端验收，不再依赖任何历史 Python Host。
  [原生 PG 测试](../scripts/run_native_pg_tests.sh)在无 Python 容器中运行，覆盖 Rust 工作区 PG16 契约。
- 独立 Worker 负责 Lean 编译和公理检查。Worker 是静态 Rust 二进制 `pm-worker`，源码与独立验证服务同在 [ProofMesh-Verifier](https://github.com/ProofMesh-org/ProofMesh-Verifier)（本仓按 `tests/cross_repo/workbenches-v1.json` 的 `verifier.commit` 锁定版本），随 `build-host.yml` 发布包和参与者镜像分发；Python Worker 已随 #1014 退役，内置验证队列已随 #1037 摘除。

## 4. 单一 PostgreSQL 16 Schema 真相源

- DDL 与有序迁移统一由 `proofmesh/schema/sql/manifest.json` 引用的版本化 SQL 定义。
  `pm-schema-bundle` 生成 Rust Host 内嵌制品，Python 兼容入口读取同一批资源。
- 全 Workspace 只允许 `sqlx = "0.8"`（`rust/Cargo.toml` 的 workspace 依赖）与
  `pm-data::PgPoolHandle`；禁止 `tokio-postgres`、`deadpool-postgres` 等第二驱动/平行连接池。
- 迁移 `0019`、`0020`、`0021` 依次移除参与者预算清理、摘要变更记录和 Worker 槽位释放触发器。
  Rust 必须在业务状态变更的同一事务内显式执行对应操作。仅离开 `CLAIMED` 的作业释放槽位，
  每条恰好释放一次。批量处理先锁定相关任务和作业，再按 `worker_id` 升序汇总扣减
  `verifier_workers.active_jobs`。切换与回滚须保持唯一写入方，详见[触发器与事务收口说明](TRIGGER_AND_TX_CONVERGENCE.md)。
- 删列/改列顺序固定：先改 Rust 读路径 → 过 `ci-rust.yml` 的 PG 16 契约测试 →
  再在 SQL 清单追加迁移删列（如 `github_policy.legacy_deadline`）。禁止先删后改。

## 5. Rust 物理分层

```text
pm-domain  ←  pm-data  ←  pm-service  ←  pm-router
（纯类型）    （sqlx）     （业务/MCP）    （Axum 契约）
                  ▲            ▲             ▲
                  └────────────┴─────────────┘
                        pm-host（唯一装配点）

pm-bench：独立黑盒压测/对拍 crate，只走 HTTP，不依赖任何内部层与 DB 驱动
```

箭头即唯一允许的依赖方向；反向依赖与源码级 `use` 由 `check-rust-layers` 在 CI 拒绝。
**任何新 crate（如队列 crate）必须同步登记进 `check-rust-layers`** 的
`BOUNDARIES`（核心层另需 `REQUIRED`），并保证 `--self-test` 通过，否则 `ci-rust.yml` 失败。

实现与规则表位于 `rust/tools/pm-tools/src/bin/check-rust-layers.rs`。命令、正反样本和退出码见 [Rust 开发手册](../rust/README.md#layer-checker-contract-498)。

## 6. 分支与 CI 门禁

日常开发与 PR 一律以 `dev` 为目标分支，`main` 只接收里程碑验收后的合并；禁止直接向 `main` 提交。

| 工作流 | 覆盖 | 阻断条件 |
| :--- | :--- | :--- |
| `ci.yml` | Python 3.11/3.13（另跑 Windows 3.12）+ PostgreSQL 16 服务：`pytest -q`、`check-verifier-image`、`check-rust-layers`（含 `--self-test`）、`python -m proofmesh.cli --version` | pytest、Verifier 镜像契约或分层检查失败 |
| `ci-rust.yml` | `check-rust-layers`（含 `--self-test`）、`cargo fmt --check`、`clippy -D warnings`、`cargo test --workspace`（含 PG 16 契约）、按 workspace `rust-version` 用 `cargo +<msrv> check --locked` 校验 MSRV（#368） | 分层越界、格式、lint、PG 契约或 MSRV 任一失败 |
| `deploy-staging.yml` | `dev` push / PR / 手动：先在 PostgreSQL 16 上跑 `pytest` 与分层、镜像检查，再经 `build-host.yml` 构建静态 `pm-host` 与 `pm-worker`（musl）发布包；仅非 PR 的 `dev` push 用 SSH 部署预发，最后对 `/api/runtime`、`/api/cluster/live` 做外部健康检查 | 契约、分层、构建或部署后健康检查失败 |
| `participant-image.yml` | 推 `verifier-image-v1-*` tag 时用原生 amd64/arm64 runner 构建 Lean 4.36 + Mathlib 基础层镜像（`deploy/Dockerfile.verifier --target participant`），仅发布不可变 `verifier-image-v1-*` 标签与索引 digest 供 `deploy/verifier/Dockerfile` 复用；旧 `:participant-v1` 提升别名已退役（DEC-29），唯一参与者发布通道为 `participant-v3.yml`（`participant-v3.x.y` / `:participant-v3`）；`verify-anonymous` 匿名核验 `linux` 双架构集合为 `amd64` + `arm64` | 双架构缺失、索引平台不符或包不可匿名访问 |

`basic`/`heavy` 两档没有 CI 流水线：构建、推送与 digest 记录都是人工动作，命令见
[Verifier 镜像发布](IMAGE_RELEASE.md#两档镜像basic-与-heavy手动构建)。`participant-image.yml`
是当前唯一在跑的镜像流水线。

结论：能改 schema 的只有 Python 迁移；能改分层规则的只有 `check-rust-layers`；
跨仓契约的最终裁判是黑盒对拍与上述四个工作流，而不是某一侧的实现细节。
