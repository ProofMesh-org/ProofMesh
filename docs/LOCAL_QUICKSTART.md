# 本地一键跑通 ProofMesh（项目/研究台流程）

这份指南面向想在本机快速看到 ProofMesh 控制面实际跑起来的开发者：**一条命令**完成
「临时 PostgreSQL 16 schema → 迁移 → 启动独立 `pm-host`（启用 `projects` 路由）→
绑定合成研究台清单 → 建项目/工作 → 认领 → 提交交付 → 非作者复核接受 → 引用回查 → 清理」。

命令由 `pm-tools` 的原生 Rust 子命令 `local-up` 提供
（[`rust/tools/pm-tools/src/bin/local-up.rs`](../rust/tools/pm-tools/src/bin/local-up.rs) 与
[`rust/tools/pm-tools/src/local_up/`](../rust/tools/pm-tools/src/local_up/mod.rs) 模块目录），复用
`sqlx` / `reqwest`，不引入脚本解释器，随 Rust CI 的 `fmt` / `clippy` / 测试一起受保护。

不需要 `ProofMesh-Bench-725`、`ProofMesh-Bench-Lean4`、`ProofMesh-Verifier` 或 Lean 工具链。
更完整的项目/研究台 HTTP 契约、暂停/回滚语义和四仓跨仓联调见
[PROJECT_WORKBENCHES.md](PROJECT_WORKBENCHES.md)；需要外部研究台固定版本的真实回归时用
[scripts/e2e_project_workbenches.py](../scripts/e2e_project_workbenches.py)，本工具不替代它。

## 最短路径

前置：

- Rust 工具链（`cargo`；首次运行时会构建 `pm-host`，已有二进制则直接复用）
- 以下 PostgreSQL 16 来源之一：
  - Docker，且本地有运行中的 `pm-pg16` 容器（默认自动复用；容器名可用 `--container` 修改）；
  - 或 Docker 可用（自动 `docker run` 一次性 `postgres:16-alpine` 容器，退出即删；
    镜像可用 `--image` 指定，例如本地已有镜像
    `docker.m.daocloud.io/library/postgres:16`）；
  - 或自备 PostgreSQL 16 并设置 `--dsn` / `PROOFMESH_DATABASE_URL`（清理直接用 `sqlx`
    连接执行，不需要 `psql`，也不会把 DSN 放到任何命令行参数里）。

```bash
# 仓库根目录（二选一：先构建再运行，或用 cargo run）
cargo build --locked --manifest-path rust/Cargo.toml -p pm-tools --bin local-up
rust/target/debug/local-up          # Windows: rust\target\debug\local-up.exe
# 或者直接
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin local-up --
```

成功时最后会打印 `=== ProofMesh 本地一键跑通：PASS ===` 并以退出码 `0` 结束。它会自动：

1. 构建或复用构建输出目录里的 `pm-host`（`target/debug/pm-host` / `pm-host.exe`）；
2. 在已有/临时 PostgreSQL 16 上生成随机 schema `pm_localup_<32 位小写十六进制>`，以
   `CREATE SCHEMA` 原子创建（遇 `42P06` 重试）并立即登记为本进程 owned，再执行
   `pm-host --migrate` 应用全部迁移（包含项目/研究台相关的 0016、0018、0023、0024、0028、0031 等迁移；
   最高版本以仓库 `proofmesh/schema/sql/migrations/` 与 `pm-host` 实际输出为准）；
3. 以 `PROOFMESH_CAPABILITIES=health,projects`（#995 统一路由能力配置）在新启的 `pm-host` 上启动
   独立 Host（随机空闲端口；不设置旧变量 `PROOFMESH_RUST_ROUTES` / `PROOFMESH_RUST_TAKEOVER`；
   不配置任何 fallback/兼容上游——相关代理已在 #967 移除）；
4. 用静态成员令牌铸造 `Plan`（planner）、`Author`（planner）、`Ada`（prover）等身份；
5. 绑定合成清单（`local-demo@0.1.0`），走完 建项目（`visibility=private`）→ 建工作 → 认领 →
   交付 → 同请求重放 → 自审被拒 → 非作者复核 `accepted` → 引用建 `followup` → 回查；
