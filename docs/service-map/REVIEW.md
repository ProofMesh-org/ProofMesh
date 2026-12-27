# 跨仓接口与兼容性核对

本文以 [ProofMesh 4.3.1][version]（`7dedcf8d`）为基准。源码链接固定到各自的提交。复现跨仓测试时，以[测试清单][pins]指定的版本为准。下文根据源码判断接口行为，未执行跨进程测试或 CI。

## 怎样判断项目交付已验证

检查 v4 项目交付时，先读 `verification_status`，再用派发记录和评审记录解释结果。

| 观察到的状态 | 能确认的事实 |
| --- | --- |
| 已收到交付，缺少验证记录 | 先查研究台清单。只有交付种类声明非空 `auto_verify_capability`，主控才会[创建自动验证记录][enqueue]。 |
| `completed` 且 `passed` | 对应作业已通过。独立验证服务[拒绝未执行的结果并复核身份][worker]，主控再[检查回执签名和任务绑定][check]。胶合检查和数值实验也可以通过。 |
| `verification_status=verified` | 项目层要求回执验证通过且能力恰为 `lean4:l1`，见[交付结算分支][promote]。 |
| `review_status=accepted` | [评审操作][review]独立更新交付和工单。已接受的交付仍可能是 `unverified`。 |

Goldbach 适配器还有独立的提交条件。主控的[发送保护检查][policy]允许非 L1 自动核验使用已完成的通过回执。适配器要求[当前交付已获接受且证据为 `l2_merged`][target]。声明自动核验时，[工单和交付都须为 `verified`][adapter]。因此，发送保护和适配器的提交资格应分别核对。

## 怎样判断入口是否可用

- **公开看板。** [主控按请求身份裁剪实时快照][live]。已认证请求即使带 `public=1`，仍可能返回诊断字段。检查公开榜单时应使用匿名会话，按 [Web 的断言][public]分别核对成员榜、验证者榜及模型聚合。
- **管理入口。** [旧 Dashboard][old-ui] 输出迁移提示后以状态码 2 退出。Web 的管理入口为 `/admin`。旧 Goldbach 运维读取和管理子路径已由[主控标记退役][retired]，收到对应 404 时不能解释为没有积压或故障。
- **项目入口。** [Daemon 的 Compose 模板][defaults] 默认选择 `core`。[主控的路由组定义][groups]将 `projects` 与 `admin-control` 列为单独选项。项目接口整体返回 404 时，应先查实际启用的能力。

## 研究台输入能否直接复用

| 输入 | 需要额外核对的条件 |
| --- | --- |
| Config 预览 | [离线预览][preview]只做匹配，返回 `not_run` 和空裁决。[Config 的交付描述][config]要求主能力并拒绝未知字段。[主控清单解析器][manifest]允许省略主能力，也接受派发证据等级等扩展字段。 |
| Lean4 规划稿 | [规划稿][plan]输出 `glue`。[胶合组装器][glue]需要交付中的 `glue_proof`、`children` 以及工单中的权威父命题。原样转交会缺少必要字段。 |
| 725 首个探针 | [Web 默认工单][probe]使用 `explore`，缺少 [Runner 需要的 `runner_v1`][runner]。该工单进入自动验证组装分支时会被[记为跳过且未验证][skip]。 |
| 725 留出集检查 | [作业示例][job]将 `holdout-check` 能力与探索分组搭配。[适配器调用][run]未传冻结清单，而[实验程序][holdout]要求留出集候选在清单内。原样使用这两个程序时，仅把分组改成 `holdout` 会被拒绝。 |

## 更新跨仓版本前的回归检查

1. **比较客户端模板。** [Daemon 版本清单][tpin]与 [Client 集成测试][cpin]均选用主控 `42f7ba38`。Client 在构建时[逐字节比较两份参与者模板][cmp]。该主控的模板与 Client `6d9f0752` 的模板内容不同。更新版本时要同时核对双方的文件。
2. **测试旧版请求解析。** [适配器 `de7b55a2`][new-field]会发送 `evidence_level`。[旧主控的请求类型][old-guard]没有该字段且拒绝未知字段。已启用项目、授权通过且请求格式正确时，旧版会返回 [400 `invalid_project_json`][old-json]。[4.3.1 的请求类型][new-guard]已接收该字段。可用合成请求分别验证两个版本。
3. **保留 725 恢复测试。** 主控[仍调用 `delivery_recovery` 测试目标][test]。[锁定版本 `9587e524`][past]包含该文件，后续[提交 `bf587566`][deleted]已移除。升级到 `0be9d1f9` 前，应先将中断恢复、重复投递及摘要冲突的断言迁移到对应测试，再更新主控测试命令。

