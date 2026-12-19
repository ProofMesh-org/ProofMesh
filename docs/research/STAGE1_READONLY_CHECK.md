# #725 1A/1D 只读研究数据检查

`pm-service` 的 `research_readonly_check` example 给 Agent 和运维一条可重复执行的
只读检查路径：输入真实 `task_id`、查询词和可选路线范围，调用现有 MCP 工具并输出
简短人读摘要（stderr）与机器可读 JSON（stdout / `--out`）。它不领取、不提交、不委派、
不发布，也不维护第二份目录；所有业务字段原样沿用 MCP 返回。

## 调用

```sh
export PROOFMESH_MCP_URL=http://127.0.0.1:8788/mcp
export PROOFMESH_TOKEN_FILE=/path/to/member.token   # 不要写进仓库或报告

cargo run --locked -p pm-service --example research_readonly_check -- \
  --task-id L-goldbach-blue-linnik-short-two-power-variance \
  --query Vaughan \
  --route-description "reflected Mobius Liouville parity at large even shifts" \
  --parity-class breaks_reflected_hN \
  --shift-regime reflected_all_even_N \
  --out /tmp/proofmesh-725-readonly-check.json
```

`--url` 覆盖 `PROOFMESH_MCP_URL`；凭据用 `--token-file`、`PROOFMESH_TOKEN_FILE` 或
`PROOFMESH_TOKEN`。默认不打印凭据；报告不包含 Authorization 头、token 或本地路径。

## 查询内容

1. `search_success_cases(query, limit=1)`：同时检查 `using_builtin_fixture`、
   `index_source`、`load_warning`、`index_sha256`、`corpus.files_scanned` 和命中数。
2. `search_toolkit_catalog`：全局、带真实 `task_id`、以及额外 `only_importable=true`
   三组；保留 `revision`、`available`、`total_matches`、`next_offset`，以及条目的
   `importable_in_task`、`signature_index_ready`、`verifier_ready_observed`、
   `verifier_ready`、`reuse_mode`、`preconditions`、`assumes_grh`。
3. `check_route_barriers`：用路线描述及可选作用域查询，保留扫描数、账本固定提交、
   快照散列、作用域过滤数、`red_flag` 和命中。
4. `get_task_summary` 与 `list_exploration`：只读检查当前身份可见性；`list_exploration`
   返回空单不等于没有认领权限。报告明确区分 `role_denied`、`empty_or_not_visible` 与
   `error`。
5. `tools/list`：记录 `list_exploration`、`claim_next_exploration`、`claim_exploration`
   和 `delegate_exploration` 是否对当前凭据可见；本工具不调用任何认领/委派写接口。

## 判定字段

- `success_cases.status`：
  - `builtin_fixture_only`：仅内置样例；不能当作真实语料检索结果。
  - `env_index_load_failed`：配置了索引但加载失败，Host 已回退样例（带
    `load_warning`）。
  - `real_index_zero_hits`：真实索引加载成功、本题查询零命中。
  - `real_index_hits`：真实索引加载成功且有命中。
  - `unavailable` / `error`：服务或传输失败；与零命中分开。
  - MCP `isError=true` 统一归为 `error`（保留 `_tool_error_text`），不会被当成可用数据源；
    配置了索引但加载失败并回退样例时，`load_warning` 优先于 `using_builtin_fixture`，
    报告 `env_index_load_failed`，与“未配置索引”的 `builtin_fixture_only` 分开。
- `toolkit_catalog.global.status` / `task.status` / `task_importable.status`：
  `unavailable`（未配置或上游不可用）、`available_zero_hits`、`available_hits`、
  `available_unknown`、`error`。本地目录已配置且存在兼容上游时，带 `task_id` 的查询
  会转发给上游；本地目录未配置时任务查询也返回本地 unavailable。全局查询仍由本地
  快照提供，二者必须分开看。`task_importable` 与全局/任务结果一样保留
  `revision`/`source_repo`/`next_offset` 元数据，用于核对两种任务级查询是否来自
  同一快照；MCP `isError=true` 同样归为 `error`。
