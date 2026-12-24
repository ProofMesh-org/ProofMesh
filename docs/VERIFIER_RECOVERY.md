# 验证器切换和回执恢复演练

此测试只启动本机子进程。它创建临时 PostgreSQL 16 集群，启动两个 Rust Host 和一个本机 Caddy，用真实的 Python Worker 和合成 DRAFT 任务检查故障恢复。结果由测试预置，排除 Lean 编译耗时。脚本不读取共享服务的令牌，不接收外部 DSN，不调用 systemd，也不修改站点配置。两个 Host 的后台调度都关闭。

## 运行

在 Linux 上准备 Python 3.11+、psycopg 3、Rust、Caddy 2，以及提供 pg_virtualenv 和 pg_stat_statements 的 PostgreSQL 16 环境。以仓库根目录为工作目录，使用当前提交的 Host 和 Worker。脚本已在 Ubuntu 的 postgresql-common 临时集群布局上测试。

```bash
cargo build --locked --manifest-path rust/Cargo.toml -p pm-host --bin pm-host
python3 scripts/e2e_verifier_recovery.py --host rust/target/debug/pm-host
```

第一条命令若指定了其他 Cargo 输出目录，相应调整 `--host`。可用 `--caddy` 指定可执行文件。默认每个场景跑一次，每轮确认恢复后再观察 3 秒。完整演练约需 41 分钟。下例要求 Host 提供 SQLx 连接池获取耗时日志（#909）。去掉 `--require-pool-stats` 可检查未启用该日志的版本，输出中的 `pool.n = 0` 表示没有样本。

```bash
python3 scripts/e2e_verifier_recovery.py \
  --host rust/target/debug/pm-host --rounds 10 --observe 60 \
  --require-pool-stats --output-json /tmp/pm-recovery.json
```

## 场景和判定

先载入 12,344 个节点和 380 个离线身份，注册 20 个在线 Worker。每约 250 毫秒轮到一个 Worker，经 Caddy 依次发送心跳、认领预置作业、提交结果，再独立查库。两个看板客户端同时轮询公开快照。20 个 Worker 轮流执行，不能据此推算 20 个进程同时编译的吞吐。

演练前各丢弃一次已提交的领单响应和完成响应。每次都切换上游，让相同身份先上报滞后的活动数，再用原请求重试。核对同一作业只有一次执行、一个 epoch 和一份完成回执，槽位与计分没有重复变化。

| 场景 | T0 与动作 |
| --- | --- |
| planned | 开始启动候选。原实例持续处理请求。候选通过运行时检查和鉴权心跳后重载本机代理，原实例留作备用。 |
| failed_candidate | 用无效路由配置启动候选，确认进程退出，原上游保留。 |
| exit | 终止测试启动的活动子进程。代理被动剔除失败上游，Worker 重试到备用实例，再补回备用容量。 |
| surge | 突增 20 个看板客户端，最多持续 5 秒。 |

- 恢复时间取自单调时钟。以完成切换或故障注入后，一次鉴权心跳、非空且匹配的领单、有效完成和独立事务查到持久化回执中最晚的时间为准。每轮从 T0 起须不超过 5 秒。仅端口可通、未鉴权或空领单都不算恢复。
- 恢复后观察期的 Worker 非 200、任何一轮观察中的完整操作超过 5 秒、计划发布时关键请求出现 502、计数或回执不一致、重复开事务警告以及只读事务写入错误均使测试失败。代理不重放 POST。突然退出时探测到的首次 502 也单独计数。
- `trials` 提供各轮数据。状态码 0 表示未收到有效 HTTP 状态。重试数按实际发送次数减去每单的三次正常 POST 计算。`first_worker_ack_ms` 是故障开始至首次成功响应的观测间隔，包含请求和退避耗时。`modes` 按场景汇总所有请求的最近秩 p95 和 p99，包含重试。
- 连接池时间来自 SQLx 取连接日志。SQL 时间来自 pg_stat_statements，包含本机探针查询。每约 100 毫秒采一次活动连接和等待锁的连接，不能排除采样间的短锁等待。完整运行结束才会写出汇总 JSON，提前异常时保留控制台中已经完成的 TRIAL 行。

## 多名 Worker 同时持有租约

