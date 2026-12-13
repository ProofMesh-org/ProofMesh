# 从历史 SQLite 快照导入 PostgreSQL 16

`pm-sqlite-import` 是离线命令。它使用内嵌的 SQLite 库，运行时只需要 Rust 可执行文件、源快照和 PostgreSQL。正常 Host 启动不会运行它。

## 准备和执行

1. 停止旧进程写入。用 SQLite 的备份接口制作独立快照，核对完整性和文件 SHA-256。保留原库、日志文件和快照。不要直接复制仍在写入的主文件，也不要删除 WAL。将独立快照只读挂载给导入进程。工具以 immutable 方式打开，要求整个过程文件不变。遇到同名 `-wal`、`-shm` 或 `-journal` 时会退出。
2. 备份 PostgreSQL，使用专用、空的目标模式。配置私有环境变量 `PROOFMESH_DATABASE_URL` 和 `PROOFMESH_DB_SCHEMA`。Host 和导入器应使用相同的模式。导入账号需具备建临时表、锁表、调整用户触发器和重置所属序列的权限。预留临时表、排序以及事务日志所需空间。整个导入与核对期间保持服务停写。
3. 在仓库根目录构建并运行。把示例路径换成只读快照所在路径。`--dry-run` 只读取 SQLite，检查完整性、外键、表、列和计数。它不会检查目标数据库。`--migrate` 是单独的准备事务，在空模式中创建当前结构。导入失败时该结构保留。

```sh
cargo build --locked --release --manifest-path rust/Cargo.toml -p pm-host -p pm-sqlite-import
bin=rust/target/release
snapshot=/mnt/backup/team.sqlite3
sha256sum "$snapshot"
"$bin/pm-sqlite-import" --sqlite "$snapshot" --dry-run
"$bin/pm-host" --migrate
"$bin/pm-sqlite-import" --sqlite "$snapshot" --import --batch-size 500
"$bin/pm-sqlite-import" --sqlite "$snapshot" --verify-only
sha256sum "$snapshot"
```

4. 核对两次文件摘要、各表行数和校验值、外键关系及业务抽样，再切换服务。参数错误退出 2，运行失败退出 1，成功退出 0 并向标准输出写 JSON。报告只应存到受控目录。`--schema` 可以显式指定目标。批量上限取 1 至 4096 行，编码后按约 4 MiB 分批，单行允许超出该大小。

## 支持范围

按表结构匹配 SQLite 3 普通数据表，不依赖 `user_version`。忽略视图、SQLite 内部表及源 `schema_migrations`。有数据的表必须在当前 PG 模式中存在，所有源列须有同名目标列。拒绝缺必填列、未知列、虚拟表、约束冲突与历史校验值漂移。目标独有列由数据库提供默认值。旧 `verifier_admissions.tier` 的 `shared` 和 `advanced` 分别映射到 `basic` 和 `heavy`。保留已有 Worker 归属行，按 Worker 补齐缺失的归属。没有 `seq` 的节点按父节点优先、同层最小可用源行号优先生成序号。

源数据分批进入会话私有临时表。`--verify-only` 需要临时表权限，核对持久数据时使用只读可重复读事务。对账按源列投影及补齐后的归属表进行。逐行对 PG 类型转换后的 JSON 字节取 SHA-256，按摘要排序并连接后再取 SHA-256，保留重复行。算法与旧工具不同，跨工具对照应比较实际行与下一序列值。不会把单独由目标生成的默认值当成源字段校验。

导入在暂存前检查目标为空，取得模式 advisory lock 和所有业务表写锁后再次检查。持久数据、用户触发器模式恢复、序列重置和对账处于同一事务。外键始终生效。锁等待上限为 10 秒。两个并发导入不能同时向同一空表集写入数据。提交后重复 `--import` 遇到非空目标会拒绝写入，改用 `--verify-only`。不支持覆盖目标和旧工具的参数全集，这些场景仍保留原 [Python 工具](../../../scripts/migrate_sqlite_to_pg.py)。

## 可选外置策略文件

