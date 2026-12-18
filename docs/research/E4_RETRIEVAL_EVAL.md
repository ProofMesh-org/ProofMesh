# E4 离线检索与评测（#826 / #725）

在仓库根目录运行。只使用公开快照和合成样本，不读取生产身份、不调用模型服务、不写 Host。
旧的 `closeout-worker retrieve` 和 `closeout-probe --baseline … --balanced …` 仍可用。

## 一次复跑

需要 Rust、Git、Bash、jq、cmp、diff 和 sha256sum。首次在有网络的环境准备锁定依赖，已有缓存可跳过第一行。

```sh
cargo fetch --locked --manifest-path rust/Cargo.toml
bash docs/research/e4_replay.sh
cargo test --manifest-path rust/Cargo.toml -p pm-tools -p pm-parity-daemon --test e4_retrieval --test e4_eval
cargo test --manifest-path rust/Cargo.toml -p pm-tools -p pm-parity-daemon
cargo run --manifest-path rust/Cargo.toml -p pm-tools --bin check-rust-layers
```

脚本默认创建新的临时目录，也接受一个空目录路径。它以 Cargo 离线模式执行两轮检索、重复导入、坏索引降级、两轮评测与复验，逐文件核对 SHA-256，检查报告和冻结集篡改、取消、超时与预算停止。查看 `batch.json`、`corrupt.json`、`run/archive_manifest.json`、`run/reverification.json` 和 `mismatch.json`。停止场景各有独立目录。CLI 也可分步运行。

```sh
D=$(mktemp -d)
B=contracts/closeout/e4_retrieval_batch.json
C=contracts/closeout/e4_eval_config.json
H=contracts/closeout/e4_holdout.json
cargo run --offline --manifest-path rust/Cargo.toml -p pm-tools --bin closeout-retrieval -- "$B" --save-index "$D/index.json" >"$D/batch.json"
cargo run --offline --manifest-path rust/Cargo.toml -p pm-tools --bin closeout-retrieval -- "$B" --index "$D/index.json" --save-index "$D/next.json" >"$D/incremental.json"
cargo run --offline --manifest-path rust/Cargo.toml -p pm-parity-daemon --bin closeout-probe -- --config "$C" --holdout "$H" --archive-dir "$D/run"
cargo run --offline --manifest-path rust/Cargo.toml -p pm-parity-daemon --bin closeout-probe -- --config "$C" --holdout "$H" --verify-archive "$D/run"
```

## 索引与判读

- 批次 v1 的 `updates` 按顺序处理，省略可只查询。内置源用 `builtin` 选择，其他源提供 `source`、`revision`、`entries`。同源键取去首尾空白并转 ASCII 小写的 id。缺省时依次回退到 qualified_name 或 decl_name，保留大小写并加 `Decl:` 前缀。旧索引若使用过回退键，升级后需要从原始来源重新建索引，避免沿用已覆盖的声明。相同键最后一条完整记录生效，`withdrawn:true` 或 `deleted:true` 撤回。版本按输入顺序处理，不比较版本字符串。
- 索引把 id、文件路径和行号留在来源记录，按其余内容的 SHA-256 共享正文。撤回一份不影响其他来源。批次 `dedup_dropped_count` 等于本次重复写入数加最终共享正文的额外引用数。每个 gap 按来源和键的字典序保留首个匹配的正文，`duplicate_hits_dropped` 记录查询中省略的副本。
- `query` 按空白分词，任一词在字段值中匹配即进入候选。目标与每条命中的 `actual_conditions`、`reason_codes` 对照。移位域和量词要求同类，无条件目标拒绝条件结果；条件目标仅接受无条件结果或假设明确且在允许集合内的条件结果。声明特征为保守启发式，假设标志优先于冲突的无条件标签。未知、猜想和障碍记录不计入 `matched_count`。所有命中仅供研究参考。
- 破损索引统一为 `corrupt_index`，阻止建议且不写回。指定源缺失或不可用为 `unavailable`。内置快照、sample、subset 或明显截断的源优先按 `sample_corpus` 解释，增量健康更新不能解除样例标记。新源默认样例。仅对明确完整的源（state 为 complete 或 ok）报告范围内的 `genuine_zero_hit`。有候选但全部错配为 `mismatch_only`。任何状态均禁止直接导入和缺工具断言。
- 检索 `input_sha256` 对批次原始字节摘要和可选索引文件原始字节摘要依次拼接后再哈希。内置数据随代码编译，实际来源修订和正文绑定在索引内。索引摘要排除自身，输出摘要覆盖添加四项运行元数据之前的紧凑 JSON。路径变化只影响复跑命令。

## 冻结、计量与独立复验

旧版 `--baseline … --balanced …` 校准入口也使用等轮数的反馈开关。第二轮两组各取六个新偶数，每个偶数模 6 剩余类至少一个。对照组均分，反馈组按第一轮各类计数优先补足稀少的类。两组共用截止时间，样本不足时返回错误。单独输出 `control_round2.*.json` 与 `feedback_round2.*.json`。搜索提案的配置摘要编码升级为 v2，包含初始字典的表达式、种类和掩码，旧提案的配置摘要应单独比较。

- 冻结清单内嵌 6 个合成偶数样本，代码和配置同时固定清单摘要。改动内容会在执行前报 `holdout_integrity_mismatch`。官方留出由独立验证者管理。此处的独立性指另起进程从指定输入重新计算，不提供人员签名或正式盲测。
- 复用 `reflection_default`，两组固定相同的 `seed`、`rounds`、`budget` 与输入，仅显式切换 `feedback_enabled`（`false` vs `true`），确认两组完成相同轮数并按实际 `new_items_evaluated` 比较候选集合。两臂完成后才通过 Holdout 探针运行同一份冻结控制样本。消融衡量反馈造成的候选变化，不衡量候选在留出上的性能提升。数值结果仅供研究，`verified` 只确认复算一致。
- 两次 replay_mock 调用按 off/on 顺序计量，token 为总数，成本为微美元。实际、估计各自求和，缺实测记 actual_missing，全部缺失时实际总额为 null。调用前按估算预留（无估算时用回放实测），调用后按实测结算，缺失时仅在预算检查中用估算。超限保留已发生调用。配置的 max_seconds 为 0 到 600，`--cancel-file PATH` 以文件存在触发。取消和时间在步骤边界检查，数值探针内部也检查截止时间。run_loop 进行中会等本轮调用返回。停止时写入步骤和用量，进程非零退出。
- 归档目录须为空。Git HEAD 是默认 code_sha，评测与复验可传同一 `--code-sha`（40 位十六进制）。清单复跑命令的 ARCHIVE 指向归档目录。评测摘要采用键排序紧凑 JSON，输入为 [配置, 冻结清单]，输出为 [报告, 消融, 用量]。files 对实际文件字节计算，排除清单自身。复验应使用可信的外部配置和冻结清单。首次成功后写入回执并更新清单，后续复验也检查回执。失败时 stdout 返回 mismatch，非零退出并保留原归档。