6. 停止 Host、删除本次随机 schema（或一次性容器），不触碰其他 schema、数据或其它 `--keep` 会话。

常用变体：

```bash
# 指定已有 PostgreSQL 16（临时 schema 建在其中，结束时 DROP SCHEMA ... CASCADE）
local-up --dsn postgresql://proofmesh:proofmesh@127.0.0.1:5432/proofmesh

# 用一次性容器（默认镜像 postgres:16-alpine；镜像拉不动时可换成本地已有镜像）
local-up --docker
local-up --docker --image docker.m.daocloud.io/library/postgres:16

# 固定 Host 端口，并保留现场（Host/schema/容器）供手工 curl 调试
local-up --port 8787 --keep
# 输出中的 state_file 路径含本次随机令牌；清理时原样传回：
local-up --cleanup --state-file "<--keep 输出的 state.json 路径>"

# 机器可读输出：stdout 只有一个 JSON 对象，所有进度/错误走 stderr
local-up --json
```

环境变量：`PROOFMESH_DATABASE_URL`（等价 `--dsn`）；`CARGO_TARGET_DIR`（`pm-host`/`local-up`
的构建输出目录）。环境变量 `PROOFMESH_LOCAL_PG_CONTAINER` / `PROOFMESH_LOCAL_PG_IMAGE` 已不再使用，
请分别用 `--container` / `--image`。

### 参数

| 参数 | 作用 |
| --- | --- |
| `--host PATH` / `--no-build` | 指定 `pm-host` 二进制；`--no-build` 禁止缺失时自动 `cargo build` |
| `--dsn URL` | 外部 PostgreSQL 16 DSN（默认也读 `PROOFMESH_DATABASE_URL`）；不能与 `--docker` 同用 |
| `--docker` / `--image IMG` | 总是起一次性 PostgreSQL 容器（显式命名 `pm-localup-<16 位小写十六进制>`）；忽略环境变量 `PROOFMESH_DATABASE_URL`；与显式 `--dsn` 互斥；指定镜像（默认 `postgres:16-alpine`） |
| `--container NAME` | 复用的本地容器名（默认 `pm-pg16`） |
| `--port N` | Host 监听端口（默认 `0` 自动选空闲端口）；显式值在启动前做绑定预检，已被占用则退出 `5` |
| `--project ID` / `--bench ID` | 合成项目 / 研究台 ID（默认均为 `local-demo`，限 `[A-Za-z0-9-_:.]`，≤128） |
| `--keep` / `--cleanup` | 保留现场 / 清理之前 `--keep` 留下的资源（互斥） |
| `--state-file PATH` | 仅与 `--cleanup` 同用且必填；`--keep` 的 state 路径自动生成并输出（`--keep --state-file` 以退出 `2` 拒绝） |
| `--timeout SECS` | 单个 HTTP 请求超时（默认 10，范围 `(0, 600]`） |
| `--json` | stdout 只输出一个 JSON 对象（运行失败与参数校验失败都是 JSON：`{"ok":false,"exit_code":N,"error":"..."}`） |
| `-h`, `--help` | 用法与安全边界说明 |

**没有 `--schema` 选项**：临时 schema 一律由本工具用系统随机数生成并按格式校验，
`--schema public` 之类的参数会以退出码 `2` 被拒绝。

### 退出码

| 退出码 | 含义 |
| --- | --- |
| `0` | 成功 |
| `2` | 前置/参数错误：未知或危险参数、`--keep`+`--cleanup` 同用、`--keep` 与 `--state-file` 同用、`--cleanup` 缺 `--state-file`、`--cleanup` 状态文件中的 schema/容器名不合法、找不到 docker/PostgreSQL、临时容器未就绪等 |
| `3` | `pm-host` 缺失且构建失败（或 `--host` 指定的文件不存在） |
| `4` | `pm-host --migrate` 失败或 PostgreSQL 连接失败 |
| `5` | Host 启动失败：显式 `--port` 绑定预检失败、`pm-host` 提前退出、或 25 秒内未满足就绪探活 |
| `6` | HTTP 流程或回读断言失败（非预期状态码、字段不符、匿名/鉴权探活不符、或收到 Ctrl-C/SIGTERM 中断） |
| `7` | 清理失败或拒绝清理：残留资源/state 文件会打印，`--cleanup` 可用同一 `--state-file` 重试 |

