# 从工具库生成 ProofMesh 离线快照（纯 Rust 工具链）

运维侧直接使用与目标 Host 同版本的 Rust 二进制（`pm-service` 内置 `toolkit_snapshot` 与 `toolkit_review`）及 Git 生成并校验快照，**不再依赖任何 Python 脚本**。Host 本身不访问 Git，不执行工具库中的任何脚本。

```sh
toolkit=../goldbach-grh-circle-toolkit
revision=$(git -C "$toolkit" rev-parse 'HEAD^{commit}')
cargo run --locked --manifest-path rust/Cargo.toml -p pm-service --example toolkit_snapshot -- \
  --toolkit-dir "$toolkit" --revision "$revision" \
  --source-repo https://github.com/goldbach-proofs-resources/goldbach-grh-circle-toolkit \
  --out /srv/proofmesh/toolkit-catalog.json

# 健康检查示例（examples/toolkit_snapshot_health.rs 校验内置的九套 R5/R6 库清单）
cargo run --locked --manifest-path rust/Cargo.toml -p pm-service --example toolkit_snapshot_health -- \
  --snapshot /srv/proofmesh/toolkit-catalog.json \
  --expected-revision "$revision" \
  --out /srv/proofmesh/toolkit-catalog-health.json

# 九套库 + 前提元数据 / usability_warning 证据（需要已生成的完整快照）
R6_TOOLKIT_SNAPSHOT_PATH=/path/toolkit-catalog.json \
R6_TOOLKIT_TARGET_SHIFT=reflected_all_even_N \
R6_TOOLKIT_SEARCH_REPORT=/path/r6_toolkit_snapshot_search_9kits.json \
cargo test --locked --manifest-path rust/Cargo.toml -p pm-service --offline \
  --test toolkit_snapshot_five_kits full_snapshot_evidence_harness -- --ignored --nocapture
```

