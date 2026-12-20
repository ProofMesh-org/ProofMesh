# Host 数据库切换与回滚

## 破坏性迁移的停服窗口

涉及 [0025 身份](../proofmesh/schema/sql/migrations/0025-simplify-identity-tables.sql)、[0026 验证器](../proofmesh/schema/sql/migrations/0026-drop-verifier-tables.sql) 或 [0027 巡检](../proofmesh/schema/sql/migrations/0027-drop-patrol-tables.sql) 时，必须在停写窗口执行。升级会删除旧身份表和列、验证队列与证书表、巡检候选表。旧程序可能仍依赖这些对象，单独回切二进制会留下不兼容的数据库。后续黑板迁移须按届时实际发布清单重新演练。

### 窗口前

1. 记录已部署版本、候选版本、Host 和 Worker 目标、发布标记、服务配置和回退负责人。用候选 `pm-host --check-migrations` 比对当前库。命令只读，逐项核对版本、名称和校验值，包含基线 0。返回 2 时对照清单逐条查明差异，禁止把漂移、未知版本或丢失的历史记录当成普通新增迁移。编号允许跳号。空库须先单独初始化。
2. 使用受控的 PG16 客户端配置。以 `proofmesh` 用户核实本地 libpq 服务 `proofmesh-staging` 与 Host 环境中的目标为同一实例、同一库，核对 Host 的 schema 和数据库角色。备份覆盖全库，角色须可读取所有对象。核对磁盘余量、表空间、扩展和角色，保留库外配置与异地副本。禁止把 DSN、密钥或备份写入发布包或日志。
3. 在隔离库还原备份并演练升级、健康检查和恢复。`pg_restore --list` 只能读取目录，不能证明可恢复。核对 `schema_migrations`、身份与授权样本、`pm_projects`、`pm_work_items`、`pm_deliveries`、`pm_knowledge_entries`、积分事件和未决回执。确认外置验证器和适配器已接管对应职责。
4. 关闭入口，暂停外部适配器、兼容服务、定时任务及其他写入者，核对在途操作。为现存长事务留出排空时间。切换完成前保持入口关闭，候选进程的后台任务也可能写入，须提前停用或单独对账。

### 预发接收器

由运维人员单独更新固定的 [SSH 接收器](../deploy/proofmesh-host-deploy.sh)。普通上传只运行 `--check-migrations`，不执行 DDL。旧版二进制若不支持此命令会被拒绝。首次部署在确认空库及目标 schema 后，先以服务用户在已经加载 Host 环境的会话运行候选 `pm-host --migrate`，再核对清单。

需要改库时，运维人员在预发主机上以 root 创建 `/opt/proofmesh/.host-migration-window`，权限 `0600`，内容为本次上传使用的完整提交 SHA（单行）。授权文件由接收器所有，禁止符号链接和组或其他用户写入。它只匹配一次指定发布，SSH 上传不能开启此模式。

- 接收器在部署锁内停止 `pm-host.service`，以服务用户执行 `pg_dump -Fc` 并校验归档目录。完整备份发布到 `/opt/proofmesh/backups/`，同时保存 `.previous` 旧二进制路径和已有的 `.release` 元数据。备份失败会清理半成品并尝试恢复原先运行的服务，未消费的授权文件须由运维人员复核或撤回。
- 执行 DDL 前，授权文件改名为 `.host-migration-pending`。接收器依次执行候选 `--migrate`、`--check-migrations`、切换和本机健康检查。完成后，标记随备份归档为 `.completed`。若迁移、重启或检查失败，保留待恢复标记并尝试停止服务。该标记会阻止后续上传，须先人工确认服务确已停止。
- `PROOFMESH_MIGRATION_LOCK_TIMEOUT_MS` 默认 `5000` 毫秒，分别约束事务中每次等待锁的时间，覆盖 schema 初始化、迁移互斥锁及 DDL。它不限制整个迁移时长。若触发超时，先查看阻塞事务和迁移账本，再决定重试或恢复。不要盲目终止其他会话。

### 生产与恢复

[生产接收器](../deploy/production/README.md)继续只接受与制品清单一致的数据库。预发授权文件在生产无效。生产变更应另行审批，安排停写、停止旧 Host、备份、迁移和验证后再运行常规发布。生产接收器自己生成的发布前备份可能已包含新结构，须另存窗口开始时的旧库备份。生产切换失败时保持写入隔离，确认旧版未在不兼容的库上继续运行。

1. 在保持停写的情况下保存故障现场，核对迁移账本、切换后写入和外部提交。若能证明数据库未变且旧版仍兼容，可直接恢复旧版本。提交结果不明时先查库。
2. 需要回退数据库时，使用单独的空库和受控的恢复角色。下例假定已配置指向**新建空库**的 `proofmesh-restore` 服务，`DUMP` 指向经核验的窗口前备份。不要向在线库覆盖还原。

   ```sh
   pg_restore --exit-on-error --single-transaction --dbname=service=proofmesh-restore "$DUMP"
   psql -X -v ON_ERROR_STOP=1 --dbname=service=proofmesh-restore \
     -c 'SELECT version, name, checksum FROM schema_migrations ORDER BY version'
   ```

