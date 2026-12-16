# Goldbach 同步进度与恢复（#496）

当前提供 Rust 库、Unix 单轮命令和隔离测试，定时任务仍由原调度器执行。保留相同的 `runtime_settings` v1 文档和乐观锁版本。已支持已有任务的目录复核，生产切换前仍需完成补缺与完整对照演练。

| 持久键 | 用途 |
| --- | --- |
| `goldbach_host_sync_state` | Host 全量和优先轮次的水位、计数及限流截止时间 |
| `goldbach_gateway_sync_state` | Gateway 独立水位、计数及限流。Host 限流不会阻止它运行 |
| `goldbach_sync_state` | 历史共享记录，保留原值，两个新读者均不使用 |
| `goldbach_gateway_catalogue` | 现有 Gateway 的题目、首次发现时间和公开详情。Gateway 复核完成后与独立进度同事务更新 |
| `goldbach_outbox` | 外部提交记录。调度和分页代码不执行提交或重试 |

`last_full_sync_at`、`last_priority_sync_at` 和 `retry_after` 是 Unix 秒。`full_sync_runs` 与 `priority_sync_runs` 分别累计完成轮次，`priority_checks` 只累计优先检查。`grace_period_pauses`、`fast_retirements` 和 `rate_limit_deferrals` 累计暂停、退役和限流。未知文档版本拒绝写入。两层都到期时先全量，默认对照间隔为 300 和 15 秒。截止时间前拒绝完成，重复限流取更晚时间。与旧实现相比，拒绝水位倒退；限流中的半次扫描不标记完成。

## 读取与提交边界

1. 在读事务中读取来源的 `Checkpoint` 和候选任务，结束读事务后再访问上游。优先查询返回 1 至 256 项，按未过期租约总数、重点标记、优先级降序，再按任务编号升序。基础查询沿用旧版排序。`Batch::plan` 在此之上加入跨轮轮转。
2. `active_tasks` 通过调用方提供的读函数逐页查询。页长为 100，偏移量取已读取的唯一条数。多页扫描从零再读一次，只有 ID 集合相同才接受第二遍的元数据。空页未达总数、重复 ID、总数变化、超限或传输失败会放弃本轮。偏移量不持久化。取消后重新从零扫描，避免列表变化造成遗漏。
3. 使用同一数据库和模式的写事务进行本地更新。将事务所有权交给 `Checkpoint::commit`，在同一次提交中按原版本更新水位。版本冲突会回滚整笔事务，重新读状态和当前业务行再决定是否重做。遇到限流时丢弃未完成工作，另开事务只写该来源的退避时间。

## 对账与回退

在目标模式只读核对两组进度。先停止新调度，等待在途事务结束。核实最近完整轮次、未完成的题目和限流时间后，只启动单个旧调度器。不要清空同步状态或提交记录。

```sql
SELECT name,version,value::jsonb->>'last_full_sync_at' AS last_full,
       value::jsonb->>'last_priority_sync_at' AS last_priority,
       value::jsonb->>'retry_after' AS retry_after
FROM runtime_settings
WHERE name IN ('goldbach_host_sync_state','goldbach_gateway_sync_state','goldbach_sync_state')
ORDER BY name;
```

在配置专用 `PROOFMESH_DATABASE_URL` 的 PG16 环境运行以下测试。分页读取使用合成响应，无官方网络请求。

```sh
cargo test --locked --manifest-path rust/Cargo.toml -p pm-domain goldbach_sync
cargo test --locked --manifest-path rust/Cargo.toml -p pm-service --lib goldbach::catalogue
PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-data --test pg_goldbach_sync
python -m pytest -q tests/test_goldbach_recovery.py tests/test_goldbach_pg_state.py -k 'priority_selection or two_tier_tick or independent_after_reopen'
```

## 优先任务状态变更

`Detail::parse` 要求返回的任务 ID 与请求相同。模块名可从 `lean/` 下的文件名派生，冻结命题按旧工具调整紧凑取模表达式的空格并统一换行。布尔字段不接受字符串。`priority::reconcile` 仅处理 Host 来源的有限批次。调用者须先完整取得详情，失败时丢弃该批，限流信息单独持久化。按任务 ID 排序加锁后复核模块名、命题和本地状态。冻结目标不一致、重复 ID、状态版本冲突和 SQL 错误均回滚整个批次，包括更新过的任务与同步计数。

