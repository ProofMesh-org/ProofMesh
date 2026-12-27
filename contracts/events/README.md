# 离线记录契约 F1

[源端 #492](https://github.com/ProofMesh-org/ProofMesh/issues/492) 与 [采集端 M3](https://github.com/ProofMesh-org/proofmesh-observability/issues/4) 共用 [trace.jsonl](trace.jsonl)、[legacy.jsonl](legacy.jsonl) 和 [输出约束](event.schema.json)。采集端应固定 Engine 提交读取这些文件，避免独立维护副本。输入是 UTF-8 JSONL，每行一个对象，上限 64 KiB。读取器只返回清洗后的 `Record`。落盘和转发都使用 `Record::json_line()` 并追加单个 LF，禁止转发原始行。

## 合成任务的因果顺序

[样本](trace.jsonl) 使用 `task-1`、`job-1`、`trace-1`。跨进程沿用这三个值，HTTP 请求各有 `request_id`，重试可更换请求 ID。下表记录一条离线合成时间线。状态转换发生在 PostgreSQL 事务内，提交成功后才可对外发布。样本未提交真实证明，网关行模拟已确认回执。

| 顺序 | 生产者和阶段 | 流 | 关联与时间来源 |
| --- | --- | --- | --- |
| 1 | pm-host / host.accept | diagnostic | 接收请求的 Host 时钟，关联请求、任务、作业 |
| 2 | pm-host / job.queued | state | PG 记录 QUEUED 的时间，与接收请求同组 |
| 3 | pm-host / queue.depth | metric | Host 采样时钟，深度 1，独立于任务链 |
| 4 | pm-worker / worker.claim | state | Worker 收到成功租约的时间，关联 Worker、claim 和租约代次 |
| 5 | pm-worker / worker.complete | diagnostic | Worker 完成编译的时间，耗时来自单调钟，不代表 Host 已接受 |
| 6 | pm-host / job.verified | state | PG 确认 VERIFIED 的时间，记录后续网关 outbox 键 |
| 7 | goldbach-gateway / gateway.receipt | state | 网关确认 ACCEPTED 的时间，用同一 outbox 键关联 |

`source_ms` 取上述来源，`stored_ms` 为节点首次持久化时间，均为 Unix 毫秒。旧档案未知落盘时间填 null。时钟可能偏移，点查按任务、作业、租约代次及 outbox 关系重建因果顺序。指标只按服务和阶段等低基数字段聚合，禁止使用事件、任务或其他稳定 ID 作指标标签。

生产者调用 `Record::from_source`，必须随源事务保存每次事件唯一的 `producer_key`。`event_id` 为紧凑 UTF-8 JSON 数组 `["pm.event.v2",service,producer_key]` 的 SHA-256 小写十六进制摘要。重放使用同一键，不使用重试次数或投递时钟生成身份。示例依次使用 `fixture-0` 至 `fixture-6`。关联字段按原始 UTF-8 字节分别取 SHA-256，一次转换，读回时不重复计算。此处理允许相等性关联，不能保证低熵标识匿名。生产者仅传入业务标识，禁止使用凭据、凭据摘要或证明正文作 ID。

## 双读与切换

| 输入 | 旧 v1 消费者 | 新 Reader |
| --- | --- | --- |
| pm.checkpoint.v1 | 沿用原格式 | 转 diagnostic，用 ts_ms，原始 JSON 值重序列化后的摘要作回放指纹，无法还原真实事件 ID、未记录的 trace 或落盘时间 |
| pm.event.v2 | 独立目录，不交给旧读者 | 识别三个流，忽略并移除未知可选字段 |
| 未知 schema | 不投递 | `unsupported` 加一，隔离该行后继续 |
| 无版本、超长、缺必要字段或无效 JSON | 不投递 | `malformed` 加一，继续处理下一行 |

隔离只保留分类计数，排障时使用源文件偏移，不复制原文。v1 缺少 `stage` 或阶段名称未识别时归为 `legacy.checkpoint`，仅保留枚举内的 outcome。v2 仍要求提供已知阶段。两个版本都拒绝类型错误的 `stage`。相同内容的旧事件可能具有相同指纹。输出仅允许 schema 所列字段。`detail` 限定为四个无符号整数和两个枚举，紧凑编码小于 256 字节；任意文本、路径、证明、嵌套对象和凭据均丢弃。新必需字段必须升级版本。保持旧写入器用于回退，双读先部署。此处只提供格式与离线读写库，实际卷归档与恢复见[节点档案操作说明](../../docs/NODE_EVENT_ARCHIVE.md)（#494），业务事务 outbox 见 #501。

在 `pm-host` 的 `diagnostic` 流中，Reader 保留两个阶段。`http.request.done` 表示一次已记录的请求结束，`detail.duration_ms` 为取整的请求耗时，`detail.outcome` 区分正常返回（`ok`）、409（`conflict`）、超时（`timeout`）和其他 5xx（`error`）。`mcp.commit_proof.done` 只表示内部提交步骤。统计请求时排除内部步骤和已归为 `legacy.checkpoint` 的历史行，未观测到请求时错误率和耗时未知。

先更新读取器及采集端的阶段白名单，再启用新写入器。旧版 Reader 无法识别含新阶段的 v2 行，回退时须保留兼容的读取器，尤其是重新打开活动段时。

## 复现

在仓库根目录运行 `cargo test --locked --manifest-path rust/Cargo.toml -p pm-host --bin pm-host checkpoint_sink` 验证 `pm.event.v2` 清洗与本地归档写入（PG outbox 与触发器兼容性见 `pm-data` 的 `pg_migration_integration`；原独立夹具测试 `--test event_stream` 已随 `#1043` 清理）。监控端用支持 Draft 2020-12 的校验器逐行验证输出。以下命令使用已安装 `jsonschema` 的 Python 环境。

```sh
python - <<'PY'
import json
from pathlib import Path
from jsonschema import Draft202012Validator
root = Path('contracts/events')
schema = json.loads((root / 'event.schema.json').read_text())
Draft202012Validator.check_schema(schema)
validator = Draft202012Validator(schema)
rows = (root / 'trace.jsonl').read_text().splitlines()
assert len(rows) == 7
for row in rows:
    validator.validate(json.loads(row))
PY
```

## 兼容扩展（迁移 9）与历史事件保留

`pm.event.v2` 新增可选生产阶段：`job.completed` 使用 `DONE`、`FAILED`、`EXPIRED` 并按作业关联；`verification.result` 使用 `VERIFIED`、`REJECTED`、`INCONCLUSIVE` 并按节点关联。原七行夹具与 ID 算法未变。触发器演进方面：`job.completed`（随迁移 `0026` 删除 `verification_jobs` 及 `capture_terminal_job`）与 `gateway.receipt`（随迁移 `0029` 移除 `capture_gateway_receipt`）采集触发器均已退役；`pm_domain::event_stream` 与 `pm_data::event_outbox` 继续保留对应阶段枚举，用于解码和回放历史归档与 outbox 记录。具体判定与回退步骤见[节点档案说明](../../docs/NODE_EVENT_ARCHIVE.md)。
