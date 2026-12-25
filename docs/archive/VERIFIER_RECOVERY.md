> **归档文档（历史留痕，不再维护）**：适用版本/基线 `#890 / #909 / #911 / #950（10cf40ea）`；现役替代入口见 [独立 Verifier 派发与多档交付](../VERIFIER_DELIVERY.md)。

# 验证器切换和回执恢复演练

> **状态（Cutover-3B / C-042）**：旧版 `scripts/e2e_verifier_recovery.py` 脚本针对已退役的内嵌 `/api/verifiers/*` 路由与 Python Worker，已从主仓移除。
> 独立验证服务（`pm-verifier-server` + `pm-worker --service`）的恢复与切流演练请使用：
> - 独立 Verifier 仓 `ProofMesh-Verifier/tests/service_e2e.py` 与 `cargo test --locked -p pm-verifier-server -p pm-worker`；
> - 本仓多通道受信验证演练 `scripts/e2e_verifier_lanes.py`（PostgreSQL 16 + `pm-host` + `pm-verifier-server` + `pm-worker`）。

下文保留原 #890 场景与恢复 SLA 判据作为演练口径参考。

## 运行

在 Linux 上准备 Python 3.11+、psycopg 3、Rust 与 PostgreSQL 16 环境，运行当前独立的五档验证与恢复演练：

```bash
cargo build --locked --manifest-path rust/Cargo.toml -p pm-host --bin pm-host -p pm-tools --bin verifier-shadow
python3 scripts/e2e_verifier_lanes.py \
  --host rust/target/debug/pm-host \
  --verifier ../ProofMesh-Verifier \
  --lean "$(which lean)"
```

独立验证服务 `pm-verifier-server` 的重启、租约恢复与熔断回放请在 `ProofMesh-Verifier` 仓库运行：

```bash
cargo test --locked --workspace
python3 tests/service_e2e.py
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

例如，在独立验证仓库中运行并发租约与恢复演练（旧版 `--in-flight 20` 对应参数化回归）：

```bash
cargo test --locked --manifest-path ../ProofMesh-Verifier/Cargo.toml -p pm-verifier-server
```

每轮先通过代理为 N 个不同的 Worker 各领取一单。允许并发领取顺序改变，但交付要与预置的 N 个任务一一对应。所有 Worker 均已进入执行阶段、尚未提交结果时，查库核对每个活动槽位和首次租约。再记 T0，执行表中动作，复查所有租约，统一放行完成请求。计划发布期间这批 Worker 持有租约等候切换，不在切换中途另发轮询请求。看板持续轮询。

这批旧单全部收到回执且查库通过后，再让 N 个 Worker 并发执行一批新任务。新一批的心跳、领单、完成和回查均在 T0 之后。以所有新单中最晚一次数据库确认计算恢复耗时，包含旧单对账和新单入队的时间。随后按默认节奏轮流探测，仍执行相同的 5 秒判定和稳定期检查。每轮 `in_flight.pending_persisted_ms` 和 `in_flight.fresh_after_ms` 分别记录旧单回查和新单各步相对 T0 的毫秒数。两批共同计入请求和数据库统计。若准备旧单时出现失败，该请求的 `after_ms` 为相对 T0 的负数，`first_worker_ack_ms` 只取 T0 之后的成功响应。测试使用一个进程内的独立 Worker 对象，共享同一个合成成员身份，每个对象有不同的 Worker ID。它不衡量多台主机或并发编译的吞吐。

## 适用边界

本机代理使用 150 毫秒拨号超时、失败一次后停用该上游 2 秒的策略。候选就绪检查使用直接连接，业务恢复检查全部经过代理。此脚本用于发布前回归，不能替代真实预发入口的发布演练。实际部署仍需验证数据库迁移顺序、单一后台调度、旧连接排空、回滚和站点限流配置。详见 [#890](https://github.com/ProofMesh-org/ProofMesh/issues/890)。