| 观察到的状态 | 本地动作 |
| --- | --- |
| 已证、已解决、关闭或反驳 | 只退役一次，记录前态，释放节点租约，结束活跃贡献和探索，停止待处理的重拆与证书工作 |
| 宽限、答案审核或关闭领取 | 暂停派发与网关探索，保留已有证明节点租约、普通 Planner 探索和已合并内容 |
| 明确开放 | 策略允许且存在宽限记录时恢复网关探索和待命任务。已退役任务需由全量对账确认撤销 |
| 状态不明 | 保留原状态 |

在隔离 PG16 上，`pg_goldbach_sync` 同时覆盖两类探索、冻结目标漂移、政策关闭期间拒绝重开、重复退役及停止事件数量。旧版对照使用 `python -m pytest -q tests/test_goldbach_recovery.py -k 'priority_tier_pauses or full_and_priority'`。测试没有申请或提交真实任务。当前入口供库调用，定时器未切换。

## 优先任务轮转

Host 以 `goldbach_host_priority_rotation` 单独保存上一次轮转的任务 ID。第一次保留旧的前 N 项。之后前 N−1 项仍按原始规则选择，最后一个名额按任务编号从上次位置向后查找，排除前面已选的任务，到末尾再从头开始。即使上次选中的任务已退役，也能定位下一项。仅有一个名额时，所有符合条件的任务依次轮转。稳定候选集内每个任务都能在有限个成功轮次内被选中。

`Batch::plan` 在同一只读快照内获取候选和进度。调用方在事务外获取状态，只有与计划 ID 完全相同的整批结果可以提交。`Batch::apply` 将轮转位置、状态变更和进度放入同一笔事务。取消时丢弃计划，收到限流时使用 `Batch::defer`，两种情况都不前移轮转位置。旧版 Python 调度器忽略独立的轮转键。不得同时启动新旧定时器。

## 已有任务的全量目录复核

在读取 `catalogue-status` 前调用 `catalogue::Scan::start` 取得 Host 进度版本。`plan` 校验完整 `gaps` 数组中的唯一 ID 和布尔 `proved`，按 ID 返回待核对详情和本地缺失项。仅对结论发生变化、有宽限标记或目录要求暂停的本地任务查询详情。目录没有列出的本地任务保持原状，空目录也不会导致批量退役。缺失清单只作对账，外部领取、补建任务和定时运行尚未接入。

在事务外取得全部详情后调用 `Plan::apply`。详情缺失、重复、冻结目标变化、目录已解决而详情未确认、进度版本冲突都会放弃本轮。遇到限流使用 `Plan::defer` 只推进退避时间。已完成的全量轮次和任务变化一起提交，优先轮转位置与优先检查计数保持原值。

撤销退役时忽略历史上重复写入的 `GOLDBACH_PROVED` 前态。没有有效历史时，有合并内容的任务恢复为 `MERGED`，普通任务恢复为 `ACTIVE`。网关创建的任务恢复到待命，等待重新选中并确认工作租约。与旧版有一处保守差异，撤销前遗留的宽限记录和旧选中记录不足以重新派发。未知详情不会解除退役，目录仍显示宽限时也不会凭开放详情解除暂停。

用上文的 `pg_goldbach_sync` 命令复验，旧版对照为 `python -m pytest -q tests/test_goldbach_recovery.py -k 'full_sync_reopens_task or full_and_priority_keep or sync_tiers_keep_grace or priority_tier_pauses'`。预发切换前仍须在同一份脱敏快照的两个副本上核对完整任务集合和外部租约。

## 选择性补缺

`goldbach_sync::import::Plan` 接收独立选出的任务 ID、公开命题和调用者已认证的工作租约摘要。三者必须一一匹配。调用者负责核对上游身份及租约有效性，不能把未经检查的外部输入标为已认证。此接口不获取租约、不运行编译器，也不启用派发。

新任务、唯一根节点、来源记录及 Host 进度版本在同一个事务内提交。任务处于 `GOLDBACH_STANDBY`，`dispatch_enabled=0`。部分导入只使旧扫描版本失效，保留全量和优先轮次时间、次数与限流字段。重复导入相同契约不更新版本，既有任务的本地进度保持不变。冻结契约、根节点或进度版本冲突会回滚整批。

