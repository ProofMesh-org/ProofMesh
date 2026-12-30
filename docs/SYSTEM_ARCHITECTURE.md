# 系统架构真相源（四仓边界 · 数据与门禁）

> 本文只写**跨仓刚性边界与已定决策**，不写实现细节。黑板领域模型、租约、外部验证器派发与合并契约见 [ARCHITECTURE.md](ARCHITECTURE.md)；HTTP/MCP 接口契约见 [INTERFACE_CONTRACT.md](INTERFACE_CONTRACT.md)。

## 1. 拓扑

```text
浏览器 React 19 静态产物 / 成员 CLI / MCP stdio / 研究台适配器
        │  （经 Nginx/Caddy 同域反代或直连）
        ▼
ProofMesh Host = rust/crates/pm-host（唯一控制面与装配点）
     ├── pm-router   Axum HTTP/MCP 路由、鉴权提取、ETag、错误脱敏
     ├── pm-service  分域业务编排、权限守卫、MCP 状态机（零入站 HTTP 框架 / 零 SQL 驱动，出站适配器经 trait 隔离）
     └── pm-data     sqlx 0.8 连接池、Repository、外部验证桥接与事务状态机
        │
        ├──► PostgreSQL 16（唯一 Schema 真相源，由 pm-host --migrate 维护）
        └──► ProofMesh-Verifier（独立服务 + pm-worker）→ Lab Runner / Lean 4 容器
```

`proofmesh/server.py`、`service.py` 等 Python 控制面已随 #387 删除，控制面只有纯 Rust `pm-host` 一套实现，不存在第二条写入路径或兼容转发上游；未启用或未匹配的路由直接返回 `404 route_not_taken_over`（`/api/v4/projects` 未启用时返回 `404 project_route_not_found`，已退役旧入口返回 `404 route_retired`）。研究台领域逻辑与专属存储留在独立仓库，通过 `/api/v4/projects`（见 [PROJECT_WORKBENCHES.md](PROJECT_WORKBENCHES.md)）和 [Lab Runner Contract v1](LAB_RUNNER_CONTRACT.md) 与主控面解耦；成员验证由独立 [ProofMesh-Verifier](https://github.com/ProofMesh-org/ProofMesh-Verifier) 执行（主仓按 `tests/cross_repo/workbenches-v1.json` 锁定 `verifier.commit`）。

## 2. 跨仓与组件职责

| 组件 / 仓 | 承担 | 明确不做 |
| :--- | :--- | :--- |
| `pm-host`（本仓控制面） | 纯 Rust 无头控制面：HTTP/MCP、GitHub OAuth 与 `pmt_` PAT、租约、合并拼装、`/api/v4/projects` 研究台协作、`external_verification_jobs` 派发与对账 | 页面渲染；内置验证队列或直连执行不可信学科脚本 |
| `proofmesh/schema/sql/` + `pm-schema-bundle` | 唯一 PG16 DDL 与迁移源（`manifest.json` 定义基础表，自动扫描 `migrations/*.sql`），由 `pm-data/build.rs` 编译期内嵌进 `pm-host`，通过 `pm-host --migrate` 执行 | 不由外部脚本或 Python 兼容入口绕过变更库结构 |
| `ProofMesh-Verifier`（独立仓） | 统一队列服务（`pm-verifier-server`）与静态 `pm-worker`，负责 Lean 4 编译（含草稿与正式验证）、公理检查、L2 预检与回执签名 | 不直连 PM 数据库，不自行写入证明树或复核状态 |
| `proofmesh-web` | React 19 + TypeScript 构建为**纯静态产物**，由 Caddy/Nginx 托管 | 不做 BFF/SSR，不持有会话真相，不直连数据库 |
| `proofmesh-client` | 成员 CLI、MCP stdio 代理、安装器、本地容器编排 | 不实现业务状态机，不自行发放租约，不绕过 `/mcp` 直连 DB |
| `proofmesh-daemon` / 研究台适配器 | 服务端 Compose/镜像编排；学科研究台通过 `/api/v4/projects` 与 `runner-v1` 接入 | 不内置于 `pm-host` 热路径，不共享数据库凭据 |

## 3. 单一 PostgreSQL 16 Schema 与触发器收口

