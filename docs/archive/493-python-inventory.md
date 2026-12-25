> **归档文档（历史留痕，不再维护）**：适用版本/基线 `#493 / #510 / adabfedabd7be03030bcb60322021de6360df675`；现役替代入口见 [系统架构真相源](../SYSTEM_ARCHITECTURE.md)。

# #493 Python 残余清单与逐入口退役判据

## 固定范围与方法

固定提交为 `adabfedabd7be03030bcb60322021de6360df675`。命令 `git ls-tree -r --name-only adabfed | awk '/\.py$/'` 重建出 81 个跟踪文件。逐行消费者由固定提交 AST 的 `Import`/`ImportFrom` 解析，并补充 `pyproject.toml` console scripts、`scripts/build_worker.py` 生成的 `__main__.py`、Docker ENTRYPOINT 和 CI 调用。每个跟踪 `.py` 在下面恰出现一行。

## 逐文件清单

- `proofmesh/__init__.py` — 消费者：proofmesh/capacity.py, proofmesh/cli.py, proofmesh/db.py, proofmesh/executor.py, proofmesh/goldbach.py, proofmesh/goldbach_gateway.py, proofmesh/goldbach_host.py, proofmesh/goldbach_policy.py, proofmesh/goldbach_runtime.py, proofmesh/goldbach_sources.py, proofmesh/goldbach_sync.py, proofmesh/guard.py, proofmesh/http_transport.py, proofmesh/import_gap.py, proofmesh/local_config.py, proofmesh/migrations.py, proofmesh/overlays.py, proofmesh/schema/__init__.py, proofmesh/updater.py, proofmesh/verifier.py, proofmesh/verifier_contract.py, proofmesh/verifier_health.py, proofmesh/verifier_inventory.py, proofmesh/verifier_modules.py, proofmesh/worker.py, proofmesh/worker_protocol.py, rust/crates/pm-service/tests/live_parity.py, scripts/check_summary_compat.py, scripts/export_pg_schema_bundle.py, scripts/migrate_sqlite_to_pg.py, tests/conftest.py, tests/test_capacity.py, tests/test_checkpoint_log.py, tests/test_compiler_cleanup.py, tests/test_goldbach_core.py, tests/test_goldbach_pg_state.py, tests/test_goldbach_recovery.py, tests/test_goldbach_sources.py, tests/test_hardware.py, tests/test_http_transport_replay.py, tests/test_import_gap.py, tests/test_pg_schema_migrations.py, tests/test_presets.py, tests/test_verifier_core.py, tests/test_verifier_inventory.py, tests/test_worker_admission.py, tests/test_worker_admission_retry.py, tests/test_worker_admission_startup.py, tests/test_worker_bundle.py, tests/test_worker_compile_lock.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/admission.py` — 消费者：proofmesh/goldbach.py, proofmesh/goldbach_gateway.py, proofmesh/goldbach_sync.py, proofmesh/verifier.py, proofmesh/worker.py, proofmesh/worker_protocol.py, tests/test_verifier_core.py, tests/test_worker_bundle.py；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/broadcasts.py` — 消费者：proofmesh/db.py, scripts/export_pg_schema_bundle.py, scripts/migrate_sqlite_to_pg.py；分项：#501；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/capacity.py` — 消费者：proofmesh/verifier.py, proofmesh/worker.py, tests/test_capacity.py；分项：#500/#502；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/checkpoint_log.py` — 消费者：proofmesh/capacity.py, proofmesh/db.py, proofmesh/goldbach_gateway.py, proofmesh/goldbach_host.py, proofmesh/goldbach_sync.py, proofmesh/verifier.py, proofmesh/worker.py, scripts/migrate_sqlite_to_pg.py, tests/test_checkpoint_log.py, tests/test_goldbach_core.py；分项：#501/#504；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/cli.py` — 消费者：pyproject.toml 的 proofmesh → cli:main；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/db.py` — 消费者：proofmesh/cli.py, proofmesh/goldbach_gateway.py, proofmesh/goldbach_sync.py, proofmesh/import_gap.py, rust/crates/pm-service/tests/live_parity.py, scripts/check_summary_compat.py, scripts/migrate_sqlite_to_pg.py, tests/conftest.py, tests/test_goldbach_pg_state.py, tests/test_goldbach_recovery.py, tests/test_pg_schema_migrations.py；分项：#495/#503；仍阻塞；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；SQLite 导入替代仍缺口；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/executor.py` — 消费者：proofmesh/goldbach_sync.py, proofmesh/import_gap.py；分项：#500；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach.py` — 消费者：proofmesh/goldbach_gateway.py, proofmesh/worker.py；分项：#496；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_contract.py` — 消费者：proofmesh/goldbach.py, proofmesh/goldbach_host.py, proofmesh/goldbach_runtime.py, proofmesh/goldbach_sources.py；分项：#496/#497；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_gateway.py` — 消费者：proofmesh/cli.py, tests/test_goldbach_core.py, tests/test_goldbach_pg_state.py, tests/test_goldbach_recovery.py, tests/test_goldbach_sources.py；分项：#496/#497；仍阻塞；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_host.py` — 消费者：proofmesh/goldbach_gateway.py, proofmesh/goldbach_sync.py, tests/test_goldbach_core.py, tests/test_goldbach_pg_state.py, tests/test_goldbach_recovery.py；分项：#496/#497；仍阻塞；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_kproof_submit.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#497；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_policy.py` — 消费者：proofmesh/db.py, proofmesh/goldbach_gateway.py, proofmesh/goldbach_host.py, proofmesh/goldbach_sync.py, scripts/migrate_sqlite_to_pg.py, tests/test_goldbach_core.py, tests/test_goldbach_recovery.py；分项：#496；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_runtime.py` — 消费者：proofmesh/cli.py, proofmesh/goldbach_gateway.py, proofmesh/goldbach_host.py, proofmesh/goldbach_sync.py, proofmesh/import_gap.py, tests/test_goldbach_core.py, tests/test_goldbach_recovery.py；分项：#496；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_sources.py` — 消费者：proofmesh/goldbach_gateway.py, proofmesh/guard.py, tests/test_goldbach_sources.py；分项：#496；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_sync.py` — 消费者：proofmesh/cli.py, tests/test_goldbach_core.py, tests/test_goldbach_pg_state.py, tests/test_goldbach_recovery.py, tests/test_worker_bundle.py，pyproject.toml 的 proofmesh-goldbach-sync → goldbach_sync:main；分项：#496/#497；仍阻塞；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/guard.py` — 消费者：proofmesh/goldbach.py, proofmesh/goldbach_runtime.py, proofmesh/goldbach_sources.py, proofmesh/overlays.py, proofmesh/verifier.py, proofmesh/verifier_contract.py, proofmesh/verifier_modules.py, tests/test_goldbach_sources.py, tests/test_verifier_core.py；分项：#500/#502；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/hardware.py` — 消费者：proofmesh/worker.py, tests/test_hardware.py；分项：#500；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/http_transport.py` — 消费者：proofmesh/goldbach_gateway.py, proofmesh/goldbach_runtime.py, proofmesh/goldbach_sync.py, proofmesh/import_gap.py, proofmesh/worker.py, tests/test_http_transport_replay.py, tests/test_worker_admission_startup.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/import_gap.py` — 消费者：proofmesh/cli.py, proofmesh/goldbach_gateway.py, proofmesh/goldbach_sync.py, tests/test_goldbach_core.py, tests/test_import_gap.py，pyproject.toml 的 proofmesh-import-gap → import_gap:main；分项：#496；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/local_config.py` — 消费者：proofmesh/goldbach_gateway.py, proofmesh/goldbach_host.py, proofmesh/goldbach_policy.py, proofmesh/goldbach_runtime.py, proofmesh/verifier.py, proofmesh/worker.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/migrations.py` — 消费者：proofmesh/db.py, scripts/export_pg_schema_bundle.py, scripts/migrate_sqlite_to_pg.py, tests/test_pg_schema_migrations.py；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/overlays.py` — 消费者：proofmesh/worker.py, tests/test_verifier_inventory.py；分项：#500；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/pg.py` — 消费者：proofmesh/db.py, proofmesh/goldbach_sync.py, rust/crates/pm-service/tests/live_parity.py, scripts/check_summary_compat.py, scripts/migrate_sqlite_to_pg.py, tests/conftest.py；分项：#495/#503；仍阻塞；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；SQLite 导入替代仍缺口；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/presets.py` — 消费者：proofmesh/worker.py, tests/test_presets.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/redirect.py` — 消费者：proofmesh/goldbach_runtime.py, proofmesh/http_transport.py, proofmesh/worker.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/__init__.py` — 消费者：proofmesh/db.py, proofmesh/migrations.py, scripts/export_pg_schema_bundle.py, scripts/migrate_sqlite_to_pg.py；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/collaboration.py` — 消费者：proofmesh/db.py, proofmesh/schema/__init__.py；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/exploration.py` — 消费者：proofmesh/schema/__init__.py；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/identity.py` — 消费者：proofmesh/schema/__init__.py；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/metadata.py` — 消费者：proofmesh/migrations.py, proofmesh/schema/__init__.py；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/tasks.py` — 消费者：proofmesh/schema/__init__.py；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/verification.py` — 消费者：proofmesh/db.py, proofmesh/schema/__init__.py, scripts/migrate_sqlite_to_pg.py；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/timeouts.py` — 消费者：proofmesh/db.py, proofmesh/verifier.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/toolchain.py` — 消费者：proofmesh/local_config.py；分项：#500/#502；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/updater.py` — 消费者：proofmesh/worker.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/verifier.py` — 消费者：proofmesh/executor.py, proofmesh/goldbach.py, proofmesh/verifier_inventory.py, proofmesh/worker.py, scripts/check_summary_compat.py, tests/test_compiler_cleanup.py, tests/test_goldbach_core.py, tests/test_goldbach_recovery.py, tests/test_verifier_core.py, tests/test_worker_admission.py, tests/test_worker_compile_lock.py；分项：#500/#502；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/verifier_contract.py` — 消费者：proofmesh/db.py, proofmesh/goldbach_runtime.py, proofmesh/verifier.py, tests/test_goldbach_sources.py；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/verifier_health.py` — 消费者：proofmesh/db.py, proofmesh/worker.py；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/verifier_inventory.py` — 消费者：proofmesh/verifier.py, proofmesh/worker.py, tests/test_verifier_inventory.py；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/verifier_modules.py` — 消费者：proofmesh/overlays.py, proofmesh/verifier.py, proofmesh/verifier_health.py, proofmesh/verifier_inventory.py, proofmesh/worker.py, tests/test_verifier_inventory.py；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/worker.py` — 消费者：proofmesh/cli.py, tests/test_hardware.py, tests/test_presets.py, tests/test_verifier_inventory.py, tests/test_worker_admission.py, tests/test_worker_admission_retry.py, tests/test_worker_admission_startup.py, tests/test_worker_bundle.py, tests/test_worker_compile_lock.py，build_worker.py 写入 zipapp 的 __main__.py，Docker ENTRYPOINT 执行 worker.pyz；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/worker_protocol.py` — 消费者：proofmesh/local_config.py, proofmesh/worker.py；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/worker_version.py` — 消费者：proofmesh/worker.py, tests/test_worker_bundle.py，scripts/build_worker.py:163 读取源码中的版本和协议，:110 在 worker.pyz 内生成同名模块；分项：#502；迁移后可删；独立 Worker 制品仍须保留版本和协议。回归 test_build_worker_zipapp_is_host_free_and_runnable 对照 zipapp --version 与 manifest，并检查协议上下限。
- `rust/crates/pm-service/tests/live_parity.py` — 消费者：rust/crates/pm-service/tests/live_parity.rs:25 启动 Python 子进程，传入 Rust 测试二进制；Python 以独立 PG schema 回调 project_fixture_snapshots；分项：#499；仍阻塞；Rust 已实现投影，Python 仍负责造数和断言。回归入口为 pm-service 的 live_parity 集成测试。
- `scripts/build_worker.py` — 消费者：.github/workflows/ci.yml、deploy-staging.yml 运行制品构建，tests/test_worker_bundle.py 按文件动态加载；分项：#498/#502；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `scripts/check_compat_matrix.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `scripts/check_host_contract.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `scripts/check_rust_layers.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `scripts/check_summary_compat.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `scripts/check_verifier_image.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498/#502；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `scripts/checkpoint_inspector.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `scripts/export_pg_schema_bundle.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#495/#498；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；SQLite 导入替代仍缺口；回归：对应 issue 的入口验收尚未完成。
- `scripts/image_manifest.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `scripts/migrate_sqlite_to_pg.py` — 消费者：tests/test_sqlite_to_pg_migration.py；分项：#503；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `tests/conftest.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/conftest.py。
- `tests/test_capacity.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_capacity.py。
- `tests/test_checkpoint_log.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_checkpoint_log.py。
- `tests/test_compiler_cleanup.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_compiler_cleanup.py。
- `tests/test_deleted_modules_have_no_importers.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_deleted_modules_have_no_importers.py。
- `tests/test_deploy_templates.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_deploy_templates.py。
- `tests/test_deploy_topology.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_deploy_topology.py。
- `tests/test_goldbach_core.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_goldbach_core.py。
- `tests/test_goldbach_pg_state.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_goldbach_pg_state.py。
- `tests/test_goldbach_recovery.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_goldbach_recovery.py。
- `tests/test_goldbach_sources.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_goldbach_sources.py。
- `tests/test_hardware.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_hardware.py。
- `tests/test_http_transport_replay.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_http_transport_replay.py。
- `tests/test_import_boundaries.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_import_boundaries.py。
- `tests/test_import_gap.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_import_gap.py。
- `tests/test_pg_schema_migrations.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_pg_schema_migrations.py。
- `tests/test_presets.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_presets.py。
- `tests/test_sqlite_to_pg_migration.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_sqlite_to_pg_migration.py。
- `tests/test_verifier_core.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_verifier_core.py。
- `tests/test_verifier_inventory.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_verifier_inventory.py。
- `tests/test_worker_admission.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_worker_admission.py。
- `tests/test_worker_admission_retry.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_worker_admission_retry.py。
- `tests/test_worker_admission_startup.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_worker_admission_startup.py。
- `tests/test_worker_bundle.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_worker_bundle.py。
- `tests/test_worker_compile_lock.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：pytest tests/test_worker_compile_lock.py。

