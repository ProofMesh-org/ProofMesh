# Rust 架构标准与最小模块样板

本文以 `dev` 的 `3fa7b82` 为基线，适用于控制面新增和修改的用例。先按现有三层落地，再对照[门禁实现](../rust/tools/pm-tools/src/bin/check-rust-layers/boundaries.rs)和[现存例外](../rust/architecture.toml)检查改动。涉及跨仓职责时参阅[系统架构](SYSTEM_ARCHITECTURE.md)。

## 现行边界

三层指职责分工。一个功能通常只需在现有 crate 内增加模块。

| 位置 | 放在这里 | 留给其他层 |
| --- | --- | --- |
| 领域与存储 | `pm-domain` 定义类型、纯校验和 `DomainError`。`pm-data` 依赖领域层，定义仓储接口并用 sqlx 实现 PostgreSQL 事务 | 领域规则不读环境、不做 I/O。仓储不依赖 HTTP 或服务层 |
| 用例 | `pm-service` 接收身份和领域请求，判断业务权限，调用仓储，编排共用操作 | 不写 SQL，不引入 Axum，不反向调用路由 |
| 接口 | `pm-router` 提取 HTTP 凭据、解析路径与请求体，调用服务，转换响应与错误 | 不直接访问 `pm-data` 或数据库，不复制业务规则 |

`pm-host` 是装配入口，负责配置、连接池、服务和路由注册。`pm-bench` 从外部通过 HTTP 对拍，不链接内部层或数据库驱动。其余成员见 [Cargo 工作区](../rust/Cargo.toml)。

- 新功能和单一课题优先复用现有模块。新增 crate 先经架构 RFC 评审，说明依赖方向和无法复用的原因，获批后同步 [architecture.toml](../rust/architecture.toml) 的 `[members]` 成员清单、适用的边界规则和正反测试。
- 模块按职责拆分，集成测试放各 crate 的 `tests/`。原千行上限、mock 路径及源码关键词扫描门禁已随 `#1386` 撤除；研究课题边界继续由工作区成员名与 `crates/*/Cargo.toml` 生产依赖检查守护。
- 研究台算法和专属存储留在独立仓库。研究台通过[项目 HTTP 契约](PROJECT_WORKBENCHES.md)读写工作和交付，不直连平台数据库。平台记录作者声明、复核与来源。人工接受不产生验证通过结论。
- HTTP 与 MCP 表达同一操作时共用服务、领域类型和授权逻辑。新增工具先对照 [MCP 目录](../rust/crates/pm-service/src/mcp/catalog.rs)说明复用限制。新增请求与回执优先采用强类型，兼容旧接口时用契约测试锁定 JSON 字段。

### 配置、错误和观测

在 [HostConfig](../rust/crates/pm-host/src/config.rs) 集中声明环境变量、默认值和取值范围，启动时校验并注入服务。可动态修改的策略由服务读取运行时设置。不要在处理请求时另读环境变量。

仓储按语义把已知失败映射为领域错误，接口只公开稳定错误码。以项目模块为例，查无记录和无项目成员资格均返回 404 `project_resource_not_found`，重放冲突返回 409 `request_id_conflict`，存储不可用返回 503 `project_service_unavailable`，未分类故障返回 500 `internal_error`。参照[存储错误转换](../rust/crates/pm-data/src/repo/projects/mod.rs)和[接口映射](../rust/crates/pm-router/src/routes/projects.rs)中的 `public_error`。

新增结构化日志按可用信息记录 `request_id`、`member_id`、`project_id`、`work_id`、`job_id` 和错误类别。用 `tracing::error!` 记录排错需要的安全字段，如 SQLSTATE。响应和共享日志都不得包含凭据、数据库连接串、交付正文或可能携带正文的原始数据库错误。

### PostgreSQL 与兼容性

迁移以 [版本化 SQL](../proofmesh/schema/sql/migrations/) 为准，用 [pm-schema-bundle](../rust/tools/pm-schema-bundle/) 重建内嵌制品。用约束保护唯一性，在 Rust 事务中显式更新状态、计数和事件，不新增业务副作用触发器；仅允许防篡改与并发不变式守卫触发器（如迁移 `0012`、`0031`），且须同步登记至 [TRIGGER_AND_TX_CONVERGENCE.md](TRIGGER_AND_TX_CONVERGENCE.md)。耗时外部工作放在事务外，写回前再次核对版本与租约。

每个写操作写明锁序、重复请求的结果和回滚范围。现有项目模块在绑定时先锁项目再锁绑定，认领时[先共享锁定绑定，再锁工作](../rust/crates/pm-data/src/repo/projects/work.rs)，复核时[先锁工作，再锁交付](../rust/crates/pm-data/src/repo/projects/delivery.rs)。提交的重放规则见下文。仓储与端到端测试使用真实 PostgreSQL 16，每个测试创建并清理独立 schema。

保持契约兼容性。项目试点由 `PROOFMESH_CAPABILITIES` 中的 `projects` 控制（例如 `PROOFMESH_CAPABILITIES=core,projects`）。关闭时项目请求返回 404 `project_route_not_found`。回退时保留迁移、事件和回执，按[试点回滚步骤](PROJECT_WORKBENCHES.md)复测。

## 最小模块样板 · 在已有工作上提交一次交付

沿 `POST /api/v4/projects/{project}/work/{work}/deliveries` 跟踪一个写操作。前置条件是项目已有绑定，具名成员已认领工作。样板直接使用仓内可运行的 HTTP 用例，无需另建服务或研究台。