## 逐步说明

`local-up` 的阶段行（`[pg]`、`[migrate]`、`[host]`、`[n/9]`）全部写到 **stderr**；文本摘要写
stdout，`--json` 时 stdout 只有 JSON。

### 1. 选 PostgreSQL 与安全地生成随机 schema

选择顺序：`--docker` 强制一次性容器（忽略环境变量 `PROOFMESH_DATABASE_URL`；显式 `--dsn`
与 `--docker` 同用是参数错误）；否则 `--dsn` / `PROOFMESH_DATABASE_URL`；否则探测运行中的
`--container`（默认 `pm-pg16`，DSN 固定为
`postgresql://proofmesh:proofmesh@127.0.0.1:5432/proofmesh`）；否则用 Docker 起临时容器；
都没有则退出码 `2`。

- 复用已有库/容器时不建新库，只使用随机 schema `pm_localup_<32 hex>`。本工具用原子
  `CREATE SCHEMA "..."` 创建它（遇 `42P06` duplicate_schema 立即换新随机名重试），在等待
  `CREATE SCHEMA` 之前就把该随机名登记为 owned；因此迁移失败或 Ctrl-C/SIGTERM 中断时，
  清理仍会 `DROP` 本次随机 schema（不提供 `--schema`，不会触碰已有 schema）。清理前再次
  核对名字格式（该前缀 + 32 位小写十六进制）并执行 `DROP SCHEMA IF EXISTS "..." CASCADE`。
- `pm-host --migrate` 只负责应用迁移（schema 由本工具创建；子进程设 `kill_on_drop(true)`，
  中断时不会留下孤儿进程）。
- 一次性容器模式：先随机生成名字 `pm-localup-<16 位小写十六进制>` 并立即登记为本次 owned，
  再执行 `docker run --rm -d --name <name> -p 127.0.0.1::5432 -e POSTGRES_HOST_AUTH_METHOD=trust
  -e POSTGRES_USER=proofmesh -e POSTGRES_DB=proofmesh <image>`；等待容器内 `pg_isready`
  **并且**用 `sqlx` 真正连上宿主发布端口。清理时只接受严格匹配
  `pm-localup-<16..32 位小写十六进制>` 的容器名（`docker rm -f <name>`），state 里写别的
  名字（如 `pm-pg16`）会被拒绝。

### 2. 构建 / 复用 `pm-host`

默认在构建输出目录（`target/debug`，受 `CARGO_TARGET_DIR` 影响）找
`pm-host(.exe)`。缺失时执行：

```bash
cargo build --locked --manifest-path rust/Cargo.toml -p pm-host --bin pm-host
```

已有二进制时只检查文件存在。自动 `cargo build` 的 stdout 重定向到 null（进度/错误仅在
stderr），不会污染 `--json` 的 stdout；其子进程同样设 `kill_on_drop(true)`。

### 3. 迁移

```bash
PROOFMESH_DATABASE_URL="postgresql://<user>:<pass>@<host>:<port>/<db>" \
PROOFMESH_RUST_PG_SCHEMA="pm_localup_<32hex>" \
rust/target/debug/pm-host --migrate
```

成功输出一行摘要，形如：
`schema migrations: applied versions <已应用版本列表>; highest version <最高版本>`
（具体编号随主线迁移目录变化；本文不写死版本号）。

### 4. 启动 Host（启用 `projects` 路由，无 fallback）

`local-up` 为 Host 构造的环境（子进程 `env_clear()` 后只保留 `PATH`/`SYSTEMROOT` 等系统变量）：

