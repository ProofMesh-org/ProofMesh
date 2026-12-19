# Closeout A · 独立成员 Worker 与协作入口

`closeout-worker` 是面向单个成员/单个进程的独立执行入口（`pm-tools` 包）。它不掌握
多人的身份令牌，不启动模型或后台无限循环；默认只读，只有在显式给出项目、身份、范围、
预算并加 `--allow-write` 后才对隔离/获准 Host 执行 claim、publish、handoff。

## 准备

从 Engine 根目录构建：

```sh
cargo build --locked --manifest-path rust/Cargo.toml -p pm-tools --bin closeout-worker
cargo build --locked --manifest-path rust/Cargo.toml -p pm-parity-daemon --bin closeout-probe
```

每个成员只把自己的 token 放进权限为仅本人可读的文件，通过 `--token-file` 交给本进程；
不要把多个人的 token 拼进一个脚本或提交到仓库。建议网络只绑定 loopback/受控内网，
不要把本地服务暴露到公网。

## 命令

```sh
BIN=rust/target/debug/closeout-worker
SERVER=http://127.0.0.1:18400
TOKEN=/path/to/my.token
STATE=/tmp/ci_prover_a-worker_a

# 预检：身份、项目绑定、允许范围、工具、预算；只读
$BIN preflight --server $SERVER --token-file $TOKEN --instance-id ci_prover_a:worker_a \
  --state-dir $STATE --task-id TASK_ID

# 发现：列出项目内可做项、为何不可领取（暂停/已交付待审/已分配等）；只读
$BIN discover --server $SERVER --token-file $TOKEN --instance-id ci_prover_a:worker_a \
  --state-dir $STATE --task-id TASK_ID

# 单次计划（默认只读）；显式允许写后执行一张工单并交接待审
$BIN once --server $SERVER --token-file $TOKEN --instance-id ci_prover_a:worker_a \
  --state-dir $STATE --ledger /shared/725-ledger.json --task-id TASK_ID \
  --purpose new --trace $STATE/trace.jsonl --allow-write

# 有界连续：每实例默认 1，连续试点最多 2；保留收尾调用/时间余量
$BIN run --server $SERVER --token-file $TOKEN --instance-id ci_prover_a:worker_a \
  --state-dir $STATE --ledger /shared/725-ledger.json --task-id TASK_ID \
  --max-items 2 --max-calls 24 --max-minutes 8 --allow-write

# 暂停/恢复/导出（暂停标记落在本实例 state-dir，不删除 Host 租约/回执）
$BIN pause --server $SERVER --token-file $TOKEN --instance-id ci_prover_a:worker_a \
  --state-dir $STATE --task-id TASK_ID
$BIN resume --server $SERVER --token-file $TOKEN --instance-id ci_prover_a:worker_a \
  --state-dir $STATE --task-id TASK_ID
$BIN export --server $SERVER --token-file $TOKEN --instance-id ci_prover_a:worker_a \
  --state-dir $STATE --ledger /shared/725-ledger.json --task-id TASK_ID

# 持久收件箱：按 (recipient, event_id) 去重、确认；延期项可升级
$BIN inbox ... --state-dir $STATE --ledger /shared/725-ledger.json --task-id TASK_ID
$BIN ack ... --state-dir $STATE --ledger /shared/725-ledger.json --task-id TASK_ID --event-id 17

# 三源检索回执（固定小快照，research_reference；direct_import 永远 false）
$BIN retrieve --query "Vaughan reflected fixed_h"
```

`--purpose` 取值：`new`（默认）、`repair`、`new_evidence`、`new_version`、
`independent_reproduce`、`handover_recovery`。只有显式的新证据/返修/新版本/独立复跑或
同一 `work_id` 的交接恢复可以越过同指纹的待审去重；普通新尝试会被
`duplicate_delivery_pending_review` 阻止，且所有尝试都记入共享 ledger。

### 限定节点的一小时试点

1. Host 维护者将试点工单的节点 ID 明确列入项目绑定的 `node_scope`。成员用各自的
   token 在试点 Host（远程使用 HTTPS）运行 `preflight`，核对身份、任务和范围。
2. Planner 委派工单时为实验和收尾留出足够时间。成员通过 MCP 的
   `list_exploration`、`claim_exploration` 领取指定工单，记录 `work_id`、
   `epoch` 和实际 `expires_at`。原始认领应覆盖收尾窗口。若 Host 的单次租约
   TTL 较短，成员须在每次到期前用相同 `agent_id` 和 `epoch` 调用
   `renew_exploration`，以返回的 `expires_at` 安排下一次续约。续约上限是
   原始认领截止时间。
   `once` / `run` 的自动整任务领取入口只支持全任务绑定。
3. 成员用同一个 `agent_id` 读取工单上下文，交流并保存证据。交付时使用下面的
   命令，核对服务器回执和交接状态。限定绑定时，工单节点本身必须在列表里。
   若响应中断，用同样的参数和状态目录重试。主持人确认独立复核可回读、收尾后无活跃租约。

```sh
$BIN submit --server "$SERVER" --token-file "$TOKEN" --instance-id ci_prover_a:worker_a \
  --state-dir "$STATE" --task-id TASK_ID --work-id WORK_ID --epoch EPOCH \
  --evidence-file evidence.md --allow-write
```