| 步骤 | 可直接参照的实现 | 关键决定 |
| --- | --- | --- |
| 定义输入 | [Submission](../rust/crates/pm-domain/src/projects/mod.rs) 与 [ProjectAction::validate](../rust/crates/pm-domain/src/projects/action.rs) | 拒绝未知字段，校验正版本、正租约轮次、请求 ID、配置摘要与 64 KiB 正文上限 |
| 定义事务 | [ProjectRepository 与 execute](../rust/crates/pm-data/src/repo/projects/mod.rs)、[delivery::submit](../rust/crates/pm-data/src/repo/projects/delivery.rs)、[迁移 0016](../proofmesh/schema/sql/migrations/0016-project-workbenches.sql) | 同一连接检查维护状态和项目成员资格，锁定工作行后再查历史回执 |
| 编排用例 | [ProjectService 的 ProjectApi::execute](../rust/crates/pm-service/src/projects.rs) | 从 `AuthContext` 取成员，校验操作后调用 `project_action`。当前项目回执为 `serde_json::Value` |
| 接收请求 | [submit](../rust/crates/pm-router/src/routes/projects/handlers.rs) 与 [Caller::run](../rust/crates/pm-router/src/routes/projects.rs) | 从路径取项目和工作 ID，从 `Input<Submission>` 取正文，构造 `ProjectAction::Submit`，成功响应设为 `no-store` |
| 装配 | [Host 运行时](../rust/crates/pm-host/src/wiring/runtime.rs)、[路由注册](../rust/crates/pm-router/src/registration.rs) | 注入仓储、运行时设置和租期，用 `with_projects` 安装服务，按路由组启用入口 |

提交以 `(project_id, work_id, author_id, request_id)` 为幂等键。锁定工作后用下一条查询读取回执，保证等待并发提交结束的请求能看见已提交的结果。相同字段返回原回执，任何提交字段变化都返回冲突。**先查回执，再检查首次提交的租约**，这样首次成功释放租约后仍能安全重试。

首次提交按工作锁定的清单检查交付种类。仅当版本、轮次、持有人和有效期都匹配时，才将工作从 `LEASED` 改为 `SUBMITTED`，释放租约、插入交付并追加 `delivery.submitted` 事件。任一写入失败，整个事务回滚。回执只包含固定字段，最新复核状态另用 GET 查询。

### 在临时数据库复现

从仓库根目录运行。需要满足工作区最低版本的 Rust、Bash、PostgreSQL 16 和 `pg_virtualenv`。临时集群退出时自动清理，强制开启 PG 测试以避免缺少连接时跳过。

```bash
pg_virtualenv -v 16 -t bash -eu <<'SH'
export PROOFMESH_DATABASE_URL="postgresql://${PGUSER}:${PGPASSWORD}@127.0.0.1:${PGPORT}/${PGDATABASE:-postgres}"
export PROOFMESH_REQUIRE_PG_TEST=1
cargo test --locked --manifest-path rust/Cargo.toml -p pm-data --test pg_projects
cargo test --locked --manifest-path rust/Cargo.toml -p pm-host --test project_workbenches
SH
```

- [PG 用例](../rust/crates/pm-data/tests/pg_projects/work_lifecycle.rs) 的 `concurrent_claim_expiry_and_receipt_replay` 断言并发重放只写一个事件。`missing_event_rolls_back_the_delivery_and_lease_release` 模拟事件写入失败，检查交付与租约一起回滚，修复后可用原请求重试。
- [HTTP 用例](../rust/crates/pm-host/tests/project_workbenches/main.rs) 的 `project_workbenches_over_http` 启动真实 Host。`deliver` 用同一成员并发提交两次，两个 200 回执相同。同键改正文得到 409，错误配置摘要得到 400。还会关闭并重启项目路由，验证回执保持稳定。

### 可复制到 PR 的清单

- [ ] 用例及入口 ______，已有服务或工具 ______，新增入口理由 ______
- [ ] 领域请求与返回类型 ______，身份来源和授权位置 ______
- [ ] 仓储事务与锁序 ______，幂等键和重放冲突 ______，失败回滚范围 ______
- [ ] 公开错误码 ______，日志字段及脱敏检查 ______
- [ ] 配置默认值 ______，旧接口兼容与回退方式 ______
- [ ] PG 并发与回滚用例 ______，HTTP 或 MCP 契约用例 ______，复现命令 ______

## 提交前的门禁

在仓库根目录执行下列定向检查。前两条分别检查当前工作区和内置样本，第三条运行[独立的门禁回归](../rust/tools/pm-tools/tests/layers.rs)。

```bash
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-rust-layers
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-rust-layers -- --self-test
cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test layers
```

检查器读取生产和构建依赖、指定层的源码引用、工作区 `[members]` 成员清单，以及成员名与 `crates/*/Cargo.toml` 生产依赖中的课题词（文件行数、mock 路径与源码关键词扫描已随 `#1386` 移除）。它无法证明事务顺序或两种协议的行为一致。[Rust CI](../.github/workflows/ci-rust.yml) 还会检查 schema 制品、格式、Clippy、工作区测试、PG16 和最低 Rust 版本。定向检查不能代替这些步骤。

## 架构演进与现状（#881）

[#881](https://github.com/ProofMesh-org/ProofMesh/issues/881) 提出的 15 个以内正交 MCP 工具目标已完成（`tools/list` 当前对外暴露 13/15 个规范正交工具，详见 [INTERFACE_CONTRACT.md](INTERFACE_CONTRACT.md#3-mcp-工具登记)），[architecture.toml](../rust/architecture.toml) 已收敛为仅维护经 RFC 审批的工作区 `[members]` 清单。其余结构提案（如收敛到 `pm-core`/`pm-store`/`pm-server`、统一 `AppError` 与配置文件支持）仍属后续重构候选，当前检查器继续按上文的现行三层拓扑执行门禁。
