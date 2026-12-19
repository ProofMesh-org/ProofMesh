# 成功证明案例挖掘平台（`pm-success-miner`）与 MCP `search_success_cases`（#725 / R6-2）

> 目标：把 4,350 个真实人类 / Agent 成功 Lean 4 证明文件变成“奇偶墙武器库”——可检索的技法指纹、可复用的成功案例、可解释的迁移缺口（`R0`/`R1`/`R2`）与待开发特攻工具提案。
>
> 红线：100% 纯 Rust（零网络、零 Python、仅 `serde` / `serde_json` / `sha2`）；只读 MCP 工具；不夸大、不虚构；所有数字来自真实语料实跑。

## 1. 交付物

| 组件 | 位置 | 说明 |
|---|---|---|
| 新 crate | `rust/crates/pm-success-miner/` | 库 + CLI `pm-success-miner`（`index` / `mine`） |
| 工作区接入 | `rust/Cargo.toml`、`rust/Cargo.lock` | 新 workspace member 与 `pm-success-miner` workspace 依赖 |
| MCP 工具 | `pm-service/src/mcp/{catalog.rs, mod.rs, prover_tools.rs}` | 只读 `search_success_cases`；`PROVER_TOOLS` 28→29，`DEFAULT_NATIVE_RUST_TOOLS` 47→48 |
| 服务配置 | `McpConfig.success_cases: Arc<SuccessCaseCorpus>` | 构造时解析 `PM_SUCCESS_CORPUS_INDEX`，失败回退内置夹具并带 `load_warning` |
| 测试 | crate 25 个单测；`pm-service/tests/mcp_service.rs` 新增 2 个（+1 个 ignored 真实索引 smoke）；`pm-host/src/main.rs` 新增 1 个全链路测试 | 含 `exclude_grh=true` 零泄漏断言 |
| 文档 | `docs/{ARCHITECTURE.md, INTERFACE_CONTRACT.md, ROLE_GUIDES.md}`、本文件 | 计数与契约同步 |
| 真实语料证据 | `D:\哥德巴赫\scratch\dsh_725_round6_results\success_corpus_*`、`r6_success_*` | 索引原始 JSON、挖掘报告、可读 MD、SHA-256、耗时/内存账单 |

`pm-router` 无需改代码：原生 MCP 工具仍走既有 `POST /mcp` 分发、认证、委派范围与兼容主机回退链路，`pm-host` 全链路测试已覆盖 `pm-host → pm-router → pm-service → pm-success-miner`。

## 2. CLI

```text
pm-success-miner index --corpus-root <dir> [--corpus-root <dir> ...] --out <index.json>
pm-success-miner mine --index <index.json> --target <profile|profile.json> \
    [--exclude-grh] [--top <N>] --out <report.json>
```

退出码：`0` 成功，`2` 用法错误，`1` 运行时错误。`--top` 默认 15，允许 1–100。`--target` 可为三个内置画像名、内联 JSON 对象或 JSON 文件路径。

## 3. 索引器（`index`）

### 3.1 扫描与排除

- 递归扫描所有 `.lean` 文件，**强制跳过** `.lake/`、`.git/`、`target/`；不跟随符号链接；目录项按名称排序，保证遍历顺序确定。
- 使用轻量 Lean 词法器（`lexer.rs`）先屏蔽注释与字符串而保留换行：`-- ...` 行注释、可嵌套的 `/- ... -/` 块注释（包括 `/--` 文档注释与 `/-!` 模块注释）、带转义的 `"..."` 字符串。
- 整个文件出现未屏蔽的 `sorry` / `admit` 记号，或出现 `axiom` 记号，则**整文件排除**（计入 `files_excluded_sorry` / `files_excluded_axiom`，按来源分别统计）。
- `corpus_source` 由语料根目录名判定：`Conjectures → goldbach_conjectures`、`ResearchSupport → goldbach_research_support`、路径含 `toolkit` 的根（`toolkit-fork/lean`）`→ toolkit`。`file_path` 是相对语料根的 `/` 分隔路径，索引中不出现任何本机绝对路径。

### 3.2 声明解析

