# Lab Runner Contract v1

承接 [#877](https://github.com/ProofMesh-org/ProofMesh/issues/877) 验收标准第 2 项与 [#954](https://github.com/ProofMesh-org/ProofMesh/issues/954)，定义 ProofMesh v4 可插拔研究台与 Lean 4 验证的标准化容器 / CLI 执行契约。本文仅作目录与快速复现指引，**完整协议规范与跨仓边界以主源 [docs/LAB_RUNNER_CONTRACT.md](../../docs/LAB_RUNNER_CONTRACT.md) 为准**。

## 文件清单

| 文件 | 作用 |
| --- | --- |
| [job.schema.json](job.schema.json) | JSON Schema Draft 2020-12 输入契约（`additionalProperties: false`） |
| [result.schema.json](result.schema.json) | JSON Schema Draft 2020-12 输出契约（含 `verdict` / `failure_class` / `trusted_execution` 强不变量） |
| [reference_runner.py](reference_runner.py) | 零外部依赖（Python 3.11+ 标准库）最小参考 CLI 与契约校验器 |
| [examples/probe-job.json](examples/probe-job.json) / [examples/probe-result.json](examples/probe-result.json) | 确定性 `lab_probe` 黄金夹具 |
| [examples/lean4-job.json](examples/lean4-job.json) / [examples/lean4-result.json](examples/lean4-result.json) | 离线 `lean4` 契约干跑黄金夹具（`verdict="not_run"`，`trusted_execution=false`） |

## 判定、失败分类与退出码

| `verdict` | `ok` | `failure_class` | `trusted_execution` | 退出码 | 说明 |
| --- | --- | --- | --- | --- | --- |
| `passed` | `true` | `null` | `true` | `0` | 受信任执行完成；**仅代表 Runner 执行通过，不代表 PM `verification_status="verified"`，也不得自动接受交付** |
| `not_run` | `false` | `null` | `false` | `0` | 离线干跑 / 输入校验通过但未执行真实验证器（如无 Lean 4 编译器） |
| `failed` | `false` | `proof_rejected` | `true` | `1` | 受信任执行判定证明失败或实验谓词出现反例（不可靠重试解决） |
| `infra_fault` | `false` | `invalid_input` | `false` / `true` | `2` | 非法 JSON、Schema 违规或 Runner 参数非法 |
| `infra_fault` | `false` | `resource_limit` / `environment` | `false` / `true` | `3` | 超出 `resource_limits` 或当前镜像不支持该 `runner_kind` / 环境异常 |
| `infra_fault` | `false` | `timeout` | `false` / `true` | `124` | 超出 `timeout_secs`（沿用 POSIX `timeout(1)` 退出码） |

## 规范化哈希

所有摘要均为 64 位小写十六进制 SHA-256，序列化使用紧凑 UTF-8 JSON（`sort_keys=True, separators=(",", ":"), ensure_ascii=False, allow_nan=False`）：

- `config_sha256`：对 `{"params": job.params, "runner_kind": job.runner_kind, "schema_version": job.schema_version}` 求摘要；若输入 JSON 无法解析或未通过输入校验，则退化为原始输入字节的 SHA-256。
- `result_sha256`：对去除 `result_sha256` 与 `metrics.duration_ms` 后的核心结果对象（`artifacts` 按 `name` 升序）求摘要，保证跨平台重复执行摘要完全一致。

## 安全不变量

1. **禁止离线伪造通过**：离线 `lean4` 模式永远输出 `verdict="not_run"`、`ok=false`、`trusted_execution=false`。任何 `verdict="passed"` 且 `trusted_execution=false` 的结果均会被 `result.schema.json` 与 `--validate-result` 拒绝。
2. **禁止路径穿越**：`artifacts[].name` 仅允许受限相对路径（禁止 `..`、`.`、前导 `/`、反斜杠 `\` 与盘符）。
3. **默认断网与零直连凭据**：`resource_limits.network` 默认为 `"none"`；Runner 进程不持有 PM 数据库凭据，也不直接回写 PM 工单或复核状态。

## 快速复现

在仓库根目录执行（Linux / macOS 使用 `python3`，Windows 使用 `python`）：

```sh
# 校验输入与黄金输出夹具（含规范化摘要核对）
python3 contracts/runner-v1/reference_runner.py --validate-job contracts/runner-v1/examples/probe-job.json
python3 contracts/runner-v1/reference_runner.py --validate-result contracts/runner-v1/examples/probe-result.json
python3 contracts/runner-v1/reference_runner.py --validate-job contracts/runner-v1/examples/lean4-job.json
python3 contracts/runner-v1/reference_runner.py --validate-result contracts/runner-v1/examples/lean4-result.json

# 复跑确定性探针与 Lean 4 离线干跑
python3 contracts/runner-v1/reference_runner.py \
  --job contracts/runner-v1/examples/probe-job.json \
  --out /tmp/probe-result.json \
  --artifacts-dir /tmp/probe-artifacts

python3 contracts/runner-v1/reference_runner.py \
  --job contracts/runner-v1/examples/lean4-job.json \
  --out /tmp/lean4-result.json \
  --artifacts-dir /tmp/lean4-artifacts

# 运行跨平台契约测试套件
pytest -q tests/test_runner_contract.py
```

Windows PowerShell 示例：

```powershell
python contracts/runner-v1/reference_runner.py --job contracts/runner-v1/examples/probe-job.json --out "$env:TEMP\probe-result.json" --artifacts-dir "$env:TEMP\probe-artifacts"
python contracts/runner-v1/reference_runner.py --validate-result "$env:TEMP\probe-result.json"
```
