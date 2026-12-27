# Lab Runner Contract v1 架构与协议规范

本文档承接 [#877](https://github.com/ProofMesh-org/ProofMesh/issues/877)（验收标准第 2 项）、[#885](https://github.com/ProofMesh-org/ProofMesh/issues/885) 与 [#954](https://github.com/ProofMesh-org/ProofMesh/issues/954)，定义 ProofMesh v4 可插拔研究台（实验探针、反例搜索、符号计算、通用 Lean 4 验证等）的容器 / CLI 执行边界。

规范化 Schema、黄金夹具与最小参考实现位于 [contracts/runner-v1/](../contracts/runner-v1/README.md)。

[执行器超时上限表](../contracts/runner-v1/timeout-limits.json) 按精确的 `runner_kind` 记录比通用范围更窄的上限，单位为秒。主服务在编译时嵌入该表，创建自动验证工作、提交交付和组装任务时使用相同的限制。未列出的执行器仍按通用范围处理。更新条目时应与对应适配器的预检及本地程序保持一致，并在重新构建前验证上下界。

## 1. 设计目标与职责边界

按照 [#885](https://github.com/ProofMesh-org/ProofMesh/issues/885) 的分仓边界，ProofMesh 体系将「协作控制面」「执行调度/验证回执」「具体学科计算」严格拆分为四类独立组件：

| 组件 / 仓库 | 持有状态与职责 | 明确禁止事项 |
| --- | --- | --- |
| **ProofMesh 主控面**（`/api/v4/projects`） | 项目、成员权限、研究台绑定清单、工单（`work`）、用户租约、交付（`deliveries`）与人工复核 | 不内置课题实验逻辑，不直接执行不可信脚本，不因 Runner 通过而自动设置 `accepted` |
| **ProofMesh-Verifier** | 执行队列、不透明执行租约（`lease-<16 hex>` + 单调 `epoch`）、`TrustPolicy`、重试状态机与回执签发 | 不直连或回写 PM 工单/交付/复核表；默认离线永不签发 `passed` |
| **研究台**（如 `ProofMesh-Bench-725`、`ProofMesh-Bench-Lean4` 及任意新研究台） | 领域清单（`bench.json`）、领域规则、通过 Lab Runner Contract v1 封装可执行容器/CLI | 不持有 PM 数据库凭据，不修改 PM 核心表结构或 Host 处理器 |
| **Lab Runner Contract v1**（本规范） | 标准化的 `job.json` 输入、`result.json` 输出、规范化摘要、退出码与资源/隔离约束 | 不承担队列持久化、认证授权或 PM 业务状态迁移 |

> **关键安全原则**：Runner 返回 `verdict = "passed"` 仅表示「该次受控执行按 Runner 自身谓词完成」，**绝不等价于** ProofMesh 控制面中的 `verification_status = "verified"`，也绝不触发 `auto_accept_on_verify_pass`（后者在 `/api/v4/projects` 清单契约中固定禁止为 `true`）。证据等级（如 `numerical` / `observation`）与人工复核结论仍由研究台交付与项目规划者分别记录。

## 2. CLI 与容器调用契约

任何实现 Lab Runner Contract v1 的容器镜像或本地 CLI 必须支持以下调用形态（容器内推荐以该命令作为 `ENTRYPOINT`）：

```sh
<runner-bin> --job <job.json> --out <result.json> [--artifacts-dir <dir>]
```

可选校验子命令（参考实现 [reference_runner.py](../contracts/runner-v1/reference_runner.py) 已提供）：

```sh
<runner-bin> --validate-job <job.json>
<runner-bin> --validate-result <result.json> [--skip-digest]
```

### 运行时约束

1. **原子落盘**：Runner 必须先写入同目录临时文件、`fsync` 后原子替换 `<result.json>`，避免调度器读到半截 JSON。所有 JSON 输出统一使用 UTF-8 编码与 LF（`\n`）换行。
2. **错误也须结构化**：即使输入 JSON 非法、触发超时或超出资源上限，Runner 也必须在退出前尽力写出符合 `result.schema.json` 的 `verdict = "infra_fault"` 结果文件，并返回约定退出码。
3. **产物路径隔离**：若传入 `--artifacts-dir`，所有写入文件都必须落在解析后的 `--artifacts-dir` 目录内，并在 `result.json` 的 `artifacts[]` 中按 `name` 升序记录相对路径、SHA-256、字节数与 `media_type`。禁止符号链接越界、绝对路径、`..` 与反斜杠。
4. **最小权限与零凭据**：调用方必须隔离环境（不传入 `DATABASE_URL`、`PROOFMESH_DATABASE_URL`、`PGHOST` 等数据库或 Host 管理凭据），并按 `resource_limits` 施加容器 cgroups 与网络隔离（默认 `--network=none`）。

## 3. 输入契约（`job.schema.json`）

完整 JSON Schema（Draft 2020-12，`additionalProperties: false`）见 [job.schema.json](../contracts/runner-v1/job.schema.json)。

### 必填字段

| 字段 | 类型与约束 | 语义 |
| --- | --- | --- |
| `schema_version` | 常量整数 `1` | 契约主版本号 |
| `job_id` | 标识符 `^[A-Za-z0-9][A-Za-z0-9_.:-]{0,127}$` | 本次执行作业唯一标识（与 `ProofMesh-Verifier` 标识符规则对齐） |
| `runner_kind` | `^[a-z0-9][a-z0-9_-]{1,63}$` | 执行器类型；参考实现内置 `lean4` 与 `lab_probe`，新研究台可自由扩展小写类型名而无需修改核心 Schema |
| `params` | JSON `object` | 执行器专属参数，完整纳入 `config_sha256` |
| `timeout_secs` | 整数 `1..=86400` | 墙钟执行超时秒数。`runner_kind="parity_725"` 的 Lab 仅支持 `1..=600` 秒，超出范围时 Engine 预检拒绝该参数，适配器在启动 Lab 前返回 `invalid_input`。 |
| `resource_limits` | 严格对象（`additionalProperties: false`） | 见下表 |

`resource_limits` 字段：

| 字段 | 必填 | 约束 | 默认值 / 语义 |
| --- | --- | --- | --- |
| `max_memory_mb` | 是 | 整数 `16..=1048576` | 内存硬上限（MiB） |
| `max_cpus` | 是 | 数值 `(0, 1024]`（允许小数如 `0.5`） | CPU 逻辑核数配额 |
| `max_output_bytes` | 是 | 整数 `1024..=1073741824` | 产物总字节数 + `result.json` 字节数上限 |
| `network` | 否 | `"none"` \| `"restricted"` | 缺省按 `"none"`（无外网出口）执行 |

### 可选溯源与绑定字段

为直接衔接 `/api/v4/projects`（见 [PROJECT_WORKBENCHES.md](PROJECT_WORKBENCHES.md)）与 `ProofMesh-Verifier`（`Request` / `Receipt`），`job.json` 支持以下可选绑定字段（全部受严格标识符或整数约束）：

- `project_id`、`work_id`、`work_version`（`>= 1`）
- `bench_id`、`manifest_version`、`request_id`
- `capability`（如 `lean4:l1`、`lean4:l1-glue`、`lab725:holdout-check`）、`environment_id`
- `source_delivery_id` 与 `source_version`（`>= 1`，`dependentRequired` 强制成对出现）
- `input_content_sha256`（上游交付内容或源文件的 64 位小写十六进制 SHA-256）

## 4. 输出契约（`result.schema.json`）

完整 JSON Schema（Draft 2020-12，`additionalProperties: false`）见 [result.schema.json](../contracts/runner-v1/result.schema.json)。

### 必填字段

- `schema_version`（常量 `1`）、`job_id`、`runner_kind`
- `ok`（布尔值）
- `verdict`：`passed` \| `failed` \| `not_run` \| `infra_fault`
- `failure_class`：`null` \| `proof_rejected` \| `resource_limit` \| `timeout` \| `environment` \| `invalid_input`
- `trusted_execution`（布尔值）：仅真实受控执行端可置 `true`；离线干跑或未执行必须为 `false`
- `config_sha256`、`result_sha256`（64 位小写十六进制 SHA-256）
- `metrics`：对象，必含整数 `duration_ms >= 0`，其余键仅允许有限数值
- `artifacts`：数组（上限 128 项），每项严格包含 `name`、`sha256`、`bytes`、`media_type`
- `diagnostics`：字符串（上限 16,384 字符，与 `ProofMesh-Verifier` 的 `MAX_PREVIEW_BYTES` 对齐）

可选字段：`summary`（确定性结构化摘要对象）以及与 `job.json` 同名的溯源回显字段（`project_id`、`work_id`、`work_version`、`bench_id`、`manifest_version`、`request_id`、`capability`、`environment_id`、`source_delivery_id`、`source_version`）。

### 判定不变量、退出码与 `ProofMesh-Verifier` 队列映射

| Runner `verdict` | `ok` | `failure_class` | `trusted_execution` | CLI 退出码 | `ProofMesh-Verifier` `Receipt.outcome` / 重试行为 |
| --- | --- | --- | --- | --- | --- |
| `passed` | `true` | `null` | `true` | `0` | `passed`（需命中 `TrustPolicy`），入终态 `completed` |
| `not_run` | `false` | `null` | `false` | `0` | `not_run`，入终态 `completed`（离线禁止升级为 `passed`） |
| `failed` | `false` | `proof_rejected` | `true` | `1` | `failed` / `proof_rejected`，入终态 `completed`（**不换 Worker 重试**） |
| `infra_fault` | `false` | `invalid_input` | `false` \| `true` | `2` | 请求/参数非法，**不应盲目重试**，须人工或上游修复输入 |
| `infra_fault` | `false` | `resource_limit` | `false` \| `true` | `3` | `infra_fault` / `resource_limit`（按策略重排或调整配额） |
| `infra_fault` | `false` | `environment` | `false` \| `true` | `3` | `infra_fault` / `environment`（可换健康节点重排至 `max_attempts`） |
| `infra_fault` | `false` | `timeout` | `false` \| `true` | `124` | `infra_fault` / `timeout`（可重排至 `max_attempts`） |

## 5. 规范化哈希算法

为保证 Python、Rust、Go、Node.js 实现得到逐字节一致的摘要，采用如下规范化 JSON 编码：

- 编码为 UTF-8，键按 Unicode 码点升序排列，冒号与逗号后无空白（等价于 Python `json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False, allow_nan=False)` 与 Rust `BTreeMap` + `serde_json::to_vec`）。
- 禁止 `NaN` / `Infinity` 与重复 JSON 键；整数不得被序列化为 `.0` 浮点。

1. **`config_sha256`**：
   - 正常作业：对 `{"params": job.params, "runner_kind": job.runner_kind, "schema_version": job.schema_version}` 求 SHA-256。
   - 排除 `job_id`、`request_id`、`timeout_secs` 等调度字段，使得同一实验配置在不同重试与不同 `job_id` 下具有稳定的 `config_sha256`，可直接填入 `/api/v4/projects/{p}/work/{w}/deliveries` 的 `config_sha256` 字段。
   - 输入无法解析或 Schema 校验失败时，对原始输入文件字节求 SHA-256。
2. **`result_sha256`**：
   - 取 `result` 对象，移除顶层 `result_sha256`，在 `metrics` 副本中移除 `duration_ms`，并将 `artifacts` 按 `name` 升序排列后求 SHA-256。
   - 因为 `duration_ms` 被排除，同一作业在 Linux / Windows 上重复执行得到的 `result_sha256` 完全一致。

## 6. 与既有研究台及验证器的衔接

- **`ProofMesh-Bench-725`（`parity-725`）**：725 的离线探针与留出复核（`lab725:holdout-check`）可封装为 `runner_kind: "parity_725"`（或参考 `lab_probe`），将规范化实验参数放入 `params`，完整实验报告写入 `--artifacts-dir` 并在 `result.json` 输出 `config_sha256` / `result_sha256` 与 `summary`。研究台适配器再将该结果打包为 `probe_report` 交付提交至 `/api/v4/projects/{p}/work/{w}/deliveries`（`evidence_level: "numerical"`，`verification_status: "unverified"`）。
- **`ProofMesh-Bench-Lean4`（`lean4-proof`）**：Lean 4 验证器封装为 `runner_kind: "lean4"`，在 `params` 中传递 `entrypoint`、`toolchain`、`capability`（`lean4:l1` / `lean4:l1-glue` / `lean4:axioms` / `lean4:module-build` / `lean4:l2` / `lean4:certificate`）、`check_axioms` 与 `forbid_sorry`。
  - 真实受控容器内（命中 `ProofMesh-Verifier` `TrustPolicy`）运行固定版本 Lean 4 编译器后，可签发 `trusted_execution = true` 的 `passed` 或 `failed / proof_rejected`。
  - 离线参考实现 [reference_runner.py](../contracts/runner-v1/reference_runner.py) 仅做契约与静态输入检查，**永远输出 `verdict = "not_run"`、`trusted_execution = false`**。
- **未来任意第三研究台**：只需声明新的小写 `runner_kind`（满足 `^[a-z0-9][a-z0-9_-]{1,63}$`）并在独立镜像中实现 `--job` / `--out` / `--artifacts-dir` 契约，即可接入统一执行队列，无需改动 ProofMesh 主仓或 `runner-v1` Schema。

## 7. 版本演化与兼容性

- `contracts/runner-v1/` 冻结 `schema_version = 1` 的语义与必填字段集合。
- 任何新增必填字段、收紧既有枚举或更改规范化哈希算法的操作，必须发布 `contracts/runner-v2/`（`schema_version = 2`），禁止就地破坏 `v1` 消费者与黄金夹具。
- 各 `runner_kind` 内部 `params` 与 `summary` 的演进应通过其自身 `mode` 或显式版本字段管理，并保持 `config_sha256` / `result_sha256` 的确定性。