- 逐行识别 `theorem` / `lemma`（支持前置 `private` / `protected` / `noncomputable` / `scoped` / `local` / `unsafe` / `partial` 修饰符与 `@[...]` 属性）。声明块从声明行到下一个命令起始行（其他声明、`def`、`end`、`section`、`namespace`、`open`、`#print` 等）。
- 维护 `namespace` / `section` / `end` 作用域栈，输出 `namespace` 与 `qualified_name`；`kind` 为 `theorem` 或 `lemma`，`line_no` 为 1 起始行号；`signature_excerpt` 取原文声明起始若干行（最多 160 字符）并压缩空白。
- `imports`：解析 `import` 行（兼容 `public` / `private` / `meta` 前缀），排序去重后写入每条案例。

### 3.3 假设分类（`unconditional` / `assumes_grh` / `assumes_rh` / `assumes_eh`）

- 取声明块中首个顶层 `:=` 之前的文本作为**签名**（括号深度为 0 的 `:=`）；在签名的点分标识符组件中检测：
  - `GRH`（大小写敏感短别名）或 `GeneralizedRiemannHypothesis` / `GrandRiemannHypothesis` / `GRHAxiom` / `GRHHypothesis`；
  - `RH`（大小写敏感）或 `RiemannHypothesis` / `RHHypothesis` / `RiemannHypothesisAxiom`；
  - `EH`（大小写敏感）或 `ElliottHalberstam` / `ElliottHalberstamConjecture` / `EHConjecture` / `EHAxiom` / `EHHypothesis`。
- `unconditional = !(grh || rh || eh)`；`conditional = !unconditional`。
- 语义是**保守**的：只要签名（假设或结论位置）出现上述记号就标依赖标签。例如 `theorem riemannHypothesis : RiemannHypothesis`（证明 RH 的结论）和 `rh_of_half_plane : RiemannHypothesis` 会被标为 `assumes_rh`；反过来证明体里的 `GoldbachGRHWindow`、`hGRH` 参数名、注释里的 `GRH` 不会触发（按完整组件匹配）。当前语料没有节级 `variable (hGRH : GRH)`，因此签名级检测不会漏掉变量带入的假设；若未来语料使用变量，这是已知局限。
- **RH/GRH 已在 Goldbach 主干完成 Lean 证明**（`Main` / `New.grh`、`ResearchSupport.GRH`）；因此 `assumes_grh` / `assumes_rh` 是依赖/导入闭包标签，不是「未证假设」或排除理由。`exclude_grh=true` 仍是可显式选择的 GRH-free 视角过滤（返回案例必满足 `unconditional=true` 且三个假设标记均为 `false`），但不再作为默认值或正确性红线。

### 3.4 20 类技法指纹与 9 类证明角色

- 词法特征：把声明块（签名 + 证明体）、所在 `namespace` 与相对模块路径拼在一起，规范化为“小写、以空格分隔的 camelCase / snake_case 子词串”（例如 `HeathBrown_decomp` → ` heath brown decomp `）；规则匹配整词或相邻子词对。把命名空间与模块路径纳入证据源是有意为之：技法命名模块（如 `LargeSieveDispersionKit`）中的引理会继承该技法标签，提高召回，但也会让同文件的基础辅助引理带上该标签（已知的精度代价）。
- 20 类技法（`TECHNIQUES`，输出按此顺序）：`vaughan_decomp`、`heath_brown_decomp`、`harman_buchstab`、`selberg_sieve`、`large_sieve`、`bilinear_dispersion`、`trilinear_dispersion`、`halasz_montgomery`、`schur_l2_duality`、`kloosterman_weil`、`siegel_walfisz_major_arc`、`minor_arc_energy`、`abel_summation`、`mobius_inversion`、`gcd_slice_reflection`、`covering_system`、`zero_density`、`smooth_numbers`、`expander_spectral`、`character_sum_pv`。规则示例：`large_sieve` 需相邻子词 `large sieve`（或单词 `largesieve`）；`bilinear_dispersion` 需 `bilinear` / `dispersion` / 相邻 `type ii`（`TypeII`）等；`zero_density` 需 `zero density` / `zerodensity` 短语（不再被任意 `zero` + `density` 误触发）；`covering_system` 需 `covering system` / `coveringsystem` 或 `covering` 搭配 `congruence` / `moduli` / `residue`。每条案例可有多个技法标签，输出按 `TECHNIQUES` 顺序排序。
- 9 类 `proof_role`（每条案例恰好一个，按优先级）：`obstruction_certificate` → `distribution_level` → `reflected_correlation` → `l2_energy_bound` → `sieve_lower_bound` → `sieve_upper_bound` → `exponential_sum_cancellation` → `identity_regroup` → 兜底 `helper_lemma`。若干角色也参考技法标签（如 `siegel_walfisz_major_arc` / `zero_density` → `distribution_level`，`gcd_slice_reflection` → `reflected_correlation`，`selberg_sieve` / `harman_buchstab` → 筛法界，`kloosterman_weil` / `halasz_montgomery` → 指数和抵消）。