- DDL 与有序迁移统一由 `proofmesh/schema/sql/`（`manifest.json` 基础表定义 + 自动扫描的 `migrations/*.sql`）维护，`pm-data/build.rs` 调用 `pm-schema-bundle` 校验已发布冻结迁移并在编译期写入 Cargo `$OUT_DIR/schema_bundle.json` 内嵌进 `pm-host`（不在源码树提交生成物），由 `pm-host --migrate` 单事务执检与升级。
- 全 Workspace 只允许 `sqlx = "0.8"`（`rust/Cargo.toml`）与 `pm-data::PgPoolHandle`；禁止 `tokio-postgres`、`deadpool-postgres` 等第二驱动/平行连接池。
- 业务副作用触发器与表演进：迁移 `0019`、`0020`、`0021` 已将三族业务副作用触发器收口至显式 Rust 事务；迁移 `0026` 整体退役内置验证表（含 `verifier_workers` 等 21 张表与 `worker_slots.rs`），外部派发改为 `external_verification_jobs`（`0028`/`0030`/`0040`/`0047`/`0048`）；迁移 `0036`–`0038` 删除了 `node_summary_changes`（由 `pm-data/src/repo/live_cache/` 无触发器 MVCC 缓存替代）、历史协作表、`node_event_outbox`、`capture_verification_result` 触发器及 5 张 `exploration_*` 表；迁移 `0012`（计分账本仅追加/禁止 `TRUNCATE`）与 `0031`/`0033`（`/api/v4/projects` 派发守卫）永久保留 6 个数据库层防篡改与并发不变式守卫触发器。完整台账见 [TRIGGER_AND_TX_CONVERGENCE.md](TRIGGER_AND_TX_CONVERGENCE.md)。
- 删列/改列顺序固定：先改 Rust 读路径 → 过 `ci-rust.yml` 的 PG 16 契约测试 → 再追加迁移删列。严禁修改已发布的历史迁移。

## 4. Rust 物理分层

```text
pm-domain  ←  pm-data  ←  pm-service  ←  pm-router
（纯类型）    （sqlx）     （业务/MCP）    （Axum 契约）
                  ▲            ▲             ▲
                  └────────────┴─────────────┘
                        pm-host（唯一装配点）

pm-bench：独立黑盒压测/对拍 crate，只走 HTTP，不依赖任何内部层与 DB 驱动
```

箭头即唯一允许的依赖方向；反向依赖与源码级 `use` 由 `check-rust-layers` 在 CI 拒绝。**任何新 crate 必须同步登记进 `check-rust-layers`** 的 `BOUNDARIES`（核心层另需 `REQUIRED`），并保证 `--self-test` 通过。实现位于 `rust/tools/pm-tools/src/bin/check-rust-layers.rs`，命令见 [Rust 开发手册](../rust/README.md#layer-checker-contract-498)。

## 5. 分支与 CI 门禁

日常开发与 PR 一律以 `dev` 为目标分支，`main` 只接收里程碑验收后的合并；禁止直接向 `main` 提交。

| 工作流 | 覆盖 | 阻断条件 |
| :--- | :--- | :--- |
| `ci.yml` | Ubuntu（Python 3.11/3.13）+ Windows（3.12）+ PG16：`pytest -q`、`pm-tools --lib deleted_helpers`、`deployment`（Ubuntu 下用固定 Caddy 2.11.9 跑 `--include-ignored`）、`check-verifier-image`、`check-rust-layers`（含 `--self-test`）与 `skeleton-lean` | 任一测试、部署模板、镜像契约或分层检查失败 |
| `ci-rust.yml` | `pm-schema-bundle` 双次构建逐字节比对、`check-rust-layers`（含 `--self-test`）、`python_residual`、`cargo fmt --check`、`clippy -D warnings`、`cargo test --workspace`（含 PG16 契约）、`scripts/run_native_pg_tests.sh`（无 Python 容器）与 MSRV `cargo check` | Schema 漂移、分层越界、原生运行时依赖越界、格式、lint、PG16 套件或 MSRV 任一失败 |
| `deploy-staging.yml` | `dev` push / PR / 手动：`pytest -q`、`check-rust-layers`、`check-verifier-image`、`build-host.yml`（musl 静态 `pm-host` + `pm-worker`）及 `ci-rust.yml`；非 PR `dev` push 经 SSH 部署预发并执行 `scripts/staging_smoke.sh` | 契约、构建、Rust CI 或外部健康检查失败 |
| `participant-image.yml` | 推 `verifier-image-v1-*` tag 时用原生 amd64/arm64 runner 构建 Lean 4.36 + Mathlib 基础层镜像（`deploy/Dockerfile.verifier --target participant`），仅发布不可变 `verifier-image-v1-*` 标签与索引 digest 供 `deploy/verifier/Dockerfile` 复用；旧 `:participant-v1` 提升别名已退役（DEC-29），唯一参与者发布通道为 `participant-v3.yml`（`participant-v3.x.y` / `:participant-v3`）；`verify-anonymous` 匿名核验 `linux` 双架构集合为 `amd64` + `arm64` | 双架构缺失、索引平台不符或包不可匿名访问 |

`basic`/`heavy` 两档无 CI 流水线：构建、推送与 digest 记录均为人工动作，见 [Verifier 镜像发布](IMAGE_RELEASE.md#两档镜像basic-与-heavy手动构建)。

结论：能改 schema 的只有 `proofmesh/schema/sql/` 迁移与 `pm-schema-bundle`；能改分层规则的只有 `check-rust-layers`；跨仓契约的最终裁判是黑盒检查与上述工作流。
