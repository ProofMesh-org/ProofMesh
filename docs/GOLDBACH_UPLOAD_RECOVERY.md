# Goldbach 受控发送与回执核对（#497）

## 本地核对

`pm-host --reconcile-upload` 只处理已经存在的 `submit` 意图。它不会启动 HTTP 服务、迁移数据库、上传内容、认定证明通过或发分。仅在指定的隔离 PG16 数据库演练。正式切换前需核对数据快照和网关版本。

1. 停止旧网关及所有同库发送者，确认没有仍在运行的提交进程。保留网关工作目录、两份设置和版本号。设置 `PROOFMESH_DATABASE_URL` 与 `PROOFMESH_RUST_PG_SCHEMA`，避免在日志或命令行中输出连接串。
2. 在受信任终端准备最小 JSON 对象，经标准输入交给 `pm-host --reconcile-upload`。已保存 `REMOTE_ACCEPTED` 回执时只需 `key`。处于 `DISPATCHING` 或 `FAILED_RETRYABLE` 时，另需同一工作目录的只读官方 `status --json` 结果和本地租约 `requested` 的必要字段。仅使用已独立核实的来源。下例为合成结构，不能作为真实证据。不要传整份租约、令牌或证明正文。

```json
{
  "key": "submit:L-demo:5bd862ab97cb0133363a7c0568b26606",
  "status": {"gap":"L-demo","kind":"prove","handle":"team","state":"checking","submission_id":"new"},
  "requested": {"uploaded":true,"head":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","submission_id":"new"}
}
```

3. 默认预览在只读快照内运行，输入上限为 1 MiB。`would_record` 表示当前证据支持补记。`already_recorded` 表示 outbox 已对账。`unconfirmed`、`dead_letter` 或错误均返回非零，保留现场供人工核对。超时、未知状态、旧编号、账号或提交不符都不能成为重发依据。
4. 核对预览后，向 `pm-host --reconcile-upload --apply` 传入相同输入。命令按固定顺序锁定 `goldbach_gateway_jobs` 和 `goldbach_outbox`，重新校验后在一个事务内补记。`recorded` 表示上传编号已注册，作业最多变为 `submitted`。后续审核、拒绝或发分仍由原业务流程负责。再次运行应为 `already_recorded`，设置版本和计数均不再变化。
5. 中断后先重新预览并核对两份设置。发生冲突时保持发送者暂停，查明旧编号、任务版本、提交头和账号差异。不能通过删除 outbox 或清空回执恢复。回退时保留兼容的 v1 文档和 16 条历史上限，仅恢复一个经授权的旧网关实例。

在隔离 PG16 运行 `PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-data --test pg_goldbach_receipt`。合成夹具覆盖双消费者、第二次写入失败后回滚、跨连接幂等、错误身份和证据不完整时两份记录均不变。

## 记录明确失败

`pm_data::goldbach_receipt::record_failure` 只记账，不发起请求。调用方须提供本次 `DISPATCHING` 对应的 outbox 版本。版本过期时重新读状态，不得以新版本盲目重放旧错误。对网络断连、响应格式变化和未独立确认的 5xx，使用 `Failure::Ambiguous`，不改文档、计数或重试时间。即使已达到尝试次数上限也应先核对回执。

只有在已独立确认本次上传没有注册时，才可传 `ConfirmedAbsent` 及 HTTP 状态。408、429、5xx 按旧版默认值从 2 秒开始指数退避，最大 300 秒，抖动比例 25%。调用方提供均匀分布的 0 至 1 采样值和可选的绝对 Unix 秒 `retry_after`。最终时间不得早于该值。其他 4xx 及耗尽预算的明确失败转为 `FAILED_TERMINAL`。保留原 UUID、尝试次数和最近 16 条历史，只记录状态码。该库未接入发送调度，未提供自动重开死信的路径。

## 从原工作目录只读核对

默认命令只读取标准输入和数据库。Unix 上可显式提供一个由运维人员安装并核实的可执行文件和原工作目录，两个路径都要写绝对路径。输入只允许 `key`，不能混入手工 `status` 或 `requested`。在隔离演练环境中使用合成替身。不要从待验证的代码仓库选择可执行文件。

