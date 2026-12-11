# ProofMesh 仓库约定

- 核心控制面位于 `rust/`（`pm-domain` / `pm-data` / `pm-service` / `pm-router` / `pm-host` + 黑盒 `pm-bench`），遵循 `scripts/check_rust_layers.py` 的物理三层边界。
- Python 仅保留三件关键运行时组件（Python 3.11+，`psycopg` 3 见 `pyproject.toml`）：
  1. 独立 Verifier Worker 闭环（`worker.py` / `verifier.py` / `guard.py` / `admission.py` 等，通过 `scripts/build_worker.py` 打包为无第三方依赖的 `worker.pyz`）；
  2. PostgreSQL 16 单一 Schema 真相源与有序迁移引导（`proofmesh/schema/`、`migrations.py`、`broadcasts.py`、`db.py`、`pg.py`）；
  3. Goldbach 外联同步与提交网关（`goldbach_gateway.py`、`goldbach_sync.py`、`goldbach_host.py`、`goldbach_policy.py`、`goldbach_runtime.py`、`import_gap.py`）。
- 保留根目录的 `feasibility_report.md`。
- 禁止加入真实未核验证明、工作目录、租约、令牌或 KProof。官方提交只经过受控网关和官方工具。
- 从仓库根目录运行 `pytest -q`（核心契约/打包/PG 迁移用例；需要 `PROOFMESH_DATABASE_URL` 运行 PG 16 用例）以及 `cargo test --manifest-path rust/Cargo.toml --workspace`。

## 版本发布流程

版本号与发布物逐环核对一致才算发版完成（#226 的教训：tag 内容落后于版本号，CLI 安装指引会指向不完整的代码）：

1. 在同一发布提交统一 Engine 版本 `X.Y.Z`：更新 `proofmesh/__init__.py` 的 `__version__`、`pyproject.toml` 的 `version`、`rust/Cargo.toml` 的 workspace 版本及 `rust/crates/pm-domain/src/lib.rs` 的 `HOST_VERSION`，同步 `rust/Cargo.lock` 中的工作区包版本。逐处核对 README/docs 中手写的本次安装、升级示例。
2. 从待发版的 `main` 提交构建 Rust Host 和独立 Worker。核对 `worker-bundle.json` 的 `engine_version` 与 `engine_commit`，并记录该制品独立的 `worker_version`。Web 与成员客户端分别在 `proofmesh-web` 和 `ProofMesh-client` 发版，记录本次搭配的版本或提交。
3. 停服切换时先部署本次选定的兼容服务，记录其可复现的版本、监听地址和承接的路由。兼容服务连接本次生产 PostgreSQL 数据和成员身份配置；将 `PROOFMESH_FALLBACK_UPSTREAM` 直接指向其监听地址。配置正式域名的 GitHub OAuth 回调与登录开关，再启动 Rust Host 并接入正式域名。配置项见 [Host 环境样例](deploy/pm-host.env.example)。
4. 从正式域名完成一次 GitHub 登录，用普通成员身份调用本次交给兼容服务的 `submit_skeleton` 和 `submit_refinement`，在专用验收任务上确认结果能从新 Host 读回。核对 `/api/runtime` 的 `version` 为 `X.Y.Z`。
5. 将 `vX.Y.Z` 打在上述构建和部署所用的 `main` 提交上，创建同名 GitHub Release 并置为 Latest。