| 环境变量 | 值 |
| --- | --- |
| `PROOFMESH_DATABASE_URL` | 上一步的 DSN |
| `PROOFMESH_RUST_PG_SCHEMA` | 本次随机 schema |
| `PROOFMESH_RUST_BIND` | `127.0.0.1:<port>` |
| `PROOFMESH_CAPABILITIES` | `health,projects`（`health` 属 core-read；`projects` 是 OptionalBusiness，必须显式 opt-in，见 [HOST_CONFIG_REFERENCE.md](HOST_CONFIG_REFERENCE.md)） |
| `PROOFMESH_RUST_PLANNER_CAN_CREATE_TASKS` | `true` |
| `PROOFMESH_RUST_BACKGROUND_TASKS` | `0` |
| `PROOFMESH_RUST_BACKEND` | `mock` |
| `PROOFMESH_RUST_HOST_TOKEN` | `Host-<secret>` |
| `PROOFMESH_RUST_MEMBER_TOKENS` | `Plan`/`Author`（planner）、`Ada`（prover）、`Worker`（trusted_verifier）、`Admin`（admin）各自的令牌 |
| `RUST_LOG` | `warn` |

不设置 `PROOFMESH_RUST_ROUTES` / `PROOFMESH_RUST_TAKEOVER`（#995 起两者仅做兼容解析并输出迁移告警，若同时设置会被 `PROOFMESH_CAPABILITIES` 覆盖）；不配置任何 fallback/兼容上游，也不存在回退陷阱；所有路由都由该 Host 原生处理。
Host 的 stdout/stderr 写入本次私有临时目录的 `host.log`；默认运行结束时删除该目录，失败时把
日志尾部附在错误里；`--keep` 时保留日志并给出路径。Windows 上启动常驻 Host 前会清除本进程
标准句柄的继承标志，避免自动化管道被 Host 继承而让调用方一直等 EOF。

探活契约（真实受保护路由）：

- `GET /api/health` 匿名必须返回 **401**（`pm-router` 对匿名健康检查始终 401，因为它携带成员角色），
  且响应体含 `bearer token required`；
- `GET /api/health` 带 `Plan` 成员令牌必须返回 **200**。

Host 就绪判定使用同一契约：先 TCP 可连，再确认匿名 `/api/health` 为上述 401，之后才携带本次
随机 `Plan` 令牌请求 `/api/health` 并确认 200；同时要求 `child.try_wait()` 仍显示子进程在运行
才算就绪。令牌不会发给不是以 ProofMesh 401 契约应答的本地服务。显式 `--port` 在启动前先做
绑定预检（被占用直接退出 5）。以上两项也会作为断言写入摘要
（`checks.anonymous_health_401` / `checks.plan_health_200`）。

### 5. 身份：静态成员令牌（不走邀请码）

本地模式直接用 `PROOFMESH_RUST_MEMBER_TOKENS` 铸造具名身份，格式
`成员ID:令牌:角色;...`，调用时带 `Authorization: Bearer <令牌>`：

- `Plan`：planner，项目 `local-demo` 的 owner，负责建项/绑定/建工作/复核/引用；
- `Author`：planner，被加进项目成员，负责认领 `probe` 并提交交付，同时是被复核的作者；
- `Ada`：prover，被加进项目成员，负责只读回查。

负向断言：拿 `Host` 凭据（没有具名成员 ID）调项目接口应得
`403 {"error":"named_member_required"}`；`Author` 复核自己交付应得
`403 {"error":"self_review_forbidden"}`。

### 6. 合成清单（不依赖外部研究台仓库）

```json
{
  "schema_version": 1,
  "bench_id": "local-demo",
  "display_name": "Local synthetic workbench",
  "version": "0.1.0",
  "work_kinds": {
    "sample_task": {"label": "sample_task"},
    "followup_task": {"label": "followup_task"}
  },
  "delivery_kinds": {
    "sample_report": {"auto_accept_on_verify_pass": false}
  }
}
```

