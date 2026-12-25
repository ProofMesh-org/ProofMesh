# Host 数据库切换与回滚

## 破坏性迁移的停服窗口

涉及 [0025 身份](../proofmesh/schema/sql/migrations/0025-simplify-identity-tables.sql)、[0026 验证器](../proofmesh/schema/sql/migrations/0026-drop-verifier-tables.sql) 或 [0027 巡检](../proofmesh/schema/sql/migrations/0027-drop-patrol-tables.sql) 时，必须在停写窗口执行。升级会删除旧身份表和列、验证队列与证书表、巡检候选表。旧程序可能仍依赖这些对象，单独回切二进制会留下不兼容的数据库。后续迁移 [0028 外部验证派发](../proofmesh/schema/sql/migrations/0028-external-verifier-dispatches.sql)、[0030 拆解操作](../proofmesh/schema/sql/migrations/0030-external-verifier-decomposition-ops.sql)、[0031 项目派发守卫](../proofmesh/schema/sql/migrations/0031-project-dispatch-guards.sql) 与 [0032 节点归属审计](../proofmesh/schema/sql/migrations/0032-node-contributor-changes.sql) 均为新增表、扩展约束或守卫触发器；跨过 `0025`–`0027` 破坏性迁移窗口后，仍不可在不恢复数据库的情况下直接回切至 `v3.0.0` 二进制。后续黑板迁移须按届时实际发布清单重新演练。

### 窗口前

1. 记录已部署版本、候选版本、Host 和 Worker 目标、发布标记、服务配置和回退负责人。用候选 `pm-host --check-migrations` 比对当前库。命令只读，逐项核对版本、名称和校验值，包含基线 0。返回 2 时对照清单逐条查明差异，禁止把漂移、未知版本或丢失的历史记录当成普通新增迁移。编号允许跳号。空库须先单独初始化。
2. 使用受控的 PG16 客户端配置。以 `proofmesh` 用户核实本地 libpq 服务 `proofmesh-staging` 与 Host 环境中的目标为同一实例、同一库，核对 Host 的 schema 和数据库角色。备份覆盖全库，角色须可读取所有对象。核对磁盘余量、表空间、扩展和角色，保留库外配置与异地副本。禁止把 DSN、密钥或备份写入发布包或日志。
3. 在隔离库还原备份并演练升级、健康检查和恢复。`pg_restore --list` 只能读取目录，不能证明可恢复。核对 `schema_migrations`、身份与授权样本、`pm_projects`、`pm_work_items`、`pm_deliveries`、`pm_knowledge_entries`、积分事件和未决回执。确认外置验证器和适配器已接管对应职责。
4. 关闭入口，暂停外部适配器、兼容服务、定时任务及其他写入者，核对在途操作。为现存长事务留出排空时间。切换完成前保持入口关闭，候选进程的后台任务也可能写入，须提前停用或单独对账。

### 预发接收器

由运维人员单独更新固定的 [SSH 接收器](../deploy/proofmesh-host-deploy.sh)。普通上传（未创建迁移窗口）只运行 `--check-migrations`，不执行 DDL；普通上传的 `--check-migrations` 才是停服前的预检，失败时不会进入 `systemctl stop`、备份或切换。旧版二进制若不支持此命令会被拒绝。自 `#1194` 起，`--check-migrations` 与 `--migrate` 在连接数据库前都会拒绝残留的 `PROOFMESH_RUST_ROUTES` / `PROOFMESH_RUST_TAKEOVER`（含空串或与新键同设）、非法 `PROOFMESH_CAPABILITIES` 和 `PROOFMESH_DB_SCHEMA`（含空串）。但在迁移窗口模式下，`host_command --migrate` 的配置拒绝发生在 `systemctl stop`、备份与 `.host-migration-pending` 生成**之后**，而非停服前：一旦触发，脚本不会执行 DDL，也不会自动重启服务，而是保持 `pm-host.service` 停服并保留 `.host-migration-pending`，要求按既有 pending 流程人工恢复（见本节下方 `.host-migration-pending` 说明与“生产与恢复”）。因此运维必须在创建窗口和上传候选包之前清理 `server.env`、`pm-host.env` 等实际环境来源中的旧键，仅保留并验证现行 `PROOFMESH_CAPABILITIES`（旧空 `PROOFMESH_RUST_TAKEOVER` 改写为 `PROOFMESH_CAPABILITIES=none`）与 `PROOFMESH_RUST_PG_SCHEMA` 配置有效；可先在不创建窗口的普通上传或等价加载 Host 环境的会话中用候选 `--check-migrations` 预先验证。首次部署在确认空库及目标 schema 后，先以服务用户在已经加载 Host 环境的会话运行候选 `pm-host --migrate`，再核对清单。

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

## 历史注记：v3.0.0 兼容回退窗口（已关闭）

早期 [#349](https://github.com/ProofMesh-org/ProofMesh/issues/349) 与 [#505](https://github.com/ProofMesh-org/ProofMesh/issues/505) 曾验证 `v3.0.0`（迁移 7）与早期 `dev`（迁移 8–9，基于 `mock` 后端演练）之间保留数据库的二进制回切窗口。自迁移 `0025`–`0027` 删除旧身份、内置验证队列与巡检表后，该跨代兼容窗口已关闭，相关历史回退演练套件与旧证据记录已退役；现行 PostgreSQL 16 迁移、项目读写与账户回归门禁见 [Native PG16 regression gate](NATIVE_PG_TESTS.md)。