## 三类统计

| 分类 | 数量 | 判定 |
|---|---:|---|
| 已有 Rust 替代可删 | 0 | #493 要求的入口级受控证据尚未覆盖任何 Python 文件，保留回退。 |
| 迁移后可删 | 47 | Rust 已有部分替代，但所属 #495–#505 尚未完成入口验收，完成后按对应回归删除。 |
| 仍阻塞 | 34 | 仍有 Python 动态/打包/外部/PG/测试消费者，缺少等价 Rust 入口或受控证据。 |
| 合计 | 81 | 与固定 SHA 的 `git ls-tree` 一致。 |

“迁移后可删”不表示当前可删除。#312 是 Rust Host 迁移主线；#349 负责 Phase 4 账号/管理面收敛、schema 迁移交接和 Python HTTP Host 退役；#396 提供 Rust 侧 schema 迁移执行入口；#416 补齐 Phase 4 管理端点、settings 409、探索归因、MCP fallback 和未挂载路由。本清单把它们作为前置实现证据，不把未完成 issue 当成已替代。

## 实际受控调用记录

在 Linux、Python 3.14.10 及 PostgreSQL 16 测试实例上运行。以下命令从仓库根目录执行，Python 与项目测试依赖位于虚拟环境中。

```text
$ python -m proofmesh.cli --version
proofmesh 2.14.0

$ python scripts/build_worker.py --out /tmp/pm493-worker
生成 worker.pyz、worker.pyz.sha256、worker-bundle.json；bundle.engine_commit=adabfedabd7be03030bcb60322021de6360df675

$ python scripts/check_verifier_image.py deploy/Dockerfile.verifier --json
ok=true；runtime、participant、basic、heavy、verifier 五阶段；ENTRYPOINT=python3 -I /opt/proofmesh/worker.pyz

$ python scripts/check_rust_layers.py --self-test
OK (1 positive + 7 negative boundary checks passed)

$ python -m pytest -q tests/test_worker_bundle.py tests/test_goldbach_sources.py
189 passed, 2 skipped
```

