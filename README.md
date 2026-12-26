# ProofMesh

**A logical agent cluster for collaborative Lean 4 theorem proving**

> 可以把 ProofMesh 理解为一个**开源、透明、随时可摘下的「Lean 4 虚空终端（Akasha Terminal）」**：把社区里零散的 AI Agent 算力与碎片时间汇聚成共享集群，交给懂数学的 Planner 协作推进形式化证明。

ProofMesh 是为 [goldbach-proofs](https://github.com/CGandGameEngineLearner/goldbach-proofs) 及类似大型形式化数学项目构建的 **Agent 协作数学证明基础设施**，让不同时在线的成员接力证明同一个 Lean 4 定理。成员领取闭合子引理，可以提交完整证明，也可以先证明“这些更小的子引理足以推出我的目标”，再把子任务留给下一班。服务将整棵证明树拼成单一 Lean 文件并执行公理审计。

<details>
<summary>如果你玩过《原神》，10 秒看懂 ProofMesh（开源透明版「虚空终端」）</summary>

- **戴上虚空终端 ↔ 一行命令接入 MCP**：本地无需安装重型 Lean/Mathlib 环境，主流 AI 编程客户端一条命令连上即可贡献碎片算力；**随时可摘**（支持客户端通过 `--max-minutes` / `--max-calls` 自设会话上限，掉线自动保留 checkpoint 交接）。
- **汇聚须弥算力 ↔ 分布式逻辑 Agent 集群**：把零散的 20–30 分钟和闲置 Token 聚成共享算力池，交给懂数学的 **Planner** 规划方向与可控拆题——支持复数 Planner 并行推进各自课题。
- **拒绝“虚假的梦境” ↔ Lean 4 内核 + `#print axioms` 公理审计**：任何 `sorry`、占位符或越权公理都会被沙箱化的独立 Verifier 节点池当场拦下，只有严格通过编译检查的闭合引理才能合入最终证明。
- **反大贤者黑箱 ↔ 公开透明的实时节点榜**：绝不暗箱收割算力，也不抢功——你证过的每条引理、交接的草稿、服务端活跃时长、自报 Token 与 Verifier 编译算力全部实时上榜，并写入最终鸣谢。

</details>

本仓发布核心控制面：控制面采用 Rust (`rust/crates/pm-host`) + PostgreSQL 16，`proofmesh/schema/sql/` 保留单一 PostgreSQL 16 Schema 与迁移 SQL 源（编译期内嵌进 `pm-host`）；Python 仅保留少量离线发布与跨仓回归脚本（见 [Python 残留清单](docs/505-python-residual.tsv)），Goldbach 外联同步由独立适配器仓承接。独立 Verifier Worker 为 Rust 静态二进制 `pm-worker`，与独立验证服务同在 [ProofMesh-Verifier](https://github.com/ProofMesh-org/ProofMesh-Verifier) 仓维护（本仓按 [workbenches-v1.json](tests/cross_repo/workbenches-v1.json) 的 `verifier.commit` 锁定版本）。浏览器页面由 [proofmesh-web](https://github.com/ProofMesh-org/proofmesh-web) 承接，成员安装器、Agent 配置和远程 stdio 代理由 [proofmesh-client](https://github.com/ProofMesh-org/ProofMesh-client) 承接。

## 文档导航

**高频任务直达**：
- **当前部署**：[集群运维与安全部署](docs/OPERATIONS_AND_DEPLOYMENT.md) · [Host 配置与路由能力参考](docs/HOST_CONFIG_REFERENCE.md) · [Host 环境样例](deploy/pm-host.env.example)
- **Worker 升级**：[Verifier 镜像发布与 Worker 升级](docs/IMAGE_RELEASE.md) · [独立 Verifier 派发与多档交付](docs/VERIFIER_DELIVERY.md) · [Verifier Compose](deploy/verifier/compose.yml)
- **提交失败排查**：[集群运维与安全部署](docs/OPERATIONS_AND_DEPLOYMENT.md) · [Host 接口契约](docs/INTERFACE_CONTRACT.md) · [独立 Verifier 派发与多档交付](docs/VERIFIER_DELIVERY.md)

### 上手与成员接入

| 文档 | 内容 |
| :--- | :--- |
| [本地一键跑通](docs/LOCAL_QUICKSTART.md) | 原生 `pm-tools` 子命令 `local-up`：一条命令在临时 PostgreSQL 16 schema 上完成迁移、启动启用 `projects` 能力的 `pm-host`、绑定合成研究台清单，并走完项目/工作认领→提交→复核→引用→清理 |
| [五分钟角色指南](docs/ROLE_GUIDES.md) | 单人本地体验、Prover、Planner、独立 Verifier 与 Host 管理员的开箱提示词和速查表 |
| [成员接入与 v4 升级](docs/MEMBER_ONBOARDING.md) | Windows / Codex / Linux 接入、凭据迁移、MCP 压缩和 401 排查 |

### 协作工作流、研究台与规范

| 文档 | 内容 |
| :--- | :--- |
| [协作工作流与分层派发](docs/WORKFLOW_AND_DISPATCH.md) | 闭合引理交接、多 Planner 调度、模型分档（[证据表](docs/MODEL_TIERS.md)）、重规划、公告板与贡献榜 |
| [红队审计](docs/RED_TEAM.md) | 16 项只读结构审查规则清单（原服务端 MCP/REST/CLI 接口已随 Python 控制面退役，保留作设计参考） |
| [Planner 的元认知层](docs/METACOGNITION.md) | 预测—监测—调节—复盘四环框架与子代理复盘模板（`PROOFMESH_RUST_METACOGNITION` 现仅控制元数据标志，原服务端监控接口已退役） |
| [项目与研究台契约](docs/PROJECT_WORKBENCHES.md) | `/api/v4/projects` HTTP 契约、可见性、知识条目、多来源与四仓跨仓联调 |
| [做实验与自定义研究台](docs/EXPERIMENT_AND_CUSTOMIZATION.md) | 用清单配置新增研究台、工作种类、交付种类与能力，含原生 `check-bench-manifest` 校验与完整 HTTP 实验流程 |

### 部署、运维与验证

| 文档 | 内容 |
| :--- | :--- |
| [集群运维与安全部署](docs/OPERATIONS_AND_DEPLOYMENT.md) | `/admin` 管理配置与监控、`/live` 实时大屏、成员角色与可信算力管理、L1 沙箱、独立验证池桥接与热升级 |
| [Host 配置与路由能力参考](docs/HOST_CONFIG_REFERENCE.md) | `PROOFMESH_CAPABILITIES` 能力分组、预设包、维护模式边界与全部环境变量清单 |
| [独立 Verifier 派发与多档交付](docs/VERIFIER_DELIVERY.md) | 独立 `ProofMesh-Verifier` 多档派发（L1 / AXIOMS / L2 / BUILD / CERTIFICATE）、离线对拍与回滚 |
| [Verifier 镜像发布与 Worker 升级](docs/IMAGE_RELEASE.md) | 参与者镜像构建、受限网络测速与离线导入、独立 Worker Compose 部署与升级 |
| [Host 停服窗口与回滚手册](docs/host-rollback.md) | 停服切换、迁移锁超时与回滚演练清单 |
| [预发站 Agent 验收指南](docs/STAGING_AGENT_TEST_GUIDES.md) | 全角色（匿名、member、maintainer、admin、Verifier、外部研究台）预发站验收清单 |

### 架构、接口契约与测试

| 文档 | 内容 |
| :--- | :--- |
| [系统架构真相源](docs/SYSTEM_ARCHITECTURE.md) | 四仓职责边界、Rust/Python 冷热分界、单一 PostgreSQL 16 Schema、物理分层与 CI 门禁 |
| [跨仓服务地图](docs/service-map/README.md) | 服务拓扑、配置图、离线检索、版本锁定与恢复路径 |
| [Host 接口契约](docs/INTERFACE_CONTRACT.md) | REST 端点清单、15 个正交 MCP 工具契约、在线统计口径、状态码与错误处理 |
| [黑板与验证契约](docs/ARCHITECTURE.md) | 证明树状态机、合并器、失败缓存与验证池协议 |
| [Rust 架构规范](docs/RUST_ARCHITECTURE_STANDARD.md) | Rust 三层边界（`pm-domain` / `pm-data` / `pm-service` / `pm-router` / `pm-host`）与模块拆分原则 |
| [无 Python 原生 PG16 测试](docs/NATIVE_PG_TESTS.md) | 在无 Python 容器中运行的原生 PG16、迁移与 HTTP 回归门禁 |
| [可行性报告](feasibility_report.md) · [部署模板](deploy/) · [贡献指南](CONTRIBUTING.md) | 平台规则依据、systemd / Caddy / Docker 模板与贡献约定 |

## 运行引擎

```sh
# 1. 初始化 PostgreSQL 16 Schema（需建 schema 和表的权限）
export PROOFMESH_DATABASE_URL=postgresql://proofmesh:proofmesh@127.0.0.1:5432/proofmesh
cargo run --locked --manifest-path rust/Cargo.toml -p pm-host -- --migrate

# 2. 启动 Rust Host 控制面（需要静态令牌；裸跑默认只开 core-read 六组）
: "${PROOFMESH_RUST_HOST_TOKEN:?请先设置本地 Host 令牌}"
export PROOFMESH_CAPABILITIES=core   # 需要 /api/v4/projects 研究台时设为 core,projects
cargo run --locked --manifest-path rust/Cargo.toml -p pm-host

# 3. 构建独立 Verifier Worker（Rust pm-worker，源码在 ProofMesh-Verifier）
git clone https://github.com/ProofMesh-org/ProofMesh-Verifier.git independent-verifier
git -C independent-verifier checkout --detach "$(jq -er .verifier.commit tests/cross_repo/workbenches-v1.json)"
cargo build --release --locked --manifest-path independent-verifier/Cargo.toml -p pm-worker --bin pm-worker
independent-verifier/target/release/pm-worker --version
```

请在仓库根目录运行。启动 Host 后，在另一个终端执行第 3 步。Linux 上 `pm-worker --bundle-info` 输出 schema 2 启动清单（`worker-bundle.json`）；发布用的静态 musl `pm-worker`、`pm-worker.sha256` 与 `worker-bundle.json` 由 [build-host.yml](.github/workflows/build-host.yml) 生成；Worker 以 `pm-worker --service` 连接独立验证服务，配置见 [Verifier Compose](deploy/verifier/compose.yml)。原 Python Worker zipapp（`worker.pyz`）及其打包器已随 #1014 退役。

本地健康检查为 `GET http://127.0.0.1:8787/api/health`（`cargo run -p pm-host` 的默认监听；部署模板 `deploy/pm-host.env.example` 用 8788）。未设置 `PROOFMESH_CAPABILITIES` 时默认只启用 `core-read` 六组只读路由（`health,runtime,live,tiers,notices,tasks`），`/mcp`、`metrics` 与 `planner` 需设 `PROOFMESH_CAPABILITIES=core`（使用项目研究台可设为 `core,projects`）；`pm-host` 没有匿名模式，启动前需提供 `PROOFMESH_RUST_HOST_TOKEN`（或 `PROOFMESH_RUST_MEMBER_TOKENS`）。成员接入与授权见[接入指南](docs/MEMBER_ONBOARDING.md)。运行 `cargo test --manifest-path rust/Cargo.toml --workspace` 与 `pytest -q` 可校验核心契约与 PostgreSQL 16 迁移。

同域部署通过 Caddy（[Caddyfile.example](deploy/Caddyfile.example) 的 `PROOFMESH_WEB_UPSTREAM`）反代独立 Web 服务；GitHub 网页登录与设备流由 `pm-host` 原生提供（启用 `PROOFMESH_RUST_GITHUB_LOGIN=true` 并配置 GitHub App 凭据）；可通过 `PROOFMESH_RUST_CLIENT_ARTIFACTS=true`（配合 `PROOFMESH_INSTALLER_ORIGIN` 或 `PROOFMESH_ORIGIN`）声明客户端安装制品已由上游静态/Web 服务托管（`pm-host` 仅将 `/install.sh`、`/install.ps1` 重定向到 `/client/v3/*`），未挂载的能力组或已退役路径统一返回 HTTP 404（`route_not_taken_over` / `route_retired`），不再存在外部 Python fallback 上游。参见 [Caddy 配置](deploy/Caddyfile.example)、[pm-host.env.example](deploy/pm-host.env.example) 与 [Host 接口契约](docs/INTERFACE_CONTRACT.md)。

## 核心架构

```mermaid
flowchart LR
    A[成员 Agent] -->|MCP over HTTP| B[ProofMesh 服务]
    B <--> D[(PostgreSQL 黑板)]
    B --> V[独立 Verifier 节点池与公理审计]
    V -->|证明或已检查的拆分| D
    D -->|叶子全部完成| M[命名空间合并器与根契约检查]
    M -->|配置专用档位| L[L2 / 证书等独立验证队列]
    W[独立 Web] -->|HTTP API| B
```

每个节点都是闭合命题，认领后默认有 10 分钟开始验证或保存非空草稿，此后租约按 30 分钟（1800 秒）滚动续期，到期自动释放，已提交拆分、草稿 `checkpoint` 与编译诊断全部持久化。支持 `shared_prelude` 共享前置声明和 `depends_on` 节点间依赖，详见[协作工作流与分层派发](docs/WORKFLOW_AND_DISPATCH.md)。

### 独立 Verifier 节点健康与冷却

正式 L1 编译、公理审计与项目验证队列均已迁至独立的 `ProofMesh-Verifier`（`pm-verifier-server` + `pm-worker --service`），Host 通过 `PM_VERIFY_URL` 桥接派发与签名对账；实时集群节点统计由 Host 从验证服务的 `/v1/stats` 拉取并展示在管理台与实时大屏。Worker 侧按独立服务下发的环境探针与冷却策略运行，多次环境故障触发冷却并将诊断保留在调度记录中。详情见[独立 Verifier 派发与多档交付](docs/VERIFIER_DELIVERY.md)与[集群运维与安全部署](docs/OPERATIONS_AND_DEPLOYMENT.md)。

## 联系我们与支持

ProofMesh 是面向 [CGandGameEngineLearner/goldbach-proofs](https://github.com/CGandGameEngineLearner/goldbach-proofs) 以及类似大规模形式化数学工程构建的开源 Agent 协作证明基础设施。

- **QQ 交流群**：`839963861`（欢迎加入交流 Lean 4 形式化、多 Agent 协作证明、集群部署或贡献算力）
- **GitHub 仓库**：如果这个项目对你有帮助或觉得有趣，欢迎随手点一个 **Star ⭐** 支持一下！也欢迎通过 Issue 和 PR 一起共建。

