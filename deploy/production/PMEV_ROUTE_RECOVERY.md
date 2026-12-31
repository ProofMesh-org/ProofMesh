# PMV / PMEV 改址与未决单恢复

**丢失接单回包（ACK）后保留原号，只查原中心。** 先暂停受影响入口的新派发和重试。查不到、超时或原中心退役都不能证明没有接单。禁止向新中心补投、换号重发、清台账或手工退额。

## 1. 盘点并停写

1. 记录变更前各时期的地址、中心标识、通道、Host 环境和凭据版本。确认旧地址背后的任务库仍属于原中心。保留原配置和回执校验配置，工单只记引用。
   对在途审批还须冻结执行环境、工作机标识、依赖模块和同机计划参数，否则同一次审批可能生成新编号，原号的防重复逻辑无法识别。
2. 暂停所有 Host 实例（含新旧槽位）的派发、后台轮询与重试，以及同步审批、合并、直连和路由入口，防止自动拉起。等在途请求收尾，确认所有旧写入进程已退出。首次查单也可能写路由台账。
3. 在同一停写窗口保留 Host PostgreSQL 快照、各中心收件记录和 SQLite 一致备份。用 SQLite 备份接口纳入已提交的 WAL，单拷主文件可能漏单。记录截点，原件留存，以下示例只用隔离副本。

## 2. 分页查未决单

清单使用与 Host 一致的数据库和 schema。若设置了 `PROOFMESH_RUST_PG_SCHEMA` 或兼容变量 `PROOFMESH_DB_SCHEMA`，两者非空时必须相同。指定的 schema 不可用或缺表时停止，不回退到 public。未指定时核对数据库连接的默认搜索路径。清单只做信封结构与归属检查，真实回执和业务结案仍由 Host 验证。

从仓库根目录运行，使用 Python 3.11+ 和 psycopg 3。通过受控环境向 `PROOFMESH_DATABASE_URL` 注入对应 PostgreSQL 副本的只读连接。账号只需查询 `external_verification_jobs`、`nodes` 和 `pm_delivery_verifications`，另需读 SQLite 副本。清单不请求中心、不给结案权限。不要用会触发结算的 `poll_mcp_job` 做盘点。

```sh
python deploy/production/inspect_pmev_pending.py --ledger drill/before.sqlite3 --limit 100 --offset 0
```

记录 JSON 的 `snapshot_epoch`。分别看 `mcp` 和 `v4` 下的总数 `total`、最老单龄 `oldest_age_seconds` 和明细 `rows`。同一个偏移量分别作用于两组，依次改为 100、200 等，直到两组都取全。两库及多次调用之间没有共同快照，运行中观察后须在停写时重核。单龄 `age_seconds` 从创建算起，轮询会刷新更新时间。

| 清单 | 逐单核对 |
| --- | --- |
| MCP 的全部 `pending=true` | 按 `job_id` 和原请求信封里的 `request_id` 查收件记录。`pending-*` 是占位号。`ack=true` 只表示已确认接单，`false` 仍可能已送达。 |
| V4 的 `pending_dispatch`、`dispatched` | 按 `project_id`、`delivery_id` 和原环境核查。空号也可能丢了 ACK，保持入口停派，勿换环境推算新号。 |
| 两组共有 | 比对 Host 的 `status`、路由 `phase`、`backend`、`center_id` 和规范地址摘要 `origin_sha256`。路由 `pending` 或 `accepted` 可在业务结束后长期保留。 |

有 `issue` 的行仍计入总数。退出码 0 只表示读取成功。`authorization_checked=false` 表明工具未核当前授权，即使 `issue=null` 也不能据此切流。

- `missing_request_id`、`invalid_envelope`、`ack_mismatch` 先核实原始记录。
- `missing_route`、`missing_owner` 对照历史证据补齐归属。
- `invalid_route`、`probe` 先隔离，检查通道、后端、ACK 和路由阶段是否冲突，或是否有未完成的查单探测。

## 3. 离线补齐历史归属

对照各时期受信配置、Host 原始记录和中心收件记录，另查同步审批、合并及直连记录。即使两边数量相同，也要逐号核对，包括仍可能重放的历史编号。旧版可能漏记 `primary`，这类旧号可能被当作新号探测当前主端，未核清前保持停派。

在隔离目录准备 UTF-8 的 `drill/owners.csv`，每行只写已核实的原归属。示例均为虚构值。

```csv
request_id,backend,origin,center_id
example-001,beta_lean,https://a.example.invalid,center-a
```

```sh
python deploy/production/import_pmev_routes.py drill/before.sqlite3 drill/owners.csv drill/candidate.sqlite3
python deploy/production/inspect_pmev_pending.py --ledger drill/candidate.sqlite3 --limit 100 --offset 0
```

使用独占目录和全新输出名，预先确认没有同名的 `-wal`、`-shm`、`-journal` 文件。逐条执行，导入失败立即停止。归属冲突或未完成的 `probing`、`probe_failed` 默认会阻止生成副本。

若需保留旧探测记录，先逐号登记并隔离，再在导入命令末尾加 `--quarantine-legacy-probes`。仅允许未列入 CSV 且 `generation` 为空（SQL NULL）的探测行原样保留。核对 `Preserved` 数量，这些编号仍被占用，不能据此查单、释放或重派。带代次的未完成探测仍会阻止导入，须先核查原端，勿删行解锁。

