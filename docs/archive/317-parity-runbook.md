> **归档文档（历史留痕，不再维护）**：适用版本/基线 `#317 / v3.3.0 / d5cd8cf6（#880 清理双 Host 对拍）`；现役替代入口见 [Host 数据库切换与回滚](../host-rollback.md)。

> 历史记录。双 Host 对拍程序已于 #880 清理，旧命令仅适用于 v3.3.0。当前单机压测使用 pm-bench 的 read_load。

# #317 Phase 1 读热面切流验收 runbook（Go/No-Go 门禁）

本 runbook 是 #317（Phase 1 闭环验收）的操作面：灰度切流前把 Python Host 与 Rust Host
放在同一库上双跑，用 #326 钉死的契约判定 Rust 侧是否可以接管六条读路由。

## 前置条件

- PostgreSQL 16 可达（`PROOFMESH_DATABASE_URL`），schema 已迁移。
- 复跑历史对拍时，按[验收报告 §1](317-acceptance-report.md) 选取仍含 Python Host
  的版本。两个 Host 各用一个回环端口，连接同一测试库，共用成员与 verifier 测试令牌。
- 从仓库根目录构建 `cargo build --manifest-path rust/Cargo.toml -p pm-bench --bins`。

## 步骤

1. **契约 sanity**：对 Python Host 跑 `cargo run --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-host-contract -- --base-url <A>`
   （带两个 token 环境变量）。FAIL 则 fixture 或 Host 本身有问题，先修再继续。
2. **读热面基线**：`BENCH_BASE_URL=<A> cargo run --manifest-path rust/Cargo.toml -p pm-bench --bin read_load`
   （匿名一轮、带 member token 一轮）。记录 per-route qps / p50 / p95 / p99 与
   mismatch / transport 计数，作为切流前的性能基线。延迟从发出请求计到读完响应正文，
   不含本地 JSON 校验。正文中途断流计入 transport，完整响应与契约不符计入 mismatch。
   对比历史数据时，请用同一版驱动重测两端，旧版在收到响应头时就停止计时。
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

若切换会更换写入端，先按[单 Host 程序升级](OPERATIONS_AND_DEPLOYMENT.md#单-host-程序升级linux--systemd)中
“开放业务后的人工回退”核对在途租约与未确认回执，使用已部署版本支持的排空与交接入口，
封闭旧写入口后再交接。若前后共享写入端，逐组核对切换前后生效的写路由和上游配置，
用已有请求日志核实均由同一后端实例处理。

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
2. 每条回退路径单独演练。用同一单调时钟在发出切换指令前记 `t0`，截止时刻为 `t0 + 10 秒`。
   配置生效、进程重载和客户端重试均计入耗时。通过代理外侧的同一预发入口，按记录的间隔发起以下四项读取，
   标记轮次；读热面独立采样，下一轮公开及鉴权读取无需等待客户端查询返回。每个请求的超时上限取剩余时间。
   - 匿名 `GET /api/cluster/live?public=1` 返回 200 且快照含 `tasks_summary`。
   - 测试成员鉴权 `GET /api/tasks` 返回 200 且含预置任务。响应体字段见[黑盒契约](../rust/tools/pm-tools/src/host_contract.rs)。
   - 原客户端用原身份调用 `get_lease_status`，核对同一节点的租约仍有效，持有者及 `lease_epoch` 与切换前一致。
   - 同一客户端以原 `job_id` 调用 `get_verification_job`，核对原 `submission_id` 和终态 `result`。
     两份样本的关联字段见[标识契约](INTERFACE_CONTRACT.md)。客户端返回工具错误或结果不符均记为该项失败。
3. 保留每项请求的时间、校验结果及可关联的请求日志，核实四项请求均经选定的回退路径到达预期的处理实例。
   无法确认归属的响应不计为通过。从同一 `t0` 分别记录两个指标：
   - **读热面恢复耗时**：前两项连续两轮通过，记这两轮读热面响应全部校验完成的时刻为 `t_read`，报告 `t_read - t0`。
   - **完整恢复耗时**：四项连续两轮全部通过，记这两轮全部响应校验完成的时刻为 `t1`。
     任一项失败即重新累计完整轮数，保留原起点和截止时刻。仅在 `t1 - t0 < 10 秒` 时该路径达标。
     例如读热面第 4 秒恢复、原作业第 12 秒才可读，应记读热面 4 秒、完整恢复未达标。
     无法证实截止前由回退目标完成全部读取时，后续成功可补记实际时间，保留原判定。

每条路径在验收报告中各填一行，附脱敏的探针和读回记录。真实令牌、租约和回执原文留在预发环境。

| 路径及适用性 | 灰度与回退制品、schema / 迁移版本 | 读热面耗时 | 完整恢复耗时 | 原租约 / 原回执读回、处理实例与证据 | 结论 |
| --- | --- | --- | --- | --- | --- |
| Host 路由开关 | | | | | |
| 反向代理 upstream | | | | | |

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
