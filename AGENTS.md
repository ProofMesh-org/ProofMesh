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

1. `proofmesh/__init__.py` 的 `__version__`、`pyproject.toml` 的 `version` 与 `rust/Cargo.toml` 版本核对一致。
2. tag `vX.Y.Z` 打在包含全部 Rust Host 与 Verifier Worker 发布内容的提交上。
3. README/docs 里手写的版本示例不随 `__version__` 派生，发版时逐处核对。
4. Web 与成员客户端分别在 `proofmesh-web` 和 `ProofMesh-client` 发版。
5. 打 tag 后创建同名 GitHub Release 并置为 Latest。
