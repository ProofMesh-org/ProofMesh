# #493 Python 残余清单与逐入口退役判据

## 固定范围与方法

固定提交为 `adabfedabd7be03030bcb60322021de6360df675`。命令 `git ls-tree -r --name-only adabfed | awk '/\.py$/'` 重建出 81 个跟踪文件。逐行消费者由固定提交 AST 的 `Import`/`ImportFrom` 解析，并补充 `pyproject.toml` console scripts、`scripts/build_worker.py` 生成的 `__main__.py`、Docker ENTRYPOINT 和 CI 调用。每个跟踪 `.py` 在下面恰出现一行。

## 逐文件清单

- `proofmesh/__init__.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/admission.py` — 消费者：proofmesh/goldbach.py, proofmesh/goldbach_gateway.py, proofmesh/goldbach_sync.py, proofmesh/verifier.py, proofmesh/worker.py, proofmesh/worker_protocol.py, tests/test_verifier_core.py, tests/test_worker_bundle.py；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/broadcasts.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#501；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/capacity.py` — 消费者：proofmesh/verifier.py, proofmesh/worker.py；分项：#500/#502；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/checkpoint_log.py` — 消费者：proofmesh/capacity.py, proofmesh/db.py, proofmesh/goldbach_gateway.py, proofmesh/goldbach_host.py, proofmesh/goldbach_sync.py, proofmesh/verifier.py, proofmesh/worker.py, scripts/migrate_sqlite_to_pg.py, tests/test_checkpoint_log.py, tests/test_goldbach_core.py；分项：#501/#504；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/cli.py` — 消费者：pyproject.toml [project.scripts] proofmesh → proofmesh.cli:main；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/db.py` — 消费者：proofmesh/cli.py, proofmesh/goldbach_gateway.py, proofmesh/goldbach_sync.py, proofmesh/import_gap.py, rust/crates/pm-service/tests/live_parity.py, scripts/check_summary_compat.py, scripts/migrate_sqlite_to_pg.py, tests/conftest.py, tests/test_goldbach_pg_state.py, tests/test_goldbach_recovery.py, tests/test_pg_schema_migrations.py；分项：#495/#503；仍阻塞；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；SQLite 导入替代仍缺口；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/executor.py` — 消费者：proofmesh/goldbach_sync.py, proofmesh/import_gap.py；分项：#500；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach.py` — 消费者：proofmesh/goldbach_gateway.py；分项：#496；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_contract.py` — 消费者：proofmesh/goldbach.py, proofmesh/goldbach_host.py, proofmesh/goldbach_runtime.py, proofmesh/goldbach_sources.py；分项：#496/#497；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_gateway.py` — 消费者：proofmesh/cli.py, tests/test_goldbach_core.py, tests/test_goldbach_pg_state.py；分项：#496/#497；仍阻塞；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_host.py` — 消费者：proofmesh/goldbach_gateway.py, proofmesh/goldbach_sync.py, tests/test_goldbach_core.py, tests/test_goldbach_pg_state.py；分项：#496/#497；仍阻塞；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_kproof_submit.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#497；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_policy.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#496；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_runtime.py` — 消费者：proofmesh/cli.py, proofmesh/goldbach_gateway.py, proofmesh/goldbach_host.py, proofmesh/goldbach_sync.py, proofmesh/import_gap.py, tests/test_goldbach_core.py, tests/test_goldbach_recovery.py；分项：#496；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_sources.py` — 消费者：proofmesh/goldbach_gateway.py, proofmesh/guard.py；分项：#496；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/goldbach_sync.py` — 消费者：proofmesh/cli.py, tests/test_worker_bundle.py, pyproject.toml [project.scripts] proofmesh-goldbach-sync → goldbach_sync:main；分项：#496/#497；仍阻塞；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/guard.py` — 消费者：proofmesh/goldbach.py, proofmesh/goldbach_runtime.py, proofmesh/goldbach_sources.py, proofmesh/overlays.py, proofmesh/verifier.py, proofmesh/verifier_contract.py, proofmesh/verifier_modules.py, tests/test_verifier_core.py；分项：#500/#502；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/hardware.py` — 消费者：proofmesh/worker.py, tests/test_hardware.py；分项：#500；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/http_transport.py` — 消费者：proofmesh/goldbach_gateway.py, proofmesh/goldbach_runtime.py, proofmesh/goldbach_sync.py, proofmesh/import_gap.py, proofmesh/worker.py, tests/test_http_transport_replay.py, tests/test_worker_admission_startup.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/import_gap.py` — 消费者：proofmesh/goldbach_gateway.py, proofmesh/goldbach_sync.py, tests/test_goldbach_core.py, pyproject.toml [project.scripts] proofmesh-import-gap → import_gap:main；分项：#496；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/local_config.py` — 消费者：proofmesh/goldbach_gateway.py, proofmesh/goldbach_host.py, proofmesh/goldbach_policy.py, proofmesh/goldbach_runtime.py, proofmesh/verifier.py, proofmesh/worker.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/migrations.py` — 消费者：scripts/export_pg_schema_bundle.py；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/overlays.py` — 消费者：proofmesh/worker.py, tests/test_verifier_inventory.py；分项：#500；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/pg.py` — 消费者：proofmesh/db.py, proofmesh/goldbach_sync.py, rust/crates/pm-service/tests/live_parity.py, scripts/check_summary_compat.py, scripts/migrate_sqlite_to_pg.py, tests/conftest.py；分项：#495/#503；仍阻塞；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；SQLite 导入替代仍缺口；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/presets.py` — 消费者：proofmesh/worker.py, tests/test_presets.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/redirect.py` — 消费者：proofmesh/goldbach_runtime.py, proofmesh/http_transport.py, proofmesh/worker.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/__init__.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/collaboration.py` — 消费者：proofmesh/db.py；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/exploration.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/identity.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/metadata.py` — 消费者：proofmesh/migrations.py；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/tasks.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/schema/verification.py` — 消费者：proofmesh/db.py, scripts/migrate_sqlite_to_pg.py；分项：#495；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/timeouts.py` — 消费者：proofmesh/db.py, proofmesh/verifier.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/toolchain.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#500/#502；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/updater.py` — 消费者：proofmesh/worker.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `proofmesh/verifier.py` — 消费者：proofmesh/executor.py, proofmesh/goldbach.py, proofmesh/verifier_inventory.py, proofmesh/worker.py, scripts/check_summary_compat.py, tests/test_goldbach_core.py, tests/test_goldbach_recovery.py, tests/test_verifier_core.py, tests/test_worker_admission.py, tests/test_worker_compile_lock.py；分项：#500/#502；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/verifier_contract.py` — 消费者：proofmesh/db.py, proofmesh/goldbach_runtime.py, proofmesh/verifier.py, tests/test_goldbach_sources.py；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/verifier_health.py` — 消费者：proofmesh/db.py, proofmesh/worker.py；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/verifier_inventory.py` — 消费者：proofmesh/verifier.py, proofmesh/worker.py；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/verifier_modules.py` — 消费者：proofmesh/overlays.py, proofmesh/verifier.py, proofmesh/verifier_health.py, proofmesh/verifier_inventory.py, proofmesh/worker.py, tests/test_verifier_inventory.py；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/worker.py` — 消费者：tests/test_hardware.py, tests/test_presets.py, tests/test_verifier_inventory.py, tests/test_worker_admission.py, tests/test_worker_bundle.py, tests/test_worker_compile_lock.py, scripts/build_worker.py generates __main__.py; Docker ENTRYPOINT worker.pyz；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/worker_protocol.py` — 消费者：proofmesh/local_config.py, proofmesh/worker.py；分项：#502；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `proofmesh/worker_version.py` — 消费者：proofmesh/worker.py, tests/test_worker_bundle.py；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `rust/crates/pm-service/tests/live_parity.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#499；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `scripts/build_worker.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498/#502；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `scripts/check_compat_matrix.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `scripts/check_host_contract.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `scripts/check_rust_layers.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `scripts/check_summary_compat.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `scripts/check_verifier_image.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498/#502；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：bundle/image CI。
- `scripts/checkpoint_inspector.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498；迁移后可删；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `scripts/export_pg_schema_bundle.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#495/#498；迁移后可删；Rust 对应：pm-host --migrate / pm-data embedded schema bundle；SQLite 导入替代仍缺口；回归：对应 issue 的入口验收尚未完成。
- `scripts/image_manifest.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#498/#505；迁移后可删；Rust 对应：两个分项均未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
- `scripts/migrate_sqlite_to_pg.py` — 消费者：无直接静态 import；由动态/打包入口消费；分项：#503；仍阻塞；Rust 对应：未发现同功能直接入口，缺口留在对应 issue；回归：对应 issue 的入口验收尚未完成。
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

“迁移后可删”不表示当前可删除。#312 是 Rust Host 主体迁移，#349 是 MCP/Planner 与 verifier 路由，#396 是 observability/PG 保留路径，#416 是 verifier/worker 迁移验收。本清单把它们作为前置实现证据，不把未完成 issue 当成已替代。

## 实际受控调用记录

环境为 Python 3.14.10、`proofmesh 2.14.0`，解释器 `/home/arcane/Projects/Project-Index/ProofMesh/proofmesh-288/.venv/bin/python`，固定 SHA 为 `adabfed`，未设置任何真实凭据，未访问官方写入接口。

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

Gateway dry-run 使用合成 lease `L-493`、模块 `Conjectures.Demo.Goldbach` 和 `http://127.0.0.1:9` 拒绝端口，无 token，实际返回 HTTP 502、退出码 1，未产生外部提交。Host 的 `--version` 和 Worker bundle 已实际调用。PG16 受控检查实际命令为 `$HOME/.cargo/bin/cargo test --manifest-path ../proofmesh-412-retry/rust/Cargo.toml -p pm-data --test pg_integration -- --nocapture`，结果 `4 passed, 0 failed`，其中需要 `PROOFMESH_DATABASE_URL` 的热读/契约 fixture 明确跳过，不能视为 PG16 连接验收。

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
