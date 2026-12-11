# #317 Phase 1 读热面切流验收 runbook（Go/No-Go 门禁）

本 runbook 是 #317（Phase 1 闭环验收）的操作面：灰度切流前把 Python Host 与 Rust Host
放在同一库上双跑，用 #326 钉死的契约判定 Rust 侧是否可以接管六条读路由。

## 前置条件

- PostgreSQL 16 可达（`PROOFMESH_DATABASE_URL`），schema 已迁移。
- 复跑历史对拍时，按[验收报告 §1](317-acceptance-report.md) 选取仍含 Python Host
  的版本。两个 Host 各用一个回环端口，连接同一测试库，共用成员与 verifier 测试令牌。
- 从仓库根目录构建 `cargo build --manifest-path rust/Cargo.toml -p pm-bench --bins`。

## 步骤

1. **契约 sanity**：对 Python Host 跑 `python scripts/check_host_contract.py --base-url <A>`
   （带两个 token 环境变量）。FAIL 则 fixture 或 Host 本身有问题，先修再继续。
2. **读热面基线**：`BENCH_BASE_URL=<A> cargo run --manifest-path rust/Cargo.toml -p pm-bench --bin read_load`
   （匿名一轮、带 member token 一轮）。记录 per-route qps / p50 / p95 / p99 与
   mismatch / transport 计数，作为切流前的性能基线。
3. **双跑对拍**：`BENCH_PYTHON_BASE=<A> BENCH_RUST_BASE=<B> BENCH_MEMBER_TOKEN=... \
   BENCH_VERIFIER_TOKEN=... cargo run --manifest-path rust/Cargo.toml -p pm-bench --bin parity_run`。
   六条路由 + 三条 probe（两个 400、一个 403）逐项比对：status、content-type、
   JSON 键集、字段类型、值（`DYNAMIC_KEYS` 豁免时序与实现声明子树）。
4. **判定**：parity 全 OK、probe 全 OK 且基线无 mismatch / transport 错误，读面对拍通过。
   记录差异、契约违反或不可达的路由。Phase 2 的 Go / No-Go 还需下述预发演练和[验收报告 §5](317-acceptance-report.md) 的其余证据。

## 回滚

### 确认实际目标

在预发记录对外入口、当前 Host 与候选回退实例实际运行的制品版本（提交 SHA 或镜像摘要）、
所连的 PostgreSQL 16 schema 名和已应用的迁移版本（`schema_migrations`）。先确认目标健康、
兼容当前 schema，且能服务本次演练的读写路由。保持同一写路由组只有一个写入方，共用数据库。

[#387](https://github.com/ProofMesh-org/ProofMesh/pull/387) 移除了仓内 Python HTTP Host。
历史对拍用的 `d5cd8cf6` 只标识那次实测。按实际拓扑分别记录 #317 的两条路径：

- **Host 路由开关**：核对运行中的 `pm-host` 有可用兼容上游（`PROOFMESH_FALLBACK_UPSTREAM`），再演练 `PROOFMESH_RUST_ROUTES=none` 生效后的转发。
- **反向代理切换**：记录预发 Nginx 的实际 upstream，或 Caddy 的 `PROOFMESH_ENGINE_UPSTREAM`，以及切换前后处理请求的实例。操作见[部署手册](OPERATIONS_AND_DEPLOYMENT.md#caddy-与-pm-host-的同域部署)。

若原 Python fallback 已退役，列出仍可用的目标及各自覆盖的路由，标明原路径是否适用。
没有兼容目标时将该路径记为“未演练”并保留 No-Go；替代路径是否满足原门禁由维护者确认。

### 计时与读回

1. 灰度切流后，通过同一预发对外入口，用原客户端和专用测试成员准备两份独立夹具：
   一笔有效期覆盖演练的在途租约，以及另一测试节点上显式提交的回执。等该提交完成后，
   用 `get_lease_status` 查租约，用 `get_verification_job` 按 `job_id` 查提交结果，保存对照值。
2. 每条回退路径单独演练。用同一单调时钟在发出切换指令前记 `t0`，包含配置生效和进程重载时间。
   从代理外侧向同一入口连续发起成对探针：匿名 `GET /api/cluster/live?public=1` 返回 200 和含
   `tasks_summary` 的公开快照，测试成员鉴权 `GET /api/tasks` 返回 200 且含预置任务。
   响应体字段见[黑盒契约](../scripts/check_host_contract.py)。用目标实例的请求日志核实这两次读取
   确由回退目标处理，并保留每轮探针的发起时间和结果。
3. 连续两轮的两项探针都通过，以第二轮最后一个响应校验完成时记 `t1`。任一探针失败则重新累计连续轮数，
   起点仍为原 `t0`。记录探针间隔、超时及实际耗时；每条路径单独判定 `t1 - t0 < 10 秒`。
4. 切换后仍从该入口用原客户端、原身份和相同 ID 重读两份样本，核对在途租约的节点、持有者、
   `lease_epoch`，以及原作业的 `submission_id` 和终态 `result`。这一步验证客户端能取回原提交结果。
   [标识契约](INTERFACE_CONTRACT.md)列出了租约、提交和作业的关联字段。任一样本无法核对，
   标记状态保留验收失败，即使探针已在限时内恢复。

每条路径在验收报告中各填一行，附脱敏的探针和读回记录。真实令牌、租约和回执原文留在预发环境。

| 路径及适用性 | 灰度与回退制品、schema / 迁移版本 | 切换及探针记录、耗时 | 原租约 / 原回执读回结果 | 结论及证据 |
| --- | --- | --- | --- | --- |
| Host 路由开关 | | | | |
| 反向代理 upstream | | | | |

## 已知局限

- 资源指标口径：RSS/CPU 取 /proc/self（fixture Host 线程活在验收进程里），
  非 Linux 平台带通知跳过；PG 侧给活跃连接数与 throwaway schema 的写计数
  delta。pg_write_delta 如实记录、不做闸——背景 reconciler 若写则照报，
  「0 写事务」的权威判定以预发真 Host 演练为准。

- `DYNAMIC_KEYS` 豁免清单是初版（version / next_cursor / cluster/live 的时序子树）；
  误报或漏报频繁时按实测调整。
- 数组长度差异按 Value diff 报告：双跑窗口内有写入时 tasks 列表长度可能假报，
  观察期后决定是否豁免。
- 基线数字的构建口径（debug / release）必须随数字一起记录，跨口径不可比。
- 压测驱动每请求 10s 超时：Host  wedged 表现为 transport 错误而非挂死。