### 3.5 规范 JSON 与全局 SHA-256

索引顶层字段：`schema_version`（1）、`generator`（`pm-success-miner`）、`generator_version`、`corpus`（扫描/索引/排除/不可读文件数、字节数、声明数、无条件/条件数、三假设计数、按来源统计 `sources`、20 技法计数 `technique_counts`、9 角色计数 `proof_role_counts`）、`assumptions`、`cases`（按 `(corpus_source, file_path, line_no, decl_name)` 排序；每条案例 ID 为 `sc-` + `sha256(corpus_source \n file_path \n line_no \n decl_name)` 前 16 个十六进制字符）、`technique_inverted_index`（技法 → 升序案例下标数组）、`cooccurrence`（`bigrams` / `trigrams`：全部非零组合，按计数降序、再按技法名典序）、`canonical_sha256`。

`canonical_sha256` 的定义：把索引序列化为紧凑 JSON，并将 `canonical_sha256` 字段替换为空串（即 `"canonical_sha256":""`）后对整段字节取 SHA-256。`SuccessIndex::verify()` 用同一算法重算比对；`from_path` / `from_json_str` 加载时强制校验 `schema_version` 与摘要，字节漂移即拒绝。案例顺序、技法顺序、imports 排序去重、`BTreeMap` 键排序、六位小数评分取整共同保证同一输入两次运行字节一致。

## 4. 真实语料实跑（2026-12-15）

环境：Windows x64，release 构建（`cargo build --release -p pm-success-miner`，GNU toolchain 1.100.1 + `rust-lld`，w64devkit PATH，`CARGO_TARGET_DIR=D:\哥德巴赫\scratch\r6_target_e2`）。语料：`goldbach-w2/lean/Conjectures`（2,946 文件）+ `goldbach-w2/lean/ResearchSupport`（797 文件）+ `toolkit-fork/lean`（607 文件）。

| 指标 | 实测值 |
|---|---|
| 扫描 `.lean` 文件 | 4,350（全部索引：`files_indexed=4350`） |
| 排除 | `files_excluded_sorry=0`，`files_excluded_axiom=0`，`files_unreadable=0`（真实语料没有注释外的 `sorry`/`admit` 或自定义 `axiom`；排除逻辑由夹具与单测验证） |
| 语料字节 | 94,881,328 |
| 成功 `theorem`/`lemma` 案例 | **77,414**（Conjectures 63,751 / ResearchSupport 7,088 / toolkit 6,575） |
| 无条件 / 条件 | 77,188 / 226 |
| `assumes_grh` / `assumes_rh` / `assumes_eh` | 148 / 78 / 0（三条假设可重叠；本语料无 EH 记号） |
| 索引文件 | 92,055,225 字节（87.79 MiB） |
| 索引 `canonical_sha256` | `2dcd31e69f6926b897743c09fe984e5c1b14e1ea9fd6af28ebaae4eb9156a8ac` |
| 索引文件字节 SHA-256 | `defc3ec34f7c7abfe8043a8851854a8d03050a641ecfc82e0626625808dfc040` |
| 扫描耗时（wall） | **88.219 s**（最终代码 release 实测；进程内 86.997 s；扫描期间本机并行跑 Round 6 其他构建/Lean 任务，CPU 负载 50–100%；同一二进制/语料在不同负载下实测约 58–123 s） |
| 扫描/序列化峰值内存 | 峰值工作集 **337.07 MiB**（353,443,840 字节），峰值提交 389.50 MiB（Windows `GetProcessMemoryInfo` 进程级测量） |
| `mine` 单次耗时 / 峰值 | 约 1.2–1.3 s / 约 378.7 MiB（含加载 92 MB 索引并重算规范 SHA-256 校验） |

