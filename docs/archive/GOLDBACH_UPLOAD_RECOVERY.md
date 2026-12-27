> **归档文档（历史留痕，不再维护）**：适用版本/基线 `#497 / #1017（Cutover-2B Slice 1）`；现役替代入口见 [集群运维、安全边界与团队部署](../OPERATIONS_AND_DEPLOYMENT.md#独立-goldbach-适配器对接与只读接口)。

# Goldbach 受控发送与回执核对（#497）

> **Cutover-2B 状态（#1017）**：`pm-host --reconcile-upload` 与 `pm-host --dispatch-goldbach`（以及环境变量 `GOLDBACH_SITE`、`PROOFMESH_GOLDBACH_SENDER` 与 Host 级测试 `reconcile_upload_cli`、`gateway_status_evidence`、`dispatch_cli`）已在 Cutover-2B Slice 1 中从 `pm-host` 退役并迁往独立 Goldbach 适配器（现在直接调用上述旧 CLI 会在启动前以退出码 `1` 退出；切流时需从 `/etc/proofmesh/pm-host.env` 清理已退役的 15 项 `*GOLDBACH*` 与 `PROOFMESH_REPORT_SECRET` 环境变量）。下文保留 `pm_data::goldbach_receipt` 账本与只读核对规则供独立适配器及 Slice 2 过渡对照。

## 本地核对（规则与数据层契约）

历史 `pm-host --reconcile-upload` 已从 `pm-host` 退役，其核对逻辑由独立适配器承接。核对与回执对账需遵守以下规则（仅处理已经存在的 `submit` 意图，不启动 HTTP 服务、迁移数据库、上传内容、认定证明通过或发分）：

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

## 从原工作目录只读核对（已迁移至独立 Goldbach 适配器）

> 本节原 `pm-host --reconcile-upload --status-cli` 已从 `pm-host` 退役（#1017）；以下协议约束与只读校验规则移交独立 Goldbach 适配器执行。

在隔离 PG16 复验底层数据层契约（原 `pm-host` 的 `reconcile_upload_cli` 与 `gateway_status_evidence` 测试已随 CLI 一并移除）：

```sh
PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-data --test pg_goldbach_intent --test pg_goldbach_receipt
```

## 已验证源码的分包对照

`pm_domain::goldbach_sources::submission_sources` 输入已通过验证的规范合并文本，返回按编译顺序排列的相对路径和内容。根据 [CLI 2.8.0 的源码规则](https://github.com/Goldbach-Proofs/goldbach-proofs-cli/blob/925e91bcf2478e89c4955a18add75047c49c6603/goldbach_cli/lean_guard.py#L147-L215)，源码单文件最多 128 KiB，合计最多 128 个文件、16 MiB，包含生成的 import 和入口模块。分包仅沿完整节点边界切分。旧证书模式下保持原始字节，超过 2 MiB 时拒绝分割。不支持的前导命令、非规范节点和无法识别的冻结契约会停止分包。该纯函数不写入工作目录，不授予提交权限，也不替代 Lean 验证。

使用独立、只读的 Python 参考检出目录（#625 的 `ddf5b0c17ff5544c32575bf3fe839c3d95b7368f`）和装有测试依赖的解释器，配置 `PM_REFERENCE_ROOT`、`PM_REFERENCE_PYTHON` 绝对路径并选用 Lean 4.36.0。执行 `cargo test --locked --manifest-path rust/Cargo.toml -p pm-domain --test goldbach_sources -- --include-ignored`。两个合成样本分别使用简单和带 witness 的冻结契约。比较三个文件的顺序、相对路径、每个字节，再在独立目录按顺序编译。该对照验证分包结果，不触发正式 CLI 上传。

额外设置 `PM_OFFICIAL_CLI_ROOT` 指向官方 CLI 2.8.0 的本地检出目录（`925e91bcf2478e89c4955a18add75047c49c6603`）可同步验证官方读取器。测试在临时 Git 仓库中生成两版合成提交，调用 `lean_guard.read_submission_sources` 离线读取差异，要求路径和字节完全相同。Linux 上两组样本共六个模块均通过。该检查不创建真实租约或联系主站。

## Unix 单次源码发送（已从 `pm-host` 退役）

`pm-host --dispatch-goldbach`（以及 `dispatch_cli` 测试套件）已在 #1017 Cutover-2B Slice 1 中从 `pm-host` 退役并移交独立 Goldbach 适配器；在 `pm-host` 传入 `--dispatch-goldbach` 会在启动前直接以退出码 `1` 报错退出。下方保留切换停写与防双发约束，供独立适配器接管期间对照：

切换与回滚原则（由独立适配器执行）：
1. 暂停所有旧发送者、定时器与自动重启，确认没有遗留工具或子进程；备份 jobs、outbox、版本和对应工作目录，先排空待核对的键。
2. 切流至独立适配器前，从 `/etc/proofmesh/pm-host.env` 清理已退役的 15 项 `*GOLDBACH*` 与 `PROOFMESH_REPORT_SECRET` 环境变量；回滚时必须先停适配器再核对已提交记录，禁止新旧发送者并存双发。

`pm-host --dispatch-goldbach` 的原 `dispatch_cli` 测试套件已随 CLI 一并退役（改由 `pm-host` 的 `retired_adapter_cli` 验证拒绝旧参数）。
