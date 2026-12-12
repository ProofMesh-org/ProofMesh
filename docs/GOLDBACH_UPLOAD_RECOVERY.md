# Goldbach 上传回执本地核对（#497）

此命令只处理已经存在的 `submit` 意图。它不会启动 HTTP 服务、迁移数据库、访问官方工具、上传内容、认定证明通过或发分。仅在指定的隔离 PG16 数据库演练。正式切换前需核对数据快照和网关版本。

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
4. 核对预览后，向 `pm-host --reconcile-upload --apply` 传入相同输入。命令按固定顺序锁定 `goldbach_gateway_jobs` 和 `goldbach_outbox`，重新校验后在一个事务内补记。`recorded` 表示上传编号已注册，作业至多从 `submitting` 变为 `submitted`。后续审核、拒绝或发分仍由原业务流程负责。再次运行应为 `already_recorded`，设置版本和计数均不再变化。
5. 中断后先重新预览并核对两份设置。发生冲突时保持发送者暂停，查明旧编号、任务版本、提交头和账号差异。不能通过删除 outbox 或清空回执恢复。回退时保留兼容的 v1 文档和 16 条历史上限，仅恢复一个经授权的旧网关实例。

在隔离 PG16 运行 `PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-data --test pg_goldbach_receipt`。合成夹具覆盖双消费者、第二次写入失败后回滚、跨连接幂等、错误身份和证据不完整时两份记录均不变。