索引 87.79 MiB 的主要来源是每条案例都完整保存其文件的 `imports` 列表（1,163,534 次引用，47.7 MB）：`DyadicCellShortPrimeFloor.lean` 等大文件单个声明可达 185 个 import。保留完整列表是为了满足“每条成功声明带 imports 列表”的契约；这是已知的体积代价（上限 256 MiB）。

### 4.1 技法计数（77,414 案例，可多标签）

| 技法 | 案例数 | 技法 | 案例数 |
|---|---:|---|---:|
| `vaughan_decomp` | 2,048 | `siegel_walfisz_major_arc` | 2,697 |
| `heath_brown_decomp` | 63 | `minor_arc_energy` | 70 |
| `harman_buchstab` | 130 | `abel_summation` | 643 |
| `selberg_sieve` | 1,187 | `mobius_inversion` | 203 |
| `large_sieve` | 749 | `gcd_slice_reflection` | 711 |
| `bilinear_dispersion` | 1,085 | `covering_system` | 16 |
| `trilinear_dispersion` | **0** | `zero_density` | 240 |
| `halasz_montgomery` | 168 | `smooth_numbers` | 823 |
| `schur_l2_duality` | 984 | `expander_spectral` | 66 |
| `kloosterman_weil` | 1,484 | `character_sum_pv` | 3,196 |

`trilinear_dispersion` 为 0 是真实观察：全语料检索 `trilinear` / `Type III` / `typeiii` 均无命中，当前语料没有三线性色散先例。

### 4.2 角色计数

`helper_lemma` 55,185；`sieve_upper_bound` 6,088；`exponential_sum_cancellation` 4,215；`distribution_level` 3,220；`l2_energy_bound` 3,192；`identity_regroup` 2,198；`reflected_correlation` 1,797；`sieve_lower_bound` 972；`obstruction_certificate` 547。

### 4.3 Top-20 技法组合（2-gram / 3-gram）

2-gram 前 10：`vaughan_decomp + bilinear_dispersion`（624）、`large_sieve + character_sum_pv`（116）、`kloosterman_weil + siegel_walfisz_major_arc`（115）、`vaughan_decomp + character_sum_pv`（111）、`bilinear_dispersion + character_sum_pv`（96）、`siegel_walfisz_major_arc + character_sum_pv`（84）、`abel_summation + character_sum_pv`（81）、`schur_l2_duality + kloosterman_weil`（74）、`large_sieve + kloosterman_weil`（72）、`bilinear_dispersion + kloosterman_weil`（68）；11–20 名为 `siegel_walfisz_major_arc + gcd_slice_reflection`（68）、`selberg_sieve + large_sieve`（64）、`halasz_montgomery + zero_density`（62）、`schur_l2_duality + character_sum_pv`（44）、`harman_buchstab + schur_l2_duality`（40）、`vaughan_decomp + large_sieve`（39）、`kloosterman_weil + gcd_slice_reflection`（36）、`siegel_walfisz_major_arc + abel_summation`（35）、`bilinear_dispersion + gcd_slice_reflection`（32）、`mobius_inversion + gcd_slice_reflection`（29）。

3-gram 前 5：`vaughan_decomp + bilinear_dispersion + character_sum_pv`（49）、`schur_l2_duality + kloosterman_weil + siegel_walfisz_major_arc`（15）、`vaughan_decomp + large_sieve + character_sum_pv`（14）、`large_sieve + bilinear_dispersion + character_sum_pv`（8）、`siegel_walfisz_major_arc + abel_summation + character_sum_pv`（7）。完整 Top-20 见证据报告 `success_corpus_report.md` 与索引 `cooccurrence` 字段。

## 5. 挖掘器（`mine`）

### 5.1 目标画像

