# 历史归档文档索引

本目录存放已完成历史阶段或对应实现已退役的文档，仅供历史留痕与审计回溯，**不再维护**。当前架构、部署与日常开发请从 [仓库首页](../../README.md) 或下列现役文档进入。

| 归档文档 | 适用阶段 / 归档原因 | 现役替代入口 |
| :--- | :--- | :--- |
| [317-acceptance-report.md](317-acceptance-report.md) | `#317` Phase 1 Rust vs Python Host 对拍验收报告；Python Host 与对拍脚本已于 `#387` / `#1043` 退役 | [无 Python 原生 PG16 测试](../NATIVE_PG_TESTS.md) |
| [317-parity-runbook.md](317-parity-runbook.md) | `#317` / `v3.3.0` 读热面双跑切流与回滚操作手册；双 Host 对拍程序已于 `#880` 清理 | [Host 数据库切换与回滚](../host-rollback.md) |
| [493-python-inventory.md](493-python-inventory.md) | `#493` / `#510`（`adabfed`）Python 残余清单与逐入口退役判据，已被实时残余台账取代 | [系统架构真相源](../SYSTEM_ARCHITECTURE.md) |
| [507-RUNBOOK.md](507-RUNBOOK.md) | `#507` / `#777` Cutover-2B 前积分系统上线操作手册，外联上报与配置已迁至独立 Goldbach 适配器（`#1017`） | [集群运维、安全边界与团队部署](../OPERATIONS_AND_DEPLOYMENT.md) |
| [pg-migration-evidence.md](pg-migration-evidence.md) | `#495` / `#501`（`v3.0.0`）PostgreSQL 16 迁移与回退演练历史证据（依赖已退役的 Python `ProofMeshDB` 对拍） | [无 Python 原生 PG16 测试](../NATIVE_PG_TESTS.md) |
| [OFFLINE_ARCHIVE_25H_DRILL.md](OFFLINE_ARCHIVE_25H_DRILL.md) | `#575`（`c3218925`）跨节点 25 小时合成归档演练记录 | [离线档案排查](../OFFLINE_ARCHIVE_INVESTIGATION.md) |
| [ONLINE_METRICS_RFC.md](ONLINE_METRICS_RFC.md) | `RFC #263`（`ec62542`）在线成员、实例与租约统计口径提案，正式口径已合入接口契约 | [Host 接口契约](../INTERFACE_CONTRACT.md) |
| [compat-rollback-runbook.md](compat-rollback-runbook.md) | `#277` / `#1014` / `#1037` 跨仓独立回滚手册骨架（Worker 与 Host 升级回滚已整合至现役运维手册） | [Host 数据库切换与回滚](../host-rollback.md) |
| [GOLDBACH_SYNC_RECOVERY.md](GOLDBACH_SYNC_RECOVERY.md) | `#496` Cutover-2B（`#1017`）前 Goldbach 目录同步进度与恢复说明，同步进程已迁至独立适配器仓 | [集群运维、安全边界与团队部署](../OPERATIONS_AND_DEPLOYMENT.md#独立-goldbach-适配器对接与只读接口) |
| [GOLDBACH_UPLOAD_RECOVERY.md](GOLDBACH_UPLOAD_RECOVERY.md) | `#497` / `#1017` Cutover-2B 前 Goldbach 受控发送与回执核对，`pm-host` 对应 CLI 已退役 | [集群运维、安全边界与团队部署](../OPERATIONS_AND_DEPLOYMENT.md#独立-goldbach-适配器对接与只读接口) |
| [VERIFIER_RECOVERY.md](VERIFIER_RECOVERY.md) | `#890` / `#911` / `#950` `e2e_verifier_recovery.py` 本机验证器切换演练（依赖旧 Python Worker 演练脚本） | [独立 Verifier 派发与多档交付](../VERIFIER_DELIVERY.md) |
| [RUST_TOOL_CALLERS.md](RUST_TOOL_CALLERS.md) | `#498` / `#499`（`4b2c6b693905`）Rust 工具过渡期 Python 调用方快照 | [系统架构真相源](../SYSTEM_ARCHITECTURE.md) |
| [EXPLORATION_REPLAY.md](EXPLORATION_REPLAY.md) | `3a1b7f73` / `e085b13c` 百人协同探索对照回放实验记录 | [协作工作流与分层派发](../WORKFLOW_AND_DISPATCH.md) |
| [BENCHMARKS.md](BENCHMARKS.md) | `#47`（`6b1f5606`）旧版 `proofmesh benchmark` 本地 Lean 基准测试说明 | [做实验与自定义研究台](../EXPERIMENT_AND_CUSTOMIZATION.md) |