此前用合成 lease `L-493` 调用 `proofmesh.import_gap` 得到 HTTP 502、退出码 1，仅覆盖导入失败分支。上面的 `proofmesh.cli --version` 是 Python CLI 检查。以下单独运行 Rust Host，并通过 PostgreSQL fixture 读取公开数据。

### Rust Host 启动与匿名读取

先为 `PROOFMESH_DATABASE_URL` 设置本地一次性 PG16 测试库的连接串，并激活安装了 `psycopg` 的测试虚拟环境。`temporary_schema` 创建随机命名的 schema，退出时清理。Host 子进程只接收本地 fixture 的连接参数，无成员令牌或外部凭据。端口 18510 须空闲。

```sh
git diff --exit-code adabfed -- rust proofmesh scripts tests
cargo build --manifest-path rust/Cargo.toml -p pm-host --bin pm-host
python3 - <<'PYHOST'
import http.client, json, os, subprocess, time
from proofmesh.db import ProofMeshDB
from proofmesh.pg import temporary_schema

with temporary_schema(prefix="pm_inventory") as (dsn, schema):
    ProofMeshDB(dsn, schema=schema).close()
    env = {"PATH": os.environ["PATH"], "PROOFMESH_DATABASE_URL": dsn,
           "PROOFMESH_RUST_PG_SCHEMA": schema, "PROOFMESH_RUST_ROUTES": "health,runtime",
           "PROOFMESH_RUST_BIND": "127.0.0.1:18510"}
    proc = subprocess.Popen(["rust/target/debug/pm-host"], env=env)
    try:
        for attempt in range(100):
            if proc.poll() is not None:
                raise RuntimeError("Host 启动失败")
            conn = http.client.HTTPConnection("127.0.0.1", 18510, timeout=2)
            try:
                conn.request("GET", "/api/runtime")
                response = conn.getresponse()
                assert response.status == 200
                print(response.status, json.load(response)["version"])
                break
            except ConnectionRefusedError:
                time.sleep(0.1)
            finally:
                conn.close()
        else:
            raise TimeoutError("Host 未就绪")
        conn = http.client.HTTPConnection("127.0.0.1", 18510, timeout=2)
        conn.request("GET", "/api/health")
        response = conn.getresponse()
        assert response.status == 401
        print(response.status, json.load(response)["error"])
        conn.close()
    finally:
        proc.terminate()
        proc.wait()
PYHOST
```

