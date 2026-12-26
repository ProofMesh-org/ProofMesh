# Host 数据库切换与回滚

## 破坏性迁移的停服窗口

涉及 [0025 身份](../proofmesh/schema/sql/migrations/0025-simplify-identity-tables.sql)、[0026 验证器](../proofmesh/schema/sql/migrations/0026-drop-verifier-tables.sql) 或 [0027 巡检](../proofmesh/schema/sql/migrations/0027-drop-patrol-tables.sql) 时，必须在停写窗口执行。升级会删除旧身份表和列、验证队列与证书表、巡检候选表。旧程序可能仍依赖这些对象，单独回切二进制会留下不兼容的数据库。后续迁移 [0028 外部验证派发](../proofmesh/schema/sql/migrations/0028-external-verifier-dispatches.sql)、[0030 拆解操作](../proofmesh/schema/sql/migrations/0030-external-verifier-decomposition-ops.sql)、[0031 项目派发守卫](../proofmesh/schema/sql/migrations/0031-project-dispatch-guards.sql) 与 [0032 节点归属审计](../proofmesh/schema/sql/migrations/0032-node-contributor-changes.sql) 均为新增表、扩展约束或守卫触发器；跨过 `0025`–`0027` 破坏性迁移窗口后，仍不可在不恢复数据库的情况下直接回切至 `v3.0.0` 二进制。后续黑板迁移须按届时实际发布清单重新演练。

### 窗口前

1. 记录已部署版本、候选版本、Host 和 Worker 目标、发布标记、服务配置和回退负责人。用候选 `pm-host --check-migrations` 比对当前库。命令只读，逐项核对版本、名称和校验值，包含基线 0。返回 2 时对照清单逐条查明差异，禁止把漂移、未知版本或丢失的历史记录当成普通新增迁移。编号允许跳号。空库须先单独初始化。
2. 使用受控的 PG16 客户端配置。以 `proofmesh` 用户核实本地 libpq 服务 `proofmesh-staging` 与 Host 环境中的目标为同一实例、同一库，核对 Host 的 schema 和数据库角色。备份覆盖全库，角色须可读取所有对象。核对磁盘余量、表空间、扩展和角色，保留库外配置与异地副本。禁止把 DSN、密钥或备份写入发布包或日志。
3. 在隔离库还原备份并演练升级、健康检查和恢复。`pg_restore --list` 只能读取目录，不能证明可恢复。核对 `schema_migrations`、身份与授权样本、`pm_projects`、`pm_work_items`、`pm_deliveries`、`pm_knowledge_entries`、积分事件和未决回执。确认外置验证器和适配器已接管对应职责。
4. 关闭入口，暂停外部适配器、兼容服务、定时任务及其他写入者，核对在途操作。为现存长事务留出排空时间。切换完成前保持入口关闭，候选进程的后台任务也可能写入，须提前停用或单独对账。

### 已执行旧 dev 0033 的库（#1215）

旧 dev（如 `224a4ce2`）曾把 `task-pause-reason` 记为 0033。同步后，0033 是 `dispatch-guard-ttl`，任务暂停原因移到 0039，只有 SQL 首行注释中的编号改变。升级前按上文核对实例、备份和停写。旧 Host 仍会访问即将退役的表。

