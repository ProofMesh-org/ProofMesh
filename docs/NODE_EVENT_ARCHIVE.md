# Node event archive

`pm-host` can archive its existing checkpoint stream to a local Unix filesystem while keeping its previous file or stderr output. Set `PROOFMESH_ARCHIVE_DIR` to a dedicated directory on a persistent volume. The variable is unset by default. `PROOFMESH_CHECKPOINT_LOG` and `PROOFMESH_CHECKPOINT_LOG_PATH` independently control the legacy sink. The archive does not send data over the network. An explicit archive configuration that cannot open or lock the directory fails Host startup.

| Producer | Suggested host directory | Container mount | Integration |
| --- | --- | --- | --- |
| Host | `/var/lib/proofmesh/archive/host` | `/var/lib/proofmesh/archive` | Set `PROOFMESH_ARCHIVE_DIR` to the mount path. |
| Worker | `/var/lib/proofmesh/archive/worker-<instance>` | `/var/lib/proofmesh/archive` | Allocate one volume per writer. Worker emission is a separate integration. |
| Gateway | `/var/lib/proofmesh/archive/gateway` | `/var/lib/proofmesh/archive` | Allocate a separate volume. Gateway emission and the transaction outbox are separate integrations. |

Create each directory for its service UID with mode `0700`. New files have mode `0600`. Use a local durable filesystem that supports `flock`, same-directory rename, directory fsync, and non-sparse writable allocation. Choose a dedicated directory outside the legacy log path, and grant read access only to the offline operator. A nonblocking kernel lock prevents concurrent writers and is released when the process exits, including SIGKILL. A replacement container uses the same UID and volume.

## Write and recovery semantics

`pm_host::archive::Archive::append` accepts a single F1 input row. The reader validates and normalizes it, stamps the node's own Unix UTC milliseconds and retains the stable `event_id`. Unknown or malformed inputs return an error. F1 requires a valid source time; very late or future source times never control deletion. A backward clock adjustment clamps the new persistence stamp to the active high watermark. Local civil time and daylight saving do not participate. Retention assumes the node UTC clock is trustworthy; a false forward step beyond the retention period can trigger cleanup.

The active file is `segment-<sequence>.open`. A full UTC hour boundary or an append beyond 16 MiB seals it by atomic rename to `segment-<sequence>-<first_stored_ms>-<latest_stored_ms>.jsonl`. Times bound records in the segment; sequence numbers preserve segment order across restarts. Every successful ordinary write syncs its newline-terminated record. Segment creation and rename also sync the directory. On restart, complete active rows survive, and an incomplete trailing line is reported by sequence, byte offset and length before truncation. A malformed *complete* line stops recovery for inspection. An append that cannot be confirmed returns an error; retries use the same stable event ID.

The Host runs maintenance immediately and every 60 seconds while running. It protects the active segment and only removes sealed segments whose newest storage time is at least 24 hours plus five minutes old. An older row can stay longer while its segment contains newer rows. Under normal hourly rotation, a newly eligible sealed segment is removed on the next tick, within 60 seconds. Maintenance resumes after restart. Failed I/O, scheduler delays and a stopped writer may extend retention. No cleanup deletes in-window records to regain capacity.

## Capacity and emergency records

`PROOFMESH_ARCHIVE_BUDGET_BYTES` defaults to 4 GiB for Host data plus reserve, and must exceed the 16 MiB segment plus the 2 MiB reserve. Size the volume for peak **normalized bytes/second** times `(86,400 + 300 + 3,600 + 60)` seconds, plus one 16 MiB active segment, 2 MiB of emergency slots, filesystem metadata and operational headroom (for example 25%). Check that expected input stays below the configured logical budget for that period. Keep space available for the filesystem journal and CoW allocations. The Host warns at 90% of the logical budget and during maintenance at 10% or less physical free blocks.

A full logical budget, `ENOSPC`, or `EDQUOT` returns `Dropped` for diagnostic and metric records, with process-local cumulative count and first/last persistence times on stderr. Monitor the service journal independently of the archive volume; a process restart starts a new counter interval. Durable state events take the separately preallocated `state.reserve` channel. Each of its 1,024 slots contains a commit byte and space for a normalized F1 row. The payload and LF are written and synced before setting and syncing commit byte `1`. `Reserved` means the slot is confirmed on disk. Maintenance copies it into a synced segment before clearing the slot. A crash between those operations permits duplicate copies of the same ID. A full reserve or failed reserve sync returns an error: the state producer must retain its pending event and retry, and must not acknowledge delivery. This API does not implement a business transaction outbox. Host checkpoint events are diagnostic.

## Offline inspection and rollback

Stop the writer or inspect a consistent read-only snapshot. Parse each complete LF-delimited F1 row in the sealed files and active file, sort by `stored_ms` and sequence as appropriate, and deduplicate by `event_id`. Never parse or emit a partial tail. Include committed emergency slots when checking for gaps. This example prints only their IDs from a stopped writer's archive:

