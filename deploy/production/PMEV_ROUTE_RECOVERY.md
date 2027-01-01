# PMV / PMEV 改址与未决单恢复

**丢失接单回包（ACK）后保留原号，只查原中心。** 先暂停受影响入口的新派发和重试。查不到、超时或原中心退役都不能证明没有接单。禁止向新中心补投、换号重发、清台账或手工退额。试点准入和放量条件见[普通设备接单与签收](../../docs/PMEV_COMPUTE.md)。

## 1. 盘点并停写

1. 记录变更前各时期的地址、中心标识、通道、Host 环境和凭据版本。确认旧地址背后的任务库仍属于原中心。保留原配置和回执校验配置，工单只记引用。对正式试点逐号比对 Host 业务记录 `payload_json` 中的 `formal_compute.center_id`、原签名别名和密钥摘要、`PM_VERIFY_FORMAL_CENTER_ID`、`BETA_CENTER_ID` 及中心实际任务库。池号只标识共享容量，不能证明中心身份。
   对在途审批还须冻结执行环境、工作机标识、依赖模块和同机计划参数，否则同一次审批可能生成新编号，原号的防重复逻辑无法识别。
2. 暂停所有 Host 实例（含新旧槽位）的派发、后台轮询与重试，以及同步审批、合并、直连和路由入口，防止自动拉起。等在途请求收尾，确认所有旧写入进程已退出。首次查单也可能写路由台账。关闭 `ROUTER_AUTO_DRAFT` 和 `ROUTER_PUBLIC_L1` 只停相应新入口，常规派发、查单、采样和回调须另行核实。
3. 在同一停写窗口保留 Host PostgreSQL 快照、各中心收件记录和 SQLite 一致备份。用 SQLite 备份接口纳入已提交的 WAL，单拷主文件可能漏单。记录截点，原件留存，以下示例只用隔离副本。
4. 核实所有共库写入和结算实例均能处理迁移 26123041 至 26123043。先在副本演练，再按发布流程统一升级。禁止新旧 Host 交错写入，旧进程仍可能在新进程查重后预留超界单。对已发生的混跑核对两个版本的派发记录、预留和中心收件，不能凭新版本报错排除旧单。

## 2. 分页查未决单

清单使用与 Host 一致的数据库和 schema。若设置了 `PROOFMESH_RUST_PG_SCHEMA` 或兼容变量 `PROOFMESH_DB_SCHEMA`，两者非空时必须相同。指定的 schema 不可用或缺基础表时停止，不回退到 public。未指定时核对数据库连接的默认搜索路径。

从仓库根目录运行，使用 Python 3.11+ 和 psycopg 3。通过受控环境向 `PROOFMESH_DATABASE_URL` 注入对应 PostgreSQL 副本的只读连接。账号须有目标 schema 的 `USAGE` 和 `external_verification_jobs`、`nodes`、`pm_delivery_verifications` 的 `SELECT`，跟踪库还须可读 `external_verifier_followup`（迁移 26123041）。另需读 SQLite 副本。工具以 PostgreSQL 只读可重复读事务和 SQLite `mode=ro` 分别取快照，不请求中心、不改库、不结案。

```sh
python deploy/production/inspect_pmev_pending.py --ledger drill/before.sqlite3 --limit 100 --offset 0
```

先记录 JSON 的 `snapshot_epoch`、`missing_columns` 和各组 `covered`。退出码 0 仅表示读取成功，可能只有部分覆盖。退出码 1 先排查连接、权限、基础表、schema 和台账。退出码 2 检查命令参数、环境变量或依赖。

