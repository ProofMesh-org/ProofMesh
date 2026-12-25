> **归档文档（历史留痕，不再维护）**：适用版本/基线 `#495 / #501 / v3.0.0（ef31e318）`；现役替代入口见 [无 Python 原生 PG16 测试](../NATIVE_PG_TESTS.md)。

# PostgreSQL 16 迁移与回退演练（#495）

## 版本 8 增量复验（#501）

在 PostgreSQL 16.15 上重跑 13 项迁移测试，全部通过。发布版先建到版本 7，参考路径仅追加版本 8 的 SQL 和迁移记录，再与 Rust 直接迁移后的完整快照对照。空库、发布库、历史数据三组均一致，v3.0.0 只读检查通过。取消测试在版本 8 记录写入时中断并验证整笔回滚。下列摘要属于版本 7 的历史基线。

## 版本 7 原始演练

2026-12-12 使用 PostgreSQL 16.15、同版本 `pg_dump` / `pg_restore`、当前 Rust `pm-host` 以及 v3.0.0 发布提交 `ef31e318d60a1030b9af24a958aa6f0e462f28d5` 的 Python 包做了以下演练。使用随机隔离的 schema 和合成记录，没有使用生产数据。

Rust 导出器独立生成两次，结果均与 v3.0.0 发布 bundle 逐字节一致（50,454 字节，SHA-256 `90fc36f1c3abaad7ce6c381fb6a84de58c3cb6b78b385828f14e81d18fe760f5`）。基线为版本 0、名称 `base-ddl`、空校验和；版本 1–7 保留各自发布时的校验和。生成命令见 [Rust 维护说明](../rust/README.md#schema-migrations)。

## 双路径结果

对每种初始状态分别运行发布版 `ProofMeshDB` 初始化和当前 `pm-host --migrate`。快照比较每个表的列顺序、类型、默认值、可空性、身份列、索引定义、约束、触发器、函数、序列当前位置及所有表的行。跨独立安装比较时统一 schema 限定名，忽略 `schema_migrations.applied_at`，保留每个版本的名称与校验和。以下 SHA-256 来自相等的快照序列化结果。

| 初始状态 | 迁移结果 | 两条路径的 SHA-256 |
| --- | --- | --- |
| 空 schema | 写入基线和 1–7 | `a7cf8863f264eb959b72d4a75df2890faebf63c3b2fb84abadfbbc7effdd3136` |
| v3.0.0 发布版建库，已有任务、笔记、设置 | 已到版本 7，已有记录可读 | `8f9537d75cc8567c19b3f4f685cd90d42952e3ab07d4434be17a7bd16cc32c50` |
| 合成历史库，缺少 6、7 的版本行和硬件列，版本 1 的校验和为空 | 补录校验和，恢复硬件列，补写 verifier 归属记录 | `2922f1b5cafaf11f633dcdb5c669017104c8f1152badf5d3f5d6da8b0f2b07b1` |

每次升级后都以 v3.0.0 的只读 `ProofMeshDB` 调用 `goldbach_policy.snapshot`。已有数据的两个场景读出原候选任务和设置版本 4。

## 故障与回退

- **中途取消。** 测试触发器在写入版本 7 时等待专属锁，此时版本 6 的数据修复和版本 7 的 DDL 均已执行。用 `pg_blocking_pids` 确认阻塞，再用 `pg_cancel_backend` 取消该语句。进程返回 1。包含原始时间戳在内的完整快照与启动前相等；重新运行成功到达版本 7，读回修复的 verifier 归属记录。
- **并发启动。** 两个 `pm-host --migrate` 同时等待同一个 schema 锁，释放后都返回 0。随后两个服务进程同时启动，各自完成迁移校验，并通过带鉴权的 `/api/health` 返回 200。启动前后完整快照相等。
- **备份恢复。** 对历史库执行 `pg_dump --format=custom --schema` 后升级。在测试专用 schema 上删除升级结果，从归档用 `pg_restore --single-transaction --exit-on-error --no-owner --no-acl` 恢复。全量快照（含版本时间戳和序列状态）与升级前相等；v3.0.0 只读代码读回相同候选任务。归档仅覆盖所选应用 schema，不包含集群角色、所有权、权限及其他 schema；生产级集群备份需要单独验证其覆盖范围。

## 复现

在仓库根目录运行，提供隔离的 PostgreSQL 16 测试数据库、带 `psycopg` 的项目测试环境、Git 中的上述发布提交，以及 `PATH` 中的 PostgreSQL 16 客户端。通过环境设置 `PROOFMESH_DATABASE_URL`。测试角色须能创建和删除自己的 schema，并取消自己的后端查询。

```sh
cargo build --locked --manifest-path rust/Cargo.toml -p pm-host
PROOFMESH_MIGRATION_TEST_HOST="$PWD/rust/target/debug/pm-host" \
  python -m pytest -q -s tests/test_pg_schema_migrations.py -k release_migration
```

测试代码位于 [test_pg_schema_migrations.py](../tests/test_pg_schema_migrations.py)。运行后记录 PostgreSQL 和客户端版本、制品提交、三个快照摘要及测试退出码。若升级失败，先保留错误与版本记录，再对照部署前备份在隔离环境恢复并运行旧版读取检查。