已有记录只补空缺，保留摘要和阶段。清单可含 `pending`、`accepted` 和原摘要有效的主端重试单，不要列入 `unsent`。新导入的历史号只可查单。旧两列 `request_id,backend` 只能占号或核对，不能补出地址。标准错误中的 `Quarantined` 统计全表缺地址或中心标识的行，可能与 `Preserved` 重叠。没有告警也不能排除漏号。对候选副本重新取全分页，逐号核对差异。

## 4. 只恢复原端查单权限

| 后端 | 当前地址 | 稳定中心标识 | 专用凭据 |
| --- | --- | --- | --- |
| `primary` | `PRIMARY_URL` | `PRIMARY_CENTER_ID` | `PRIMARY_SUBMIT_TOKEN` |
| `beta_lean` | `BETA_URL` | `BETA_CENTER_ID` | `BETA_SUBMIT_TOKEN` |
| `beta_dag` | `BETA_DAG_URL` | `BETA_DAG_CENTER_ID` | `BETA_DAG_SUBMIT_TOKEN` |

逐通道显式配置，轮换后重启所有实例。先用隔离请求验证每条启用通道和历史端的认证。旧配置若依赖转发入口凭据或让 DAG 借用 Lean 凭据，缺少专用值时不会匿名发单。仅在写事务确认是全新编号后，路由才可登记确实未发的结果并返回 503。原有同步审批与 V4 仍按原条件重试。其他已确认未发的编号保持占用，补齐凭据后由 Host 按正常业务流程重新发起。已接收或无法确定的旧单不改判。DAG 不继承 Lean 凭据，入口 `ROUTER_SUBMIT_TOKEN` 不用于上游。地址仅含 HTTP(S) 协议、主机及可选端口。中心标识匹配 `[A-Za-z0-9][A-Za-z0-9_.-]{0,63}`，缺省 `by-origin` 只适用于地址始终专属同一任务库的情况。

若当前 `BETA_URL` 已改指 B，且 A 的原地址仍通往原任务库，将下列格式的 JSON 数组通过密钥管理注入 `ROUTER_STATUS_TARGETS`。示例中的 token 是占位符。使用原端专用原始值，不带 `Bearer` 前缀，勿写入 CSV、台账、日志或工单。

```json
[{"backend":"beta_lean","origin":"https://a.example.invalid","center_id":"center-a","token":"EXAMPLE_ONLY"}]
```

历史授权精确匹配三个归属字段，仅用于 `POST /v1/status`，不可重派。轮换凭据时保留原归属。不得重复登记当前或历史目标。跨通道也不能让同一规范地址同时对应两个标识。同址换库前先停旧进程、撤旧授权并更换标识。路由无法识别未申报的 DNS 或代理改向。原地址已被 B 复用时，旧 A 单继续隔离，不能改写地址或把 A 的凭据交给 B。

## 5. 逐单恢复、结案与回退

1. 先在隔离环境演练 A 丢 ACK 后切 B。旧号未获授权时查单不联系任何中心并返回 503、`uncommitted=false`，恢复授权后仅查 A，新号按配置走 B。按两端收件记录确认旧号只投递一次。
2. 核清历史覆盖、隔离范围及原端授权，确认旧进程退出后，才将所有路由实例统一指向核准的新副本。核对 `ROUTER_DB_PATH` 及旧别名 `STATE_DB_PATH`、`DB_PATH`，确保同一持久文件、同一规范绝对路径和同一 WAL。拒绝空库、不同副本或不同名硬链接。
3. 恢复原有 Host 对账流程，保持新派发受控。核验完整原请求信封，正式结果沿用原端受信的工作节点及回执密钥校验，草稿按协议核验无签名的 `draft_result`。HTTP 200、排队或接单回放都不足以结案。历史授权不恢复 `retryable`、`retryable_sync` 的发单权，原绑定和当前可发的原主端仍须匹配。
4. 由 Host 正常处理有效终态。取恢复后的快照重查全部分页，按原号核对 MCP 的 `pending=false`、业务结果及一次结算记录。V4 单独核对交付结果。只有尚未 ACK 且确证未发的草稿或正式证明才走现有预留撤销流程，核对预留消失且只撤一次。清单中少了一行不能单独证明结案。
5. 对照原租约 `lease_epoch`，仅在 `same_lease` 为真时核对 `verify_attempts_used` 与 `max_verify_attempts`。草稿实际编译可消耗一次尝试，旧租约不能退到新租约。另核成员大单 `member_large`、全局多文件 `global_dag` 的并发占用及正式单的 `VERIFYING` 状态。并发占用可能跨租约。
6. 对持续 404、503、断连或无有效终态的单，登记原号、证据引用、单龄、占用、责任人和下次复查时间。保持隔离，暂停放量并提交业务负责人决定。永久失联的草稿可能继续占额，本工具无权强制结案或释放配额。确认无单依赖旧授权后再撤权。

**回退边界**　仅在尚未放流、确认无新写入和外呼且旧配置仍能正确定位原端时，才可撤销切换。一旦有写入、查单或派发，先重新停写，保留最新台账与 WAL，用理解新字段的版本核差恢复。禁止退回旧快照、混跑旧写入者或绕过路由补派。
