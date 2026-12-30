# ProofMesh 仓库约定

- 核心控制面位于 `rust/`（`pm-domain` / `pm-data` / `pm-service` / `pm-router` / `pm-host` + 黑盒 `pm-bench`），遵循 Rust 工具 `check-rust-layers` 的物理三层边界。
- 独立 Verifier Worker 为 Rust 静态二进制 `pm-worker`，源码与独立验证服务同在 [ProofMesh-Verifier](https://github.com/ProofMesh-org/ProofMesh-Verifier)（本仓按 `tests/cross_repo/workbenches-v1.json` 的 `verifier.commit` 锁定版本；`--bundle-info` 生成 `worker-bundle.json`，发布物由 `.github/workflows/build-host.yml` 产出）；Python Worker 闭环及其 zipapp 打包器已随 #1014 退役，仓内 `rust/crates/pm-worker` 已随 #1037 移出。
- 本仓已无 Python 控制面或网关运行时（Goldbach 外联同步由独立适配器仓承接）。`proofmesh/schema/sql/` 为唯一的 PostgreSQL 16 Schema 与迁移 SQL 源，由 `pm-data/build.rs` 调用 `pm-schema-bundle` 自动扫描 `migrations/<version>-<name>.sql` 并在编译期内嵌进 `pm-host`（新增迁移只需添加单个 `.sql` 文件，建议使用 `YYMMDDNN` 版本号防并行撞号，无需改 JSON 清单）；Python 用于离线发布、维护与跨仓回归（Python 3.11+，`psycopg` 3 见 `pyproject.toml`），不进入控制面运行时。运行 `cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test python_residual` 做原生运行时前置检查；[无 Python 容器回归](docs/NATIVE_PG_TESTS.md)实际验证 Host 迁移、HTTP 与 PG16 核心行为。
- 保留根目录的 `feasibility_report.md`。
- 禁止加入真实未核验证明、工作目录、租约、令牌或 KProof。官方提交只经过受控网关和官方工具。
- 从仓库根目录运行 `cargo test --manifest-path rust/Cargo.toml --workspace` 与 `pytest -q`（需要 `PROOFMESH_DATABASE_URL` 运行 PG 16 用例）。

## 版本发布流程

版本号与发布物逐环核对一致才算发版完成（#226 的教训：tag 内容落后于版本号，CLI 安装指引会指向不完整的代码）：

1. 在同一发布提交统一 Engine 版本 `X.Y.Z`（对齐 `deploy/production/plan.py` 校验点）：更新 `pyproject.toml` 的 `version`、`rust/Cargo.toml` 的 workspace 版本及 `rust/crates/pm-domain/src/lib.rs` 的 `HOST_VERSION`，并同步 `rust/Cargo.lock` 中的工作区包版本。逐处核对 README/docs 中手写的本次安装、升级示例。
2. 从待发版的 `main` 提交构建 Rust Host 和独立 Worker。核对 `worker-bundle.json` 的 `engine_version` 与 `engine_commit`，并记录该制品独立的 `worker_version`。Web 与成员客户端分别在 `proofmesh-web` 和 `ProofMesh-client` 发版，记录本次搭配的版本或提交。
3. 停服切换时按 [生产发布指南](deploy/production/README.md) 备份数据库并校验待执行迁移：先运行 `pm-host --migrate`（或 `--check-migrations` 检查），配置 [Host 环境样例](deploy/pm-host.env.example) 中的正式域名、`PROOFMESH_RUST_GITHUB_LOGIN=1`、`PROOFMESH_ORIGIN`、`PROOFMESH_CAPABILITIES`、GitHub OAuth 凭据与可选 `PM_VERIFY_*` 桥接参数后启动纯 Rust `pm-host` 并切流（旧版外部兼容 fallback 代理已随 #387 退役）。
4. 通过正式域名完成一次 GitHub 登录与只读 MCP 握手，核对 `/api/runtime` 的 `version`（`X.Y.Z`）、`commit` 与 `capabilities`，并在专用验收任务上验证原生 MCP `decompose_node`（`mode="skeleton"` 或 `mode="refinement"`）与独立 `ProofMesh-Verifier`（`pm-verifier-server` + `pm-worker --service`）联调链路。
5. 将 `vX.Y.Z` 打在上述构建和部署所用的 `main` 提交上，创建同名 GitHub Release 并置为 Latest。
6. 按[Verifier 服务端和在线节点升级](deploy/production/README.md#verifier-服务端和在线节点升级)核对独立服务端和稳定镜像通道。需要升级时先运行 Verifier 仓的 `deploy-production.yml`，验收后单独运行 Engine 仓的 `participant-v3.yml`。分别记录服务端提交、稳定别名摘要和节点实际覆盖情况，再报告发布结果。