- `--check-migrations` 始终只读，遇到旧账本仍返回 2。不要手工清空校验值，也不要直接把旧 0033 改成派发守卫。
- `--migrate` 在同一事务中核对基线和截至 0032 的完整历史、旧 0033 的名称和指纹、后续记录不存在、`tasks.pause_reason` 的类型以及新 0033 和 0039 的定义。它保留旧账本到 `pm_dev33_schema_migrations`，将旧 0033 连同原执行时间移到 0039，并正常执行 0033 到 0038。提交前再次逐行核对完整账本。
- [旧研究分支部署](https://github.com/ProofMesh-org/ProofMesh/actions/runs/50432318174/job/155611455959) 曾执行 0013 到 0015。按 [0016](../proofmesh/schema/sql/migrations/0016-project-workbenches.sql) 保留的编号空档，只有三条记录的名称和校验值全部与 `66a610c9` 一致时，才会在核对归档副本后从活动账本移出。研究表和业务记录原样保留。缺一条、指纹变化或多出未知版本都会中止升级。
- [归档 SQL](../proofmesh/schema/sql/compat/dev-0033.sql) 将 0036 到 0038 涉及的十张旧表在原 schema 内改名，统一加 `pm_dev33_` 前缀，保留原有数据和权限。移除归档表指向活动任务和节点的外键，避免阻止删除或级联丢失历史。归档重名、结构不符或后续迁移失败会回滚整个事务。库内归档不能替代停写窗口的全库备份。
- 复核 `--check-migrations` 返回 0、0033 的守卫过期字段、0039 的原执行时间、任务暂停状态及归档表记录。保留归档至完成独立核验，恢复旧版时按下文在隔离库恢复备份。

### 预发接收器

由运维人员单独更新固定的 [SSH 接收器](../deploy/proofmesh-host-deploy.sh)。普通上传只运行 `--check-migrations`，不执行 DDL。旧版二进制若不支持此命令会被拒绝。首次部署在确认空库及目标 schema 后，先以服务用户在已经加载 Host 环境的会话运行候选 `pm-host --migrate`，再核对清单。

更新接收器前先暂停新上传，等待已有接收器进程全部退出，包括仍在等锁的进程。替换脚本并核对摘要后再恢复上传。部署锁只串行化部署，不能约束独立的安装操作。并发替换可能让已打开旧脚本的 Bash 按路径读到新文件的摘要。

每次发布先核对两条日志，记录作业链接、文件摘要和发布 SHA 即可。请勿粘贴环境文件、密钥、数据库内容或备份。

- `STAGING_RECEIVER sha256=… release=…` 分别记录锁内读取的接收器文件摘要和上传的发布 SHA。运维人员应核对 SSH 强制命令实际调用的文件，默认用 `sha256sum /usr/local/libexec/proofmesh-host-deploy`。把安装接收器时的提交号设为 `RECEIVER_REV`，在仓库中用 `git show "${RECEIVER_REV:?}:deploy/proofmesh-host-deploy.sh" | sha256sum` 比对原始字节。发布 SHA 不能代替接收器版本。
- `STAGING_MIGRATION mode=check-only` 表示即将只读检查。`mode=approved` 仅在归档目录校验通过且本地授权已转为待恢复标记后、执行迁移前输出。仍须核对授权记录、备份及最终的 `DEPLOY_OK` 和健康检查结果。缺行可能是旧版接收器或提前失败，不能据此推断已获授权或迁移成功。

需要改库时，运维人员在预发主机上以 root 创建 `/opt/proofmesh/.host-migration-window`，权限 `0600`，内容为本次上传使用的完整提交 SHA（单行）。授权文件由接收器所有，禁止符号链接和组或其他用户写入。它只匹配一次指定发布，SSH 上传不能开启此模式。

- 接收器在部署锁内停止 `pm-host.service`，以服务用户执行 `pg_dump -Fc` 并校验归档目录。完整备份发布到 `/opt/proofmesh/backups/`，同时保存 `.previous` 旧二进制路径和已有的 `.release` 元数据。备份失败会清理半成品并尝试恢复原先运行的服务，未消费的授权文件须由运维人员复核或撤回。
- 执行 DDL 前，授权文件改名为 `.host-migration-pending`。接收器依次执行候选 `--migrate`、`--check-migrations`、切换和本机健康检查。完成后，标记随备份归档为 `.completed`。若迁移、重启或检查失败，保留待恢复标记并尝试停止服务。该标记会阻止后续上传，须先人工确认服务确已停止。
- `PROOFMESH_MIGRATION_LOCK_TIMEOUT_MS` 默认 `5000` 毫秒，分别约束每次等待锁的时间，覆盖 schema 初始化、迁移互斥锁及 DDL。它不限制整个迁移时长。若触发超时，先查看阻塞事务和迁移账本，再决定重试或恢复。不要盲目终止其他会话。

### 生产与恢复

[生产接收器](../deploy/production/README.md)继续只接受与制品清单一致的数据库。预发授权文件在生产无效。生产变更应另行审批，安排停写、停止旧 Host、备份、迁移和验证后再运行常规发布。生产接收器自己生成的发布前备份可能已包含新结构，须另存窗口开始时的旧库备份。生产切换失败时保持写入隔离，确认旧版未在不兼容的库上继续运行。

1. 在保持停写的情况下保存故障现场，核对迁移账本、切换后写入和外部提交。若能证明数据库未变且旧版仍兼容，可直接恢复旧版本。提交结果不明时先查库。
2. 需要回退数据库时，使用单独的空库和受控的恢复角色。下例假定已配置指向**新建空库**的 `proofmesh-restore` 服务，`DUMP` 指向经核验的窗口前备份。不要向在线库覆盖还原。

   ```sh
   pg_restore --exit-on-error --single-transaction --dbname=service=proofmesh-restore "$DUMP"
   psql -X -v ON_ERROR_STOP=1 --dbname=service=proofmesh-restore \
     -c 'SELECT version, name, checksum FROM schema_migrations ORDER BY version' \
     -c 'SELECT n.nspname, c.relkind, c.relname FROM pg_catalog.pg_class c
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = current_schema() ORDER BY c.relkind, c.relname'
   ```

   确认恢复连接的当前 schema 与 Host 目标一致，将上述账本和对象清单与窗口前的同版本清单逐项比对。`--check-migrations` 核对账本，包含 0043 的版本还校验该索引。即使通过也要检查是否多出已退役表。仅当账本不存在或为空，且目标 schema 没有其他表、视图或序列时，`--migrate` 才能执行初装。其余情况下缺少基线 0 会触发漂移错误（退出码 2）。请保留现场并复查备份，避免直接补行或删除对象来绕过检查。

3. 比对窗口前清单和业务样本，逐笔核实增量与对外回执，保留原库。切换旧 Host 配置到已恢复库，恢复记录的二进制、发布标记及配套组件，验证本机健康和项目读写。确认恢复完成后归档待恢复标记，再逐一启用写入者、恢复流量。数据库还原无法撤销已发出的外部提交。

## 0043 在租成员索引的在线预建

[迁移 0043](../proofmesh/schema/sql/migrations/0043-leased-owner-index.sql) 为在租节点新增 `nodes_leased_by_owner` 部分索引。键取 `claimed_by` 第一个冒号前的至多 64 个字符，查询仍核对完整 ID 或字面前缀和到期时间。迁移不修改表的填充因子。

1. 核对目标库、schema、备份和变更授权。窗口前预建仅用于账本完整且校验值与 0042 版本完全一致的库。使用直连 PostgreSQL 16 或固定后端的会话池，迁移期间需要保持同一数据库会话。检查长事务、磁盘空间、WAL 归档和复制延迟。
2. 在已获准在线执行这项 DDL 时，以服务用户加载目标环境，执行候选版本的 `pm-host --prepare-lease-index`。它只预建并验证该索引，保持账本不变。构建期间可认领、续租和回收，但两轮表扫描会消耗 I/O，还可能等待旧事务。用 `pg_stat_progress_create_index` 查看进度。预建完成后，候选 `--check-migrations` 仍应因缺少 0043 记录返回 2。
3. 按原有停服、备份和授权流程执行候选 `--migrate` 和 `--check-migrations`。迁移器会复核并复用有效索引，在事务中登记 0043。未预建时，从正常 0042 升级也会使用 `CREATE INDEX CONCURRENTLY`，此时扫描仍占用接收器的停服窗口。预发接收器的普通上传只读，不能通过上传开启 DDL。初装及尚需执行 0041 或 0042 的旧库仍按原事务路径处理。

**中断与重试**　排除并行维护，并在整个重试期间保持互斥。只有 0043 尚未登记、同名索引定义完全匹配、检查维护锁后复查仍无效且对象编号未变时，迁移器才会并发删除后重建。重试可复用已建成但未登记的索引。遇到定义不符的同名索引、其他同名对象，或登记后索引缺失、失效，须先排查漂移。不要手工补写或删除迁移记录。

**应用回退**　旧查询可以在保留索引的库上运行。若 0043 已登记，用包含 0043 的匹配版本 `pm-host --check-migrations` 核验该账本。只含 0042 的旧版会把多出的 0043 视为漂移并返回 2，要求旧版预检通过的回退流程会被阻止。不要跳过预检。需要恢复到完全匹配 0042 的状态时，按上文在隔离库恢复变更前的备份并核对后续写入，再用旧版复检。

## 0041 租用节点索引的停写窗口

[迁移 0041](../proofmesh/schema/sql/migrations/0041-leased-nodes-index.sql) 在 `nodes` 上为 `status = 'LEASED'` 的节点建立 `nodes_leased_by_id` 部分索引。键为 `node_id`，与回收加锁顺序一致。仅续租时不会因修改到期时间而失去页内更新（HOT）的机会。

- `pm-host --migrate` 在单一事务内执行普通 `CREATE INDEX`，需扫描整张 `nodes` 表。该语句取得的 `SHARE` 锁允许普通查询，阻塞认领、续租、回收等写入直到事务结束。按上文停写并排空事务，先在同规模隔离库估算建索引时长和磁盘余量。锁等待超时不限制建索引耗时。事务内不能使用 `CREATE INDEX CONCURRENTLY`。
- `--check-migrations` 核对账本。另从目标 schema 的 `pg_indexes` 核对索引所属表、键和过滤条件，尤其注意升级前已有同名对象的情况。用有代表性的租用率检查查询计划和续租写入成本。租用率较高时 PostgreSQL 仍可能选择顺序扫描。

---

## 历史注记：v3.0.0 兼容回退窗口（已关闭）

早期 [#349](https://github.com/ProofMesh-org/ProofMesh/issues/349) 与 [#505](https://github.com/ProofMesh-org/ProofMesh/issues/505) 曾验证 `v3.0.0`（迁移 7）与早期 `dev`（迁移 8–9，基于 `mock` 后端演练）之间保留数据库的二进制回切窗口。自迁移 `0025`–`0027` 删除旧身份、内置验证队列与巡检表后，该跨代兼容窗口已关闭，相关历史回退演练套件与旧证据记录已退役；现行 PostgreSQL 16 迁移、项目读写与账户回归门禁见 [Native PG16 regression gate](NATIVE_PG_TESTS.md)。
