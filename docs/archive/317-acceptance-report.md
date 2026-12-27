> **归档文档（历史留痕，不再维护）**：适用版本/基线 `#317 / #384 / #387（c98a810、d5cd8cf6）`；现役替代入口见 [无 Python 原生 PG16 测试](../NATIVE_PG_TESTS.md)。

# Phase 1 Rust Host vs Python Host 契约对拍与读热面压测报告（#317 DoD 1）

在 `c98a810` 完成了本地双跑和 release 口径压测。当时对拍记录了 9 处
`Content-Type` 差异，旧比较器因此跳过了这些响应的 JSON 比较。响应头经 #384
对齐后，在 `d5cd8cf6` 的两轮独立复测中确认 18 个响应头均符合预期，同时观察到
3 条路由的 11 处 JSON 差异。Phase 2 仍为条件性 No-Go，详见第 4、5 节。
[#381 预发响应头验收](https://github.com/ProofMesh-org/ProofMesh/issues/381#issuecomment-7596020210) ·
[独立复测记录](https://github.com/ProofMesh-org/ProofMesh/issues/317#issuecomment-7597089331)

## 1. 复现命令

历史脚本 `scripts/run_parity_acceptance.py` 自举两套 Python fixture Host，
适用于 §3 的基线。请在对应的历史检出中运行，并将 `PROOFMESH_DATABASE_URL`
设为隔离的 PostgreSQL 16 测试库。

```bash
# 双 fixture Host 的契约检查、基线、对拍和资源指标
python scripts/run_parity_acceptance.py
# release 口径基线
BENCH_RELEASE=1 python scripts/run_parity_acceptance.py
```

Python 与 Rust 双跑时，让两端连接同一临时 schema，并共用随机生成的成员和 Verifier
测试令牌。将两个 Host 的回环地址记为 `PYTHON_BASE_URL` 和 `RUST_BASE_URL`。
对两端分别运行 `cargo run --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-host-contract -- --base-url <地址>`，
并通过 `PROOFMESH_CONTRACT_MEMBER_TOKEN` 和 `PROOFMESH_CONTRACT_VERIFIER_TOKEN`
传入测试令牌。随后在仓库根目录运行对拍，将同一组令牌传给 `BENCH_MEMBER_TOKEN`
和 `BENCH_VERIFIER_TOKEN`。

```bash
BENCH_PYTHON_BASE="$PYTHON_BASE_URL" BENCH_RUST_BASE="$RUST_BASE_URL" \
  cargo run --manifest-path rust/Cargo.toml -p pm-bench --bin parity_run
```

复现 §4 的 release 压测时，对两个地址各运行一次匿名轮和成员鉴权轮。成员鉴权轮设置
`BENCH_MEMBER_TOKEN`，匿名轮清除该变量。结束后删除临时 schema。

```bash
BENCH_BASE_URL="$RUST_BASE_URL" BENCH_OPS=10 BENCH_WORKERS=4 \
  cargo run --manifest-path rust/Cargo.toml --release -p pm-bench --bin read_load
```

#387 已从 `dev` 删除 Python Host 和历史脚本。复跑 §4.2 可固定历史版本
`d5cd8cf6`，该版本仍包含旧 Host，也已合入 #384 的响应头修复。
[#387 清理记录](https://github.com/ProofMesh-org/ProofMesh/pull/387) ·
[历史源码](https://github.com/ProofMesh-org/ProofMesh/tree/d5cd8cf6d7ba554a85d2e77cdfd0425d8bea4862)

§4 的 release 压测编排使用本地驱动。临时 schema
经 `proofmesh.db` bootstrap 并 seed_demo → Python fixture Host A 进程内起
（public_dashboard=True、live cache 30s）→ pm-host B 子进程起（release；
`PROOFMESH_RUST_PG_SCHEMA` 同 schema、`PROOFMESH_FALLBACK_UPSTREAM` 指 A、
`PROOFMESH_TOKENS` 同一 roster、live cache 对齐 30s）→ 契约 sanity×2 →
parity_run → read_load×4（匿名/member × A/B）→ PG 指标。

## 2. 环境与口径

- PostgreSQL 16（容器）；fixture Host 为同库双 Python 实例（throwaway schema）。
- 压测口径：`BENCH_OPS`（每路由 op 数）、4 workers、回环。
- 构建口径：debug / release **数字不可跨口径比**；下表分列。
- ops=10 样本量下 p99 无统计意义，表列 p50 / p95。
- 基线测量点：dev 672758c（#336 合入前）。#336（runtime settings 迁 PG、
  live 读写解耦）合入后读热面行为可能变化，真双跑时基线需重测并记录新测量点。
  重测已在 dev c98a810（2026-12-11）完成，两侧数字见 §4.3 / §4.4。

## 3. Python 侧基线（已实测）

### 3.1 读热面压测（debug，ops=10，4 workers，回环）

匿名轮（聚合 qps 43.12）：

| route | p50 | p95 |
| --- | --- | --- |
| /api/health | 9.4 | 14.6 |
| /api/runtime | 11.5 | 17.2 |
| /api/cluster/live?public=1 | 14.6 | 41.7 |
| /api/models/tiers | 14.4 | 22.6 |
| /api/site-notices | 26.8 | 64.4 |
| /api/tasks | 10.8 | 47.4 |

member token 轮（聚合 qps 12.96）：

| route | p50 | p95 |
| --- | --- | --- |
| /api/health | 23.1 | 35.5 |
| /api/runtime | 8.2 | 16.8 |
| /api/cluster/live?public=1 | 158.1 | 185.9 |
| /api/models/tiers | 11.3 | 18.1 |
| /api/site-notices | 24.5 | 69.1 |
| /api/tasks | 93.9 | 120.0 |

鉴权路径（cluster/live、tasks）明显慢于公开路径：DB 查询与 live cache 在鉴权
分支内。切流观察重点。

### 3.2 release 口径（ops=10，4 workers，回环）

匿名轮（聚合 qps 44.81）：health 9.6/17.5、runtime 9.0/20.5、live 10.0/72.5、
tiers 8.9/101.3、notices 22.0/28.2、tasks 8.6/59.1（p50/p95）。

member token 轮（聚合 qps 12.26）：health 28.7/40.0、runtime 11.3/20.3、
live 152.5/200.2、tiers 9.7/18.9、notices 30.4/61.8、tasks 86.4/95.6。

### 3.3 资源指标（#317 DoD 3）

- `pg_write_delta=0`：读热面窗口内 throwaway schema 零写事务（如实记录口径，
  背景 reconciler 若写照报）。
- `pg_active`：压测窗口连接数上升（2→5），回环 4 workers 正常。
- RSS / CPU delta：Linux 取 /proc/self（fixture Host 线程活在验收进程）；
  预发真 Host 演练时补 Linux 实测值。

### 3.4 契约对拍（Python vs Python fixture）

6 路由 PARITY OK + 3 probe（400 匿名 / 400 member / 403 verifier）OK +
ETag/304 往返双侧 OK + 凭据不泄漏。checker 对两 Host 各跑一遍均 PASS。

## 4. Rust 侧双跑

历史压测使用 `c98a810`（2026-12-11，release 口径）。双跑共用
一个临时 schema（`proofmesh.db` bootstrap + seed_demo），Python
fixture Host A 进程内（public_dashboard=True、live cache 30s）；Rust pm-host B
子进程（release，`PROOFMESH_RUST_ROUTES` 缺省全六——启动日志确认
routes=[health,runtime,live,tiers,notices,tasks]、db_wired=true，
`PROOFMESH_FALLBACK_UPSTREAM` 指 A，同一 token roster，live cache 对齐 30s）。
压测口径 ops=10、4 workers、回环；驱动为 release 口径。

### 4.1 判定汇总

| 项 | `c98a810` 历史双跑 | `d5cd8cf6` 独立复测 |
| --- | --- | --- |
| #326 黑盒契约 | 两端各通过 6 条路由的检查 | 两端各通过 6 条路由的检查 |
| `Content-Type` | 9 处差异，涉及 6 条正常路由和 3 条错误探针 | 两端共 18 个响应通过精确响应头检查 |
| JSON 对拍 | 响应头不同后提前返回，相关响应体未参与比较 | 3 条路由共 11 处字段差异（§4.2） |
| 错误探针状态码及 ETag/304 往返 | 两端通过 | 两端通过 |
| 读热面基线（release）及 PG 写计数 | 见 §4.3–§4.5，读窗口 `pg_write_delta=0` | §4.2 的复测范围为本地读接口契约 |

### 4.2 响应头与 JSON 差异

在 `c98a810`，Python 返回 `application/json; charset=utf-8`，Rust 返回
`application/json`。比较器记录 `Content-Type` 差异后立即返回。旧的 9 处
是当时记录的响应头差异，从该次输出无法判断同一批响应的 JSON 键、类型或值是否一致。
[旧比较器](https://github.com/ProofMesh-org/ProofMesh/blob/c98a810/rust/crates/pm-bench/src/parity.rs#L259-L283)

#384 将 Rust JSON 响应头对齐为 `application/json; charset=utf-8`。维护者在预发
验收后关闭 #381。此后的两轮本地复测在 Windows 使用同一 `d5cd8cf6` 检出中的 Python
Host 和编译出的 Rust `pm-host`，共用 PostgreSQL 16.16 临时 schema、同一演示任务和
临时成员/Verifier 身份。Python 版本为 3.12.6，验证后端为 mock，配置为 remote，
测试库中无在线 L1 Worker。Rust 接管六条读路由。
[#384 响应头修复](https://github.com/ProofMesh-org/ProofMesh/pull/384) ·
[#381 预发验收](https://github.com/ProofMesh-org/ProofMesh/issues/381#issuecomment-7596020210) ·
[独立复测记录](https://github.com/ProofMesh-org/ProofMesh/issues/317#issuecomment-7597089331)

两端各 9 个响应精确匹配预期响应头，两个 400 探针、一个 403 探针和两端各自的
ETag/304 往返全通过。严格对拍两轮均返回 11 处 JSON 差异，退出码为 `1`。
`/api/runtime`、`/api/models/tiers`、`/api/site-notices` 的响应对拍一致。

| 路由 | JSON 差异数 | 本地实测 |
| --- | ---: | --- |
| `/api/health` | 1 | Python 返回 `tools_fingerprint`，Rust 省略该字段。 |
| `/api/cluster/live?public=1` | 2 | Rust 公开快照包含 `maintenance` 和 `schedule`，Python 省略这两个字段。 |
| `/api/tasks` | 8 | 在无在线 L1 Worker 的测试库中，Python 的 `environment_ready=false`、`ready_open_nodes=0`，Rust 的值为 `true`、`2`。其余差异体现在同一次就绪判定产生的 `ready`、`blockers` 和标签。 |

#359 已明确将 `maintenance` 和 `schedule` 列为 Phase 1 中 Rust 快照有意保留的
差异。当前严格对拍器仍会计入这两个字段。切流复评时应在 #317 记清已约定的差异，
并单独核对 `tools_fingerprint` 与任务就绪性。
[#359 快照契约](https://github.com/ProofMesh-org/ProofMesh/pull/359)

### 4.3 读热面基线重测 — Python Host（release，新测量点 c98a810）

匿名轮（聚合 qps 39.64）：health 9.8/20.7、runtime 13.1/22.9、
live 9.7/23.3、tiers 11.8/50.5、notices 26.9/70.4、tasks 12.2/48.3（p50/p95）。

member token 轮（聚合 qps 18.95）：health 29.2/39.2、runtime 8.8/19.2、
live 93.8/165.4、tiers 11.5/26.6、notices 25.1/36.6、tasks 33.0/56.2。

与 §3.2 旧测量点（672758c）对比：量级一致，差异在本机噪声范围内；#336 合入后
未观察到显著行为漂移（ops=10 样本量，只作定性）。

### 4.4 读热面基线 — Rust pm-host（release，同窗口）

匿名轮（聚合 qps 126.58）：health 0.1/0.7、runtime 0.5/0.6、
live 0.7/3.4、tiers 0.8/3.6、notices 9.4/39.3、tasks 0.1/3.3。

member token 轮（聚合 qps 21.24）：health 12.9/20.9、runtime 4.8/29.8、
live 71.7/162.3、tiers 6.7/20.8、notices 21.3/62.3、tasks 31.4/55.2。

四轮 mismatch=0、transport=0。

### 4.5 基线判定与资源指标

- 匿名读：Rust 聚合 qps 126.58 ≈ Python 39.64 的 3.2 倍；p50 0.1–9.4ms 对
  9.7–26.9ms。
- member token 轮：Rust 21.24 对 Python 18.95 qps；live p50 71.7 对 93.8ms——
  鉴权路径以 DB 查询为主，两侧差距收窄，与 §3.1 的观察一致。
- pg_active 4→12（4 workers × 双 Host）；pg_write_delta=0（读窗口零写事务）。
- RSS / CPU delta：非 Linux 平台跳过（如实记录，预发真 Host 演练时补）。
- 阈值在切流评审时定（骨架约定）；本节给数字，不单方面判 Go；ops=10 的 p99
  无统计意义，只列 p50 / p95。

## 5. Go / No-Go 结论（Phase 2 #347 门禁）

Go 要求对拍 0 差异、探针全通过、读路径零写事务、性能基线达阈值，并在预发留存
灰度切流和小于 10 秒回滚的演练记录。按当前门禁，任一对拍差异、契约违反、端点
不可达、读路径产生写事务或回滚超时均为 No-Go。
[#317 验收标准](https://github.com/ProofMesh-org/ProofMesh/issues/317)

**本轮结论：No-Go（条件性）。**

- #381 已完成响应头验收。§4.2 的严格对拍仍有差异。应确认尚待核对的字段契约，
  处理差异后重跑对拍并复评。
- #317 已勾选黑盒套件、Web 预发联调和 Client 端到端回归项目。灰度切流和回滚演练
  仍待预发留痕。§4.2 的结果来自本地回环、mock Verifier 和无在线 L1 Worker 的数据集。
  [#317 验收进度](https://github.com/ProofMesh-org/ProofMesh/issues/317)
- 两轮复测的契约检查、错误探针及 ETag/304 均通过。§4.3–§4.5 记录了 `c98a810`
  的读热面性能和资源指标，含四轮 mismatch/transport=0 及 `pg_write_delta=0`。

## 6. 已知局限

见 `docs/317-parity-runbook.md`「已知局限」：DYNAMIC_KEYS 豁免清单初版、数组
长度与 live 数据漂移如实报告不豁免、构建口径随数字记录。

另：Rust Host（#357 收敛项）的 401 响应带 `WWW-Authenticate: Bearer` 头；
parity 不比对该头、#326 契约也不断言它，不构成双跑 diff。

对拍要求 `Content-Type` 字符串全等。#317 记录了 §4.2 中定位的提前返回行为和
对应的回归测试方案。[对拍器讨论](https://github.com/ProofMesh-org/ProofMesh/issues/317#issuecomment-7607097766)

分工：#287 的运维模板与切流操作文档（pm-host systemd、双上游灰度切换、
回滚演练条目）已由 zhaojianqing93 认领（范围 deploy/ 与 docs/）；本报告与
runbook 只承载验收判据与实测数据，操作步骤以 #287 的部署文档为准，
避免两份 SOP。
