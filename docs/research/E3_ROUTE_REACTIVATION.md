# E3 · 工具升级或撤回后的旧路线复查建议

状态：纯 domain 规则与合成夹具；本 PR 不接数据库、HTTP、MCP 或通知，也不冒充已经接入 E1/E4 的正式事件流。

关联：#725、#826（E3 第二段）。第一段 Lean 下游复用见 [PR #828](https://github.com/ProofMesh-org/ProofMesh/pull/828)。

## 输入

变更事件（`ToolkitChangeEvent`）：

- `event_id`：事件身份，用于 idempotency；
- `entry_id`、`module`：工具目录条目和它的 Lean 模块；
- `change=updated|retracted`；
- `from_revision`：发生变更的旧版本；
- `to_revision`：更新后的版本；撤回时为 `null`；
- `affected_scopes`：本次变更影响的适用范围集合；
- `changed_declarations`：受影响的精确声明。空集表示模块级变更。

旧路线使用记录（`ResearchRouteToolUse`）：

- `project_id`、`task_id`、`target_version`、`route_id`；
- `entry_id`、`module`、`revision`（路线当时固定的版本）；
- `scopes`、路线当时使用的 `declarations`；
- `evidence_ref`：定位路线证据、回执或讨论的引用。

字段名称和拟用规则已在 [#826 的接口说明评论](https://github.com/ProofMesh-org/ProofMesh/issues/826#issuecomment-7838282802) 中公开，若 E1/E4 的最终名称不同，只需在接线层做字段映射，不影响下面的匹配规则。

## 规则

`pm_domain::research_reuse::reactivation_suggestion(event, routes)` 返回至多一条建议，所有受影响路线都放在 `affected_routes` 中：

1. 事件必须有效：`event_id`、`entry_id`、`module`、`from_revision` 非空；更新必须有一个非空且不同于旧版本的新版本；撤回必须没有新版本。
2. 路线必须有效，并且 `entry_id`、`module` 都和事件完全相同，路线固定的 `revision` 必须等于事件的 `from_revision`。只引用了另一个版本的路线不会被这条事件误报。
3. 路线的 `scopes` 和事件的 `affected_scopes` 必须有非空交集。
4. 当事件的 `changed_declarations` 非空时，它必须与路线实际使用的 `declarations` 有非空交集；为空时按模块级变更处理。空字符串不会参与匹配。
5. 以 `(project_id, task_id, target_version, route_id)` 作为路线的唯一作用域：同名 `route_id` 在不同项目、任务或目标版本下是不同路线，必须全部保留；同一作用域的重复记录只保留一个。结果按这个四元组排序，`matched_scopes` 与 `matched_declarations` 也按稳定顺序排列。受影响的路线记录保留全部定位字段和 `evidence_ref`。
6. 建议的 `suggestion_id` 由 `pm.research_reuse.v1\0event_id` 的 SHA-256 得出，只依赖于事件身份。`ReactivationStore::accept_event` 以该 id 去重：同一 `event_id` 重复投递只保留一条建议，返回 `false` 且不增加条目。
7. `updated` 的建议带 `to_revision=Some(new)`；`retracted` 的建议带 `to_revision=null`，并列出全部受影响的旧路线。建议均标记 `requires_revalidation=true`，`reason` 分别为 `toolkit_updated` / `toolkit_retracted`。

## E4 → E3 字段映射

E4 当前保存的是 `closeout_retrieval::batch::Index::snapshot()` 形态的前后快照（源级 `revision`、按小写入库的 `entries`、`contents[fingerprint]` 与 `provenance`），尚未产生独立事件日志。`pm_domain::research_reuse::toolkit_changes_from_e4_snapshots(previous, next, "toolkit")` 直接消费这两个 JSON 快照并生成 `ToolkitChangeEvent`：

| E3 字段 | 从 E4 快照投影的规则 |
| --- | --- |
| `event_id` | 无原始字段。用 `e4:` + `pm.research_reuse.e4.v1`、源名、旧/新 revision、旧条目身份、旧/新 fingerprint 和 `updated`/`retracted` 的 SHA-256 生成，同一快照对重放得到同一 id。 |
| `entry_id` | 还原行（`contents[fingerprint]` 合并 `provenance`）里的原始 `id`；依次尝试 `id`、`qualified_name`、`decl_name`，最后才用 E4 的查找 key。 |
| `module` | kit 条目的 `import`。 |
| `change` | 旧条目存在、新快照无此条目 → `retracted`；同一 kit 的 fingerprint 不同 → `updated`；只新增、不存在的旧条目不会产生事件。 |
| `from_revision` | 旧快照 `sources[source].revision`。 |
| `to_revision` | `updated` 使用新快照 `sources[source].revision`；`retracted` 为 `null`。若 fingerprint 改变但源 revision 没前进，适配器返回错误而不是造一个无效事件。 |
| `affected_scopes` | `updated` 取旧/新 `applicable_shift_regimes` 的并集；`retracted` 取旧条目的集合。 |
| `changed_declarations` | `updated` 若模块、适用范围（`applicable_shift_regimes`）或 `preconditions` 改变，固定输出空集触发模块级复查；否则取旧/新 `symbols` 的对称差（若符号名集合未变但 fingerprint 改变，对称差为空集，同样自动退化为模块级；在引入逐符号签名散列前，保留符号的签名级变更需由调用方传空集触发模块级复查）；`retracted` 固定输出空集（模块级），避免漏报未列出 `declarations` 的旧路线。 |

适配器只处理 `kind="kit"` 且有 `import` 的条目，其他来源/条目（以及缺少 `import` 的 kit）保留在 E4 索引中但不进入 E3 规则。`contracts/e3/e4-reactivation-contract.json` 是该契约的可复跑夹具：它用 E4 快照相同时的 `sources`/`entries`/`fingerprint`/`provenance`/`contents` 字段表示一次工具更新和随后撤回，并用同名 `route_id` 跨项目/任务/目标版本的路线验证不会折叠。测试直接调用上面的适配器、`reactivation_suggestion` 和 `ReactivationStore`。

### 跨来源版本复查与完整性护栏

消费方保留连续的 E4 快照时，调用 `toolkit_changes_from_e4_snapshot_history`，按从旧到新的顺序传入旧快照，最后一份是本次变更前的快照。目录在 v1、v2 中都包含同一条目，而 v3 撤回它时，适配器按从旧到新顺序分别生成匹配 v1 和 v2 的事件。条目曾发生变更、消失或遇到非完整快照（`state != "complete"` 或 `sample != false`）时，向前追溯在该处停止。重复快照不会生成重复事件。

`previous` 和 `next` 均须满足 `state == "complete"` 且 `sample == false`（未标记 `subset` / 覆盖缩小）；若快照携带 `index_sha256`，还会先核验其散列。样例、不可用、坏索引和覆盖缩小不会被解释成工具撤回或更新。只有单份旧快照时，`toolkit_changes_from_e4_snapshots` 保留两份快照的用法。

## 交给 E1 或后续消费方的形态

这两段目前不假设 E1 已有可调用的收件箱写入 API。消费方可直接使用 `Vec<ReactivationSuggestion>` 的 JSON 表示（`serde` 已实现）：

1. E4 的 `retrieve` 返回新 `snapshot` 后，把它与上一份快照交给 `toolkit_changes_from_e4_snapshots` 得到事件；
2. 以 E1 提供的路线使用记录作为 `routes`，调用 `reactivation_suggestion` 得到一条事件建议；
3. 后续 E1 收件箱/审计表以 `suggestion_id` 为唯一键插入这条 JSON，并按 `affected_routes` 里的 `project_id`/`task_id`/`target_version` 生成 Planner 待处理项。`ReactivationStore` 已示范同一幂等语义；
4. 消费方只把 `requires_revalidation=true` 的建议作为“请复查”的输入，不自动修改证明树、路线状态或正式采用结论。

## 代码与验证

- 实现：`rust/crates/pm-domain/src/research_reuse.rs`
- 测试：`rust/crates/pm-domain/tests/research_reuse.rs`
- 夹具：`contracts/e3/e4-reactivation-contract.json`
- 测试覆盖：更新时命中正确的旧版本/范围/声明；版本、scope、模块或声明不符时不触发；同一作用域的重复路线不重复，同名 `route_id` 跨项目/任务/目标版本全部保留；撤回定位全部受影响路线且没有替代版本；同一事件重复投递只保留一条建议；非法版本迁移被忽略；E4 快照形状到 E3 输入的投影、重复事件与撤回；建议/去重视图可以 JSON 往返。

隔离环境复跑：

```powershell
cargo test --locked --manifest-path rust/Cargo.toml -p pm-domain --test research_reuse
cargo fmt --manifest-path rust/Cargo.toml --all -- --check
cargo clippy --locked --manifest-path rust/Cargo.toml -p pm-domain --all-targets -- -D warnings
```

本 PR 的 Rust CI 会执行 workspace 级别的格式、clippy 和测试。`tests/research_reuse.rs` 还包含同名 `route_id` 跨项目/任务/目标版本保留，以及 E4 快照夹具到 E3 建议的投影/幂等测试；实际 CI run 与通过输出记录在 PR 正文的“验证”一节。本机 Windows 环境没有 MSVC linker，因此真实编译/测试证据来自 CI，而不是本机自述。

## 边界

- 目前只有纯函数和内存去重视图，没有 PostgreSQL 表、路由或收件箱事件。需要持久化时，把 `suggestion_id` 作为唯一键即可复用同一幂等语义。
- 输入是索引/检索层的变更事件和路线依赖快照；没有真实 E4 事件源之前，测试只用合成事件与公开 Vaughan 条目。
- 该规则只给 Planner 生成复查建议，不自动更改证明树、路线状态或任何正式裁决。