- **旧库缺项不能当作零。** 若 `covered=false`，该组 `rows=[]`，统计为 `null`。如缺追查表或路由跟踪列，须另核旧账、中心收件与部署历史。迁移后新增空列不能还原历史信息。即使 `covered=true` 也要核对缺失列和逐行警告。
- 各组独立给出全组 `total`、最老已知单龄 `oldest_age_seconds`、单龄未知数 `unknown_age_count` 和本页 `rows`。单龄 `age_seconds` 从各自创建时间算，轮询和重试时间不代表单龄。已知创建时间早的在前，未知的在后。
- `--limit` 为每组 1 至 1000 条。`--offset` 同时作用于四组。本例依次改成 100、200 等，直到所有已覆盖组都取全。两库及多次调用之间没有共同快照，运行中观察后须在停写时重核。

| 清单 | 逐单核对 |
| --- | --- |
| `mcp` 的全部 `pending=true` | 按 `job_id` 和原请求信封里的 `request_id` 查收件记录。`pending-*` 是占位号。`ack=true` 只表示已确认接单，`false` 仍可能已送达。按 `router_notifications`、`unconfirmed_since`、`unconfirmed_probes` 核实跟踪和失联进度。|
| `v4` 的 `pending_dispatch`、`dispatched` | 按 `project_id`、`delivery_id` 和原环境核查。空号也可能丢了 ACK，保持入口停派，勿换环境推算新号。|
| `followup` 的追查与通知 | 取 `status IS NULL OR next_attempt_at IS NOT NULL`（含未来重试），并核查已有 passed、failed 或 error 终态却没有通知记录的草稿。`kind=trace` 追查原执行，`kind=notify` 核草稿终态通知。按 `job_id`、原号、`acknowledged`、`refunded`、`late`、`status`、`attempts` 和 `next_attempt_at` 核实。`job_present=false` 仍须逐号查证，不猜通道或单龄。|
| `open_slots` 的草稿执行槽 | 独立查 SQLite，含无对应业务记录的占位。仅计 `phase` 为 `pending` 或 `accepted` 且 `terminal` 为空的旧端 `draft`、`baseline` 和同池跨环境的 `auto`。分别看 `primary_total` 和 `auto_by_pool`。`auto_unknown_pool` 计入总量，若非零须隔离核查。带池号的 `baseline` 仍属旧端。`trial` 和 `probe` 不计入。|

**四组可能重叠，不能相加，也不能凭任何一组清零判定排空。** 草稿已退还验证次数，`mcp` 可能已无此行，追查和占槽仍在。路由已收终态但回包丢失时，通知仍待重试，执行槽已释放。槽数不能推算远端实际执行数或剩余预算。另核 `primary_at` 记录的最近 60 秒用量和最近一次队列采样以来的派发量，包括已结束的单和同步 `probe`。

比对 Host 的 `status` 与路由的 `phase`、`backend`、`center_id`、规范地址摘要 `origin_sha256`、`lane`、`pool_id`、`uncertain`、`terminal`。路由阶段可以在业务结束后仍为 `pending` 或 `accepted`。有 `issue` 的行仍计入总数。查看 `warnings` 和比对结果，`null` 不证明一致。`authorization_checked=false` 表明工具未核当前授权，即使 `issue=null` 也不能据此切流。

- `missing_request_id`、`invalid_envelope`、`ack_mismatch` 先核实原始记录。
- `missing_route`、`missing_owner` 对照历史证据补齐归属。
- `invalid_route`、`probe` 先隔离，检查通道、后端、ACK 和路由阶段是否冲突，或是否有未完成的查单探测。
- `delivery_mismatch`、`envelope_mismatch` 或 `terminal_mismatch` 先隔离。核对原始完整信封、`delivery_id` 和终态。`envelope_matches`、`terminal_matches` 只供对账，真实回执和业务结果仍由 Host 验证。
- 试点单核对 `formal_center_matches`。若为 false 或 `center_mismatch`，立即停派复核。若为 null、有 `formal_center_unchecked` 警告或归属不全，按第一节核对冻结配置，不视作匹配。清单不输出原业务载荷。
- `invalid_job_id` 表示追查编号损坏，清单隐去该值。停写后由有权限的操作人核对原表。
- `unscheduled` 表示按规则应追查或通知但未安排重试。保留未决记录，核查后台追查与原端证据。迟到正式单、确证未发的单无需补发草稿终态通知，不能按 `notified_at` 为空筛未决。