绑定请求：`PUT /api/v4/projects/local-demo/benches/local-demo`，
body `{"expected_revision":0,"enabled":true,"manifest": <上面的清单>}`，返回 `revision=1`。
`local-up` 启动前还会用 `pm_domain::projects::BenchManifest::validate_for` 校验内置清单。

### 7. 端到端流程与断言

路径均相对 `/api/v4/projects`，写入带 `Content-Type: application/json`：

| 步骤 | 身份 | 请求 | 断言要点 |
| --- | --- | --- | --- |
| 项目 | `Plan` | `POST ""` `{project_id,title,members:["Author","Ada"],visibility:"private"}` | `owner_id == "Plan"`、`visibility == "private"`（项目可带 `visibility`，缺省 `private`） |
| 绑定 | `Plan` | `PUT /local-demo/benches/local-demo` | `revision == 1`、`manifest_version == 0.1.0` |
| 建工作 | `Plan` | `POST /local-demo/work`，`work_id=probe`、`kind=sample_task`、`spec={"rows":[1,1,2]}` | 返回项目/工作/清单版本 |
| 认领 | `Author` | `POST /local-demo/work/probe/claim` `{work_version:1, expected_epoch:0}` | `holder_id == "Author"`、`lease_epoch == 1` |
| 交付 | `Author` | `POST /local-demo/work/probe/deliveries` | `author_id == "Author"`、`version == 1`、`content_sha256` 为正文 SHA-256 |
| 重放 | `Author` | 同一交付请求重发 | 回执逐字段相等（幂等） |
| 自审拦截 | `Author` | `POST /local-demo/deliveries/<id>/review` `accepted` | `403 self_review_forbidden` |
| 复核前读 | `Ada` | `GET /local-demo/deliveries/<id>` | `review_status == "pending"`、正文一致 |
| 复核 | `Plan` | 同上 review `{version, decision:"accepted", note}` | `review_status == "accepted"`、`reviewer_id == "Plan"` |
| 引用 | `Plan` | `POST /local-demo/work`，`work_id=followup`、`kind=followup_task`、`source:{delivery_id,version}` | 创建成功 |
| 回查 | `Ada` | `GET /local-demo/work/followup`、`GET /local-demo/deliveries/<id>`、`GET /local-demo/work/probe`、`GET /local-demo/work?claimable=true` | followup `OPEN`/`unverified`、`source` 完整、源交付正文与复核说明一致、probe `ACCEPTED` 且事件链为 `work.created → work.claimed → delivery.submitted → delivery.accepted`、可认领列表只有 `followup` 且带 `source_delivery_id`/`source_version` |

交付的合成内容为：

```text
Local quickstart sample report.
Rows: [1, 1, 2]; distinct values: 2.
```

`config_sha256 = sha256("local-quickstart-config v1\n")`，
`input_fingerprint = "sha256:<config_sha256>"`，`evidence_level = "observation"`。
整个流程只产生人工接受（`accepted`）与引用，**`verification_status` 始终保持 `unverified`**，
Host 不调度任何验证器。

### 8. 清理、`--keep` 与 `--cleanup`

- 默认（不带 `--keep`）：无论成功、失败或收到 Ctrl-C/SIGTERM，都会结束自己 spawn 的 Host
  子进程（`kill_on_drop(true)` 兜底）、删除本次 owned schema 或一次性容器，并删除本次日志目录。
- `--keep`（仅成功时保留）：保留 Host 进程、schema（以及一次性容器）。本次运行在系统临时目录下
  原子创建私有目录 `proofmesh-local-up-<随机数>`（Unix 用 `DirBuilderExt::mode(0o700)` 创建；
  Windows 用当前用户 `%TEMP%` 并尽力用 `icacls` 只保留当前用户 ACE），把 `pid`、端口、
  `base_url`、`schema`、`tokens`、`start_token`（进程启动身份）、清理方式写入 `state.json`
  （Unix `0600`，Windows 同样收紧 ACL）。若读不到 Host 的进程启动身份，`--keep` 直接报错
  （退出 5）并清理，不会写入 `null`。输出摘要里的 `state_file` 就是它；`--state-file` 只用于
  `--cleanup`，与 `--keep` 同用会被拒绝。该文件含本次随机本地令牌与 DSN，只用于本机调试，不要提交或分享。