```sh
python3 - "$PROOFMESH_ARCHIVE_DIR" <<'PY'
import json, pathlib, sys
with (pathlib.Path(sys.argv[1]) / 'state.reserve').open('rb') as f:
    while slot := f.read(2048):
        assert len(slot) == 2048
        if slot[0] == 1:
            print(json.loads(slot[1:].split(b'\n', 1)[0])['event_id'])
PY
```

To stop cleanup and roll back, remove `PROOFMESH_ARCHIVE_DIR`, configure the previous checkpoint sink as needed and restart the Host. Preserve the entire volume, including `.open`, the reserve and any repair evidence, for reconciliation.

## Synthetic evidence

Run from the repository root. All test volumes are temporary. No command fills a real filesystem.

```sh
cargo test --locked --manifest-path rust/Cargo.toml -p pm-host archive -- --nocapture
PM_ARCHIVE_TEST_IMAGE=docker.io/library/debian:trixie cargo test --offline --locked --manifest-path rust/Cargo.toml -p pm-host --lib offline_container_recovery -- --ignored --nocapture
```

The first command checks a real SIGKILL and tail recovery, interprocess exclusion, byte and UTC-hour rotation, backward clocks, the 23:59:59 / 24:00:00 / grace boundaries, explicit loss intervals and bounded state reserve replay. The controlled clock test writes 1,501 individual minute markers and compares all 1,440 IDs in the final rolling day. The container smoke test uses an already installed compatible image and two `--network=none` containers sharing a temporary bind-mounted directory. It kills the first after two durable records and a 14-byte torn tail, recreates the writer, and verifies IDs 1, 2 and 3 after one new append. A real 25-hour staging soak remains a separate acceptance gate.

## 验证作业事件投递（#501，首批）

迁移 8 创建独立的 `node_event_outbox`。历史迁移 0–7 保持原校验值。初始触发器禁用，消费者默认关闭。只在合成环境开启本阶段验收，尚无自动清理已确认行的策略，需监测 PG 占用。启用后，事件插入失败会回滚同一笔业务写入。归档 I/O 在提交之后独立运行，不占用业务事务。没有中心服务依赖，也不读取或发送 Goldbach 提交。

| 写入点 | 记录时机 | 含义 |
| --- | --- | --- |
| `verification_jobs` 行触发器 | 插入或转入 QUEUED | `pm-host` 记录 `job.queued`，包括重新排队 |
| 同一触发器 | 转入 CLAIMED 或领取代次改变 | `pm-host` 记录 `worker.claim`，时间为数据库观察到领取的时间，无法证明 Worker 已收到响应 |

只采集有非空 `task_id` 的作业。续租和重复写相同状态、代次不产生新事件。完成和验证记录由版本 9 单独控制，见下节。业务键为作业 ID 的 SHA-256。作业行锁串行化同一作业的变更，`job_seq` 递增，保留历史行。不同作业之间的 `cursor_id` 仅表示分配顺序，可能留空或晚提交，不能当作提交水位。投递按待确认状态查找，按作业阻止越序。每行保存随机 UUID `producer_key`，事件 ID 遵循 [F1](../contracts/events/README.md)，重试沿用该键。任务、作业、Worker 和领取标识在 PG 中只保存摘要。

### 合成环境演练

1. 使用已迁移的 PG 16 模式。Unix Host 配置私有 `PROOFMESH_ARCHIVE_DIR`、`PROOFMESH_RUST_BACKGROUND_TASKS=1` 和 `PROOFMESH_EVENT_CONSUMER=1`，与检查点共享节点的单写者。每个实例每批最多 32 行，两批之间至少 1 秒。多实例竞争时每个事件只需在获租节点持久化一次。
2. 在目标模式执行 `ALTER TABLE verification_jobs ENABLE TRIGGER capture_verification_event`。只捕获之后的变更。每次领取持有 60 秒租约，使用代次防止旧消费者确认。仅在普通段或应急槽同步完成后确认。写档后确认前中断会产生相同 ID 的重复记录，按 `event_id` 去重。
3. 用以下只读查询核对积压、游标及隔离。`available_at` 同时表示租约到期或下次重试时间。未确认数包括隔离和在途行。

```sql
SELECT min(cursor_id), max(cursor_id), count(*) FILTER (WHERE archived_at IS NULL) AS pending,
       count(*) FILTER (WHERE isolated_reason IS NOT NULL) AS isolated,
       pg_total_relation_size('node_event_outbox') AS bytes
FROM node_event_outbox;
SELECT cursor_id, job_seq, failures, isolated_reason, available_at
FROM node_event_outbox WHERE archived_at IS NULL ORDER BY cursor_id LIMIT 50;
```

档案写失败按 1、2、4、8、16、32、64 秒退避，第 8 次失败隔离为 `archive_io`。格式错误立即隔离为 `invalid_event`。同一作业后续事件保持等待。修复空间或卷故障后，用已核对的游标作为绑定参数执行以下语句。格式错误需先核对契约，禁止直接标记已投递。

```sql
UPDATE node_event_outbox SET isolated_reason=NULL, failures=0, available_at=clock_timestamp()
WHERE cursor_id=$1 AND isolated_reason='archive_io' AND archived_at IS NULL;
```