在隔离 PG16 运行 `PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-data --test pg_goldbach_import --test pg_goldbach_sync`。此入口尚未接入定时器或生产环境。

## 周期增量缺口发现与健康指标（#726）

`goldbach_sync::scan` 提供周期增量缺口发现，补足按需单轮命令与两段对账：每个获准扫描的 tick 只读一次上游 `catalogue-status` 清单（不做逐条详情拉取，遵守站点限流契约），把 `gaps` 数组与本地任务对照，将「发现缺失清单 + 健康快照」写入 `runtime_settings` 的 `goldbach_sync_health`。扫描对业务行只读；建任务仍走经过认证的选择性补缺（`goldbach_sync::import`），本模块只让发现可见、可分级，为那条路径提供有界、可查询的选题依据。目录清单的 gaps 行只保证 `id` 与 `proved`（`statement_sha256` 可选作漂移信号），因此本模块不创建任务，也不依赖逐条详情。

快照文档记录最近成功扫描时间、上游 `catalogue_revision`、主站开放缺口数、本地已导入数、缺失数、候选数（命中暂存允许清单者）、被跳过的畸形行数，以及发现清单（含 `first_seen_at`/`last_seen_at`，上限 2000 条，超出时 `truncated` 置位、总数仍如实记录）。失败扫描保留最近成功计数，并记录 `last_error` 与 `retry_after`。未知文档版本被拒绝而不是合并。

同一 schema 的各副本每轮先读取共享快照。只有达到 `next_scan_at` 和 `retry_after` 两个时间点且按版本成功抢占的副本才读取上游。存储不可用时跳过本轮。抢占期间 `next_scan_at` 至少覆盖 CLI 的 120 秒超时，完成后按本轮起点和配置间隔计算。结果按抢占版本写回，迟到的成功不能清除新限流，迟到的 429 只能延长仍有效的退避。

后台 loop 由 `PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS`（60–86400 秒，opt-in）启用，需要 `PROOFMESH_RUST_GOLDBACH_CLI` 指向可信 CLI 的绝对路径，站点用 `GOLDBACH_SITE`（默认 `https://www.goldbach.tech`）。`PROOFMESH_RUST_GOLDBACH_SYNC_STAGING_ALLOW` 是逗号分隔的题号前缀允许清单：命中的题目标为 `candidate` 暂存候选，其余保持 `observe` 只读观察；允许清单为空时全部只读观察。该 loop 是 Unix Host 适配器（可信 CLI 读取器是 Unix 组件），非 Unix 平台设置间隔时告警并不启动。loop 不推进两段对账水位，与旧调度器职责不同；但切换发现到 loop 前仍应遵守「不得同时启动新旧写入者」的纪律，避免上游配额双份消耗。

读端点 `GET /api/goldbach/sync-health`（路由组 `sync-health`，任意认证角色可读，verifier 受限）返回快照、最近 24 小时新增/停派计数与快照年龄，从不访问上游。每次实际扫描结束写一条 `sync.scan.done` checkpoint 事件，等待共享时间窗时记录 `sync.scan.deferred`。

### 全量快照自动补题（#726 片 4）

主站 `research/gaps.json` 的只读快照带有完整公开契约（`id`/`module`/`statement`/`imports`）与选题信号（`program`/`track`/`points_base`），不必逐题拉详情。设置 `PROOFMESH_RUST_GOLDBACH_GAPS_FILE`（绝对路径）与 `PROOFMESH_RUST_GOLDBACH_IMPORT_INTERVAL_SECS`（60–86400 秒，opt-in）后 Host 启动平台中性的补题 loop；`PROOFMESH_RUST_GOLDBACH_GAPS_REVISION` 可把主站 commit SHA 写进健康快照的 `catalogue_revision`。每 tick 先以该快照刷新健康快照（`gaps.json` 列出的条目按开放 gap 对待），再在运行时开关 `goldbach_auto_import_enabled`（`runtime_settings`，`{"enabled": true}`，默认关）打开时按选择器补题。