- `--cleanup --state-file <state.json>`：
  1. 只接受普通文件（拒绝符号链接），并校验 `schema_owned == true` 且 schema 名符合
     `pm_localup_<32 hex>`；若清理方式是一次性容器（`kind=docker`），还要求容器名严格匹配
     `pm-localup-<16..32 位小写十六进制>`。任一不符即退出 `2` 拒绝清理（不会删除 `pm-pg16`
     等其它容器，也不会向 `docker` 传递 `-` 开头的参数）；
  2. 先匿名请求 `GET /api/health` 确认其具有 ProofMesh 的 `401 + bearer token required`
     契约（此步不发送任何令牌），再用 state 中的 `Plan` 随机令牌向
     `http://127.0.0.1:<port>/api/v4/projects?limit=1` 探活以确认端口上仍是**本次** Host 实例；
     同时重新读取 PID 的启动身份（Linux `/proc/<pid>/stat` 的 starttime、Windows 进程创建
     FILETIME、其他 Unix `ps -o lstart=`）与 state 中的 `start_token` 比对；
  3. 仅在“令牌探活 200 **且** 启动身份一致”时结束进程（Unix `kill -TERM` 等待后再核对
     `start_token`，仍一致才 `kill -KILL`；Windows `taskkill /T /F`）；若端口有响应但身份不匹配、
     或端口仍开放却既不能用令牌确认归属也不能确认进程身份，则退出 `7` 并保留 state/schema，
     **绝不单凭 PID 杀进程**；进程身份一致但端口已无响应时，同样只在身份核对通过后结束；
     Linux 上 `/proc/<pid>/stat` 状态为 `Z`（僵尸）视为已退出；
  4. 用 `sqlx` 直连（`kind=dsn`）执行 `DROP SCHEMA IF EXISTS "<本次 schema>" CASCADE`；
     一次性容器则校验名字后用 `docker rm -f <pm-localup-...>` 删除；
  5. 成功后删除 state 文件（保留日志目录与 `host.log` 以便查看）。
- 默认运行不读写任何其他 `--keep` 会话的 state 文件；`--cleanup` 只处理 `--state-file` 指向的
  那个会话。

`--keep` 后手工调用示例（打印本次 Host 的 `base_url` 与 `Plan` 令牌）：

```bash
python3 -X utf8 -c "import json,sys;d=json.load(open(sys.argv[1],encoding='utf-8'));print(d['host']['base_url']);print(d['host']['port']);print(d['tokens']['Plan'])" "<state.json>"
# 把上面打印的地址 / Plan 令牌填进来
curl -s -H "Authorization: Bearer <Plan-token>" "<base_url>" | python3 -X utf8 -m json.tool
```

## 常见错误与清理