```sh
pm-host --reconcile-upload --status-cli "$STATUS_TOOL" "$CHECKOUT" < key.json
pm-host --reconcile-upload --status-cli "$STATUS_TOOL" "$CHECKOUT" --apply < key.json
```

使用 `--status-cli` 时必须显式设置 `GOLDBACH_SITE` 为与租约一致的可信 HTTPS 站点，不能包含用户名、密码、查询串或片段。工具继承该站点和已有代理及证书配置，不继承数据库连接或 GitHub 凭据。工具仅收到 `status --json`，工作目录必须是可信的独立检出目录。只读调用前后都读取 `.git/goldbach-lease.json` 的 `requested`，核对 `head`、`uploaded` 和 `submission_id`。拒绝符号链接、非常规文件和超过 1 MiB 的标记。查询限时 30 秒，标准输出和错误合计最多 1 MiB。超时、格式异常、标记变化、数据库任一版本变化时停止，不提交新记录。读取工具期间没有数据库事务。已核对完的记录不会重复查询。

| 环境或输入 | 支持范围 | 验证情况 |
| --- | --- | --- |
| Rust 本地 JSON 输入 | v1 `submit` 记录、已有远程回执和配对证据 | Linux、PG16，真实命令跨进程预览与应用 |
| Unix 可执行工具 | 独立 CLI v2 的 `status --json` 字段子集，要求 `gap`、`kind`、`handle`、`state`，确认注册还需新 `submission_id` | 合成替身。没有执行正式站点查询或正式 CLI 版本认证 |
| 官方 Python 入口 | CLI 2.8.0 需要 Python ≥ 3.10 和 Git，包声明无第三方运行时依赖。受信启动器使用绝对解释器路径并遵守指定站点 | Rust 不导入仓内 Python。无法确认账号或目标站点时使用经独立核实的离线证据 |
| 上传、证书、发分 | 此命令均不执行 | 受控源码发送见下文 |

对于旧网关的 `blocked` 作业，只有恢复点为 `submitting` 且身份与版本一致时才补记上传编号。已保存 `REMOTE_ACCEPTED` 时可以直接核对。`FAILED_TERMINAL` 仍需独立的远程状态与本地上传标记。恢复过程没有可供调度器观察到的中间重发状态。拒绝或已接受状态仅说明上传获得了编号，后续业务判定单独处理。

`reserve_attempt` 是本地原子登记接口。调用方负责在登记前校验提交权限、工作目录、当前已验证源码和账号。按 jobs、outbox 的顺序锁定并核对版本，同一版本仅允许一个竞争者登记。若进程在登记后退出，保留 `DISPATCHING` 并先核对回执。旧失败记录没有 `confirmed_absent` 时禁止直接重试。人工重开只重置已确认未注册的失败预算，保留历史和 UUID。该接口不启动发送进程，也不能阻止未遵守同一协议的旧进程，切换前仍须停旧发送者。

```sh
PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-host --test reconcile_upload_cli --test gateway_status_evidence -p pm-data --test pg_goldbach_intent --test pg_goldbach_receipt
```

在合成工具的独立场景中，三次错误、一次预览和一次应用共五次只读查询，重复应用不再调用工具。无外部提交。另有两个数据库连接竞争一次登记，模拟丢失回复后没有第二次登记，收到明确未注册证据并度过退避窗口后才允许下一次登记。

## 已验证源码的分包对照