加上 `--in-flight 20` 可单独检查切换前已有作业与恢复后新领作业。可选范围为 1 到 20。默认值 0 保留上面的轮流探测，便于复查切换时的连续请求。

例如，在仓库根目录执行一次短测。

```bash
python3 scripts/e2e_verifier_recovery.py --host rust/target/debug/pm-host --in-flight 20
```

每轮先通过代理为 N 个不同的 Worker 各领取一单。允许并发领取顺序改变，但交付要与预置的 N 个任务一一对应。所有 Worker 均已进入执行阶段、尚未提交结果时，查库核对每个活动槽位和首次租约。再记 T0，执行表中动作，复查所有租约，统一放行完成请求。计划发布期间这批 Worker 持有租约等候切换，不在切换中途另发轮询请求。看板持续轮询。

这批旧单全部收到回执且查库通过后，再让 N 个 Worker 并发执行一批新任务。新一批的心跳、领单、完成和回查均在 T0 之后。以所有新单中最晚一次数据库确认计算恢复耗时，包含旧单对账和新单入队的时间。随后按默认节奏轮流探测，仍执行相同的 5 秒判定和稳定期检查。每轮 `in_flight.pending_persisted_ms` 和 `in_flight.fresh_after_ms` 分别记录旧单回查和新单各步相对 T0 的毫秒数。两批共同计入请求和数据库统计。若准备旧单时出现失败，该请求的 `after_ms` 为相对 T0 的负数，`first_worker_ack_ms` 只取 T0 之后的成功响应。测试使用一个进程内的独立 Worker 对象，共享同一个合成成员身份，每个对象有不同的 Worker ID。它不衡量多台主机或并发编译的吞吐。

## 适用边界

本机代理使用 150 毫秒拨号超时、失败一次后停用该上游 2 秒的策略。候选就绪检查使用直接连接，业务恢复检查全部经过代理。此脚本用于发布前回归，不能替代真实预发入口的发布演练。实际部署仍需验证数据库迁移顺序、单一后台调度、旧连接排空、回滚和站点限流配置。详见 [#890](https://github.com/ProofMesh-org/ProofMesh/issues/890)。

## 管理员重验已终止的正式提交（#1164）

先确认事故已修复、Host 已启用管理员路由、Trusted L1 和后台对账。按事故记录收集原始 `vj_` 作业 ID，等待正常租约回收使节点回到 `OPEN`。每批 1 至 32 个 ID，按请求顺序处理。示例使用测试环境和占位 ID。

```bash
url="$HOST/api/admin/submissions/recover"
curl -fsS "$url" -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H 'Content-Type: application/json' -d '{"job_ids":["vj_example1","vj_example2"]}'
# 核对 eligible 的节点和原作者，显式执行选中的作业
curl -fsS "$url" -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H 'Content-Type: application/json' -d '{"job_ids":["vj_example1"],"execute":true}'
```

预览不改库、不派发，也不返回源码。仅支持保留完整材料和原贡献会话的 Trusted L1 `submit_proof`，须有可重试的 `infra_fault/environment` 终态证据。验证器可以修复实现，原环境、能力和重组后的证明输入仍须匹配。节点已被领取、任务暂停、依赖不满足、材料缺失或已有在途作业时跳过。相同节点和证明内容在批内只取首个合格项。

响应的 `items` 逐项列出 `job_id` 和 `status`。预览返回 `eligible`，跳过项返回 `skipped` 和 `reason`。执行时逐项重查资格。`submitted` 表示已派发，`dispatch_failed` 表示派发失败，均返回 `new_job_id`。预留后无法确认数据库更新时返回 `pending_reconciliation` 和新 ID。批次非原子，连接中断后可重新预览。用管理员凭据访问 `GET /api/verification-jobs/{new_job_id}` 跟踪结果。旧作业保留，新作业的 `payload_json.recovery` 记录原作业、操作者和原贡献代次，最终结果写入同一行的 `result_json`。若新作业再次出现符合条件的环境故障，需用新 ID 重新预览。

恢复占用最多 10 分钟。成功写回时复查代次、输入和原作者，沿用正常提交的贡献结算。失败时释放占用，超时由既有租约回收和对账流程处理。不要手工恢复旧租约或修改旧作业。
