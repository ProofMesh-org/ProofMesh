# 独立 Verifier 项目派发、对拍与回滚

## 数据归属

Host 负责接收交付、冻结工单和研究台清单、派发以及核对回执。验证服务只持有本地队列、载荷和执行租约，不连接 PM 数据库。Worker 不持有 Host 或签名密钥。人工复核和成员工作租约独立于验证结果。

| 对象 | 现行职责 |
| --- | --- |
| `public_verification_jobs`、`verification_jobs` | 已由迁移 0026 删除。历史 `enqueue_no_worker_bridge` 记录不能转换为通过回执。 |
| `external_verification_jobs` | 迁移 0028 建立的 MCP 外部派发记录。迁移 0030 扩展分解操作，项目灰度不消费这张表。 |
| `pm_delivery_verifications` | 迁移 0028 建立的 v4 交付台账。保存当前交付的原文摘要、实际执行输入摘要、绑定请求和对账结果。 |
| 独立 Verifier | 按请求 ID 保证幂等，管理执行租约、超时换租、故障重排和签名。 |

本次无需新增迁移。切换前先核对目标环境已经具备上述表。发布程序与 `cross-repo-e2e` 作业从 [跨仓清单](../tests/cross_repo/workbenches-v1.json) 读取当前锁定的 `ProofMesh-Verifier` 提交（`ea2fc018aa3a49880d9c68542e27e755e89423bd`）；而 [联测工作流](../.github/workflows/workbench-cross-repo.yml) 的 `trusted-lean-lanes` 作业单独固定 [Verifier #27](https://github.com/ProofMesh-org/ProofMesh-Verifier/pull/27) 的提交（`35a5658651c3c3fe3991e3e410a39fc730867005`）验证五档协议。发布五档专用服务前须确认纳入发布清单的 `ProofMesh-Verifier` 版本包含以下五个专用档位并重建配套服务。

## 准备队列

每档单独部署受信 `pm-verifier-server` 和 `pm-worker --service`。按 [执行端要求](https://github.com/ProofMesh-org/ProofMesh-Verifier/blob/8326f0fa2203b42ac2ff0449cdf1d2b36f32a991/docs/TRUSTED_LEAN_LANES.md) 固定环境、工具和数据目录。先用合成样例验证成功、失败及错误基线的行为，再允许项目交付进入队列。草稿池的在线人数不能用作专用档位的容量证明。

| 档位 | 清单中的 `auto_verify_capability` | 交付和环境 |
| --- | --- | --- |
| L1 | `lean4:l1` | `leaf_proof`，使用已冻结的叶子命题。 |
| L1_GLUE | `lean4:l1-glue` | `decomposition`，检查以子命题为假设的父命题证明。 |
| AXIOMS | `lean4:axioms` | 如 `audit`，对冻结命题的具名声明检查传递公理。 |
| L2 | `lean4:l2` | 如 `preflight`，预装 toolkit、官方 CLI 守卫及所需依赖。 |
| BUILD_L1 | `lean4:module-build` | `module_build`，环境后缀 `:build-l1`。 |
| BUILD_L2 | `lean4:module-build` | `module_build`，环境后缀 `:build-l2`。 |
| CERTIFICATE | `lean4:certificate` | 如 `certificate`，预装能导出并二次检查的 CheckLemma。 |

默认 Lean 清单 `0.1.0` 只有叶子证明与分解。可选的 [项目试点清单](../deploy/lean4-delivery.example.json) 采用新版本 `0.1.0-verifier.1`，提供上述交付、构建用的 `module` 工作类型，以及对同一份 `leaf_proof` 做 AXIOMS、L2 和证书只读对拍的声明。它不会自动注册，也不会更改发布清单。

在试点项目用 `PUT /api/v4/projects/{project_id}/benches/lean4-proof` 绑定。请求中写入 `enabled=true`、当前 `expected_revision`（首次为 0），并将示例文件的整个 JSON 对象作为 `manifest`。同一版本内容不可更改。新工单指定新版本，旧工单继续使用创建时的版本。需要撤回时先停派发，再使用最新 revision 重新绑定原清单。

项目的研究台清单须在对应 `delivery_kinds` 下显式声明能力，例如 `"audit": {"auto_verify_capability":"lean4:axioms","auto_accept_on_verify_pass":false}`。没有声明的交付不会自动增加验证工作。每条交付只有一个自动验证能力，多项检查使用不同交付或独立对拍。项目灰度暂支持每档一个项目。

- 叶子证明及其专用检查的 `spec.frozen_statement`、`imports`、`allowed_imports` 和可选 `target_module` 来自工单。交付正文为包含 `proof_body` 的 JSON 文本。L2 和证书使用形如 `theorem Conjectures.Demo.Test : True` 的声明，证书的量词写进命题。Host 先核对原文摘要，随后对实际组装的 Lean 文件取摘要。
- 构建工单的 `spec` 须包含 `target_module`、`build_tier`（`BUILD_L1` 或 `BUILD_L2`）和 `module_source_sha256`。交付正文为与准入工作区同一模块完全一致的 UTF-8 源码。Worker 还会核对本地模块白名单。构建成功不表示证明通过。
- 五个专用档位保留签名 `outcome`，`verification_status` 仍为 `unverified`。只有受信 L1 主验证通过才可令该交付变为 `verified`。所有档位均不改变 `review_status`。

### 从规划草稿提交分解

1. `build_decomposition_draft` 生成的 `content` 使用 `glue`。人工接续保留草稿原文、摘要、来源证据和 `planning_draft` 等级。生成草稿本身不派发验证。
2. 需要自动检查时，在声明了 `lean4:l1-glue` 的 `decomposition` 交付中原样提交 `content`。Host 核对原文摘要后，在组装时将 `glue` 读作 `glue_proof`。直接构造交付可用 `glue_proof`。两者同时出现时，解码后的字符串必须完全一致，空白差异也会导致组装失败。
3. 工单须提供 `frozen_statement` 或 `statement`，导入白名单由工单决定。正文须包含非空证明和 1 至 64 个 `children`，每项含 `node_id` 和 `statement`。缺少必要输入或字段冲突时不派发。即使胶水检查通过，交付仍为 `unverified`，人工复核状态不变。

## 先对拍，再逐档开放

1. 先保持 `PM_VERIFY_DELIVERY_LANES` 为空。准备仅能读目标项目的 `PM_SHADOW_TOKEN` 和独立的验证服务变量 `PM_VERIFY_URL`、`PM_VERIFY_SUBMIT_TOKEN`、`PM_VERIFY_WORKER_ID`、`PM_VERIFY_RECEIPT_KEY`。所有凭据由机密管理系统提供。只向获准处理该项目正文的服务发送数据。
2. 将以下内容写入本地受控的 `scope.json`。设置 `send_lean_payload` 会向队列发送组装后的源码、声明、导入名单和目标，PM 一侧只发 GET。离线 `enqueue/status` 保留原来的摘要模式，不能使用正文选项。

```json
{
  "host": "http://127.0.0.1:8788",
  "project_id": "alpha",
  "bench_id": "lean4-proof",
  "capability": "lean4:axioms",
  "environment_id": "lean436:audit",
  "send_lean_payload": true
}
```

```sh
cargo build --locked --manifest-path rust/Cargo.toml -p pm-tools --bin verifier-shadow
rust/target/debug/verifier-shadow dispatch scope.json "$DELIVERY_ID"
rust/target/debug/verifier-shadow receipt scope.json "$DELIVERY_ID"
```

3. 用同一输入重跑 `dispatch` 应返回 `replayed`。从独立参考执行取得 `passed` 或 `failed`，在 scope 的 `reference` 内填写该 `outcome` 和上一步返回的完整 `request`。再次调用 `receipt` 会给出 `agrees`、`differs` 或 `inconclusive`。不提供参考时仅展示签名状态和 PM 的 `primary_status`。参考值不能替代签名，也不会写入 PM。任一绑定字段不同会拒绝比较。
4. 对拍一致后，从单个项目的一个档位开始。配置示例见 [Host 环境样例](../deploy/pm-host.env.example)，完整变量定义与约束见 [Host 配置参考](HOST_CONFIG_REFERENCE.md#33-外部-verifier-与多档派发)。Host 需要 PG16、`projects` 路由和后台任务。每个档位以 `PM_VERIFY_<档位>_` 为前缀独立配置，URL 使用 HTTPS 或回环 HTTP，密钥、队列地址及 Worker ID 不得跨档复用，Host 不持有 Worker 令牌。
5. 设置 `PM_VERIFY_DELIVERY_LANES=AXIOMS` 并滚动重启 Host。开关会覆盖该项目内所有匹配的待派发交付，启用前先核查积压。核对派发记录、`/api/verifiers` 的在线 Worker 和对应的签名状态，再按需扩为 `AXIOMS,L2,BUILD_L1,BUILD_L2,CERTIFICATE`。保留既有全局 L1 时无需在列表中写 L1。项目限定的 L1 与全局 L1 互斥。

## 故障与回滚

- 停机时保留待处理交付，其他队列独立对账。可继续提交和人工复核。超时或入队响应丢失时，先按原请求查状态，按原 ID 重试。过期租约的完成请求应被拒绝，`infra_fault` 由独立队列按尝试上限重排。
- Host 对照请求的 11 项字段、Worker、租约、轮次和次数，校验回执签名。发生摘要冲突、签名失败或持续排队时，停用对应档位，保留日志和原请求。未通过核对的结果不得计入证明状态。
- **紧急回滚**只需清空 `PM_VERIFY_DELIVERY_LANES` 并滚动重启 Host。单档回滚从列表移除该档即可。开关同时暂停该档新派发和结果轮询，已经发出的任务可能继续完成。保留队列、密钥和台账，恢复相同配置后沿用原 ID 继续核对。正常切换先暂停新增输入并排空旧环境，避免更换环境后旧条目无人轮询。无需回迁数据库。

## 本地复验

构建上面的 `verifier-shadow`、同目录的 `pm-host` 和相邻 Verifier 仓库的服务二进制后，在装有 Docker、Python 3、psycopg 3 和 Lean 4.36 的 Linux 环境运行下列命令。脚本创建仅监听回环地址的临时 PG16，不读取生产账号。

```sh
python3 scripts/e2e_verifier_lanes.py --host rust/target/debug/pm-host \
  --verifier ../ProofMesh-Verifier --lean /opt/lean/bin/lean
```

默认用合成的守卫与证书工具测试协议。可同时指定 `--toolkit-bin`、`--toolkit-repo` 以及 `--certificate-workspace` 使用已准入的真实工具和单独的测试工作区。与 #1102 的容量投影组合验证时加 `--check-capacity`。只有通过目标基线实测后才可宣告该环境具备相应能力。
