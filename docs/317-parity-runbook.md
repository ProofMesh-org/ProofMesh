# #317 Phase 1 读热面切流验收 runbook（Go/No-Go 门禁）

本 runbook 是 #317（Phase 1 闭环验收）的操作面：灰度切流前把 Python Host 与 Rust Host
放在同一库上双跑，用 #326 钉死的契约判定 Rust 侧是否可以接管六条读路由。

## 前置条件

- PostgreSQL 16 可达（`PROOFMESH_DATABASE_URL`），schema 已迁移。
- Python Host 与 Rust Host 各起一个回环端口，指向同一库。
- 成员 / verifier fixture token（与 `tests/test_host_http_contract.py` 同一约定：
  静态 token map，本地回环 fixture，非真实凭据）。
- `rust/crates/pm-bench` 已构建（`cargo build -p pm-bench --bins`）。

## 步骤

1. **契约 sanity**：对 Python Host 跑 `python scripts/check_host_contract.py --base-url <A>`
   （带两个 token 环境变量）。FAIL 则 fixture 或 Host 本身有问题，先修再继续。
2. **读热面基线**：`BENCH_BASE_URL=<A> cargo run -p pm-bench --bin read_load`
   （匿名一轮、带 member token 一轮）。记录 per-route qps / p50 / p95 / p99 与
   mismatch / transport 计数，作为切流前的性能基线。
3. **双跑对拍**：`BENCH_PYTHON_BASE=<A> BENCH_RUST_BASE=<B> BENCH_MEMBER_TOKEN=... \
   BENCH_VERIFIER_TOKEN=... cargo run -p pm-bench --bin parity_run`。
   六条路由 + 三条 probe（两个 400、一个 403）逐项比对：status、content-type、
   JSON 键集、字段类型、值（`DYNAMIC_KEYS` 豁免时序与实现声明子树）。
4. **判定**：parity 全 OK 且 probe 全 OK 且基线无 mismatch / transport 错误 → Go；
   任一 diff、契约违反或不可达 → No-Go，diff 明细即排查清单。

## 回滚

灰度期 Rust 与 Python 互斥承接同一写路由组（#312 红线 5）。切流发现问题时把流量
收回 Python Host 即可，数据面单库单真相源，无回滚数据动作。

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