若旧 Host 把设置另存为 JSON，在预检、导入、复验三步中传入相同的 `--legacy-state-dir DIR`。每个键先查找以快照文件名为前缀的 `.goldbach-pool.json` 或 `.goldbach-policy.json`，再查找以 `proofmesh.state` 为前缀的对应文件。文件须为普通文件且包含 JSON 对象，单个文件最多 16 MiB。不要使用符号链接。预检仅列出已发现的键。SQLite 中已有的同名设置和版本优先，缺失的设置以版本 1 一同写入。整个过程不会调用网关或主站。复验时应提供相同的快照和文件。缺失或变化的有效导入值会导致复验失败。

## 故障处理及复验

中断后先执行 `--verify-only`，处理提交成功但回复丢失的情况。发现差异时保持停写，核对目标模式和来源。确认业务表仍空且失败事务已退出后，按原参数重试。若已切换并产生新记录，保留现场并使用导入前备份恢复至独立模式核对，避免覆盖新数据。

`PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-sqlite-import` 在可创建隔离模式的 PG16 测试库运行。测试以合成约束错误中断写入，验证先写入表回滚、原序列状态 `(37,true)` 保留，修正后下一值为 56。还覆盖两个导入进程竞争、重复行、二进制、JSON null、自引用节点、历史归属和篡改后对账失败。

2026-12-12 使用 [空库](tests/fixtures/empty.sql)、[历史库](tests/fixtures/historical.sql)、[边界库](tests/fixtures/boundary.sql) 分别生成 SQLite 文件。旧 Python 和新 Rust 各导入独立的 PG16.15 模式，按表比较所有业务行，包括默认生成的节点序号，三组均一致。另在无外网的 Podman pod 内以专用 PG16 和无 Python 的只读 Debian trixie 容器运行 release 二进制，三组预检、导入和复验均成功，源文件摘要未变。这些是合成夹具，真实历史库仍需独立演练。

## Python 与 Rust 的事务回归对照

以 `19ec447` 为基线，在同一个 PG16 测试实例上分别运行旧 Python 套件和 Rust CLI 套件。每个场景使用独立 schema 与合成 SQLite 快照。[Python 套件](../../../tests/test_sqlite_to_pg_migration.py) 现仅保留校验失败和重试时的 checkpoint 回调顺序检查。[Rust 事务用例](tests/cases/transaction.rs) 从外部运行导入器，通过真实数据库状态、退出码和报错验证行为。

| Python 场景 | Rust 复现与实际结果 |
| --- | --- |
| 只读检查后有独立写者提交 | 用 schema advisory lock 让导入器停在初检之后，独立连接插入一行；释放锁后导入返回 1，保留该行，未写入设置，也未推进序列。另在初始目标已非空时持有同一锁，验证导入在请求写锁之前报告 `non-empty target`。 |
| 复查期间独立写者尝试写入 | 导入器持有业务表锁，等待测试端释放序列锁。独立连接尝试插入收到 `55P03`；释放序列锁后导入返回 0，只有快照中的两行。两个并发窗口均用 `pg_blocking_pids` 确认。 |
| 校验失败、事务回滚与重试 | 测试 schema 的写入规则在复制时插入额外行，真实摘要校验失败，返回 1。三张业务表仍空，序列仍为 `(37,true)`；移除规则后重试返回 0，下一值为 56。第二次导入拒绝非空目标，两次 `--verify-only` 的摘要与序列报告一致，设置行 `xmin` 和源文件字节未变。人为改动序列后复验返回 1，保留改动后的序列值。 |
| Worker 归属表存在或缺失（2 组） | 比较排序后的全部 `(worker_id, member_id, first_seen_at)`，包括历史归属与匿名 Worker；两种输入都能复验，篡改匿名归属后均返回 1。 |
| 事件捕获模式（4 组） | 按 `D/O/R/A` 分别初始化触发器，在实际导入队列表记录后读取 `pg_trigger.tgenabled`，四组均保留原模式并通过复验。 |

复现时设置 `PROOFMESH_DATABASE_URL` 指向隔离 PG16 测试库，再从仓库根目录执行：

```sh
PROOFMESH_REQUIRE_PG_TEST=1 python -m pytest -q tests/test_sqlite_to_pg_migration.py
PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-sqlite-import
```

退役前 Python 为 9 passed，Rust 为 9 passed（含已有 3 项；两类归属和四种触发器模式各在单项 Rust 测试内遍历）。Python 的 checkpoint 回调次序仍由旧测试覆盖；Rust 使用 CLI 退出码、诊断及已提交数据作为判据。Rust `--dry-run` 只检查源快照，目标空表预检属于 `--import`。