## 3. 离线补齐历史归属

对照各时期受信配置、Host 原始记录和中心收件记录，另查同步审批、合并及直连记录。即使两边数量相同，也要逐号核对，包括仍可能重放的历史编号。旧版可能漏记 `primary`，普通旧号首次查单可能探测当前主端，未核清前保持停派。`pmformal-` 只能查询原 `beta_lean`。缺行或误记为主端时，不探主端，也不代表未发。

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

旧台账即使已有地址、池号或终态，也可能缺中心标识和代次。只凭历史证据补原归属，勿从当前地址、`by-origin` 或池号推算。导入不重建代次、请求绑定、信封、分流资格或终态。逐号对照原库的池号、`lane`、信封摘要、`terminal`、占槽及分钟用量。已标记 `auto` 或 `trial` 的在途记录若缺必需的池号或信封摘要，应隔离核查。

## 4. 只恢复原端查单权限

| 后端 | 当前地址 | 稳定中心标识 | 专用凭据 |
| --- | --- | --- | --- |
| `primary` | `PRIMARY_URL` | `PRIMARY_CENTER_ID` | `PRIMARY_SUBMIT_TOKEN` |
| `beta_lean` | `BETA_URL` | `BETA_CENTER_ID` | `BETA_SUBMIT_TOKEN` |
| `beta_dag` | `BETA_DAG_URL` | `BETA_DAG_CENTER_ID` | `BETA_DAG_SUBMIT_TOKEN` |

逐通道显式配置，轮换后重启所有实例。先用隔离请求验证每条启用通道和历史端的认证。DAG 不继承 Lean 凭据，入口 `ROUTER_SUBMIT_TOKEN` 不用于上游。地址仅含 HTTP(S) 协议、主机及可选端口。中心标识匹配 `[A-Za-z0-9][A-Za-z0-9_.-]{0,63}`，缺省 `by-origin` 只适用于地址始终专属同一任务库的情况。

当前目标须同时匹配后端、规范地址和中心标识。当前入池的 `beta_lean` 单还须匹配原池号，使用通道专用凭据。停发后保留 `ROUTER_PMEV_POOL_ID` 和原池映射，查单无需新鲜容量快照。即使 `ROUTER_PMEV_POOLS` 仍含旧地址，`ROUTER_PMEV_STATS_TOKEN` 或 `ROUTER_PMEV_STATS_TOKENS` 也不能自动授权查旧单。`primary` 的 `baseline` 只用主端凭据。

若当前 `BETA_URL` 已改指 B，且 A 的原地址仍通往原任务库，将下列格式的 JSON 数组通过密钥管理注入 `ROUTER_STATUS_TARGETS`。示例中的 token 是占位符。使用原端专用原始值，不带 `Bearer` 前缀，勿写入 CSV、台账、日志或工单。

```json
[{"backend":"beta_lean","origin":"https://a.example.invalid","center_id":"center-a","token":"EXAMPLE_ONLY"}]
```

历史授权精确匹配三个归属字段，仅用于 `POST /v1/status`，不可重派。原地址不必继续采样，若仍采样则不能指向不同池。每个路由进程对入池单最多并发查 4 笔，上游超时设置不超过 2 秒，响应上限为 256 KiB。轮换凭据时保留原归属。不得重复登记当前或历史目标。跨通道也不能让同一规范地址同时对应两个标识。同址换库前先停旧进程、撤旧授权并更换标识。路由无法识别未申报的 DNS 或代理改向。原地址已被 B 复用时，旧 A 单继续隔离，不能改写地址或把 A 的凭据交给 B。

### 判断能否再发