`pm_domain::goldbach_sources::submission_sources` 输入已通过验证的规范合并文本，返回按编译顺序排列的相对路径和内容。根据 [CLI 2.8.0 的源码规则](https://github.com/Goldbach-Proofs/goldbach-proofs-cli/blob/925e91bcf2478e89c4955a18add75047c49c6603/goldbach_cli/lean_guard.py#L147-L215)，源码单文件最多 128 KiB，合计最多 128 个文件、16 MiB，包含生成的 import 和入口模块。分包仅沿完整节点边界切分。旧证书模式下保持原始字节，超过 2 MiB 时拒绝分割。不支持的前导命令、非规范节点和无法识别的冻结契约会停止分包。该纯函数不写入工作目录，不授予提交权限，也不替代 Lean 验证。

使用独立、只读的 Python 参考检出目录（#625 的 `ddf5b0c17ff5544c32575bf3fe839c3d95b7368f`）和装有测试依赖的解释器，配置 `PM_REFERENCE_ROOT`、`PM_REFERENCE_PYTHON` 绝对路径并选用 Lean 4.36.0。执行 `cargo test --locked --manifest-path rust/Cargo.toml -p pm-domain --test goldbach_sources -- --include-ignored`。两个合成样本分别使用简单和带 witness 的冻结契约。比较三个文件的顺序、相对路径、每个字节，再在独立目录按顺序编译。该对照验证分包结果，不触发正式 CLI 上传。

额外设置 `PM_OFFICIAL_CLI_ROOT` 指向官方 CLI 2.8.0 的本地检出目录（`925e91bcf2478e89c4955a18add75047c49c6603`）可同步验证官方读取器。测试在临时 Git 仓库中生成两版合成提交，调用 `lean_guard.read_submission_sources` 离线读取差异，要求路径和字节完全相同。Linux 上两组样本共六个模块均通过。该检查不创建真实租约或联系主站。

## Unix 单次源码发送

`pm-host --dispatch-goldbach` 可以从已有的 v1 `claimed` 作业登记首次提交，也可以接管 `submitting` 作业和对应意图。它不创建任务、申请租约、生成审批、提交 Git 改动或启动轮询服务。Rust 根据 PG 中的合并文本重新分包，对照已经准备好的工作目录。操作者需要提供任务 ID，登记时指定已审核的 HEAD，发送时指定预期 `submit:` 键。没有已准备的记录时保持停用，不能手工构造授权记录来启动网关。

| 组件 | 支持及限制 |
| --- | --- |
| Linux、PG16、`/usr/bin/git` | 显式迁移完毕的独立 schema，直连或会话级连接池。事务池无法保证会话锁。使用操作者独占的可信本地状态目录和 Git 配置，禁止其他进程并发写入。其他 Unix 平台未实测。 |
| [独立 CLI 2.8.0](https://github.com/Goldbach-Proofs/goldbach-proofs-cli/blob/925e91bcf2478e89c4955a18add75047c49c6603/goldbach_cli/submissions.py#L230-L405) | 仅 `goldbach`、`prove`、已有工作租约和 `source`。固定 `status --json` 与 `submit --model MODEL --harness HARNESS`。不支持 direct、替换旧提交、含块注释的冻结前导、KProof、自动选题或发分。 |
| 外部工具 | 官方实现需要 Python ≥ 3.10、Git、已认证的 `gh` 和匹配领取账号的贡献者授权。由状态目录外的可信绝对路径启动器提供独立的认证环境。保留指定站点、代理和证书配置。子进程不继承 Host 凭据、HOME、数据库连接或 GitHub 令牌。禁止从检出目录启动脚本或在 argv 传秘密。Rust 此路径无需仓内 Python。 |

### 从已领取作业登记首次提交

先按下节第一步停旧发送者和备份，再用 `pm-host --dispatch-goldbach --stage "$CLI" "$STATE" "$TASK" "$HEAD"` 核对已准备的 Git 提交。HEAD 必须是完整的 40 位小写十六进制值。PG 必须已有同一账号、任务和尝试号的 `RECONCILED` 领取记录，分支匹配，作业仍为 `claimed` 且版本为零，任务没有历史提交。缺少任一条件都要先核查原始状态。

预览返回 `would_stage` 和计算出的键。取得登记授权后，为这一次命令设置 `PROOFMESH_GOLDBACH_SENDER=source-v2` 并追加 `--apply`。Rust 读取贡献署名，检查工作目录和远端状态，在同一事务写入 `submitting` 作业与 `PENDING` 意图，返回 `staged` 和键。两种模式均只调用一次 `status`，不会调用 `submit`。记录中保留原始署名，必须与所选官方工具的模型、harness 支持范围匹配。发生冲突时两份记录一起回滚。重复登记会被拒绝。已经有意图时直接按下节预览，切勿清空历史重新登记。

### 切换与退出

1. 暂停所有旧发送者、定时器与自动重启，确认没有遗留工具或子进程。备份 jobs、outbox、版本和对应工作目录，先排空待核对的键。保持 `PROOFMESH_GOLDBACH_SENDER` 未设置。配置上文的 PG 参数和 `GOLDBACH_SITE`。该站点必须与领取时一致。CLI 与状态目录路径均使用规范绝对路径。
2. 在受控环境执行 `pm-host --dispatch-goldbach "$CLI" "$STATE" "$TASK" "$KEY"`。预览会创建或锁定 `gateway.lock` 并调用一次只读状态查询，输出 `would_dispatch` 才表示检查通过。预览不登记尝试，不调用提交。使用 `$STATE/$TASK` 或非零尝试号的 `$STATE/$TASK.$ATTEMPT`。同一目录用旧版 flock 互斥，不同目录用同一 PG schema 的会话锁互斥。旧进程不遵守 PG 锁，切换期间必须停机。
3. 仅在另行取得出站授权后，对单次命令设置 `PROOFMESH_GOLDBACH_SENDER=source-v2` 并追加 `--apply`。普通 Host 启动、单独设置开关或单独添加参数均不会发送。显式账号、`before_submit` 或 `on_progress`、源码模式、开放目录和无暂停的 Lean 任务必须一致。要求 `PREFLIGHT_PASSED`，最新根节点 L2 必须通过 docker、guard 和编译检查。租约必须匹配账号、命题、文件与分支，远端为无编号的 `working`。已有 `requested` 或未完成换租时先对账。Git 必须干净，基线到 HEAD 只允许新增预期普通文件，工作区和 Git blob 都要逐字节匹配。
4. 两次检查之间不持有行锁。写入前复查设置版本、任务、源码摘要、键、UUID、历史、预算和退避。提交 `DISPATCHING` 后最多启动一次提交工具，限时 300 秒，两路输出合计最多 1 MiB。**一次工具启动可能包含多次 HTTP 请求**，包括官方实现处理冲突时的取消、重新领取和重试。若授权不覆盖这些副作用，保持预览模式。工具退出码和输出都不能单独证明成功。只在上传标记与新远程编号配对时补记 `submitted`，即使远端返回 `rejected` 也只登记编号。
5. 非零退出、超时、中断或未知回执时检查 PG，若为 `DISPATCHING` 则停发并按上文对账。没有独立未注册证据时保留现场。回退时撤销开关，停止命令及其子进程，导出所有未确认键、UUID、回执与最近历史，逐一核对后才恢复单个旧发送者。禁止让旧调度器自动重放未知状态。

### 合成复验

在隔离 PG16 指定 `PROOFMESH_DATABASE_URL`，执行 `PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-host --test dispatch_cli`。用临时 Git 仓库和无网络替身记录以下调用。每行独立还原初始夹具，重复运行发送命令不增加调用。

| 情况 | `status` 次数 | `submit` 次数 | 结果 |
| --- | ---: | ---: | --- |
| 缺少 L2、错误账号、暂停、锁冲突、错误文件或命题 | 0 | 0 | 不登记 |
| 预览 | 1 | 0 | `would_dispatch`，文档不变 |
| 已登记后进程退出，尚未启动提交 | 0 次新增 | 0 | `DISPATCHING` |
| `accepted` 或 `rejected` 且有匹配编号 | 2 | 1 | `RECONCILED`，作业 `submitted` |
| 仍为 `working` 或返回格式变化 | 2 | 1 | `DISPATCHING`，非零退出 |
| 工具非零或写入标记后断连 | 1 | 1 | `DISPATCHING`，断连后只读核对再查询一次即可补记匹配编号 |

首次登记另有从领取记录开始的独立测试，注入 outbox 写入失败后两份文档均保持原值，再次登记成功后仅执行一次提交。超时与进程组回收由共享执行器测试覆盖，明确失败、死信和重开由上文数据层测试覆盖。未执行正式 CLI 上传、生产切换或真实账号验收。