| 现象 / 退出码 | 原因与处理 |
| --- | --- |
| 退出码 `2`：`找不到可用的 PostgreSQL` | 没有 `--dsn`/`PROOFMESH_DATABASE_URL`、没有运行中的 `pm-pg16`、也没装 docker。启动容器（`docker start pm-pg16`）、设置 DSN 或安装 docker。 |
| 退出码 `2`：`docker run 失败` / 容器 90 秒未就绪 | 镜像拉取失败或 Docker 未运行。用 `--image` 指定本地已有镜像（例如 `docker.m.daocloud.io/library/postgres:16`），或先手动起 `pm-pg16`。 |
| 退出码 `2`：`未知参数：--schema` | 本工具不提供 schema 覆盖；危险参数一律拒绝。 |
| 退出码 `3`：`pm-host 不存在...` / `cargo build 失败` | 检查 Rust 工具链与依赖缓存；或先手工 `cargo build --locked --manifest-path rust/Cargo.toml -p pm-host --bin pm-host`，再用 `--host` 指向产物。 |
| 退出码 `4`：`pm-host --migrate 失败` / `连接 PostgreSQL 失败` | DSN 主机/端口/用户/库不对，或容器刚发布端口还不接受会话（临时容器模式会重试 30 秒）。确认 `docker ps`、`docker port <容器> 5432/tcp` 可达；Windows Docker Desktop 首次映射端口需要几秒，仍失败时重跑一次并检查容器日志。 |
| 退出码 `5`：`pm-host 提前退出`（日志含 `schema_migrations is missing required versions ...`） | 当前 schema 没迁移完整或连错库。不要复用已有 schema 名；删除后重跑，让工具用新的随机 schema。 |
| 退出码 `6`：`403 named_member_required` / `planner_creation_disabled` | 用了 `Host-*` 凭据而不是具名成员令牌，或 `PROOFMESH_RUST_PLANNER_CAN_CREATE_TASKS` 没开；工具自己会设置，手工复刻时别漏。 |
| 退出码 `6`：`404 project_route_not_found` | `PROOFMESH_CAPABILITIES` 里没带 `projects`，或 Host 不是本次启动的。 |
| 退出码 `6`：`409 stale_work_or_lease` / `work_not_claimable` | 认领用了过期的 `work_version`/`expected_epoch`。先 `GET /api/v4/projects/<p>/work/<w>` 读回再认领。 |
| 退出码 `6`：`409 delivery_version_changed` / `delivery_already_reviewed` | 复核用的版本不是最新交付版本，或交付已被复核；先读交付详情。 |
| 退出码 `6`：`收到终止信号（Ctrl-C/SIGTERM）` | 正常中断：工具已清理自己创建的 Host/schema/容器。`--keep` 仅在成功时保留，中断不会留下保留会话。 |
| 退出码 `7`：`拒绝清理` / 端口有响应但无法确认归属 | state 被改动、PID 被复用或无法取得进程启动身份（例如 PowerShell 不可用）。工具不会冒险杀进程；确认端口/PID 后可手工结束，再用合法 state 重试 `--cleanup`。 |
| 退出码 `7`：`清理失败` | 残留的 schema/容器已打印，修复后重试 `local-up --cleanup --state-file <原路径>`；或手工执行下面的兜底。 |

手工兜底清理（schema 名和容器名以工具/状态文件输出为准）：

```bash
# 复用容器/外部 PG：删掉本次 schema（名字必须是 pm_localup_<32hex>）
docker exec -e PGPASSWORD=proofmesh pm-pg16 psql -h 127.0.0.1 -U proofmesh -d proofmesh \
  -c 'DROP SCHEMA IF EXISTS "pm_localup_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" CASCADE;'
# 一次性容器：按容器名强制删除
docker rm -f <container-id>
```

状态目录在 `<系统临时目录>/proofmesh-local-up-<随机数>/`（Unix 0700、Windows 用户 `%TEMP%` +
`icacls` 收紧），其中 `host.log` 可留作排查；`state.json` 在成功 `--cleanup` 后会被删除，
未经清理的残留 state 文件不会影响新的运行（每次使用新的随机目录）。

## 如何改成自定义实验

1. **只换清单**：改 `rust/tools/pm-tools/src/local_up/flow.rs` 里 `demo_manifest()` 的 `bench_id`、
   `version`、`work_kinds`、`delivery_kinds`（内置清单每次运行前都会经过
   `BenchManifest::validate_for`）。也可以先单独校验自己的 `bench.json`（离线、不需要 PG）：

   ```bash
   cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-bench-manifest -- path/to/bench.json
   cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-bench-manifest -- --bench-id parity-725 path/to/bench.json
   ```

   清单约束（以 `pm_domain::projects::BenchManifest::validate_for` 为准）：`schema_version=1`；
   `bench_id` 与 PUT 路径一致；`version`、种类名只能由字母/数字/`-_:.` 组成且非零版本；
   `display_name` 为 1–128 个非控制字符；`work_kinds`（允许字段 `label`）与 `delivery_kinds`
   （允许字段 `auto_verify_capability`、`capabilities`、`auto_accept_on_verify_pass`，后者只能省略
   或 `false`）各 1–64 项。已有 `bench_id`/`version` 绑定后同版内容不可变，改内容须升
   `version` 并带当前 `revision`。示例可参考
   [`bench-725.json`](../rust/crates/pm-host/tests/fixtures/bench-725.json) 与
   [`bench-lean4.json`](../rust/crates/pm-host/tests/fixtures/bench-lean4.json)。
