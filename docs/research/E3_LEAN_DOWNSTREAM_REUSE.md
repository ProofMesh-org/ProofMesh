# E3 · VaughanHeathBrownKitCore 独立下游复用

状态：隔离环境中的 Lean 编译、实际调用与公理审计通过；未向主站提交、未领取主站租约，也没有替代维护者的正式验收。

关联：#725、#826（E3 第一段：Lean 下游复用与主站格式测试适配）。

## 固定输入与关键证据

| 项目 | 固定值 |
| --- | --- |
| Engine `dev` 基线 | `f75ca1b552bc396de6ff5fe4dfa5a1bcd1b97688`（#823 已合入） |
| 目录快照 | `contracts/closeout/toolkit_snapshot.json`，`revision=313cf0d620dbe3d68b5f496845ea1b19b77d7eb4`，文件 SHA-256 `f465370bf25516185fb0d0b1afaa51059e4397368aabfdfc44560eea7dac6980` |
| 快照条目 | `VaughanHeathBrownKitCore`，`kind=kit`、`unconditional=true`、`assumes_grh=false`、`applicable_shift_regimes=["all_finite"]` |
| 工具库源码 | `goldbach-proofs-resources/goldbach-grh-circle-toolkit@313cf0d620dbe3d68b5f496845ea1b19b77d7eb4`，`lean/GoldbachCircleToolkit/VaughanHeathBrownKitCore.lean`，SHA-256 `7cd50c8ac49fe87dbe7b454cf7da0dcf2ea7740c93b499c64d6d04eda2c09da2` |
| 精确声明 | `GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughan_identity`、`GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughan_finite_sum`（均在快照 `symbols` 中） |
| Lean / Lake | Lean `4.36.0`，Lean commit `611c117bfaf7b7ae1cfcf246ce6fba31e8f509e9`，Lake `5.0.0-src+611c117` |
| Mathlib | `fc4f59e577feb1a4956671bc04ac18aaaf8cd842` |
| 独立消费夹具 | `tests/fixtures/e3/VaughanConsumer.lean`，SHA-256 `9aa118cd08f4bcde1a1dfebfcb7c2e0c0466f6b79de19230e0f817609e540e05` |
| 机读清单 | `contracts/e3/vaughan-consumer.json` |
| 复验器 | `scripts/e3_vaughan_consumer.py` |
| 自动测试 | `tests/test_e3_vaughan_consumer.py` |
| 隔离运行回执 | [vaughan-consumer.receipt.json](e3/vaughan-consumer.receipt.json) |

## 实际调用的内容

消费文件只 `import GoldbachCircleToolkit.VaughanHeathBrownKitCore`，不复制工具库证明正文，定义两个新命名空间内的消费者定理：

- `E3VaughanConsumer.vaughan_identity_consumer` 直接把 `vaughan_identity U V` 应用到任意 `U V : Nat`，得到完整 Vaughan 恒等式。
- `E3VaughanConsumer.vaughan_finite_sum_three` 在快照清单之外取一组新的具体实例 `N=3, U=1, V=2, F(n)=n`，调用 `vaughan_finite_sum`，得到一条新的有限权重和分解。

复验器不在现有 Mathlib 目录或工具库目录写入 `.olean`：它把固定源码放进临时目录，先只编译这一个提供者模块到临时 `.olean`，再用该临时 `LEAN_PATH` 编译消费者和临时公理审计文件。审计命令只在临时副本末尾追加 `#print axioms`，不把该命令放入可提交源码。

2026-12-18 在本机隔离环境执行上面的固定输入，结果如下。脱敏回执随本 PR 保存在
[docs/research/e3/vaughan-consumer.receipt.json](e3/vaughan-consumer.receipt.json)，
本机路径在回执中用 `<repo>`、`<work>`、`<mathlib-project>`、`lake` 表示：

```text
lean_version       exit 0   Lean 4.36.0 (commit 611c117…)
compile_toolkit    exit 0   28,755 ms
compile_consumer   exit 0   25,941 ms
audit_axioms       exit 0   26,641 ms
```

公理输出原文：