选择器环境变量：`PROOFMESH_RUST_GOLDBACH_IMPORT_PROGRAMS`、`PROOFMESH_RUST_GOLDBACH_IMPORT_TRACKS`（逗号分隔，命中任一即通过对应维度）、`PROOFMESH_RUST_GOLDBACH_IMPORT_MIN_POINTS`（`points_base` 下限）、`PROOFMESH_RUST_GOLDBACH_IMPORT_MAX`（每 tick 上限，1–200，默认 25，硬上限 200）。三者都没配时**不导入任何题**（fail closed），只刷新健康。导入走共享的公开契约校验与 `goldbach_import` 暂存（`GOLDBACH_STANDBY`、`dispatch_enabled=0`、根节点、`goldbach_created` 笔记），已有同 id 任务直接跳过、不改动；同批按 `points_base` 降序取前 `MAX` 条。上一轮结果写在 `runtime_settings.goldbach_auto_import_state`（`last_run_at`/`created`/`eligible`/`skipped_existing`/`skipped_invalid`/`capped`/`last_error`），读端点把它放在 `auto_import` 并补充 `sync_lag_minutes`（扫描距今分钟数，未扫描过为 `null`）与 `coverage_ratio`（`imported_gaps / open_gaps`，开放题为 0 时为 `null`）。该 loop 不推进两段对账水位，也不退役/刷新已导入题的上游状态（另走既有全量/优先对账入口）。

在隔离 PG16 复验：

```sh
PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-data --test pg_goldbach_sync_scan
```

测试使用合成目录，不发起官方站点请求。

## Gateway 多目录复核

`pm_host::gateway_scan::prepare` 先固定 Gateway 进度和缓存版本，再通过注入的 `DeskReader` 依次读取每个问题的目录、同一修订的注册表和活动页。读取时不占用数据库事务。`max_active` 限制全部目录合计的活动行数。分页结果需要从偏移零再次读取，只有两轮的 ID 集合相同时才使用第二轮的内容。这个限制不约束单条响应的字节数，实际传输适配器还需限制响应大小和请求时间。

读取中断或丢弃计划时保留旧缓存。有效的限流截止时间只写入 `goldbach_gateway_sync_state`，重启后在截止前不请求任何目录。冲突时放弃旧计划，从零重新读取。读取成功后调用者仍须逐项提供 `Resolution`，所有决定与冻结契约校验通过后才会一起提交 `goldbach_gateway_catalogue` 和 Gateway 进度。错误或过期的旧缓存不能单独用作派发凭据。

用隔离的 PostgreSQL 16 数据库复验。测试中第二个目录发生故障，再次读取遇到限流，旧计划无法提交。重新连接后先验证截止前上游调用数为零，再验证截止时一次完整扫描写入三个合成 ID 的首次发现时间。

```sh
PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-host --test gateway_scan
```

测试使用本地替身。这里没有启用生产网络适配器或定时任务。

## Unix Host 单轮命令

从仓库根目录构建 `cargo build --locked --manifest-path rust/Cargo.toml -p pm-host`。以下命令只适用于已迁移的独立 PG16 模式。通过受控环境设置 `PROOFMESH_DATABASE_URL`、`PROOFMESH_RUST_PG_SCHEMA` 和可信 CLI 可执行文件的绝对路径 `GOLDBACH_CLI`。命令要求显式模式，不回落到 public。CLI 必须能在自己的目录中以 `catalogue-status --problem goldbach` 输出 JSON，使用与详情请求一致的 `GOLDBACH_SITE`，默认 `https://www.goldbach.tech`。目录输出和错误合计限制 16 MiB、120 秒，单条详情限制 1 MiB、30 秒，不跟随重定向。HTTP 仅用于数字回环测试。

```sh
rust/target/debug/pm-host --sync-goldbach "$GOLDBACH_CLI"
# 只在独立演练库或已获准的单写者窗口执行下一行
rust/target/debug/pm-host --sync-goldbach "$GOLDBACH_CLI" --apply
```

