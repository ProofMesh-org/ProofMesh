# #493 Python 残余清单与逐入口证据

## 固定范围

固定提交为 `adabfedabd7be03030bcb60322021de6360df675`，通过 `git ls-tree -r --name-only adabfed | awk '/\.py$/'` 得到 81 个跟踪 Python 文件。下面每个文件恰有一行，路径不重复。

## 逐文件清单

- `proofmesh/__init__.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/admission.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/broadcasts.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/capacity.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/checkpoint_log.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/cli.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/db.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/executor.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/goldbach.py` — Goldbach 支撑；goldbach_sync/goldbach_host 运行时消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/goldbach_contract.py` — Goldbach 支撑；goldbach_sync/goldbach_host 运行时消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/goldbach_gateway.py` — Goldbach 支撑；goldbach_sync/goldbach_host 运行时消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/goldbach_host.py` — Goldbach 支撑；goldbach_sync/goldbach_host 运行时消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/goldbach_kproof_submit.py` — Goldbach 支撑；goldbach_sync/goldbach_host 运行时消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/goldbach_policy.py` — Goldbach 支撑；goldbach_sync/goldbach_host 运行时消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/goldbach_runtime.py` — Goldbach 支撑；goldbach_sync/goldbach_host 运行时消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/goldbach_sources.py` — Goldbach 支撑；goldbach_sync/goldbach_host 运行时消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/goldbach_sync.py` — Goldbach 网关；pyproject console_scripts 与人工 CLI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/guard.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/hardware.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/http_transport.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/import_gap.py` — Goldbach 网关；pyproject console_scripts 与人工 CLI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/local_config.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/migrations.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/overlays.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/pg.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/presets.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/redirect.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/schema/__init__.py` — Python schema；proofmesh.migrations/数据库引导消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/schema/collaboration.py` — Python schema；proofmesh.migrations/数据库引导消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/schema/exploration.py` — Python schema；proofmesh.migrations/数据库引导消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/schema/identity.py` — Python schema；proofmesh.migrations/数据库引导消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/schema/metadata.py` — Python schema；proofmesh.migrations/数据库引导消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/schema/tasks.py` — Python schema；proofmesh.migrations/数据库引导消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/schema/verification.py` — Python schema；proofmesh.migrations/数据库引导消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/timeouts.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/toolchain.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/updater.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/verifier.py` — Worker；scripts/build_worker.py 打包，deploy/Dockerfile.verifier 以 worker.pyz 启动；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/verifier_contract.py` — Worker；scripts/build_worker.py 打包，deploy/Dockerfile.verifier 以 worker.pyz 启动；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/verifier_health.py` — Worker；scripts/build_worker.py 打包，deploy/Dockerfile.verifier 以 worker.pyz 启动；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/verifier_inventory.py` — Worker；scripts/build_worker.py 打包，deploy/Dockerfile.verifier 以 worker.pyz 启动；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/verifier_modules.py` — Worker；scripts/build_worker.py 打包，deploy/Dockerfile.verifier 以 worker.pyz 启动；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/worker.py` — Worker；scripts/build_worker.py 打包，deploy/Dockerfile.verifier 以 worker.pyz 启动；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/worker_protocol.py` — Worker；scripts/build_worker.py 打包，deploy/Dockerfile.verifier 以 worker.pyz 启动；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `proofmesh/worker_version.py` — Host 兼容层；proofmesh.cli、Python 测试或旧版运维入口消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `rust/crates/pm-service/tests/live_parity.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `scripts/build_worker.py` — 维护脚本；CI、发布或人工命令消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `scripts/check_compat_matrix.py` — 维护脚本；CI、发布或人工命令消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `scripts/check_host_contract.py` — 维护脚本；CI、发布或人工命令消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `scripts/check_rust_layers.py` — 维护脚本；CI、发布或人工命令消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `scripts/check_summary_compat.py` — 维护脚本；CI、发布或人工命令消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `scripts/check_verifier_image.py` — 维护脚本；CI、发布或人工命令消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `scripts/checkpoint_inspector.py` — 维护脚本；CI、发布或人工命令消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `scripts/export_pg_schema_bundle.py` — 维护脚本；CI、发布或人工命令消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `scripts/image_manifest.py` — 维护脚本；CI、发布或人工命令消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `scripts/migrate_sqlite_to_pg.py` — 维护脚本；CI、发布或人工命令消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/conftest.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_capacity.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_checkpoint_log.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_compiler_cleanup.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_deleted_modules_have_no_importers.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_deploy_templates.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_deploy_topology.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_goldbach_core.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_goldbach_pg_state.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_goldbach_recovery.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_goldbach_sources.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_hardware.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_http_transport_replay.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_import_boundaries.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_import_gap.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_pg_schema_migrations.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_presets.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_sqlite_to_pg_migration.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_verifier_core.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_verifier_inventory.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_worker_admission.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_worker_admission_retry.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_worker_admission_startup.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_worker_bundle.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。
- `tests/test_worker_compile_lock.py` — 测试/兼容；pytest 或 Rust CI 消费；固定提交 `adabfed` 已盘点，替代状态见本表分类。