实际响应为 `200 2.14.0` 和 `401 bearer token required`。前者验证公开运行时元数据，后者验证健康接口的授权边界。

```sh
export PROOFMESH_REQUIRE_PG_TEST=1
export PROOFMESH_TEST_PYTHON="$(command -v python3)"
cargo test --manifest-path rust/Cargo.toml -p pm-data --test pg_integration -- --nocapture
cargo test --manifest-path rust/Cargo.toml -p pm-service --test live_parity -- --nocapture
python3 -m pytest -q tests/test_worker_bundle.py::test_build_worker_zipapp_is_host_free_and_runnable
```

PG16 集成测试 `5 passed, 0 failed, 0 ignored`。`python_live_parity` 通过，其 Python 驱动显式运行 `project_fixture_snapshots` 并通过；外层显示的 `1 ignored` 是该子测试的默认标记。Worker 制品回归 `1 passed`。

## 缺口和后继工单

- #495 负责 schema 真相源、bundle 导出和历史迁移，清除 `schema/`、`migrations.py`、`export_pg_schema_bundle.py` 的 Python 维护入口。
- #496/#497 负责 Goldbach sync/import/submit、官方 CLI 适配、未知回执和 PG 恢复状态机，完成后清除 gateway 组的 Python runtime。
- #498 负责 build/check/compat/image 维护脚本和兼容命令，#505 负责纯 Rust 制品、零 Python 构建和跨版本回滚门禁。
- #499 负责 pytest/live parity 到 Rust，当前全部测试文件仍阻塞删除。
- #500 负责本地 verifier、资源约束和结果归一化，#502 负责 worker 协议、准入和独立制品。
- #501/#504 负责事务 outbox、回放和离线排障 CLI，当前 checkpoint/inspector 入口仍阻塞。
- #503 负责 SQLite→PG 导入和中断重跑，当前迁移脚本仍阻塞。