2. **换工作数据或交付正文**：在 [flow/project.rs](../rust/tools/pm-tools/src/local_up/flow/project.rs)
   里改 `probe` 工作的 `spec`，在 [flow/delivery.rs](../rust/tools/pm-tools/src/local_up/flow/delivery.rs)
   里改 `content`、`config_sha256`、`evidence_level`（如 `observation`/`numerical`）。交付的
   `input_fingerprint` 按 `sha256:<config_sha256>` 构造；`content_sha256` 由 Host 按正文 UTF-8
   字节计算。
3. **加步骤/验证别的契约**：`run_demo()` 依次调用项目创建与认领、交付与复核、
   [引用与回查](../rust/tools/pm-tools/src/local_up/flow/followup.rs) 三个步骤。可在对应函数里按 API 继续加
   `call(client, base, tokens, actor, method, path, Some(&body), 200)`；`actor` 只能是
   `Plan`/`Author`/`Ada`/`Worker`/`Admin`/`Host`。错误码与字段语义以
   [PROJECT_WORKBENCHES.md](PROJECT_WORKBENCHES.md) 的 HTTP 契约表格为准（含公开项目只读、
   `visibility`、列表游标 `after` 等）。
4. **接真实研究台与固定版本联调**：`local-up` 只是本地轻量冒烟；真实四仓固定 pin 回归
   （725 运行、Lean4 草案、独立 Verifier、并发重放与篡改负向检查）仍用
   [scripts/e2e_project_workbenches.py](../scripts/e2e_project_workbenches.py)，先读
   [PROJECT_WORKBENCHES.md](PROJECT_WORKBENCHES.md) 的「四仓跨仓联调回归」一节。
5. **测试保护**：`rust/tools/pm-tools/src/local_up/tests.rs` 内的单元测试覆盖参数解析（含拒绝
   `--schema public`、`--keep --state-file`、互斥参数、非法 ID）、owned schema 名/一次性容器名
   （严格前缀与十六进制长度）/state 校验、DSN 用户信息与 query `password=` 脱敏、pid/port
   越界、清单校验、进程启动身份、Unix 状态目录/文件权限；`rust/tools/pm-tools/tests/local_up.rs`
   覆盖 `--json` 参数错误也是纯 JSON、占用端口快速失败、篡改容器名/`start_token` 的拒绝，以及
   可选 PostgreSQL 往返测试（设置 `PROOFMESH_DATABASE_URL` 且同目录有 `pm-host` 时运行，
   `PROOFMESH_REQUIRE_PG_TEST=1` 时缺前置直接失败）：

   ```bash
   cargo build --locked --manifest-path rust/Cargo.toml -p pm-host --bin pm-host
   cargo build --locked --manifest-path rust/Cargo.toml -p pm-tools --bin local-up
   PROOFMESH_DATABASE_URL="postgresql://proofmesh:proofmesh@127.0.0.1:5432/proofmesh" \
     cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test local_up -- --nocapture --test-threads=1
   ```
6. **不在本工具范围内**：真实 Lean/Verifier 调度、v3 任务/派发/评分、Web 前端、账号登录与邀请流、
   多实例/分布式部署——这些属于部署与产品层，超出本轻量冒烟工具的范围
   （见 [OPERATIONS_AND_DEPLOYMENT.md](OPERATIONS_AND_DEPLOYMENT.md) 与
   [PROJECT_WORKBENCHES.md](PROJECT_WORKBENCHES.md)）。