暂停消费者时设置 `PROOFMESH_EVENT_CONSUMER=0` 并重启。需要停止新增时另执行 `ALTER TABLE verification_jobs DISABLE TRIGGER capture_verification_event`，记录停采窗口。回退保留表和档案。恢复消费者会继续处理未确认行。只读导出方法见下节。

在已配置测试数据库的 Unix 环境运行 `PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-host --lib pg_event_outbox_recovery`。使用隔离模式和合成数据，覆盖回滚、双消费者、租约过期、写档后丢失确认、预算耗尽与扩容排空。测试直接推进租约时间并重开档案，未执行生产故障注入。

### 从 PG 快照回放到新目录（Unix）

在受信任的私有父目录运行。沿用 Host 的 PG 地址和模式配置，建议用仅有该模式 USAGE 和 `node_event_outbox` SELECT 权限的账号。命令直接进入只读导出，不运行迁移、HTTP 服务、租约消费或任何官方提交。以下两个例子分别按游标和事件来源时间筛选，都是左闭右开区间。时间单位为 Unix 毫秒。

```sh
pm-host --replay-events cursor 1 101 ./replay-cursor
pm-host --replay-events source-ms 1797033600000 1797120000000 ./replay-time
pm-archive-inspect --node replay=./replay-cursor --format json
```

每次命令开启一个 `REPEATABLE READ READ ONLY` 快照，按游标升序每页读取 256 行，包括待投、隔离和已确认记录。快照建立后提交的行要在下一次回放中查看。并发事务可能较晚提交较小的游标，跨次对账要覆盖重叠区间并按 `event_id` 去重。大量数据分窗导出可减少长事务和磁盘压力。

输出目录必须不存在。工具创建权限 0700 的目录和权限 0600 的临时文件，完整读取并同步后用硬链接发布一个供检查器读取的 JSONL 段。目标文件系统须支持硬链接。未完成的临时文件不作为成功结果，失败后检查空间、格式及权限，使用新目录重试。每条记录沿用原事件 ID，`stored_ms` 保留 null，检查器使用 `source_ms`。该输出只能证明业务事件在数据库快照中可见。核实某个节点的持久化情况仍需检查其原始卷。

### 作业终态与验证结果（迁移 9）

版本 9 追加三个独立且默认关闭的触发器。升级保留版本 8 的采集开关。先更新所有消费者、检查器和中心读取器，使其接受新增阶段和状态，再在合成环境开启下列触发器。旧消费者不能识别新增枚举，回退前先停止采集并用新版读者排空待投记录。保留新版工具用于读取这段时间的档案。

```sql
ALTER TABLE verification_jobs ENABLE TRIGGER capture_terminal_job;
ALTER TABLE verifications ENABLE TRIGGER capture_verification_result;
ALTER TABLE runtime_settings ENABLE TRIGGER capture_gateway_receipt;
```

- `job.completed` 记录 DONE、FAILED 或 EXPIRED，沿用同一作业序号。租约回收清空 Worker 和 claim 时，仅在代次未变的情况下使用变更前的关联摘要。DONE 只表示作业结束。
- `verification.result` 在 `verifications` 新增时记录一次单独的验证结果。只有参与判定、守卫通过、编译器实检并且 Lean 或 Docker 后端返回成功才记录 VERIFIED。明确失败记为 REJECTED，未计入结果、未实检或无法确认的成功记为 INCONCLUSIVE。单次成功不代表整个任务已经完成或官方已接受。
- 验证记录按节点序列化，内部业务键为 `node:` 加节点摘要。输出只给 `node_id` 和 `task_id` 的摘要，不猜测 `job_id`。不传送错误内容、验证事实或源码。任务、作业和节点时钟之间无全局提交顺序保证。

- `gateway.receipt` 仅观察本地 `goldbach_gateway_jobs` 中带提交编号的 accepted 变更。以任务、提交编号的摘要组合去重，按任务维护网关序号。只保存关联摘要，不保存原始状态文档、诊断或证明。读取器按 `goldbach-gateway` 生成事件 ID，不附带虚构的作业编号或租约代次。该事件不负责外部提交，也不认定积分到账。

关闭时将上述三条语句的 `ENABLE` 换为 `DISABLE`。即使终态采集关闭，版本 8 的排队和领取仍遵循原开关。回退至版本 8 消费者前必须先排空新增事件，历史回放使用版本 9 工具。

### 离线查看容量

在 Unix 上使用 `pm-host --archive-capacity DIR BUDGET_BYTES`，传入已有的私有档案目录和写入端配置的总字节预算。请使用停止写入后的目录或一致快照。命令不启动服务、不读取数据库、不创建目录，也不修复或清理段。成功时返回一行 JSON，告警位 1 表示普通段已使用至少 90% 的预算或文件系统可用空间不超过 10%。`headroom_bytes` 取逻辑剩余预算和扣除待分配应急区后的可用空间两者中的较小值。配额和其他进程写入仍会影响实际容量。目录超过 4,096 项、权限不符或段元数据异常时非零退出。