## 回退规则

每一项在对应 issue 的 Rust 入口、无凭据受控调用和回归结果齐备前保持 Python 路径。外部官方 CLI、PG、Docker 平台和旧版客户端未在本地 fixture 中完全替代时，不标为可删。

## 复算 Python 静态消费者

从仓库根目录执行以下命令，输出每个跟踪文件及直接导入它的文件。算法按导入者的包名解析相对导入，同时检查 `from package import child` 对应的子模块和 Python 加载其父包时执行的 `__init__.py`。制品生成、子进程和 console script 的调用关系另取自清单列出的入口。

```sh
python3 - <<'PY'
import ast, importlib.util, subprocess
from collections import defaultdict
from pathlib import PurePosixPath

sha = 'adabfed'
paths = subprocess.check_output(['git', 'ls-tree', '-r', '--name-only', sha], text=True).splitlines()
modules = {}
for path in map(PurePosixPath, paths):
    if path.suffix == '.py':
        parts = path.with_suffix('').parts
        modules['.'.join(parts[:-1] if parts[-1] == '__init__' else parts)] = str(path)
readers = defaultdict(set)
for module, path in modules.items():
    package = module if path.endswith('/__init__.py') else module.rpartition('.')[0]
    tree = ast.parse(subprocess.check_output(['git', 'show', f'{sha}:{path}']))
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            names = [alias.name for alias in node.names]
        elif isinstance(node, ast.ImportFrom):
            base = importlib.util.resolve_name('.' * node.level + (node.module or ''), package)
            names = [base] + [f'{base}.{alias.name}' for alias in node.names]
        else:
            continue
        for name in names:
            while name:
                if name in modules and modules[name] != path:
                    readers[modules[name]].add(path)
                name = name.rpartition('.')[0]
for path in sorted(modules.values()):
    print(path, ', '.join(sorted(readers[path])), sep='\t')
PY
```