```text
'E3VaughanConsumer.vaughan_identity_consumer' depends on axioms: [propext, Classical.choice, Quot.sound]
'E3VaughanConsumer.vaughan_finite_sum_three' depends on axioms: [propext, Classical.choice, Quot.sound]
```

## 主站格式测试适配

`scripts/e3_vaughan_consumer.py` 先用 `proofmesh.guard.check_lean_source`（本仓库中的 Goldbach 静态守卫镜像）检查消费文件：

- 目标模块 `Conjectures.Goldbach.E3VaughanConsumer`；
- 允许导入集合只有 `GoldbachCircleToolkit.VaughanHeathBrownKitCore`；
- `require_theorem=true`、`forbid_global_simp=true`，并要求声明文件里的两个消费者定理都存在。

这次检查返回 `accepted=true`、`theorem_count=2`、无错误。另传入一个公开 `goldbach-proofs` 检出目录时，复验器还会直接调用它的 `tools/goldbach.py::local_check_proof`，以同样的 `gap.imports` 做独立静态检查；本次使用的检出回执记录了其提交和检查器 SHA-256。

这是**格式测试适配，不是上线验收**：没有租约、上传、任务写入或主站 `ACCEPTED` 回执。真正提交时仍需维护者为目标任务提供允许导入，并确认 `GoldbachCircleToolkit.VaughanHeathBrownKitCore` 已在目标主站的已核验模块清单中；本仓库的 `check_lean_source` 只检查传给它的允许集合，不证明站点当前确实接受该模块。

## 复跑

环境需要 Python 3.11+、Lean `4.36.0`，以及一个已经准备过 Mathlib 缓存的 Lean 项目。项目根目录的 `lean-toolchain` 必须是 `leanprover/lean4:v4.36.0`，其 `lake-manifest.json` 中 Mathlib 的 `rev` 必须是 `fc4f59e577feb1a4956671bc04ac18aaaf8cd842`。例如可从固定公开检出准备：

```powershell
git clone https://github.com/CGandGameEngineLearner/goldbach-proofs.git "$env:TEMP\goldbach-proofs"
Set-Location "$env:TEMP\goldbach-proofs\lean"
lake exe cache get
```

然后在 ProofMesh 检出根目录先跑不依赖 Lean 的检查与测试：

```powershell
python scripts/e3_vaughan_consumer.py check
python -m pytest -q tests/test_e3_vaughan_consumer.py
```

再做真实编译和审计。以下命令默认从固定工具库提交下载提供者源码并核对 SHA-256；离线时加 `--source-file <固定源码文件>`：

```powershell
python scripts/e3_vaughan_consumer.py verify `
  --mathlib-project "$env:TEMP\goldbach-proofs\lean" `
  --main-site-repo "$env:TEMP\goldbach-proofs" `
  --receipt "$env:TEMP\e3-vaughan-receipt.json"
```

`--receipt` 会写入 SHA-256、源码路径与版本、四条命令的退出码、耗时、输出摘要和公理结果；回执中的本机路径会替换成 `<repo>`、`<work>`、`<mathlib-project>`、`lake`。只有同时调整固定输入、快照条目和消费者哈希后，才应在清单中更换样例。

真实 Lean 用例默认跳过；设置下列环境变量后可用 pytest 单独运行：

```powershell
$env:PROOFMESH_E3_MATHLIB_PROJECT = "$env:TEMP\goldbach-proofs\lean"
$env:PROOFMESH_E3_MAIN_SITE_REPO = "$env:TEMP\goldbach-proofs"
python -m pytest -q tests/test_e3_vaughan_consumer.py -k real_pinned
```

## 边界与未完成项

- 未做正式主站提交，也未把工具库模块登记进任何生产任务的允许导入；这需要维护者权限。
- 这里只验证一个快照条目和一个最小消费文件，不代表整个工具目录都已核验。
- 编译使用已准备的项目缓存（Mathlib 的 `.olean`），但提供者和消费者模块每次都从固定源码重新编译；没有使用工具库预编译缓存。
- 工具更新或撤回后生成旧路线复查建议，是 E3 的第二段，需要 E1/E4 的版本事件、依赖记录和通知接口；本 PR 不伪造这些接口。