[version]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-domain/src/lib.rs#L8-L9
[pins]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/tests/cross_repo/workbenches-v1.json#L16-L82
[enqueue]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-data/src/repo/projects/delivery.rs#L90-L116
[review]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-data/src/repo/projects/delivery.rs#L161-L186
[worker]: https://github.com/ProofMesh-org/ProofMesh-Verifier/blob/c35b04bc077524420e16ba2a573d31c2e1317766/rust/crates/pm-verifier-server/src/http.rs#L2183-L2212
[check]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-service/src/verifier/client.rs#L354-L436
[promote]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-service/src/verifier/reconciler/delivery.rs#L379-L399
[old-ui]: https://github.com/ProofMesh-org/proofmesh-dashboard/blob/9f0044b82f3f57f11ef3cfd56cf922e6857b9afc/pm_admin_panel.py#L18-L53
[retired]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-router/src/registration.rs#L18-L37
[live]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-router/src/routes/live.rs#L17-L60
[public]: https://github.com/ProofMesh-org/proofmesh-web/blob/c53113b47986385c651f0245ad5244266023d9db/scripts/check_public_rankings.mjs#L13-L28
[defaults]: https://github.com/ProofMesh-org/proofmesh-daemon/blob/d77f753dc6b5e4eaa6cf3cebe0ddafe1aa26c9aa/compose.yml#L31-L47
[groups]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-router/src/lib.rs#L109-L143
[tpin]: https://github.com/ProofMesh-org/proofmesh-daemon/blob/d77f753dc6b5e4eaa6cf3cebe0ddafe1aa26c9aa/release-pins.json#L2-L6
[cpin]: https://github.com/ProofMesh-org/proofmesh-client/blob/6d9f075241578ed7e820151d8349610019c1e31e/.github/workflows/ci.yml#L140-L151
[cmp]: https://github.com/ProofMesh-org/proofmesh-client/blob/6d9f075241578ed7e820151d8349610019c1e31e/.github/workflows/ci.yml#L186-L192
[new-field]: https://github.com/ProofMesh-org/ProofMesh-Adapter-Goldbach/blob/de7b55a2db6589bae3078f1acfb08a7d422ee502/src/runtime.rs#L850-L860
[old-guard]: https://github.com/ProofMesh-org/ProofMesh/blob/42f7ba38ac8bab770290655664d4553bd2bb08de/rust/crates/pm-domain/src/projects.rs#L122-L133
[old-json]: https://github.com/ProofMesh-org/ProofMesh/blob/42f7ba38ac8bab770290655664d4553bd2bb08de/rust/crates/pm-router/src/routes/projects.rs#L170-L178
[new-guard]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-domain/src/projects.rs#L126-L141
[policy]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-data/src/repo/projects/dispatch_guard.rs#L133-L148
[adapter]: https://github.com/ProofMesh-org/ProofMesh-Adapter-Goldbach/blob/de7b55a2db6589bae3078f1acfb08a7d422ee502/src/runtime/delivery.rs#L26-L38
[target]: https://github.com/ProofMesh-org/ProofMesh-Adapter-Goldbach/blob/de7b55a2db6589bae3078f1acfb08a7d422ee502/src/runtime/delivery.rs#L118-L151
[config]: https://github.com/ProofMesh-org/ProofMesh-Bench-Config/blob/211d7f2803fd1306ab289306626ae74cda0926d5/src/lib.rs#L140-L157
[preview]: https://github.com/ProofMesh-org/ProofMesh-Bench-Config/blob/211d7f2803fd1306ab289306626ae74cda0926d5/src/lib.rs#L398-L429
[manifest]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-domain/src/projects.rs#L391-L422
[plan]: https://github.com/ProofMesh-org/ProofMesh-Bench-Lean4/blob/5b751891fc7ff255ab0bcaca44a8b1be98bbbb24/src/planning.rs#L385-L393
[glue]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-service/src/verifier/assembly/v4_glue.rs#L99-L145
[probe]: https://github.com/ProofMesh-org/proofmesh-web/blob/c53113b47986385c651f0245ad5244266023d9db/src/features/research/parityLab.ts#L31-L62
[runner]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-service/src/verifier/lanes/runner.rs#L98-L124
[skip]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/rust/crates/pm-service/src/verifier/reconciler/delivery.rs#L245-L267
[job]: https://github.com/ProofMesh-org/ProofMesh-Bench-725/blob/0be9d1f9c51ee7504c1713f189e3202ce5b214cd/contracts/runner-v1/examples/parity725-job.json#L11-L25
[run]: https://github.com/ProofMesh-org/ProofMesh-Bench-725/blob/0be9d1f9c51ee7504c1713f189e3202ce5b214cd/contracts/runner-v1/adapter.py#L2223-L2235
[holdout]: https://github.com/ProofMesh-org/ProofMesh-Bench-725/blob/0be9d1f9c51ee7504c1713f189e3202ce5b214cd/rust/crates/pm-parity-lab/src/calibration.rs#L220-L238
[test]: https://github.com/ProofMesh-org/ProofMesh/blob/7dedcf8d998d9e9c5207f07263d48955cb9a361e/scripts/e2e_project_workbenches.py#L414-L431
[past]: https://github.com/ProofMesh-org/ProofMesh-Bench-725/blob/9587e52432dc75e4ddee1aa32511c02b02acdc8c/rust/crates/pm-parity-daemon/tests/delivery_recovery.rs#L232-L236
[deleted]: https://github.com/ProofMesh-org/ProofMesh-Bench-725/commit/bf587566aaf5e8f6d7775bac0b73388ff05878fe
