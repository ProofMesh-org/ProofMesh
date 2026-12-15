# 系统架构真相源（四仓边界 · 冷热分界 · 数据与门禁）

> 本文只写**跨仓刚性边界与已定决策**，不写实现细节。黑板状态机、租约、MCP 工具与
> 验证/合并契约见 [ARCHITECTURE.md](ARCHITECTURE.md)（保留原有契约细节，仅把已随 #387
> 删除的命令与模块改标为退役）。
> 路线图编号以 #312 当前正文为准；本文对应 `dev`，改动需随中控地图同步。

## 1. 拓扑

```text
浏览器 React 19 静态产物 / 成员 CLI / MCP stdio / 独立 worker.pyz
        │  前两者经 Nginx/Caddy；worker.pyz 以 --url 直连 Host
        ▼
ProofMesh Host = rust/crates/pm-host（唯一装配点）
     ├── pm-router   Axum 路由、鉴权提取、ETag、错误映射
     ├── pm-service  分域业务编排、权限守卫、MCP 状态机（零 SQL / 零 HTTP）
     └── pm-data     sqlx 0.8 连接池、Repository、SKIP LOCKED 队列
        │
        ├──► PostgreSQL 16（唯一 Schema 真相源）
        └──► goldbach_gateway.py（出站提交网关，Python 运行时）→ 官方平台
```

`proofmesh/server.py`、`service.py` 等 Python 控制面已随 #387 删除，控制面只有 `pm-host` 一套实现，
不存在与 Python Host 并行的第二条写入路径。`pm-host` 仍保留可选的上游代理：设置
`PROOFMESH_FALLBACK_UPSTREAM`（仅回环地址）时把未接管路由转发给该上游，未配置时返回
404 `route_not_taken_over`；冷域与 GitHub OAuth 允许托管在本仓之外（见 `deploy/pm-host.env.example`）。
对外 HTTP/MCP 契约不因迁移改变，验收以 `check-host-contract` 黑盒对拍为准（#326）。

## 2. 四仓职责

| 仓 | 承担 | 明确不做 |
| :--- | :--- | :--- |
| `ProofMesh`（本仓） | 无头控制面：HTTP/MCP、鉴权、租约、验证队列与合并，实现为 `rust/crates/pm-host`（Python Host 已于 #387 删除）；产出 `worker.pyz`、Verifier 镜像契约与 `goldbach-gateway` | 页面渲染；成员安装器；不得把冷域分析塞进热路径 |
| `proofmesh-web` | React 19 + TypeScript，构建为**纯静态产物**，由 Nginx/Caddy 托管 | 不做 BFF/SSR，不持有会话真相，不直连数据库 |
| `proofmesh-client` | 成员 CLI、MCP stdio 代理、安装器、本机 Worker 服务编排 | 不实现业务状态机，不自行发放租约，不绕过 `/mcp` 直连 DB |
| `proofmesh-daemon` | 服务端部署与打包：`db`+`host`+`web` 的 Compose 编排与 entrypoint/bootstrap、Host 与控制台镜像配方；用户端 verifier 的部署定义在 `proofmesh-client` 的 `deploy/verifier/` | 不实现引擎、前端或客户端代码；不生成成员/verifier 凭据（只打印 Host 管理令牌） |

## 3. Rust / Python 冷热分界

热面（控制面）现由 Rust `pm-host` 提供；冷域（计算与外部集成）留在 Python 的只剩 Worker 闭环与
Goldbach 外联/网关（见 `AGENTS.md`）。下表是迁移历史：Phase 1–3 的路由已由 `pm-host` 原生提供，
Phase 4 的账号/管理面与 GitHub OAuth 尚无原生路由，按 fallback 处理。

| 阶段 | 迁入 Rust 的热面 | 中控单号 |
| :--- | :--- | :--- |
| Phase 0 | 5-crate 底座、分层门禁、`ci-rust.yml`（已完成） | #313 |
| Phase 1 | 6 条只读热路由 `/api/health`、`/api/runtime`、`/api/cluster/live`、`/api/models/tiers`、`/api/site-notices`、`/api/tasks` + 统一鉴权/ETag，其余透明 fallback（#316 实现已由 #357 合入 `dev`；#317 闭环验收进行中）；独立 `pm-bench` 黑盒压测/对拍 crate（#317，见 §5） | #316 / #317 |
| Phase 2 | Verifier 写热面：`/api/verifiers/*`、`/metrics`、`SKIP LOCKED` 队列、`LISTEN/NOTIFY`、单活回收（原 #285 已关闭并收编至此） | #346 / #347 |
| Phase 3 | MCP 核心状态机：`/mcp` 按工具粒度路由/Fallback、`lease_epoch` 乐观锁 CAS、升序行锁 | #348 |
| Phase 4 | 账号/管理面迁移、Schema 迁移交接、`server.py`/`service.py` 退役（后两者已由 #387 删除，账号/管理面仍按 fallback 处理） | #349 / #387 |