- `strong_goldbach_reflected_parity`：强哥猜大位移反射奇偶障碍；RH/GRH 已证可用，显式需要 GRH-free 时才用 `--exclude-grh`。6 条需求：`REQ-REFLECTED-CORRELATION`（`gcd_slice_reflection` + 角色 `reflected_correlation`）、`REQ-VAUGHAN-BILINEAR`（`vaughan_decomp` + `bilinear_dispersion`）、`REQ-LARGE-SIEVE-L2`（`large_sieve` + 角色 `l2_energy_bound`）、`REQ-MINOR-ARC-ENERGY`（`minor_arc_energy` + `halasz_montgomery` + 角色 `l2_energy_bound`）、`REQ-MAJOR-ARC-DISTRIBUTION`（`siegel_walfisz_major_arc`）、`REQ-MOBIUS-PARITY`（`mobius_inversion` + `gcd_slice_reflection`）。
- `blue_linnik_short_shift_minor_arc`：短移位 Linnik 次弧联合峰值；RH/GRH 已证可用，显式需要 GRH-free 时才用 `--exclude-grh`。7 条需求：`REQ-MINOR-ARC-JOINT-PEAK`（`minor_arc_energy` + `halasz_montgomery` + `l2_energy_bound`）、`REQ-SHORT-SHIFT-VAUGHAN`、`REQ-BILINEAR-VARIANCE`、`REQ-SCHUR-L2`、`REQ-REFLECTED-GCD`、`REQ-EXPANDER-SPECTRAL`、`REQ-SMOOTH-SUPPORT`。
- `harman_bilinear_sieve_improvement`：Harman 双线性/三线性筛常数推进；RH/GRH 已证可用，显式需要 GRH-free 时才用 `--exclude-grh`。6 条需求：`REQ-HARMAN-BUCHSTAB-UPPER`（`harman_buchstab` + `selberg_sieve` + `sieve_upper_bound`）、`REQ-BILINEAR-DISPERSION-CONST`、`REQ-TRILINEAR-DISPERSION`（当前语料 0 支撑）、`REQ-DECOMPOSITION-COMPARISON`、`REQ-SELBERG-LOWER-WITNESS`、`REQ-SMOOTH-WEIGHT`。
- 自定义画像 JSON 字段：`name`, `title`, `obstacle`, `target_shift_regime`, `default_exclude_grh`, `techniques: [{technique, weight}]`, `requirements: [{id, description, bridge_lemma, techniques, proof_role?, weight, blocked_route}]`, `supportive_keywords`；未知字段 / 未知技法 / 重复 ID / 非正权重会被拒绝。
- `--exclude-grh` 与画像的 `default_exclude_grh` 取或；三个内置画像的 `default_exclude_grh` 现为 `false`（GRH/RH 已在本地证明，只作依赖标签；显式 `--exclude-grh` 仍可得到 GRH-free 视角）。

### 5.2 评分与迁移缺口

- `technique_coverage` = 案例命中的画像技法权重和 / 画像总权重（0..1）。
- `unconditional_compatibility` = 无条件案例 1.0；否则 `0.4 × 0.8^GRH × 0.7^RH × 0.6^EH`；这是排序偏好，不是「GRH 未证」的判断；`exclude_grh=true` 下带条件标签的案例才不参与 Top-K（默认 false，GRH/RH 标签案例可正常进入榜单）。
- `cooccurrence_salience` = `1 + 0.1 ×` 命中技法 `t` 的加权平均：对每个其他画像技法 `u`，取 `weight(u) × ln(1 + 语料中同时含 t 与 u 的案例数)`，再除以这些权重之和，最后对命中技法取平均（下界 1.0）。
- `score = technique_coverage × unconditional_compatibility × cooccurrence_salience`，六位小数取整；同分按案例 ID 升序。
- 需求审计：对每条需求，在所有带该需求技法（且角色匹配）的案例中区分无条件支撑与条件支撑；`status ∈ {covered_unconditionally, conditional_only, missing}`。
- 可达性：`R0` = 所有需求都有无条件支撑；`R1` = 存在缺失桥梁，但无条件需求加权覆盖 ≥ 0.5（其余桥梁可由可复用组件拼装）；`R2` = 无条件覆盖 < 0.5（核心需求只有条件支撑或完全缺失）。
- 输出 `reusable_components`（每条被覆盖需求：组合标签、无条件支撑数、Top-3 证据 ID）与 `missing_bridge_lemmas`（每条未覆盖需求：桥梁引理、受阻路线、所需技法/角色、支撑等级、条件先例 ID、`reachability_impact`）。
- 每个 Top-K 案例附带自身迁移缺口：满足的需求 ID（`reusable_components`）、缺失需求 ID（`missing_bridge_lemmas`）、需求权重满足比例与单案例 `R0`（满足全部）/`R1`（无条件且满足至少一条）/`R2`。
- 特攻工具提案：对缺失桥梁按（技法集合 + 角色）分组（相同签名的多条需求合并为一条提案，提升“覆盖受阻路线数”）；统计语料中带该组合的案例数 `cooccurrence_count`、无条件/条件部分支撑与 Top-3 证据 ID；`priority_score = blocked_route_weight × (1 + 0.25 × (blocked_route_coverage − 1)) × (1 + ln(1 + cooccurrence_count))`；给出 `reachability_if_built` 与理由。按 `priority_score` 降序、提案 ID 升序。