- 旧配置若依赖入口认证透传或 DAG 借用 Lean 凭据，缺少专用值时不会匿名补发。对缺凭据的新号，路由器须先在写事务中确认未发并留存绑定，才能据此返回同号 503、`uncommitted=true`。原有同步审批与 V4 按原条件重试。其他已确认未发的编号仍被占用，补齐凭据后由 Host 按正常业务流程重新发起。切换配置不改变旧号的接单事实。
- 主站先核既有业务记录。显式 PMEV 单文件证明按组装后每条声明的 UTF-8 字节数计量，含依赖参数，默认上限为 16,384 字节。只有主站标记的合格 `lean4:l1` 正式试点单且恰有一条声明时，才可放宽至 65,536 字节。主站和路由器须分别显式设置 `PMEV_FORMAL_SIGNATURE_MAX_BYTES=65536`。草稿和未入选的正式单仍限 16,384 字节。主站发现超限时先在节点锁内复查最终提交键，确认是新单才在预留前拒绝。
- 通过基础校验后，路由器先核旧号绑定，仅对新号复核声明和导入上限，显式试点单另查 2,621,440 字节的原始请求体上限。本地预检拒绝先记绑定的 `unsent`，首次返回 400、`invalid_request`、原号及 `uncommitted=true`。同绑定重放或查单返回同号 503、`uncommitted=true`，换内容冲突为 409。收紧上限不能把原有未决单改判为未发。
- 正式试点单遇到主站已放宽、路由器仍限 16,384 字节时，主站可能已预留。即使入队的 400 带有 `uncommitted=true`，主站仍须按原号查证。只有查到同号 503、错误码为 `pmev_grayscale_unavailable` 或 `upstream_unavailable` 且 `uncommitted=true`，才可据此撤销尚无 ACK 和正式裁决的预留。查单超时、404 或编号不符时保留预留，继续原端对账。放宽上限不会重新启用已记为 `unsent` 的试点编号。
- 对 `/v1/admit-lean`，普通 400、413、422 不能证明未接收。入池单缺有效 ACK 且无确凿拒收时保留原归属，返回 503、`uncommitted=false`，包括普通 400 后查单 404 的情形。
- 对未入池的显式单文件 `/v1/enqueue-lean`，主站保留现有原生输入错误处理。路由器仅透传约定的 JSON 拒绝（400 的 invalid_request、413 的 payload_too_large、422 的 invalid_request 或 scope_mismatch），不将代理错误页或其他格式当成已拒收。接收端必须固定为审核过的直连服务，代理不能合成这些响应。两条通道都不能因普通 4xx 获得跨端重派权。
- 仅自动草稿在连接阶段确认零字节发出，或 `/v1/admit-lean` 返回精确的持久拒收（503、`queue_capacity_exceeded`、`sealed=true`、原号、池号、原始请求体摘要均匹配）时可由路由器按旧端预算回退一次。回退前复核原归属、代次和终态，转主端换代后只查主端。旧代迟到响应不能改新归属。试点正式单绝不跨端重投。

## 5. 逐单恢复、结案与回退