3. 比对窗口前清单和业务样本，逐笔核实增量与对外回执，保留原库。切换旧 Host 配置到已恢复库，恢复记录的二进制、发布标记及配套组件，验证本机健康和项目读写。确认恢复完成后归档待恢复标记，再逐一启用写入者、恢复流量。数据库还原无法撤销已发出的外部提交。

---

## v3.0.0 Host 兼容回退历史演练

以下记录仅适用于当时验证过的兼容版本组合。

这项演练检查 [#349](https://github.com/ProofMesh-org/ProofMesh/issues/349) 和 [#505](https://github.com/ProofMesh-org/ProofMesh/issues/505) 的 Host 二进制回退窗口。保留新版数据库，切回旧版 Host 后，原 Prover 需要能续租、读回提交状态、重试同一提交并写入新 checkpoint。

### 复跑

在 Engine 仓库根目录运行。准备独立、空白的 PostgreSQL 16 测试库，把连接地址放入 `PROOFMESH_DATABASE_URL`。测试账号需要创建临时 schema 的权限。测试使用独立的随机 schema，退出时清理该 schema。使用本机回环端口，不需要 Python、外部网关或在线账号。

```sh
set -eu
: "${PROOFMESH_DATABASE_URL:?请先配置独立的 PG16 测试库}"
lab=$(mktemp -d)
git archive v3.0.0 | tar -x -C "$lab"
cargo build --locked --manifest-path "$lab/rust/Cargo.toml" \
  --target-dir "$lab/target" -p pm-host
export PM_V3_HOST="$lab/target/debug/pm-host"
cargo test --locked --manifest-path rust/Cargo.toml -p pm-host \
  --test host_rollback -- --ignored --nocapture
```

[集成测试](../rust/crates/pm-host/tests/host_rollback.rs) 要求显式提供旧版二进制。旧版与当前版本分别构建，避免同名可执行文件相互覆盖。默认工作区测试会跳过这项演练。

### 判断依据

1. 用 v3.0.0 的 `pm-host --migrate` 初始化库。通过 REST 创建合成任务，通过 MCP 领取节点并保存带提交 ID 的 checkpoint。
2. 停止旧进程，用候选版本迁移并启动。检查原有迁移记录的版本、名称、校验和与应用时间均保留。读取任务并续租，重放原 checkpoint，提交一份合成证明并保留排队中的作业。
3. 停止候选进程，直接启动旧版 Host。保留数据库和队列现状，跳过旧版迁移。用同一身份、租约轮次和提交 ID 查询并重试。要求返回同一作业，原 checkpoint 可重放，新 checkpoint 可写入，迁移记录保持不变。

任一断言失败都应暂停该版本组合的回退放行。保留错误信息和对应提交，先在隔离库定位失败步骤。

### 2026-12-12 演练记录

Linux x86_64，PostgreSQL 16.2，Cargo 1.100.1。旧版取自 [v3.0.0](https://github.com/ProofMesh-org/ProofMesh/commit/ef31e318d60a1030b9af24a958aa6f0e462f28d5)，候选版取自 [dev](https://github.com/ProofMesh-org/ProofMesh/commit/aaff0fd744583ddfce4cd647b767c2872b4c3494)。两个版本均从对应提交按 Cargo.lock 本地编译。

| 阶段 | 预期 | 实测 |
| --- | --- | --- |
| v3.0.0 建库并写入 | 迁移到 7，建立第一轮租约 | 版本 7，领取成功，首次保存 checkpoint 成功 |
| dev 升级 | 追加迁移，保留原租约和回执 | 追加 8、9，原迁移记录未变，同轮续租成功，checkpoint 重放返回原保存时间，提交进入 QUEUED |
| v3.0.0 复用升级后的库 | 同轮可续租，重试不重复入队，允许新写入 | 任务与持有人一致，续租成功，查询与重试均返回原作业，新增 checkpoint 成功。最终保留两条 checkpoint 回执、一条公开验证作业，迁移记录仍到 9 且逐行未变 |

这个结果只覆盖上述提交组合与读写路径。迁移或 Host 版本变化后应重新运行。

## 验收范围

使用真实 Rust Host 进程、HTTP/MCP 和 PostgreSQL，验证后端设为 mock，关闭后台回收。作业保持排队以检验在途提交。Worker 执行、正式提交、生产切流和 Web / Client 独立回退仍需单独验收。历史数据、备份恢复和旧 Python 读路径见[迁移演练记录](pg-migration-evidence.md)。