**不提前重写**（Phase 1–3 禁止顺手 Rust 化）：`worker.py`/`verifier.py`（打包为 `worker.pyz`）、
`goldbach_gateway.py`、`goldbach_sync.py`。
判断标准：读热面与状态机才迁；编译、分析、外部同步只在 Python 侧演进。
`reflector.py`、`redteam.py`、`exploration.py` 等冷域分析实现已随 #387 从本仓删除，不再是
"留在 Python"的对象；`pm-service` 对这些 MCP 工具只保留 fallback 路由。

## 4. 单一 PostgreSQL 16 Schema 真相源

- DDL 与有序迁移统一由 `proofmesh/schema/sql/manifest.json` 引用的版本化 SQL 定义。
  `pm-schema-bundle` 生成 Rust Host 内嵌制品，Python 兼容入口读取同一批资源。
- 全 Workspace 只允许 `sqlx = "0.8"`（`rust/Cargo.toml` 的 workspace 依赖）与
  `pm-data::PgPoolHandle`；禁止 `tokio-postgres`、`deadpool-postgres` 等第二驱动/平行连接池。
- `summary_on_*`、`clear_participant_budget`、`release_verifier_slot` 等触发器由
  `proofmesh/schema/sql/base/triggers.sql` 定义、随 schema 引导安装，**归 DB 维护**。Rust 写 SQL
  不得再扣 `active_jobs` 或再清预算——双扣按 P0 事故处理。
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
| `ci.yml` | Python 3.11/3.13（另跑 Windows 3.12）+ PostgreSQL 16 服务：`pytest -q`、`pm-tools build-worker` 打包、`check-verifier-image`、`check-rust-layers`（含 `--self-test`）、`python -m proofmesh.cli --version` | pytest、打包、Verifier 镜像契约或分层检查失败 |
| `ci-rust.yml` | `check-rust-layers`（含 `--self-test`）、`cargo fmt --check`、`clippy -D warnings`、`cargo test --workspace`（含 PG 16 契约）、按 workspace `rust-version` 用 `cargo +<msrv> check --locked` 校验 MSRV（#368） | 分层越界、格式、lint、PG 契约或 MSRV 任一失败 |
| `deploy-staging.yml` | `dev` push / PR / 手动：先在 PostgreSQL 16 上跑 `pytest` 与分层、镜像检查，再构建静态 `pm-host`（musl）与 `worker.pyz` 发布包；仅非 PR 的 `dev` push 用 SSH 部署预发，最后对 `/api/runtime`、`/api/cluster/live` 做外部健康检查 | 契约、分层、构建或部署后健康检查失败 |
| `participant-v3.yml` | [Client v3 参与者镜像](IMAGE_RELEASE.md#client-v3-参与者验证镜像)在 amd64 和 arm64 上用 Compose 验收本人和共享草稿 | 自检失败、遗漏应领取的草稿或误领范围外的作业 |
| `participant-image.yml`（旧版） | 推 `verifier-image-v1-*` tag 时用原生 amd64/arm64 runner 构建参与者镜像（`--target participant`），仅发布 `verifier-image-v1-*` 候选。人工触发提升并核验实测索引摘要后才更新 `participant-v1`；`verify-anonymous` 匿名读镜像索引，`linux` 架构集合必须恰好是 `amd64` + `arm64` | 双架构缺失、索引平台不符或包不可匿名访问 |

`basic`/`heavy` 两档没有 CI 流水线：构建、推送与 digest 记录都是人工动作，命令见
[Verifier 镜像发布](IMAGE_RELEASE.md#两档镜像basic-与-heavy手动构建)。

结论：能改 schema 的只有 Python 迁移；能改分层规则的只有 `check-rust-layers`；
跨仓契约的最终裁判是黑盒对拍与上述工作流，而不是某一侧的实现细节。