### 5.3 真实语料挖掘结果（显式 `--exclude-grh --top 15` 的 GRH-free 视角；当前默认已不排除 GRH）

两个目标画像都落在 **`R1`**，且缺失的是同一条组合需求：

| 画像 | 可达性 | 无条件覆盖 | 覆盖/缺失 | 缺失桥梁 | 工具提案 |
|---|---|---|---|---|---|
| `strong_goldbach_reflected_parity` | **R1** | 0.846154（4.4/5.2） | 5 / 1 | `REQ-MINOR-ARC-ENERGY`：`halasz_montgomery + minor_arc_energy [l2_energy_bound]`，支撑 `absent`（条件先例 0，共现 0） | `pt-9aebccdcc72c`，priority 0.8，routes 1，cooccurrence 0，uncond/cond partial 0/0，若建成 `R0` |
| `blue_linnik_short_shift_minor_arc` | **R1** | 0.803922（4.1/5.1） | 6 / 1 | `REQ-MINOR-ARC-JOINT-PEAK`：`halasz_montgomery + minor_arc_energy [l2_energy_bound]`，支撑 `absent`（条件先例 0，共现 0） | `pt-74694f6aeb4a`，priority 1.0，routes 1，cooccurrence 0，uncond/cond partial 0/0，若建成 `R0` |

强哥猜画像已无条件覆盖的组件与证据：`gcd_slice_reflection [reflected_correlation]`（624 条无条件案例）、`vaughan_decomp + bilinear_dispersion`（624 条）、`large_sieve [l2_energy_bound]`（84 条）、`siegel_walfisz_major_arc`（2,697 条）、`mobius_inversion + gcd_slice_reflection`（29 条）。蓝皮书画像已无条件覆盖：`vaughan_decomp`（2,048）、`bilinear_dispersion + large_sieve`（16）、`schur_l2_duality [l2_energy_bound]`（588）、`gcd_slice_reflection + mobius_inversion`（29）、`expander_spectral`（66）、`smooth_numbers`（822，另有 1 条条件先例）。

Top-5 案例（强哥猜画像）：`GoldbachCircleToolkit.small_q_minorArc_scale` 与 `minorArc_shift_lift`（`WeilDispersionKit.lean`，score 0.258684，技法 `bilinear_dispersion, kloosterman_weil, siegel_walfisz_major_arc, minor_arc_energy`）；随后是 `sharp_conductor_block_aux_equal_cutoff_mean`、`OAI.LargePrimeGaps.vaughan_typeII_active_mean`、`vaughan_typeII_active_dyadic` 等 `vaughan_decomp + bilinear_dispersion + character_sum_pv` 案例（score 0.243643）。蓝皮书画像 Top-5：`balancedMinorArcCramerAndFrobeniusDemo`、`BalancedMinorArcGram.bilinear_form_le_l2_mul_frobenius`（score 0.264970）、`small_q_minorArc_scale`、`minorArc_shift_lift`（0.262433）、`OAI.LargePrimeGaps.bilinear_primitive_mean_le`（0.253930）。完整 Top-15、逐条需求审计与全部字段见证据报告 `success_corpus_report.md` 与原始 JSON。

诚实解读：`halasz_montgomery`（168 条）与 `minor_arc_energy`（70 条）各自有大量成功案例，但没有任何一条案例同时带两个技法（因此共现为 0，需求 `missing`、`conditional_support=0`）。这说明成功语料提供了两个“零件”却没有联合峰值的现成先例——这是一个可操作的待开发特攻工具方向，而不是一个已经存在的工具。

