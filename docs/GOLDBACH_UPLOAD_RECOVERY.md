# Goldbach 上传回执本地核对（#497）

此命令只处理已经存在的 `submit` 意图。它不会启动 HTTP 服务、迁移数据库、上传内容、认定证明通过或发分。仅在指定的隔离 PG16 数据库演练。正式切换前需核对数据快照和网关版本。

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
| 上传、证书、发分 | 此命令均不执行 | 旧发送者的切换另行验收 |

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
