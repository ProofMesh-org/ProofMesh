# Closeout A · 主持人与成员各一页

## 主持人（获批测试环境）

1. 用一次性 PG16 schema 启动兼容 Host 与 Rust Host，只绑定 loopback/受控内网；生成
   `planner` 与各成员**各自**的短时 token 文件，不把 token 写进公开说明或提交仓库。
2. 在 Host 通过正式接口发布一个合成验收任务，委派三个合格工单（方向 A/B/C），为
   项目配置显式绑定：`allowed_work_types=["exploration"]`、空 `node_scope`、并发上限。
3. 开场检查：每人 `preflight` 成功；`discover` 能看到可做项和不可领取原因；预算、
   角色、环境版本、身份与退出方式已确认；没有把生产课题/真实证明树作为测试占位。
4. 按五人核心角色跑：Planner（发布/裁决/查看）、研究员 A（A 方向交付）、研究员 B
   （B 方向不同内容）、接替者 C（对 A 的半成品显式 `--purpose handover_recovery`）、
   独立复跑者 D（普通 `--purpose new` 应被同指纹待审去重挡住，改做独立新工单）。
   3 张工单、额度 2 的边界测试确认第三张从未发起 claim（以代理/服务请求计数为准）。
5. 观察并保存：时间线、事件 ID、错误类别、峰值并发、预算、隔离 trace、停止原因；
   确认结束后活动租约为 0，无重复交付/重复计费。暂停后不再派发；恢复需显式操作。
6. 撤场：停止 Worker，撤销/删除一次性 token 文件，关闭本机 Host/兼容服务，归档脱敏
   trace 和 ledger，清理临时 schema；不触碰生产配置/数据。

## 成员（每个 Worker 进程）

1. 拿到**自己的** `--token-file`、`--server`、`--instance-id`（必须属于本人身份）和
   本实例 `--state-dir`；共享交付 ledger 用主持人给的 `--ledger`，不要复制或共用别人的
   state/token。只使用说明里的命令，不编辑源码或手工拼 JSON。
2. 先 `preflight`，确认成员、项目/任务绑定、允许范围、工具和预算；再 `discover` 看
   可做项和 `reason`。无合格项就按停止原因退出，不空转。
3. 需要写入时才加 `--allow-write`；`once` 默认只读计划。交付后 `export` 查看事件 ID、
   evidence 摘要和停止原因。中途收到暂停/取消/版本变化先停写并保留已保存回执。
4. 退出：`pause` 后结束进程，或将 `--max-items/--max-calls/--max-minutes` 设为本轮
   上限并保存 `trace.jsonl`；把 trace/失败原因回报主持人即可，不在聊天里贴 token。

## 角色与权限矩阵

| 角色 | 身份/凭据 | 允许 | 禁止/边界 |
|---|---|---|---|
| Planner | 独立 planner token | 发布/委派、最终裁决、读取全局目录与账本 | 不代写成员交付、不自批，不越过范围替他人课题批准 |
| Researcher A/B | 各自 member token + 实例 ID | 领取本范围 exploration、检索回执、提交 observation/complete/handoff | 不能领取未授权项目/子树范围；不能伪造检索/Lean 证明 |
| 接替者 C | 自己 member token | 对同一 work_id 显式 `handover_recovery`，读前序失败/证据后继续 | 不能抢待审 CANDIDATE；不能用普通 new 绕过待审去重 |
| 独立复跑 D | 自己 member token | 普通 new 做新的合格工单；显式 `independent_reproduce` 复跑 | 不能重领已交待审结果；不能自审/自批 |
| 辅助成员 E.. | 自己 member token | 通过共享 ledger 的 `aux-*` 领取/续租/取消/交接/提交来源提取/反例复算/复现 | 辅助单不绕过正式准入/Lean 验证，不由模型决定权限 |
| 只读 / 角色负例 | 受限 token 或错身份 | 读可见范围；负例被拒绝并留 trace | 不能写、不能借用他人身份、不能把拒绝当“无障碍/任务可见” |

## 离线与授权边界

- 成员可各自在本地独立复算（`closeout-probe` / `pm-parity-lab`）和人工对照；这是
  **离线模式**，不计为真实在线 5/10 人联调。
- 真实人员名单、外部预发、生产部署、实际招募/通知由负责人另行安排；本单仅准备与
  隔离自测。跨域受审摘要正式发布、服务端订阅/通知、正式异人审查与正式实验属于 B。
- `closeout-probe` 的基线/平衡样本是已见校准样本（非盲测），结果均为
  `negative_finding`，只作 research_reference；不发起 Host/网络写入。
