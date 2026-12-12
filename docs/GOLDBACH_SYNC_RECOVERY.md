# Goldbach 同步进度与恢复（#496）

当前提供 Rust 库和隔离测试，定时任务仍由原调度器执行。保留相同的 `runtime_settings` v1 文档和乐观锁版本。生产切换前仍需完成目录合并、补缺与任务状态变更的对照演练。

| 持久键 | 用途 |
| --- | --- |
| `goldbach_host_sync_state` | Host 全量和优先轮次的水位、计数及限流截止时间 |
| `goldbach_gateway_sync_state` | Gateway 独立水位、计数及限流。Host 限流不会阻止它运行 |
| `goldbach_sync_state` | 历史共享记录，保留原值，两个新读者均不使用 |
| `goldbach_gateway_catalogue` | 现有 Gateway 的题目、首次发现时间和公开详情。当前 Rust 读取器不覆盖此文档 |
| `goldbach_outbox` | 外部提交记录。调度和分页代码不执行提交或重试 |

`last_full_sync_at`、`last_priority_sync_at` 和 `retry_after` 是 Unix 秒。`full_sync_runs` 与 `priority_sync_runs` 分别累计完成轮次，`priority_checks` 只累计优先检查。`grace_period_pauses`、`fast_retirements` 和 `rate_limit_deferrals` 累计暂停、退役和限流。未知文档版本拒绝写入。两层都到期时先全量，默认对照间隔为 300 和 15 秒。截止时间前拒绝完成，重复限流取更晚时间。与旧实现相比，拒绝水位倒退；限流中的半次扫描不标记完成。

## 读取与提交边界

1. 在读事务中读取来源的 `Checkpoint` 和候选任务，结束读事务后再访问上游。优先查询返回 1 至 256 项，按未过期租约总数、重点标记、优先级降序，再按任务编号升序。此查询沿用旧版排序，尚未接入跨轮轮转。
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
