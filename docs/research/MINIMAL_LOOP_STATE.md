# #725 1C/2A/2B 最小循环状态层（schema v2）

`pm_service::research_loop` 是可持久化、按结构化作用域隔离的客户端状态层，供隔离
协议演练与真实驱动共用。它不是调度器、证明树或租约权威；任何认领/发布/交接仍由
原 MCP 服务校验。首版默认手动单次；显式有限循环最多 2 单。

## 作用域与迁移

- `LoopScope` 是结构化字段（不使用竖线拼接）：`server_id`、`member_id`、`instance_id`、
  `channel`（`exploration`/`proof`）、`project_id`、`project_version`、
  `authorization_scope`、排序去重的 `task_ids`。稳定编码使用 JSON quoting，避免分隔符
  碰撞；凭据/令牌不进入状态文件。
- 加载时逐字段比较同一个结构；同实例换 Host、换成员、换通道、项目版本变化、权限范围
  缩小或任务边界变化都拒绝复用旧状态。
- schema v1（旧 `scope` 字符串）被明确识别为 legacy 并报错，不静默迁移为新作用域；
  需要先与 Host 对账再建立新状态。损坏/缺失状态同样不默认为全新任务。
- `open_for_run(path, scope, reconciled_empty_with_host)` 仅在文件确实返回 `NotFound`
  且显式记录已完成 Host 对账时允许创建新状态；否则返回错误。`StateLock` 使用操作系统
  文件锁（Unix `flock` 带 `EINTR` 重试 / Windows `LockFileEx`）提供单写者互斥，并支持
  `acquire_with_timeout` 带抖动退避重试。进程退出或崩溃时操作系统会自动释放锁，**严禁
  手工或按时长删除 `.lock` 文件**（否则会破坏 inode 级互斥）。

## 原子写与故障恢复

- `save_atomic` 在同一目录用 `create_new` 唯一临时文件（pid + 纳秒 + 原子计数），
  写入并 `sync_all`，再原子替换目标：Unix 用 `rename`，Windows 用
  `MoveFileExW(REPLACE_EXISTING|WRITE_THROUGH)`。替换前不删除旧文件；替换失败清理临时
  文件并保留最后一份完整状态。
- 故障注入单测验证“替换失败后旧状态字节不变且无临时残留”；另验证并发写者被锁拒绝、
  重启加载最后完整状态。真实崩溃/断电窗口由这一原子替换边界覆盖，不把写入中的临时
  文件当作有效状态。

## 游标、去重与重开

- `after_work_id`、`since_id`、`after_note_id` 分别保存且单调递增；驱动必须先落处理
  结果/回执再推进游标，异步到达按实际游标读取。不同任务/范围各有独立状态文件。
- `seen_event_ids` 提供有界重复投递消重；`observe_event(event_id, work_id, reopened)`
  在事件游标发现旧 `work_id` 重开时把它放入 `reopened_work_ids`，驱动按 `work_id` 重新
  读取（不会因 `after_work_id` 已越过而漏掉）。`take_reopened_work` 消费一次。

## 写回执、待对账与计数

- `LoopReceipt` 必须带 `work_id/task_id/agent_id/instance_id/epoch/event_id/result_kind/handed_off`。
- `PendingWrite` 支持领取响应丢失时 `work_id=None, epoch=None` 的情况，也保存
  `request_id`、`task_id`、`before_event_id` 和尝试次数。`reconcile` 只有精确匹配
  实例、执行者、任务、工单、代次、类别且 `event_id` 严格大于写前事件游标才清除 pending；
  旧同类事件、错误 epoch、另一实例的 handoff、旧代次写入都不会清除，状态保持
  `needs_manual_review`，禁止盲重发。
- `record_receipt` 仅在一个全新的 `(work_id, agent_id, epoch)` 首次成功领取时把
  `work_items_started` 加一；同一租约的重复 claim、complete、handoff、对账和事件重放
  都不新增工单数。`counters` 分别统计 `work_items_started`、`network_calls`、
  `elapsed_seconds`。
- `complete` 只记录报告，状态保持 `running`（租约仍在）；只有显式 `handoff` 回执才转
  `handed_off`。`confirm_handoff_readback` 记录读回的 `OPEN` 或 `CANDIDATE`；
  `order_status_claimable` 只允许 `OPEN`，待审候选 `CANDIDATE` 不得被自动重新抢走。

## 预算与租约

- `LoopBudget` 限制 `max_items`（1—2）、`max_tool_calls`、`max_minutes`，并保留
  `reserve_calls/reserve_seconds` 给本单收尾（报告/交接）。`validate_for_auto_start`
  要求资源可计量且硬上限大于收尾余量；不可计量/无硬上限不得自动启动。
  `within_budget` 保护当前单；`can_start_next_item` 在下一单开始前额外检查收尾余量。
- `LeaseHandle::authorize_write` 在每次写入前复核通道、agent/work/epoch、过期、暂停与
  撤权；旧代次/跨通道/过期/暂停/撤权全部拒绝。

## 真实驱动与未覆盖分支

- 真实驱动位于 `pm-tools` 的 `check-exploration-handoff`（隔离栈演练/写驱动，与
  `check-summary-compat` 的 CI 步骤共用执行路径）；它调用 Rust Host `/mcp` 与
  `/api/research/projects`，状态文件由本模块管理。详见 `REPORT.md` 与
  `handoff_trace.jsonl`。
- 固定兼容版本在 handoff 时会根据待审候选转为 `OPEN` 或 `CANDIDATE`。本模块已用单测
  覆盖 `CANDIDATE` 不可认领分支；隔离演练若无法用 mock verifier 构造合法候选拆解，
  真实 `CANDIDATE` 分支仍列为缺口（不伪造成已实服通过）。