## 6. MCP `search_success_cases`

- 注册：`PROVER_TOOLS` 增加 `search_success_cases`（29 项）；`DEFAULT_NATIVE_RUST_TOOLS` 增加同名项（48 项）。所有非验证者成员角色（Prover / Planner / Admin）可见可调用，Researcher 复用 Prover 权限因此同样可用；实例凭据按 Prover 工具规则可调用；受限 `research_session` 与 `research_handoff` 不可见。Schema 与契约见 `docs/INTERFACE_CONTRACT.md` §3。
- 参数：`query`（可选，≤256 字节，全部词命中，匹配声明名/限定名/命名空间/文件路径/签名摘录/技法/角色/来源/imports）、`techniques`（数组 ≤20，须为合法技法名，AND 语义）、`exclude_grh`（默认 false；true 时只返回无条件案例）、`proof_role`（9 类之一）、`target_profile`（3 个内置画像之一，按画像分数排序且只保留至少命中一个画像技法的案例）、`limit`（默认 10，1–50）、`offset`（默认 0，非负）。未知技法/角色/画像、类型错误、越界、超长查询、无字母数字的非空查询均为工具错误（`isError=true`）；嵌入 ProofMesh 凭据的文本由共享校验器拒绝。
- 响应：`available`, `read_only`, `index_source`, `using_builtin_fixture`, `load_warning`, `index_sha256`, `schema_version`, `generator`, `generator_version`, `corpus`, `assumptions`, `filters`, `target_profile`, `total_matches`, `returned`, `next_offset`, `limit`, `offset`, `cases`（案例字段 + `rank`, 启发式 `score`, `matched_techniques`, `matched_query_terms`）, `policy`, `hint`。
- 索引来源：`McpConfig` 构造时读取 `PM_SUCCESS_CORPUS_INDEX`。合法索引（≤256 MiB，规范 SHA 通过）→ `index_source="env:PM_SUCCESS_CORPUS_INDEX"`；未设置 → 内置精选夹具（10 个成功文件、16 条案例、13 无条件 / 3 条件，其中 1 个文件含真 `sorry`、1 个含真 `axiom` 被排除）→ `index_source="builtin_fixture"`；路径不可读/无效 → 回退内置夹具并带 `load_warning`（消息不泄露本机路径）。`McpConfig::with_success_case_index` / `with_success_cases` 供测试显式注入。`pm-host` 全链路测试通过设置 `PM_SUCCESS_CORPUS_INDEX`、经 `load_mcp_config` 与服务真实构造路径验证 env 加载、schema、RBAC、分页与零泄漏。
- 只读：不写任务、租约、失败记录、笔记、工具包；不做网络 I/O；不回退 Python。
- 测试：
  - `pm-success-miner` 25 个单测：注释/字符串屏蔽与换行保持、camelCase/工具词对、点分组件、声明解析、命名空间、imports、`sorry`/`axiom` 排除、GRH/RH/EH 检测、20 技法、9 角色、共现与倒排一致、夹具形状与排除计数、评分/显著度、`exclude_grh` 掩码、分页、确定性字节与 SHA、篡改检测、内置与自定义画像校验与挖掘。
  - `pm-service/tests/mcp_service.rs`：`search_success_cases_is_visible_to_all_roles_and_masks_grh`（Prover / Planner / Admin 三种角色可见、schema、技法过滤 4→3、major-arc GRH/RH 案例 2→0、角色/画像过滤、分页、12 组非法参数）；`search_success_cases_loads_env_index_and_falls_back_with_warning`（env 加载、坏路径回退 + `load_warning`、SHA 一致）；ignored 的 `real_corpus_env_index_smoke`（需 `PM_SUCCESS_CORPUS_INDEX` 指向真实全量索引，显式 `--ignored --exact` 运行；本地已实跑，见证据日志）。
  - `pm-host/src/main.rs`：`host_mcp_success_case_search_chain_loads_env_index_and_masks_grh` 全链路（HTTP `POST /mcp` + Bearer 认证 + 角色裁剪 + env 索引 + `exclude_grh=true` 零泄漏 + 非法技法报错）。

## 7. 已知局限与诚实边界