1. 在隔离环境演练 A 丢 ACK 后切 B。只留 A 的统计配置时，旧号查单不联系任何中心并返回 503、`uncommitted=false`。明确授权后仅查 A，撤权后重新隔离，新号按配置走 B。按两端收件记录确认旧号只投递一次。
2. 核清历史覆盖、隔离范围及原端授权，确认旧进程退出后，才将所有路由实例统一指向核准的新副本。核对 `ROUTER_DB_PATH` 及旧别名 `STATE_DB_PATH`、`DB_PATH`，确保同一持久文件、同一规范绝对路径和同一 WAL。拒绝空库、不同副本或不同名硬链接。
3. 保持新增派发受控，恢复兼容版本 Host 的后台对账。对仍为 `pending` 的单，有权用户可用 `GET /api/verification-jobs/{job_id}` 或 MCP `get_verification_job` 触发核验。这可能外呼并写库，不能用于只读盘点。对 `pending-*` 占位号，正常对账会给派发保留 30 秒。已 `DONE` 的单重复读取不会触发追查。
4. 核验完整原请求信封。正式结果沿用原端受信设备、回执密钥及适用的试点裁决校验，单文件草稿按协议核验无签名的 `draft_result`。HTTP 200、排队或接单回放都不足以结案。历史授权不恢复 `retryable`、`retryable_sync` 的发单权，原绑定、重试类别和当前可发的原主端仍须匹配。
5. 由 Host 正常处理有效终态。按原号核对 MCP 的 `pending=false`、业务结果及一次结算记录。V4 单独核对交付结果。只有尚未 ACK 且确证未发的草稿或正式证明才走现有预留撤销流程，核对预留消失且只撤一次。清单中少了一行不能单独证明结案。
6. 对照原租约 `lease_epoch`，仅在 `same_lease` 为真时核对 `verify_attempts_used` 与 `max_verify_attempts`。另核正式单的 `quota_released`、`verifying_this_job` 和节点状态。名额已提前归还时节点仍可能为 `VERIFYING`，成员大单 `member_large`、全局多文件 `global_dag` 的并发占用也可能持续或跨租约。

### 失联计时与结案核查

- **草稿**　新跟踪草稿连续失联至少三次，且从首次失联起满 3,600 秒后，才可在核查时按原信封结束失联业务。有效接单确认或有效在途状态会清除连续失联计时。核对 `DRAFT_EXECUTION_UNCONFIRMED`、`verify_attempt_refunded` 和追查行的 `refunded`。仅同租约且尚有已用次数时可退一次，换租约后可能已 `DONE` 却没有退还次数。草稿实际编译可消耗一次尝试。未标记的历史草稿沿旧流程。
- **正式证明**　另核原租约和节点版本。对仍由本单锁定的同代节点，按失联结束须同时满足原租约到期、连续至少三次未确认、从首次失联起满一小时。换代后按实际节点及原业务记录复核。业务结束后的迟到正式回执只记审计，不重开业务或重复发分。
- **后台追查**　保留原号、原端授权和后台对账。核查 `external_verifier_followup` 的追查与通知是否按 `next_attempt_at` 执行。待追查与待通知分批处理，重试退避从 10 秒起，最长一小时。该间隔不表示结案期限。保留 `PM_VERIFY_ROUTER_TERMINAL_TOKEN` 与 `ROUTER_TERMINAL_TOKEN` 的独立配对。退还次数、超时和重启均不会单独释放执行槽。
- **终态通知**　Host 对已核实的草稿结果重送 `POST /v1/record_terminal`。核原号、完整信封和路由 `terminal`（迟到加前缀 `late-`，随后为 `status`，已退还次数加后缀 `-refunded`）。同值重放 200，只释放一次。冲突 409 时隔离核查。正式试点不走草稿通知。即使已停发，也要保留主站 `PM_VERIFY_FORMAL_COMPUTE`、许可与裁决回调、原密钥和指定复算设备，直至中心预留、待审和冻结裁决均已核清。
- **持续失联**　再次停写取快照，重查全部分页并与中心记录逐号核对。对持续 404、503、断连或无有效终态的单，登记原号、归属、证据引用、单龄、占用、责任人和下次复查时间。保持隔离、暂停放量并提交业务负责人决定。不得伪造终态、手工退额、清槽或补派。保留统计和三项旧端预算，确认无单依赖旧授权后再撤权。

**回退边界**　仅在尚未放流、确认无新写入和外呼且旧配置仍能正确定位原端时，才可撤销切换。一旦有写入、查单或派发，先重新停写，保留最新台账与 WAL，用理解新字段的版本核差恢复。禁止退回旧快照、混跑旧写入者或绕过路由补派。