### 调用/时限语义（硬上限）

- `--max-calls N`：本次 Worker 进程从启动开始发出的**全部 HTTP 请求**上限（含
  `GET /api/health`、`GET /api/research/projects`、启动对账读、task list、claim、
  publish、readback 和所有重试尝试）；每次请求发出前检查，达到 N 后不会再发出任何
  HTTP 请求。默认 16。
- 发起认领前必须预留**整单收尾预算**。单页情况下从 claim 开始需要 9 个请求
  （claim、work events、context、observation、complete、pre-handoff events、
  handoff、handoff readback、最终 orders）；再接上前置 task list 共 10 个。剩余额度
  不足时在认领前以 `budget_below_claim_reserve` 停止（例如仅有 3 个总调用时不会发起
  claim，完成启动读取后停止。单页时 13 个总调用可完成 1 张单）。
  多页时按 `after_work_id` 和 `since_id` 分别读取。额外请求同样计入硬上限，
  超限时保留已存的进度，重新运行时需为分页留出预算。
- `--max-minutes M`：本次进程的绝对墙钟截止时间（从启动读取开始计时）；每个请求发出前
  检查截止时间，并用剩余时间作为请求超时；认领前同样要求至少剩余
  `ITEM_TIME_RESERVE_SECS`（5 秒）的收尾余量。预算不是 token 计费上限，真实模型
  token 消耗仍需独立计量。

### 启动恢复/对账

- 发布前比对目标节点和版本，检查上下文中返回的工单、任务及代次。发现不一致时停止发布，
  应先与 Host 核实租约及当前目标。
- 状态文件在每次 observation 和 complete 之前保存 `publication`。重启时按工单、
  代次、实例、事件顺序和内容确认唯一回执。无法确认时停止并要求人工核查。
  已有旧版发布事件但缺少对应记录时也停止。不要删除状态文件来重试。
- 交接确认和待写账本的四个事件 ID 一起保存。若账本锁冲突，使用相同实例、
  状态目录和账本路径重启。Worker 在领取新单前补记交付，写入成功后清理记录。
  `export` 的 `ledger_write_pending` 标明是否仍需补记。升级前先收尾旧实例，
  回退前也应清空待处理记录，旧版无法解析进行中的新增字段。
- 辅助单显式过期后可用 `aux-claim` 领取新代次。指定 `--result-file` 时解析失败
  保留原租约并返回非零退出码。

- 进程启动、取得状态锁并载入本实例状态后，若 `pending` 非空，先按服务端事件对账：
  `claim_exploration` pending 需要找到本实例、本 `work_id`、严格晚于
  `before_event_id` 的唯一 `claimed` 事件；`handoff` pending 需要找到唯一对应
  `handoff` 事件并回读订单状态。成功后清 pending、按原回执计数/交接；有歧义或找不到
  事件时保留 pending 并拒绝新单。
- 对账后若 Host 仍有本成员的活跃租约：若该租约属于本实例且已在状态中计数，则不发起
  新 claim，直接续做完该工单（读上下文、报告、handoff、记录交付 ledger）；若租约
  未与该实例状态对上、或存在多份活跃租约，则拒绝新 claim 并要求人工核查。只读模式下
  返回 `active_lease_reconciled_read_only`。
- 丢失 `claim_exploration` 响应的重启会返回 `recovered_leases=1`、不重复 claim、交付
  ledger 一条记录；丢失 `handoff` 响应的重启会补记待审交付，并在 `--max-items 2`
  时只对新工单发起 claim，不会重新认领已 handoff 的 work_id。

## 安全与恢复边界

- 一个进程一个身份/一个 `instance_id`，`--instance-id` 必须属于该 token 的
  `/api/health` 身份（成员或 `member:*` 子实例），不能借用别人的 token。
- 领取前要求项目 active、绑定已配置且启用、`allowed_work_types` 含 `exploration`；
  若限制在子树（`node_scope` 非空）则禁用整题自动领取，避免绕过范围。
- `research_loop::StateLock` 使用 OS 文件锁（Unix `flock` / Windows `LockFileEx`），
  进程退出或被杀死由内核释放，不做按文件年龄删锁，不误删新持有者的锁。
- 状态缺失但 Host 仍显示当前成员有效租约时拒绝新领（`host_has_active_lease`）；先查
  回执/交接，不把兼容路径 `open_for_run(true)` 当作 Host 已清空租约的证据。
- 重复 `claimed` 回执不会把 `handed_off` 倒退成 `running`，也不会重复计费；越界任务
  回执/对账被拒绝。Host 对同一工单的版本、租约代次和身份仍是最终权威。
- 本地共享 ledger（`--ledger`）是隔离演练/原型服务层，记录交付指纹、收件箱、辅助工作；
  生产化时映射到服务端持久表与同一套 Host 权限校验。辅助工作（`aux-*`）不绕过正式
  准入/验证路径。

## 5/10 人隔离联调与验收

主持人/成员指南见 [CLOSEOUT_A_GUIDE.md](./CLOSEOUT_A_GUIDE.md)。第三批隔离栈
（PG16 + Rust Host + 兼容 Host）在本地和 CI 中复用；CI 不调用收费模型。实际人员列
在 [725_closeout_A/REPORT.md](../../../scratch/725_closeout_A/REPORT.md) 中保留待试点填写。