预览读取到期轮次和上游数据，输出候选 ID 与缺失 ID，不写数据库。应用时重新读取，锁定并复核冻结契约，旧预览不构成写入授权。每次启动最多提交一个轮次。可由单个外部定时器每 15 秒调用一次，禁止与旧写入者同时运行。先全量后优先，优先每次最多 32 项。全量读取暂时不可用时允许已到期的优先检查独立提交，输出 `full_read_failed` 并以非零退出，不能将其算作全量成功。详情 HTTP 429 按 Retry-After 秒数或日期退避，无法解析时默认 60 秒。限流期间不请求上游。与旧实现不同，部分详情失败不推进对应轮次。此命令仅复核已有任务。`missing` 仅供后续经过认证的选择性补缺使用，命令不认领、不派发、不提交。

在切换前后使用同一受控 psql 服务配置和目标模式，保存下面的查询结果与单轮 JSON 日志。用已提交的 `operation_id` 中的版本号核对 Host 水位，再按 `checked` 中任务 ID 和轮次时间核对状态、历史记录。无状态变化的检查可能没有新增笔记。

```sh
psql -X -v ON_ERROR_STOP=1 -v schema="$PROOFMESH_RUST_PG_SCHEMA" <<'SQL'
BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL search_path TO :"schema";
SELECT name, version, value::jsonb FROM runtime_settings
WHERE name IN ('goldbach_host_sync_state','goldbach_host_priority_rotation','goldbach_gateway_sync_state') ORDER BY name;
SELECT t.task_id,t.status,t.dispatch_enabled,n.kind,n.created_at
FROM tasks t LEFT JOIN task_notes n ON n.task_id=t.task_id AND n.author_role='host'
AND n.kind IN ('goldbach_created','goldbach_retired_from','goldbach_grace_period','goldbach_reopened')
WHERE t.task_id LIKE 'L-%' ORDER BY t.task_id,n.created_at;
COMMIT;
SQL
```

若有差异，暂停新定时器并等待当前进程退出，按上面的 SQL 复核后，在原有环境中只恢复旧的单实例入口 `python -m proofmesh.goldbach_sync --config "$SYNC_CONFIG" --mode two-tier --interval 300 --priority-interval 15`。不要恢复旧水位覆盖已提交的业务状态。调度器回退不撤销已经完成的任务变更。

隔离复验用 `PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-host --test host_sync --test gateway_scan`。合成 CLI 与回环响应覆盖并发全量、优先回退、预览、429、进程重启、冻结命题冲突、退役和空闲轮次。实际部署、正式站点和生产定时器未在此测试中使用。

### 同快照优先轮次对照

在两个全新 PG16 模式创建相同的 `L-grace`、`L-solved`、`L-idle` 和对应的 OPEN 根节点。冻结目标均为 `Synthetic`、`True`，优先级依次为 60、60、1，设置相同的最近一次全量时间。用回环替身分别返回 `grace_period=true`、`proved=true`。先预览，确认数据库快照不变，再执行 Rust 应用，取输出 `at` 作为 Python `run_two_tier_tick` 的 `now`，用相同详情替身运行旧版。2026-12-12 实测两者检查的 ID 和顺序一致，任务状态依次为 `GOLDBACH_STANDBY`、`GOLDBACH_PROVED`、`ACTIVE`，节点状态、Host 笔记类型和完整同步进度文档（含版本）相同。此对照只涵盖合成优先轮次，不代表生产快照或所有选题与派发流程。

### 关联任务状态事件

在 `--apply` 的运行环境中启用 `PROOFMESH_CHECKPOINT_LOG=1`，将 `PROOFMESH_CHECKPOINT_LOG_PATH` 指向此定时器专用的受保护 JSONL 文件。事务成功提交后，每个实际改变状态的任务写一条 `gb.sync.task.committed` 诊断记录。`request_id` 对应本轮 JSON 的 `operation_id`，`task_id` 对应任务，`before_state` 和 `after_state` 记录变更。按数据库和模式分别保留日志。预览、版本冲突和未改变状态的查询不产生成功转换事件。此通道是提交后诊断，进程在提交与写日志之间退出时，以 PG 水位和任务笔记为准。单轮命令不取得常驻 Host 归档目录的锁。

```sh
jq -c --arg op "$SYNC_OPERATION_ID" 'select(.stage=="gb.sync.task.committed" and .request_id==$op) | {task_id,before_state,after_state}' "$PROOFMESH_CHECKPOINT_LOG_PATH"
```