`dev` 分支已合入 [#673](https://github.com/ProofMesh-org/ProofMesh/pull/673)（文献条目支持）与 [#677](https://github.com/ProofMesh-org/ProofMesh/pull/677)（`search_verified_lemmas`）。如需兼容尚未包含 `#673` 的旧版 Host，可显式加 `--without-literature` 生成两类快照。生成器在进程内直接调用生产加载器 `ToolkitCatalog::from_json_str` 完成全量校验，失败时报错并保留上一个文件。

`scripts/refresh_toolkit_snapshot.sh` 把「fetch 工具库 main → 确认九套 R5/R6 库的 catalog shard 与 Lean 模块都在该提交 → 生成 candidate → 九库健康检查 → 原子替换」串成一条命令；旧的 `scripts/refresh_toolkit_snapshot_5kits.sh` 仅作为兼容入口转发。健康检查通过后才会把旧快照复制到 `OUT.prev` 并替换 `OUT`；任何一步失败都以非零退出，candidate 会被清理，正式快照保持不变。需要回滚时运行：

```sh
scripts/refresh_toolkit_snapshot.sh --rollback /srv/proofmesh/toolkit-catalog.json
```

回滚同样先对 `OUT.prev` 做健康检查，再原子替换 `OUT`；损坏的备份不会覆盖当前可用快照。九套库与前提元数据的完整检索证据仍可按上面的 `full_snapshot_evidence_harness` 生成。

可将生成步骤交给部署侧定时任务，例如每三小时先 fetch 经批准的上游分支，解析完整提交 SHA，再从该提交生成文件。对比上次成功部署的 SHA，未变化时跳过。只有校验和原子替换成功后，才滚动重启设置了 `PROOFMESH_TOOLKIT_CATALOG=/srv/proofmesh/toolkit-catalog.json` 的 Host；未设置该变量时，`search_toolkit_catalog` 会返回 `available=false` 与「No toolkit catalog is configured on this Host.」提示。在本地目录已配置且设置了 `PROOFMESH_FALLBACK_UPSTREAM` 时，带 `task_id` 的目录查询会转发给兼容 Host（任务级验证覆盖由上游负责），全局查询仍由本地 `PROOFMESH_TOOLKIT_CATALOG` 服务；本地目录不可用时任务查询返回本地 unavailable，不交给上游。
刷新和回滚脚本为每次调用生成独立 pid/纳秒/随机后缀的临时文件（`candidate`、`health`、`rollback.tmp`、`backup.tmp`），`cleanup` 只删除本次调用的临时文件；并发执行的定时任务或人工命令不会相互覆盖或删除临时路径。

## 已合入的 parity 工具库（main@313cf0d）

当前 Schema v2 快照从工具库 `main@313cf0d620dbe3d68b5f496845ea1b19b77d7eb4` 生成（在 #777/#780/#781/#786/#787 之上接力合入 #798/#793/#797/#799），共 **1185 条（558 kit / 413 barrier / 214 literature）**，其中九套自研 parity 核心库全部已合入 `main` 并可通过 `only_importable=true` 精确检索。快照文件 SHA-256 为 `56a0b9fa4bb800caa65a83afed72f45b61f2020beda492fd6e4341db6343b4c3`。

| 工具库 | 合并 PR / SHA | Stage | Symbols | 关键内容 | 提取的 preconditions | applicable_shift_regimes |
| --- | --- | --- | --- | --- | --- | --- |
| `VaughanHeathBrownKitCore` | #777 / `a480ff67ef8a6d210ed0222decedc6a059b896da` | `verify` | 15 | Vaughan identity、有限和分解、Type I/II 双重和重索引 | `finite_sum_unconditional` | `all_finite` |
| `LargeSieveDispersionKitCore` | #780 / `3565d1f7fdff99dd9381c9bf1176b5cde9756c31` | `harmonic` | 12 | L² 对偶、Schur test、Halász–Montgomery 大值、双线性色散 | `finite_sum_unconditional` | `all_finite` |
| `ReflectedCorrelationKitCore` | #781 / `cf8654ab20f1d8a3180a2a84d544f8990fc24f5f` | `explicit-bounds` | 33 | 反射对称、模 6 分块、gcd 分片/Möbius 展开、离散 Abel | `finite_sum_unconditional` | `all_finite`, `fixed_shift` |
| `VaughanLargeSieveBridgeKitCore` | #786 / `d1674c6dd941efd73fe50ece6291f0e8b1fd0d70` | `harmonic` | 25 | Vaughan Type I/II 与大筛、色散的有限桥接 | `finite_sum_unconditional`, `requires_inner_bound_input` | `all_finite` |
| `HeathBrownIdentityKitCore` | #787 / `737ed3e15f600440ed43614d4f14a17a5c1504f1` | `sieve-linnik` | 7 | 一般 K ≥ 1 的 Heath-Brown 恒等式、K = 2/3 展开与加权有限和 | `finite_sum_unconditional` | `all_finite` |
| `HarmanBuchstabSieveKitCore` | #798 / `0ec688d5be088f46e1d69971851f2d5cca19b430` | `sieve-linnik` | 25 | 有限 Buchstab 恒等式、两项展开、Harman 角色分裂与比较下界 | `finite_sum_unconditional`, `requires_nonnegative_weight`, `requires_good_role_error_input` | `all_finite` |
| `TrilinearBilinearDispersionKitCore` | #793 / `349fe39a467860e2aea0949921c2ab998e4abda2` | `harmonic` | 8 | 三线性重组、迭代双线性色散、双曲乘积核 | `finite_sum_unconditional` | `all_finite` |
| `BombieriVinogradovLevelKitCore` | #797 / `609270edbd01373a854b5cb5823d18c721f0dec0` | `residue` | 33 | 有限分布水平接口、AP 误差输入、二进块分解、Type I 归约 | `finite_sum_unconditional`, `requires_ap_error_input` | `all_finite` |
| `SiegelWalfiszMajorArcKitCore` | #799 / `313cf0d620dbe3d68b5f496845ea1b19b77d7eb4` | `major-arcs` | 17 | 无条件有限 Siegel–Walfisz 主弧套件、局部模型、Ramanujan 正交、Abel 转移 | `finite_sum_unconditional`, `requires_ap_error_input`, `requires_tail_bound_input` | `all_finite`, `major_arc_local` |

九套库的模块均为最小精准 Mathlib 导入、无 `sorry`/自定义 `axiom`/`native_decide`/GRH，`#print axioms` 仅为 `[propext, Classical.choice, Quot.sound]`（各库合入时的工具库审计见对应 PR）。实测 `ToolkitCatalog::search` 对九套库均命中自身精确 ID 且排在首位（`reuse_mode=reference_or_request_import`，0 barrier hits）；由于 `HeathBrownIdentityKitCore` 导入了 `VaughanHeathBrownKitCore`、`VaughanLargeSieveBridgeKitCore` 复用了大筛/色散库、`TrilinearBilinearDispersionKitCore` 复用了 `LargeSieveDispersionKitCore` 等，按 ID 查询时还会返回引用该库的相关 kit 条目——它们是 kit，不是文献/壁垒泄漏，精确命中契约是「存在唯一精确 ID 行且排在首位」，而不是要求总条目数为 1。

`only_importable=true` 的宽查询（Vaughan / LargeSieve / dispersion / sieve / reflected / major arc / Harman / Bombieri / Siegel）只返回 kit，零 `research_reference` / `literature_caveated` / `barrier_warning` 泄漏（实测 0）；`only_importable=false` 的同样查询能看到 barrier/literature 行，证明过滤确实生效。完整 313cf0d 快照的九库检索证据为 `r6_toolkit_snapshot_search_9kits.json`（含精确命中、每条前提字段、`only_importable` 零泄漏与 `usability_warning` 负控样例）。

### 真实使用前提元数据（#725 R6-1）

快照生成器 `toolkit_ops::kit_entry` 与 `ToolkitCatalog` 加载器为条目附加/派生以下结构化字段；旧快照（如 `r5_merged_toolkit_kits.v2.json`）缺少这些字段时在加载阶段从 `id` / `summary` / `imports` / `stage` / 符号静态派生，行为向后兼容；字段存在时严格校验类型与取值。

* `unconditional: bool`：条目是 kit 且其陈述本身没有显式 GRH/RH/EH 假设时为 `true`；这只是陈述形状标签，不代表带 GRH 依赖的条目不可用；
* `assumes_grh: bool`：检测 GRH / "Riemann hypothesis" / RH 假设；"no GRH" 等否定表达与 "obstruction / barrier / wall / failed / counterexample" 语境不计。Elliott–Halberstam 假设是独立字段：它不置 `assumes_grh`，而在 `preconditions` 里记 `assumes_EH` 并令 `unconditional=false`。**本项目主干已在 Lean 中证明 RH/GRH**（`Main` / `New.grh`、`ResearchSupport.GRH`），因此 `assumes_grh` 只是依赖/导入闭包标签，不是「未证假设」或禁用理由；未证的 EH 仍会被 `usability_warning` 提示；
* `preconditions: Vec<String>`：当前取值集合为 `finite_sum_unconditional`、`unconditional_statement`、`requires_inner_bound_input`、`requires_ap_error_input`、`requires_nonnegative_weight`、`requires_tail_bound_input`、`requires_good_role_error_input`、`requires_grh_input`、`assumes_GRH`、`assumes_EH`、`reference_only`、`numerical_or_experimental`；
* `applicable_shift_regimes: Vec<String>`：`all_finite` / `fixed_shift` / `large_reflected_shift` / `major_arc_local`；
* `usability_warning: Option<String>`：**每次检索按目标计算**（快照内为 `null`）。当查询文本或 `target_shift_regime=reflected_all_even_N` 表示无条件 / 大位移目标，而命中条目是非 kit 参考记录、带 GRH 之外条件（如 EH）的工具，或仅覆盖固定位移的工具时，搜索结果才带显式警示。**GRH/RH 已在本地有 Lean 证明，因此 `assumes_grh=true` 本身不再产生「searchable != usable」警示**；`ReflectedCorrelationKitCore` 在 `reflected_all_even_N` 目标下仍返回 `only covers fixed-shift regimes` 警示，`VaughanHeathBrownKitCore`（仅 `all_finite`）不报固定位移警示。

全量 313cf0d 快照中 558 个 kit 里 526 个陈述本身无显式 GRH 假设、32 个带 GRH 依赖标签（GRH/RH 已在主干证明，可按需使用并检查导入闭包）；前提分布：`finite_sum_unconditional` 300、`unconditional_statement` 226、`assumes_GRH` 32、`requires_tail_bound_input` 5、`requires_nonnegative_weight` 5、`requires_ap_error_input` 3、`requires_inner_bound_input` 2、`requires_good_role_error_input` 1、`requires_grh_input` 1。

回归测试 `pm-service/tests/toolkit_snapshot_five_kits.rs` 现锁定：(1) 旧 737ed3e 五套 fixture 的精确命中、stage/符号数与 `only_importable` 零泄漏，以及旧快照缺字段时的前提派生；(2) 新 313cf0d 九套 fixture 的 9/9 精确命中（`only_importable` false/true 两种）、每套库的 `unconditional` / `assumes_grh` / `preconditions` / `applicable_shift_regimes`、宽查询零泄漏，**GRH 依赖标签不再产生 usability_warning**、`ReflectedCorrelationKitCore` 的固定位移警示仍生效；(3) `#[ignore]` 的 `full_snapshot_evidence_harness` 对完整快照复现上述九库与警示证据。MCP `initialize` 的 `DECOMPOSITION_GUIDANCE` 仍要求先调用 `check_route_barriers`、检索时使用 `only_importable=true`、晋升前调用 `validate_parity_promotion`，并由 `pm-service/tests/mcp_service.rs` 的初始化握手指令回归测试锁定。

## Planner 复核路线

1. 在拆题前和连续失败后调用 `search_toolkit_catalog(query="parity", kind="barrier")`。外部台账的 FALSE 等状态仅针对台账中描述的具体命题。Schema v2 快照可用 `family_id`、`parity_class`、`shift_regime`、`representation_kind`、`target_shift_regime` 精确过滤；响应中的 `uniformity_warning` 与 `barrier_hits` 直接给出目标 shift 的均匀性警示与失败总账雷达。每个命中条目还带有 `unconditional`、`assumes_grh`、`preconditions`、`applicable_shift_regimes` 与 `usability_warning`：**RH/GRH 已在主干 Lean 中证明，GRH 依赖条目可按需使用（核查导入闭包即可），不再因为 `assumes_grh=true` 被判为不可用**；被警示的仅固定位移命中或参考记录应按 `usability_warning` 处理。新路线可先用只读的 `check_route_barriers(route_description=..., parity_class=..., shift_regime=...)` 查精确壁垒命中；Planner / Admin 用 `validate_parity_promotion(candidate=...)` 预检候选 JSON，R2 空心归约与 `InsufficientEvidence` 一律返回 `promoted:false` 与拒绝码。
2. 复制命中的完整壁垒 ID，例如 `B09-grh-pointwise-single-log-gap`，将其作为 `query` 搜索 `kind="literature"`。查看 `audit_status`、`unrefereed`、`provenance_tier` 和假设。用 `next_offset` 翻页。
3. 按 `related_toolkit_modules` 搜索 `kind="kit"` 并传目标 `task_id`。同时用 `search_verified_lemmas` 查集群已验证的引理。文献只提供思路，只有 Host 给出 `direct_import` 时才直接导入。
4. 需要离线复核材料时，运行下列纯 Rust 命令：

```sh
cargo run --locked --manifest-path rust/Cargo.toml -p pm-service --example toolkit_review -- \
  --catalog /srv/proofmesh/toolkit-catalog.json \
  --barrier B09-grh-pointwise-single-log-gap
```

## 合并后提炼

在运维侧的合并后流程中，可把 `get_merged_proof` 的 JSON 结果对象保存在私有目录，运行下列命令生成低优先级工单草案（仅当 `tool_maker` 非空时进入人工复核队列，用模块名和 `source_sha256` 去重）：

```sh
cargo run --locked --manifest-path rust/Cargo.toml -p pm-service --example toolkit_review -- \
  --merged-proof ./merged.json --threshold 800
```

只处理已通过编译检查、状态为 `MERGED` 且超过阈值的 Lean 源码。输出只含定位信息和检查清单，不回显证明正文。此工具不运行外部证明、不自动发单或发布。

## 输入约定

生成器直接读取 Git 提交对象，忽略工作树和暂存区。它合并 `docs/tool_catalog.json` 与 `docs/catalog.d/`、`docs/route_barriers_2026.json` 与 `docs/route_barriers.d/`，并投影 `docs/literature/index.d/` 的审计和分类字段。Lean 和 Mathlib 版本取自根目录或 `.github/ci-lean-env/` 的同一组文件。输出按种类、ID 排序。重名、格式错误、符号链接、非法 `source_repo`、超限（64 MiB）或校验失败时立即停止。
