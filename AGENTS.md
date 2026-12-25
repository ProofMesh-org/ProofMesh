# ProofMesh 仓库约定

- 核心控制面位于 `rust/`（`pm-domain` / `pm-data` / `pm-service` / `pm-router` / `pm-host` + 黑盒 `pm-bench`），遵循 Rust 工具 `check-rust-layers` 的物理三层边界。
- 独立 Verifier Worker 为 Rust 静态二进制 `pm-worker`，源码与独立验证服务同在 [ProofMesh-Verifier](https://github.com/ProofMesh-org/ProofMesh-Verifier)（本仓按 `tests/cross_repo/workbenches-v1.json` 的 `verifier.commit` 锁定版本；`--bundle-info` 生成 `worker-bundle.json`，发布物由 `.github/workflows/build-host.yml` 产出）；Python Worker 闭环及其 zipapp 打包器已随 #1014 退役，仓内 `rust/crates/pm-worker` 已随 #1037 移出。
- Python 仅保留两件关键运行时组件（Python 3.11+，`psycopg` 3 见 `pyproject.toml`）：
  1. PostgreSQL 16 兼容读者与旧迁移引导（版本化 SQL 唯一源位于 `proofmesh/schema/sql/`，Rust 工具 `pm-schema-bundle` 生成 Host 内嵌制品）；
  2. Goldbach 外联同步与提交网关（`goldbach_gateway.py`、`goldbach_sync.py`、`goldbach_host.py`、`goldbach_policy.py`、`goldbach_runtime.py`、`import_gap.py`）。
- 保留根目录的 `feasibility_report.md`。
- 禁止加入真实未核验证明、工作目录、租约、令牌或 KProof。官方提交只经过受控网关和官方工具。
- 从仓库根目录运行 `pytest -q`（核心契约/打包/PG 迁移用例；需要 `PROOFMESH_DATABASE_URL` 运行 PG 16 用例）以及 `cargo test --manifest-path rust/Cargo.toml --workspace`。

## 版本发布流程

版本号与发布物逐环核对一致才算发版完成（#226 的教训：tag 内容落后于版本号，CLI 安装指引会指向不完整的代码）：

1. 在同一发布提交统一 Engine 版本 `X.Y.Z`：更新 `proofmesh/__init__.py` 的 `__version__`、`pyproject.toml` 的 `version`、`rust/Cargo.toml` 的 workspace 版本及 `rust/crates/pm-domain/src/lib.rs` 的 `HOST_VERSION`，同步 `rust/Cargo.lock` 中的工作区包版本。逐处核对 README/docs 中手写的本次安装、升级示例。
2. 从待发版的 `main` 提交构建 Rust Host 和独立 Worker。核对 `worker-bundle.json` 的 `engine_version` 与 `engine_commit`，并记录该制品独立的 `worker_version`。Web 与成员客户端分别在 `proofmesh-web` 和 `ProofMesh-client` 发版，记录本次搭配的版本或提交。
3. 停服切换时直接部署本次构建的原生 Rust `pm-host`，连接本次生产 PostgreSQL 16 数据库与成员身份配置，显式配置正式域名的 GitHub OAuth 回调、`PROOFMESH_RUST_GITHUB_LOGIN=1`、`PROOFMESH_ORIGIN` 及 `PROOFMESH_CAPABILITIES`，再启动服务并接入正式域名（旧版外部兼容 fallback 代理已随 #387 退役）。配置项见 [Host 环境样例](deploy/pm-host.env.example)。
4. 从正式域名完成一次 GitHub 登录，用普通成员身份在专用验收任务上验证原生 MCP `decompose_node`（及旧别名 `submit_skeleton` / `submit_refinement`）与读回链路。核对 `/api/runtime` 的 `version` 为 `X.Y.Z`。
5. 将 `vX.Y.Z` 打在上述构建和部署所用的 `main` 提交上，创建同名 GitHub Release 并置为 Latest。
