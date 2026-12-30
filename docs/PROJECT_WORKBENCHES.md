# 项目与研究台试点（#886）

在同一合成项目内，成员提交 725 报告，另一名成员人工接受，规划者引用该版本创建 Lean 工作。**人工接受只允许引用。** 工作和交付的 `verification_status` 均为 `unverified`，`evidence_level` 保留作者声明。本节演示关闭自动派发时的行为。配置[独立 Verifier](VERIFIER_DELIVERY.md) 后，可按清单请求外部验证。验证不会触发官方提交。

本试点使用[固定版离线契约](https://github.com/ProofMesh-org/ProofMesh/tree/0cfb48a51b2530fabc98b724879ae20004875bc5/contracts/workbench-v1)的清单。研究台经 Host 操作，不能直连 PM 库。项目/研究台相关迁移（`proofmesh/schema/sql/migrations/` 下的 0016、0018、0023、0024、0028、0031 等）增设项目、可见性、`pm_knowledge_entries`、`pm_work_sources`、`pm_delivery_verifications` 与 `pm_project_dispatch_guards`，沿用 v3 写入路径，无须导入 725-dev 数据。

## HTTP 契约

试点默认关闭。新版 Host 启动前会检查完整迁移清单（以 `proofmesh/schema/sql/migrations/` 为准），即使关闭试点也要先在测试库运行 `pm-host --migrate`。启用时在 `PROOFMESH_CAPABILITIES` 中加入 `projects`（例如 `PROOFMESH_CAPABILITIES=core,projects`）再启动 Host。以下路径相对 `/api/v4/projects`。只有四个集合读取接口接受下文列出的查询参数。可通过 `Authorization: Bearer <成员令牌>` 或已有成员会话访问；公开项目的只读 GET/HEAD 也允许匿名或未绑定 `pm_web_*` 浏览器会话访问。写入用 `Content-Type: application/json`，请求体上限 128 KiB。成功返回 HTTP 200、JSON 和 `Cache-Control: no-store`（GET/HEAD 另附 `Vary: Authorization, Cookie`）。

- **公开只读与写权限隔离**：项目创建时可传 `visibility`（`private` 或 `public`，缺省为 `private`；存量项目升级迁移 0018 后默认为 `private`）。`public` 项目允许匿名、未绑定 `pm_web_*` 会话或非成员具名用户只读浏览项目摘要、详情、工单、交付与复核历史，摘要与详情继续不返回 `members` 名单；`private` 项目对匿名及非成员从列表隐藏，详情与嵌套路径仍统一返回 404 `project_resource_not_found`。
- **凭据与写操作红线**：全部写接口（创建、绑定、建工单、认领、提交交付、复核、写知识条目）及回执重放均严格要求项目内具名成员与对应角色，公开可见性绝不授予任何写权限，管理员也须属于该项目。无成员 ID 的 Host 凭据、实例凭据、`pmx_*` 委派令牌、仅有验证角色的身份及无效/伪造 Bearer 令牌在公开只读接口上仍一律拒绝。
- 维护期间项目读写返回 503 `host_maintenance`。全局调度处于 `pause` 或 `focus` 时，新认领返回 409 `dispatch_restricted`。项目工作没有 v3 任务身份，与聚焦任务同名也不会取得资格。项目 GET 和 HEAD 计入 Host 读取流量预算（匿名与未绑定会话计入公共预算）。
- 下表的「规划」要求主角色为 `planner` 或 `admin`。创建项目和工作时，`planner` 还须有生效的 `planner_can_create_tasks` 权限，运行时设置优先于 `PROOFMESH_RUST_PLANNER_CAN_CREATE_TASKS`。

| 方法和路径 | 权限和请求体字段 | 成功结果 |
|---|---|---|
| `GET` 根路径 | 公开只读或具名成员 | 所有公开项目及当前成员可见的私有项目摘要（含 `visibility`，不含成员名单） |
| `POST` 根路径 | 规划。传 `project_id, title`，可选 `members` 数组与 `visibility`（默认 `private`） | `project_id, owner_id, visibility` |
| `GET /{p}` | 公开项目可读，私有项目限成员 | `project_id, title, owner_id, visibility, benches[]`，每项含绑定状态及当前 `manifest` |
| `PUT /{p}/benches/{b}` | 具备规划权限的所有者。传 `expected_revision, enabled`，首次必传 `manifest` | `project_id, bench_id, revision, enabled, manifest_version` |
| `GET /{p}/work` | 公开项目可读，私有项目限成员，可选 `claimable=true` | 工作摘要，含锁定的清单版本、当前状态、认领所需的版本与轮次，以及主来源 `source_delivery_id, source_version` 与全部来源 `sources[]`（每项 `delivery_id, version`；完整来源摘要见详情接口） |
| `POST /{p}/work` | 项目内规划。传 `work_id, bench_id, manifest_version, kind, title, spec`，可选 `source` 或 `sources` | `project_id, work_id, bench_id, manifest_version, source, sources` |
| `GET /{p}/work/{w}` | 公开项目可读，私有项目限成员 | 工作详情、锁定的清单、当前 `enabled`、状态、租约、当前版本的 `delivery_id`、主来源 `source`、全部来源 `sources` 和最近 64 条 `events`（按事件 ID 升序） |
| `POST /{p}/work/{w}/claim` | 项目成员。传 `work_version, expected_epoch` | 项目、工作、研究台及清单版本，另含 `work_version, holder_id, lease_epoch, expires_at` |
| `POST /{p}/work/{w}/dispatch-guard` | 项目成员（迁移 0031）。传 `guard_id`（UUID）, `delivery_id, work_version, lease_epoch, manifest_version, bench_id, kind, content_sha256` | `guard_id, active`（`true`）；同参数重放幂等，复用异参返回 409 |
| `POST /{p}/work/{w}/dispatch-guard/release` | 项目成员（迁移 0031）。传 `guard_id`（UUID） | `guard_id, active`（`false`）；先于获取到达时安装永久墓碑 |
| `POST /{p}/work/{w}/deliveries` | 有效租约持有者。传 `work_version, lease_epoch, request_id, kind, input_fingerprint, config_sha256, evidence_level, content` | 固定回执含项目、工作、研究台及清单版本和 `work_version, lease_epoch, request_id, author_id, delivery_id, version, content_sha256` |
| `GET /{p}/deliveries` | 公开项目可读，私有项目限成员，可选 `pending=true` | 交付摘要，含版本、作者、证据等级、正文摘要、复核状态与 `review_failure_class` |
| `GET /{p}/deliveries/{d}` | 公开项目可读，私有项目限成员 | 报告原文与摘要、输入指纹、配置摘要、证据等级、版本、作者及 `review_status, reviewer_id, review_note` |
| `POST /{p}/deliveries/{d}/review` | 项目内规划，须与作者不同。传 `version, decision, note` | `delivery_id, version, review_status, reviewer_id` |
| `GET /{p}/knowledge` | 公开项目可读，私有项目限成员，可选 `kind, tag, q, limit, after`；`q` 走全文索引，按 `simple` 词典整词匹配标题与正文（`websearch_to_tsquery` 语法），不做子串匹配，标签请用 `tag` 精确过滤 | 通用知识条目摘要列表，含标题、类型、标签、元数据与正文预览 |
| `POST /{p}/knowledge` | 项目内规划。传 `entry_id, kind, title, content`，可选 `tags`、`metadata`（对象） | `project_id, entry_id, kind, title, tags, metadata, created_by`；同 ID 同内容重放一致，异内容返回 409 |
| `GET /{p}/knowledge/{e}` | 公开项目可读，私有项目限成员 | 通用知识条目全文与元数据 |

### 从项目列表开始

具名成员可从以下请求开始，不需要预先交换项目、工作或交付的 ID。示例假设返回项目 `alpha`。复核使用项目内另一名有规划权限的成员身份。

```http
GET /api/v4/projects?limit=10
GET /api/v4/projects/alpha/work?claimable=true&limit=1
GET /api/v4/projects/alpha/work?claimable=true&limit=1&after=probe
GET /api/v4/projects/alpha/deliveries?pending=true
```

四个集合都返回 `{"items":[…],"next_after":"…"}`。各自按项目、工作、交付或知识条目 ID 在数据库中的升序排列，交付 ID 与提交先后无关。`limit` 默认为 20，范围 1–50。下一页保持相同筛选，将 `next_after` 原值按 URL 参数编码放进 `after`，跳过该 ID 及之前的项。末页返回 `next_after: null`，空页的 `items` 为空数组。每次读取都重新判断当前状态与成员范围，翻页期间可能有项目或工作变化。

- 从项目项读取 `project_id` 与 `visibility`。公开项目对匿名与未绑定会话也可见；私有项目只有所有者和成员能看到。项目列表不返回成员名单，也不提供其他私有项目的数量。
- 工作列表只列摘要。可认领项同时满足 `status=OPEN`、绑定启用和全局调度正常。过期租约显示为开放，原轮次仍保留。`claimable=true` 只返回这些项，省略或传 `false` 读取全部。按 `work_id` 读详情核对 `spec` 与锁定的清单，再将 `work_version` 和 `lease_epoch` 分别填入认领请求的 `work_version`、`expected_epoch`。列表不保留名额，遇到 409 应重读。
- 交付列表默认保留历史版本，`is_current` 标识是否对应当前工作修订。`pending=true` 仅返回当前 `SUBMITTED` 工作中复核状态为 `pending` 的交付。列表不返回正文、请求 ID 或复核说明。复核者按 `delivery_id` 读取正文后带上 `version` 复核，禁止自审。来源可从工作摘要的 `source_delivery_id` 和 `source_version` 回查。所有列表保留原证据等级及未验证状态。
- 复核者确认命题存在反例时，可在 `needs_revision` 的 `note` 中单独填写 `STATEMENT_FALSE`，或用保留前缀 `STATEMENT_FALSE:` 开头并附说明。列表仅对此类交付返回 `review_failure_class="STATEMENT_FALSE"`，其他情况返回 `null`。标记区分大小写，正文中提及该词不计。这个类别表达人工复核结论，与 `verification_status` 无关。
- 知识条目以 `project_id + entry_id` 隔离，所有研究台使用同一组通用字段，不再为 Lean 证明树、工具库或成功案例各建专用接口。`kind` 为 1–64 字符标识符，`title` 最多 512 字节，`content` 最多 64 KiB，`tags` 最多 32 项，`metadata` 为 JSON 对象；`q` 使用 PostgreSQL `tsvector` 全文索引（`websearch_to_tsquery('simple', ...)` 整词匹配标题与正文，不做子串回退），`tag` 精确匹配标签，`kind` 精确匹配类型。列表只返回 512 字符正文预览，全文由详情接口读取。
- 非法游标、超限页长、重复参数、未知参数或在其他集合使用专属筛选返回 400 `invalid_project_query`。详情与写请求仍拒绝查询参数。列表沿用现有项目路由开关、流量预算与 `no-store`，关闭时不会转发到 v3。回退接口版本前先停用列表调用，保留迁移 0016 和全部已存交付。

### 版本与重放

1. 每项目最多**绑定** 32 个研究台。首次 `expected_revision=0`，以后填当前 `revision`，每次成功加一。清单的 `schema_version` 为 1，`bench_id` 与路径一致，项目内同一研究台的同版内容不可变。`work_kinds` 和 `delivery_kinds` 各含 1–64 个对象，`auto_accept_on_verify_pass` 只能省略或为 `false`。创建工作时 `spec` 为对象，`kind` 来自当前清单的 `work_kinds`。后续提交按该工作锁定的 `delivery_kinds` 校验。清单字段的完整校验规则与离线检查命令见下文「清单字段与本地校验」。
2. 新工作为 `OPEN`，`work_version=1`，`lease_epoch=0`。**认领**时用读到的轮次作 `expected_epoch`，每次成功进入 `LEASED` 并将轮次加一。到期后读为 `OPEN`，轮次保留，旧租约失效。租期取 `PROOFMESH_RUST_MCP_LEASE_TTL_SECS`，默认 1800 秒。提交后释放租约，工作变为 `SUBMITTED`，交付 `version` 等于提交时的工作版本，复核状态为 `pending`。
3. **交付**正文最多 64 KiB，Host 按正文 UTF-8 字节计算 `content_sha256`。作者提供 64 个小写十六进制字符的 `config_sha256`。同一项目、工作、作者和 `request_id` 下，提交字段相同即返回原回执，即使复核已结束。更改字段返回冲突。查询最新状态请用 GET。
4. **复核**决定 `accepted` 使工作进入 `ACCEPTED`。`needs_revision` 将工作版本加一并重新开放，保留旧交付，下一次提交须换请求 ID。相同复核者、版本、决定和说明可重放。
5. **引用**可用单来源简写 `source={delivery_id,version}`，或用 `sources=[{delivery_id,version},…]` 引用多个来源；两者互斥，最多 64 项且不得重复，所有来源必须属于同项目且已接受并精确匹配版本。相同创建者以同一工作 ID 和相同字段重放只建一次；一个已接受交付可扇出创建多个不同 `work_id` 的子工作（如骨架拆解），一个工作也可引用多个已接受交付（如子证明合并）。读工作详情可从 `sources` 取得全部原项目、工作、交付版本、内容摘要、证据等级及复核者，`source` 保留首个来源以兼容旧调用方。

### Runner 人工复核与自动验证

规划者在创建工作时设置 `spec.runner_verification`，交付正文不能更改该选择。此设置只控制非 Lean 的 Runner 验证。

| 工单设置 | 新交付的处理 |
| --- | --- |
| `"manual"` | 接收节选，供成员人工复核。保留 `unverified`，不创建 Runner 派发记录。 |
| `"automatic"` | 建单时检查冻结规格、后台任务及清单中至少一个可路由的 Runner 主能力。提交时按实际交付种类复查主能力、项目通道、研究台启用状态和正文输入。 |
| 省略 | 沿用原有清单行为。若有主能力，仍可创建待派发记录。缺通道时可能等待，组装缺项时可能跳过。 |

以下合成工单的 `spec` 配合主能力为 `sample:holdout-check` 的交付种类。提交的 `content` 字符串应含 JSON 对象，例如 `{"candidate":{"n":2}}`。

```json
{
  "runner_verification": "automatic",
  "runner_v1": {
    "runner_kind": "sample_probe",
    "timeout_secs": 30,
    "resource_limits": {"max_memory_mb": 256, "max_cpus": 1, "max_output_bytes": 65536},
    "params": {},
    "content_param_key": "candidate"
  }
}
```

若适配器支持已冻结的相对路径，可在建单时改用 `"params":{"candidate_path":"fixtures/sample.json"}` 并省略 `content_param_key`。这时可提交节选。Host 不读取执行端文件，路径可用性由执行端核对。正文只可提供所声明的参数，不会覆盖已冻结参数。

| 错误 | 处理方法 |
| --- | --- |
| 400 `invalid_runner_verification` 或 `runner_v1_required` | 使用上表的模式值，为自动工作填写完整的 `runner_v1`。 |
| 400 `runner_content_param_missing.candidate` | 按错误末尾的键名提供非空值。缺键和 JSON `null` 都会失败。 |
| 409 `runner_auto_capability_missing` | 使用带非 Lean `auto_verify_capability` 的交付种类。附加 `capabilities` 不参与自动路由。 |
| 409 `runner_background_tasks_disabled` 或 `runner_route_missing` | 请管理员检查后台任务，以及受信主通道或 `PM_VERIFY_RUNNER_LANES` 中与项目和主能力均匹配的通道。 |
| 409 `bench_paused` | 研究台恢复后重试。 |

预检只检查提交时的配置和输入，不探测在线容量。失败不消耗原租约，租约仍有效时可补齐内容重交。成功后用 `GET /api/v4/projects/{p}/deliveries/{delivery_id}` 查看显式选择的 `runner_verification`。自动交付还返回 `runner_dispatch_state` 和 `runner_outcome`。先等到 `completed` 并核对结果，再完成独立人工复核。Runner 返回 `passed` 时，`verification_status` 仍为 `unverified`。

**历史交付**保留原回执。重发相同请求只返回原回执，已跳过的交付不会自动重跑。开启通道前先核对已有待派发项，它们仍可能被原协调器选中。若旧工单只缺正文输入，可由另一名复核者退回 `needs_revision`，再按新版本认领并用新 `request_id` 提交。若需变更冻结规格、模式或清单，请用新的 `work_id` 建单，明确选择自动验证后重新认领和提交。

### 清单字段与本地校验

绑定请求按下列规则校验 `bench.json`，与 workbench-v1 契约一致：

- 顶层只允许 `schema_version`、`bench_id`、`version`、`display_name`、`work_kinds`、`delivery_kinds`；出现其他字段时由 JSON 解析返回 400 `invalid_project_json`。`schema_version` 必须为 1；`bench_id` 与 `version` 须为合法标识符（1–128 个 ASCII 字母、数字或 `-_:.`，且不得为 `.` 或 `..`），其中 `bench_id` 须与绑定路径一致，`version` 不能是纯零版本（`0`、`0.0`、`0.0.0` 等仅含 `0` 与 `.` 的值均拒绝）；`display_name` 须为 1–128 个非控制字符（不可全为空白）。
- `work_kinds` 与 `delivery_kinds` 各含 1–64 项，键为上述标识符，值为对象。`work_kinds.<kind>` 只允许可选的 `label`。`label` 若出现，须为 1–128 个非控制字符（不可全为空白）；省略 `label` 的旧清单（如 `{}`）仍可绑定。
- `delivery_kinds.<kind>` 可声明 `auto_verify_capability`（标识符）、`capabilities`（标识符数组，最多 64 项，不得重复，也不得重复 `auto_verify_capability`）与 `auto_accept_on_verify_pass`（只能省略或为 `false`）。允许的能力集合为 `auto_verify_capability` ∪ `capabilities`。只有主能力用于自动派发，验证不会自动接受交付。缺省能力字段的旧清单仍可绑定。
- 种类条目内的其他字段或上述字段类型不符时返回 400 `invalid_project_request`。

不启动 PostgreSQL 或 Host，也能用同一个校验器（`pm-domain` 的 `BenchManifest`）离线检查清单：

```bash
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-bench-manifest -- path/to/bench.json
```

成功退出码为 0，stdout 输出排序后的 JSON 摘要（`bench_id`、`version`、`work_kinds`、`delivery_kinds`、`capabilities`）；校验失败或文件超过 128 KiB 退出码为 1，stderr 指明具体原因；用法错误退出码为 2。清单的 `bench_id` 与计划绑定名称不同时，用 `--bench-id` 按 `PUT /{p}/benches/{b}` 的路径语义检查：

```bash
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-bench-manifest -- --bench-id parity-725 path/to/bench.json
```

### 常见失败

业务错误返回 JSON，例如 `{"error":"stale_work_or_lease"}`。发生版本冲突先读回当前状态，勿自动换键重提。

| HTTP | 含义或错误值 |
|---|---|
| 400 / 413 / 415 | 查询参数、未知请求字段或参数非法分别见 `unexpected_query`、`invalid_project_json`、`invalid_project_request`。超限为 `project_body_too_large`，非 JSON 为 `expected_json` |
| 401 / 403 | 缺失或无效凭据，或身份与权限不足，如 `named_member_required`、`planner_creation_disabled`、`project_owner_required`、`self_review_forbidden` |
| 404 | 项目外成员与不存在的资源同为 `project_resource_not_found`。路由关闭或未知路径为 `project_route_not_found` |
| 409 | 绑定与准入冲突包括 `binding_revision_changed`、`manifest_version_immutable`、`manifest_changed`、`bench_paused`、`unsupported_work_kind`、`unsupported_delivery_kind` |
| 409 | 工作、交付及知识条目冲突包括 `work_not_claimable`、`stale_work_or_lease`、`request_id_conflict`、`delivery_version_changed`、`delivery_already_reviewed`、`accepted_source_version_required`、`work_id_conflict`、`knowledge_entry_conflict` |
| 500 / 503 | `internal_error`、`host_maintenance` 或 `project_service_unavailable` |

## 在临时 PostgreSQL 16 上复现

从仓库根目录运行，需 Rust 工具链、Bash、PostgreSQL 16 和 `pg_virtualenv`。命令创建临时集群，退出时自动清理。`PROOFMESH_REQUIRE_PG_TEST=1` 防止漏配数据库时跳过测试。

```bash
pg_virtualenv -v 16 -t bash -eu <<'SH'
export PROOFMESH_DATABASE_URL="postgresql://${PGUSER}:${PGPASSWORD}@127.0.0.1:${PGPORT}/${PGDATABASE:-postgres}"
export PROOFMESH_REQUIRE_PG_TEST=1
cargo test --locked --manifest-path rust/Cargo.toml -p pm-data --test pg_projects
cargo test --locked --manifest-path rust/Cargo.toml -p pm-host --test project_workbenches
SH
```

- [PG 集成测试](../rust/crates/pm-data/tests/pg_projects/main.rs) 从旧版 schema 升级并重跑迁移，检查全局调度、维护开关、并发认领、租约过期、清单更新期间的重放、复核退回，以及事件写入失败时交付与租约一起回滚。
- [HTTP 黑盒样例](../rust/crates/pm-host/tests/project_workbenches/main.rs) 在 `alpha` 和 `beta` 分别绑定 [725](../rust/crates/pm-host/tests/fixtures/bench-725.json) 与 [Lean 4](../rust/crates/pm-host/tests/fixtures/bench-lean4.json) 清单。`Author` 在 `alpha` 认领 `probe`，725 升版并暂停后仍按 0.1.0 提交 `probe_report`。`Plan` 接受后引用回执中的 `delivery_id` 和 `version` 创建 `theorem`，并验证同一交付可扇出多个子工作、多来源合并工作可读回全部已接受来源。读 `/alpha/work/theorem` 应见 `OPEN`、`unverified` 和原始证据等级 `numerical`。暂停期间 `Ada` 可继续认领 Lean 任务。通过 `beta` 读取或引用同一交付均返回 404。

### 用新清单接入第三台

同一个 Host 进程接着运行[第三台黑盒用例](../rust/crates/pm-host/tests/project_workbenches/third_manifest.rs)。它在运行时生成台名、工作种类与交付种类，只向 `alpha` 注册合成的行计数研究台。`Author` 认领并提交计数报告，`Plan` 复核。暂停第三台后，新建与新认领均返回 `bench_paused`，原请求仍能读回同一回执。Lean 台可以引用已接受版本，`Ada` 从新工作回查原文、摘要与复核人，证据仍是 `observation / unverified`。`beta` 不能引用该报告。

这个用例只使用既有项目 HTTP 契约和临时数据，无需注册新的 Host 处理器、执行迁移或重启进程。它验证清单接入与数据流，未执行 Lean 证明。

### 复现研究台输入

黑盒测试内置[一份 725 数值实验节选](../rust/crates/pm-host/tests/fixtures/bench-725-report.json)，常规 CI 无需其他仓库。固定提交号以 [workbenches-v1.json](../tests/cross_repo/workbenches-v1.json) 为唯一真相源（当前 `bench_725.commit` 为 `707c3d8a5f79c2745348ef0d74fe6ad96c7258f3`）。可在 Linux x86_64 上按该提交将 `ProofMesh-Bench-725` 检出到同级目录，在 PM 根目录用 Bash 和 jq 比对：

```bash
set -eo pipefail
lab=../ProofMesh-Bench-725
test "$(git -C "$lab" rev-parse HEAD)" = "$(jq -er .bench_725.commit tests/cross_repo/workbenches-v1.json)"
cmp "$lab/bench.json" rust/crates/pm-host/tests/fixtures/bench-725.json
cargo run -q --locked --manifest-path "$lab/rust/Cargo.toml" -p pm-parity-lab -- \
  run "$lab/rust/crates/pm-parity-lab/tests/fixtures/reflection_small.v02.json" \
  --max-n 1006 --split explore --timeout-secs 10 |
  jq -S '{candidate_id,config_sha256,source_sha256,split,samples:[.rows[].N],
          control_precondition_match,rough_control_verdict,proof_status,
          deduction,missing_inputs,report_sha256}' |
  cmp - rust/crates/pm-host/tests/fixtures/bench-725-report.json
```

样例的 `input_fingerprint` 取 `sha256:<config_sha256>`，其中 `config_sha256` 按研究台规范化换行后的输入计算。`report_sha256` 是研究台内部的完整报告摘要，PM 回执里的 `content_sha256` 是本次提交的节选正文（含末尾 LF）的摘要。该实验记录了负面结果，接受报告只表示认可这份记录。

### 四仓跨仓联调回归（P0-E）

版本化跨仓固定输入（725、Lean 4 与独立 Verifier 提交号、清单摘要与期望报告摘要）位于 [tests/cross_repo/workbenches-v1.json](../tests/cross_repo/workbenches-v1.json)。单命令回归脚本 [scripts/e2e_project_workbenches.py](../scripts/e2e_project_workbenches.py) 会在空 PostgreSQL 16 上依次完成迁移、双绑定、独立进程运行 725（含 `delivery_recovery` 预写 outbox 与两类崩溃点补偿回归）与 Lean 4（含 `verify_source` / `build_decomposition_draft` / `build_leaf_draft` / `check_receipt_work_version` 守卫）、24 路并发重放、非作者复核、引用建单、暂停源台、独立 `ProofMesh-Verifier` 离线队列与反伪造通过检查、路由关闭/恢复以及 1 字节清单/正文篡改负向检测：

```bash
cargo build --locked --manifest-path rust/Cargo.toml -p pm-host --bin pm-host
python3 scripts/e2e_project_workbenches.py \
  --host rust/target/debug/pm-host \
  --bench-725 ../ProofMesh-Bench-725 \
  --bench-lean4 ../ProofMesh-Bench-Lean4 \
  --verifier ../ProofMesh-Verifier
```

默认要求两个研究台和传入的 Verifier 的 HEAD 与固定版本一致，工作区没有暂存、未暂存或未跟踪的改动（Git 忽略的文件除外）。仅本地排查可用 `--allow-unpinned` 跳过这两项检查。两份清单、报告、Lean 分解草案和叶子草案仍须通过摘要核对。

每次运行，PM 都为来源交付生成新的 UUID。脚本先核对两份草案的原始字节摘要和 `source.delivery_id`，再仅将该编号替换为全零 UUID，比对固定的模板摘要。子目标、胶水、来源正文摘要和末尾换行均参与比对。实际提交及核对回执使用原文。

CI 用同一份 Host 和三个固定版本的外部仓库，在两个空 PostgreSQL 16 数据库各跑一遍。每轮都检查工作事件的种类和顺序、来源字段以及路由恢复后重放的回执与工作快照。两份去敏 JSON 保存到 `workbench-cross-repo` 构件，保留 14 天。若比对失败，已生成的结果仍会上传。

本地复跑时，请从同一 PM 检出版本按上面的命令构建 Host，准备两个不同的空库。把连接串分别放入 `FIRST_TEST_DSN` 和 `SECOND_TEST_DSN`，只用于本次测试。也可以两次都省略 `--database-url`，由脚本为每轮启动独立的临时容器。

```bash
common=(
  --host rust/target/debug/pm-host
  --bench-725 ../ProofMesh-Bench-725
  --bench-lean4 ../ProofMesh-Bench-Lean4
  --verifier ../ProofMesh-Verifier
)
python3 scripts/e2e_project_workbenches.py "${common[@]}" \
  --database-url "$FIRST_TEST_DSN" --output-json first.json
python3 scripts/e2e_project_workbenches.py "${common[@]}" \
  --database-url "$SECOND_TEST_DSN" --compare-with first.json --output-json second.json
```

`--compare-with` 要求固定版本、干净的外部工作区和离线 Verifier。每轮先验证草案，再跨轮比较全部字段。仅在比较时剔除 `theorem.lean4_draft_sha256` 和 `theorem.lean4_leaf_draft_sha256`，两份原文摘要仍保存在各轮结果中。两份模板摘要、PM 检出版本、三个外部提交、证据等级和离线结果均须一致。草案保持 `pending / unverified`，离线 `not_run` 不代表证明通过。

路由恢复后，在同一 Host 恢复 725，再暂停目标台 Lean。Lean 新建与认领应返回 409 `bench_paused`，725 先前被拒的新建请求可成功并取得首份租约。暂停期间和恢复后都重放原草案，逐项核对回执、工作事件、引用、草案和 725 交付。恢复后再认领暂停前的等待项，租约轮次应为 1。两轮都须记录 `checks.lean_pause_and_resume=true`。旧版结果缺少此项，升级脚本后须从两个空库重新生成。

独立跨仓 CI 见 [.github/workflows/workbench-cross-repo.yml](../.github/workflows/workbench-cross-repo.yml)（常规主仓 CI 仍保持零外部研究台编译依赖）。

## 暂停、回滚与恢复

1. **暂停单个研究台**前先 GET 项目。若 `parity-725` 的 `revision` 为 1，所有者向 `/{p}/benches/parity-725` PUT `{"expected_revision":1,"enabled":false}`。新建和认领返回 409 `bench_paused`。已有有效租约仍可提交，历史引用仍可读，其他绑定照常工作。若最新修订号为 2，PUT `{"expected_revision":2,"enabled":true}` 即可恢复。
2. **关闭整个试点**时保留当前 Host 和所有已应用的迁移，从 `PROOFMESH_CAPABILITIES` 中移除 `projects`（例如改回 `PROOFMESH_CAPABILITIES=core`）后重启 `pm-host`。检查项目路径返回 404 `project_route_not_found`，再核对原有核心读写。保留迁移记录、清单、交付和事件，不删表、不执行旧版迁移。恢复时重新在 `PROOFMESH_CAPABILITIES` 中加入 `projects` 并重启，读回项目、工作和租约再继续。若需切换二进制，另见 [Host 回滚演练](host-rollback.md)。

### 独立 Verifier 离线对拍

v4 迁移 0026 已删除 `public_verification_jobs` 和 `verification_jobs`。迁移 0028 引入 MCP 派发记录 `external_verification_jobs` 与项目交付记录 `pm_delivery_verifications`。历史 `enqueue_no_worker_bridge` 不可用离线回执补签。受信执行、项目灰度和回滚见 [独立 Verifier 项目派发](VERIFIER_DELIVERY.md)。以下步骤只验证离线队列。

默认关闭。管理员先按 [跨库固定版本](../tests/cross_repo/workbenches-v1.json) 构建独立仓库的 `pm-verifier-contract`，在受控目录准备仅本人可写的 scope.json 和专用队列目录。配置决定读取凭据的目标和运行的程序，只能使用本机管理员核准的文件。每份配置限定一个项目、研究台、能力和环境。

```json
{
  "host": "http://127.0.0.1:8788",
  "project_id": "alpha",
  "bench_id": "lean4-proof",
  "capability": "lean4:l1-glue",
  "environment_id": "offline-v1",
  "verifier": "/opt/verifier/pm-verifier-contract",
  "state_dir": "/var/lib/verifier/shadow-alpha"
}
```

通过环境注入仅有目标项目读取权限的 `PM_SHADOW_TOKEN`，将 `DELIVERY_ID` 设为待复核或已接受的当前交付。公网只允许 HTTPS，HTTP 只用于回环地址。

```sh
cargo build --locked --manifest-path rust/Cargo.toml -p pm-tools --bin verifier-shadow
rust/target/debug/verifier-shadow enqueue scope.json "$DELIVERY_ID"
rust/target/debug/verifier-shadow status scope.json "$DELIVERY_ID"
```

两条命令均重新读取交付与工单，核对启用状态、版本、能力和正文摘要。队列只接收 11 项绑定字段，不接收正文或 Host 凭据。首次入队返回 enqueued，重跑同一请求返回 replayed。若命令超时，先查 status，再用相同配置重试。摘要冲突、过期版本或暂停时停止该项对拍并保留记录。

独立队列由单独的执行者领取和完成。status 读取队列快照，完成时比对请求和末次租约，只接受非可信 not_run 或 infra_fault，始终输出 unverified。队列完成不代表 Lean 编译通过。停止调用即可回滚，无需改 Host 配置、重启或迁移数据库。留存队列供审计。

跨库 CI 用两个工作台验证重放、摘要冲突、超时换租、基础设施故障重排、旧回执拒绝及独立程序缺失，最后核对 PM 工单未变。独立的 `trusted-lean-lanes` 作业在临时 PG16 上验证六档派发和回执。生产使用的 Worker 版本由发布流程单独固定。