1. **技法指纹是词法级而非语义级**：识别基于名称/注释外代码中的整词与词对，并吸收模块路径与命名空间。模块内辅助引理继承技法标签，`siegel_walfisz_major_arc` 同时覆盖 “Siegel/Walfisz” 与 “major arc” 机器；这是为了召回率，不代表每个带标签的定理都在数学上使用了该技法。
2. **假设检测只查签名**：节级 `variable` 带入的假设不会被传播（当前语料没有）；证明体里引用 GRH 命名空间不会误触发（如 `GoldbachGRHWindow`），而结论为 `RiemannHypothesis` 的证明会被保守标为条件。
3. **索引体积**：每条案例完整保存 imports，使真实索引达到 87.79 MiB；加载约 1.4 s、峰值约 378 MiB（`mine` 进程，包含校验）。MCP 服务在 `McpConfig` 构造时一次性加载。
4. **扫描耗时**：本机并行负载下最终实测 88.2 s（负载较低时约 58 s，最重时 122.6 s），不是性能基准；内存峰值稳定在约 336–337 MiB（索引进程）。
5. **真实语料无 `sorry`/`axiom` 排除**：排除数为 0，已如实披露；过滤逻辑由夹具（1 个 `sorry` 文件、1 个 `axiom` 文件）与单测覆盖。
6. **`trilinear_dispersion` 0 命中**：当前语料无三线性先例；`harman_bilinear_sieve_improvement` 画像的 `REQ-TRILINEAR-DISPERSION` 若单独挖会如实显示无支撑。
7. **`score` 不是证明质量或真值分数**，只是确定性的检索/排序启发式；所有结果仍需回到 Lean 中验证，案例不是可导入模块或公理。

## 8. 复现

```powershell
# 1) 构建
cargo build --release -p pm-success-miner --offline
# 2) 全量索引（4,350 文件）
& target\release\pm-success-miner index `
  --corpus-root '<corpus-root>/goldbach-w2/lean/Conjectures' `
  --corpus-root '<corpus-root>/goldbach-w2/lean/ResearchSupport' `
  --corpus-root '<corpus-root>/toolkit-fork/lean' `
  --out '<out-dir>/success_corpus_index.json'
# 3) 两个目标画像（显式 GRH-free 视角，Top-15；默认已不排除 GRH）
& target\release\pm-success-miner mine `
  --index '<out-dir>/success_corpus_index.json' `
  --target strong_goldbach_reflected_parity --exclude-grh --top 15 `
  --out '<out-dir>/success_corpus_mine_strong_goldbach_reflected_parity.json'
& target\release\pm-success-miner mine `
  --index '<out-dir>/success_corpus_index.json' `
  --target blue_linnik_short_shift_minor_arc --exclude-grh --top 15 `
  --out '<out-dir>/success_corpus_mine_blue_linnik_short_shift_minor_arc.json'
# 4) 真实全量索引通过 MCP（ignored smoke）
$env:PM_SUCCESS_CORPUS_INDEX='<out-dir>/success_corpus_index.json'
cargo test -p pm-service --test mcp_service real_corpus_env_index_smoke --offline -- --ignored --exact --nocapture
Remove-Item Env:PM_SUCCESS_CORPUS_INDEX
```

证据文件（`<out-dir>/`）：`success_corpus_index.json`、`success_corpus_mine_strong_goldbach_reflected_parity.json`、`success_corpus_mine_blue_linnik_short_shift_minor_arc.json`、`success_corpus_report.md`、`success_corpus_hashes.txt`、`r6_success_index_stdout.log` / `r6_success_index_measure.json`、`r6_success_mine_strong_*`、`r6_success_mine_blue_*`。

## 9. 线上数据源只读检查（#725 1A/1D）

`search_success_cases` 的线上验收不能只看请求成功：内置 12 文件夹具会在
`using_builtin_fixture=true`、`index_source=builtin_fixture` 时正常返回，真实索引漏配
或损坏时也可能回退。用 `pm-service` 的 `research_readonly_check` example 同时核对
`index_source`、`using_builtin_fixture`、`load_warning`、`index_sha256`、文件/声明计数
和已知只在全量语料中存在的声明；它也会一并调用工具目录、障碍账本和任务/探索只读
接口，给出机器可读报告。完整命令、字段判定和故障处理见
[STAGE1_READONLY_CHECK.md](STAGE1_READONLY_CHECK.md)。