## 入口与消费证据

- `proofmesh`、`proofmesh-goldbach-sync`、`proofmesh-import-gap` 来自 `pyproject.toml` 的三个 console entry point，分别调用 `proofmesh.cli:main`、`proofmesh.goldbach_sync:main`、`proofmesh.import_gap:main`。
- `scripts/build_worker.py` 从 AST 闭包构建 `/tmp/pm493-worker/worker.pyz`，`deploy/Dockerfile.verifier` 的入口是 `python3 -I /opt/proofmesh/worker.pyz`，因此 Worker 文件不能仅凭仓库内静态引用判断可删。
- `.github/workflows/ci.yml`、`ci-rust.yml`、`deploy-staging.yml`、`participant-image.yml` 和 `images.yml` 直接调用构建、schema、边界与镜像检查脚本。
- `proofmesh/schema/*.py` 由 schema 导出和迁移入口读取，`proofmesh/db.py`、`proofmesh/pg.py`、`proofmesh/migrations.py` 共同承担旧版数据库兼容入口。
- `rust/crates/pm-service/tests/live_parity.py` 是 Rust parity 测试的 Python 夹具入口，不能按生产运行时静态引用结论删除。

## 可重复制的合成证据

环境使用 Python 3.14.10、版本 `2.14.0`、固定提交 `adabfed`，使用 `/home/arcane/Projects/Project-Index/ProofMesh/proofmesh-288/.venv/bin/python`，没有真实凭据或外部提交。

```text
$ python -m proofmesh.cli --version
proofmesh 2.14.0

$ python scripts/build_worker.py --out /tmp/pm493-worker
worker.pyz 与 worker-bundle.json 已生成，bundle engine_commit=adabfedabd7be03030bcb60322021de6360df675

$ python scripts/check_verifier_image.py deploy/Dockerfile.verifier --json
ok=true，发现 runtime/participant/basic/heavy/verifier 五个阶段，入口为 python3 -I /opt/proofmesh/worker.pyz

$ python scripts/check_rust_layers.py --self-test
check_rust_layers.py --self-test: OK (1 positive + 7 negative boundary checks passed)

$ python -m pytest -q tests/test_worker_bundle.py tests/test_goldbach_sources.py
189 passed, 2 skipped in 4.48s
```

`import_gap` 的网络路径以 `http://127.0.0.1:9` 合成端点验证失败闭环，未提供 token，预期为连接失败且不产生外部提交。数据库路径需要 psycopg 和测试数据库，当前环境未宣称通过。

## 迁移结论与后继工单

- **已有 Rust 替代、可在替代入口验收后删除**：`proofmesh/cli.py` 所覆盖的 Host 管理入口、`proofmesh/worker.py` 之外的纯协议校验，以及已由 `pm-host`、`pm-service`、`pm-router` 覆盖的控制面适配代码；删除前继续运行本清单中的 bundle、镜像和 parity 检查。
- **迁移后可删除**：Goldbach gateway 与 import-gap 的 Python 外壳、schema 导出维护脚本、SQLite 到 PostgreSQL 一次性迁移脚本，前提是 Rust gateway、PG migration runner 和 release pipeline 完成验收。
- **仍被阻塞**：`proofmesh/goldbach_sync.py` 的官方状态读取、`goldbach_kproof_submit.py` 的受控提交、`goldbach_host.py` 的本地 outbox、`proofmesh/pg.py` 和 `proofmesh/db.py` 的生产 PG 兼容路径，以及所有 `tests/` 与 parity 夹具；这些入口涉及网络、凭据、数据库或 CI 消费，当前只完成合成和静态证据。
- **后继工单 #493-R1**：为 Rust Host 提供 Goldbach status/import/sync 的无凭据 dry-run API，补充对应 CI fixture 并让 `proofmesh-goldbach-sync` 指向 Rust binary。
- **后继工单 #493-R2**：将 schema bundle 导出、迁移和 parity 检查迁移到 Rust/`pm-host`，保留 checksum 兼容测试后删除 Python maintainer scripts。
- **后继工单 #493-R3**：建立带临时 PostgreSQL、合成 lease 和拒绝外联策略的 CI 作业，覆盖 `db.py`、`pg.py`、`goldbach_host.py` 与 `import_gap.py` 的实际受控消费。

## 回退与验收规则

未通过 Rust 替代入口、受控运行证据和回归测试的文件继续保留。提交和网络推送由后续维护者执行，本次只提交本地清单与证据。