- `barriers.status`：`no_barrier_matches_in_scope` 只表示本次作用域未命中，不是数学
  上不存在障碍；`barrier_matches` 必须结合 `filtered_out_by_scope` 与作用域参数解释。
  MCP `isError=true`（例如 `check_route_barriers` 失败）必须报告 `error`，不得落入
  `no_barrier_matches_in_scope`；任务摘要与探索工具错误同样报告 `error`（角色拒绝仍
  单独保留 `role_denied`）。
- `coverage` 把状态拆开：`success_cases_full_corpus` 与
  `success_cases_positive_hits` / `success_cases_zero_hits_in_scope` 分开；
  `toolkit_global_available`、`toolkit_task_available`、
  `toolkit_task_importable_available` 分别记录，`toolkit_task_ready` 要求
  **task 与 task_importable 两者同时可用**（单独一个只记 `partial`），
  `toolkit_task_scope_status` 为 `complete` / `partial` / `unavailable`；
  另有 `barrier_ledger_available`、`task_summary_visible`、`project_entry_visible`。
  `missing_math_tool_conclusion_allowed` 只在**真实索引有正命中**、目录全局与两种任务
  查询、障碍账本、任务摘要都可用时为 `true`；真实零命中只说明所查作用域无命中，
  不能据此说缺少数学工具。旧字段保留作向后兼容诊断。
- `project_entry`（独立于数据覆盖）：调用同一 Host 的只读
  `GET /api/research/projects`，状态为 `visible` / `not_visible` / `unauthorized` /
  `unavailable` / `error`；只展示 `binding_status`、任务绑定和
  `participation_eligibility="not_evaluated"`，`claimable_count=null`。它不把
  “项目页面可见”当成“可领取”，也不把授权不足混入数据源降级。
- `gap_suggestion`（独立于项目参与资格与数据覆盖）：`status` 为
  `blocked_by_authorization` / `blocked_by_data_source` / `blocked_by_zero_scope` /
  `blocked_by_catalog_coverage` / `blocked_by_missing_context` /
  `eligible_for_manual_review`；`automatic_dispatch_allowed` 固定为 `false`。
  即使 `eligible_for_manual_review` 也只表示“可人工复核的缺口建议”，不自动创建任务，
  也不能成为自动发单依据。

`returned_direct_import_candidates` 只计数当前 `task_importable` 返回页（最多取前 20 条）
中 `reuse_mode=direct_import` 的条目，并在 `returned_direct_import_candidates_scope`
标明 `returned_entries_only_not_total_matches`；它不是全部匹配的完整计数，不能据此
推断全目录候选总数。目录命中本身不等于已复用成功，仍需目标环境实际调用并核对验证器/
导入白名单。研究/文献条目与证明导入保持隔离。

## 故障处理

- **HTTP 429 + `compression required`**：生产 `/mcp` 要求压缩响应；本工具固定发送
  `Accept-Encoding: gzip` 并解码。若旧客户端收到该 429，应升级客户端，不要把 429
  当成限流或服务不可用。
- **只有样例**：先检查 Host 进程的 `PM_SUCCESS_CORPUS_INDEX` 是否指向已校验索引；
  未能确认部署配置时，记录 `builtin_fixture_only` 并补部署，不要改写数学结论。
- **目录不可用**：检查 Host 的 `PROOFMESH_TOOLKIT_CATALOG` 是否指向健康快照；
  现有契约要求本地目录可用后，带任务查询才转发兼容上游；本地目录未配置时任务查询
  返回本地 unavailable。
- **权限错误**：`get_task_summary` 对非 Planner 可能返回 `planner role required`；
  这是角色边界，不是任务不存在。`list_exploration` 空单也不代表当前凭据可认领。
- **传输/协议错误**：工具以非零退出停止；检查 URL、凭据有效期和与 Host 版本的
  JSON-RPC 握手。凭据只从环境或文件读取，不要写进命令行历史或报告。
