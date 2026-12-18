# Closeout B · E1 服务端 closeout 交付账本（E1-A）

对应 `#725` / `#826` / `#833`（§1.2、§2.1–§2.5）：把 A 批本地共享账本
（`pm-tools::closeout_ledger`）的交付去重、权威核对与复核审计接入 Host 服务端持久化。
本批在回滚后的 `dev`（`#832`）上基于 `@406464` 的 `dcdc3cc9` 完成安全与并发加固；
收件箱、辅助任务持久化、订阅通知、显式退修链与贡献回执导出在后续 E1-B 批次交付。

## 数据库迁移（`0013` + `0014`）

- **`0013-research-closeout-ledger.sql`（与 `da375c7` 字节完全一致）**：
  由于 staging 在 `#832` 回滚前已运行过原 `0013`，本文件保持 2188 字节原样与校验和
  `59e807349c7f54021efeaeb1560cfce033f92b573f2e7baca9dfb6ea264df203`，避免触发
  `verify_startup_migrations` 的 checksum drift（`Conflict`）。
- **`0014-research-closeout-hardening.sql`（增量加固，兼容全新库与已跑旧 `0013` 的 staging）**：
  - 在 `research_closeout_deliveries` 新增 `direction_sha256`（对既有行以 PG 内置
    `pg_catalog.sha256(convert_to(direction, 'UTF8'))` 零丢失回填），删除基于原始
    `direction` 的 `research_closeout_deliveries_fp_idx`（避免超过 PG B-tree ~2704 字节上限），
    改为 `(project_id, task_id, target_version, direction_sha256, input_fingerprint)` 索引。
  - 新增 `review_version BIGINT NOT NULL DEFAULT 0`（每次复核/撤回状态变更自增 1），
    防止并发 `repair` 与 `disputed` 静默覆盖。
  - 预留可空外键 `supersedes_delivery_id`（`ON DELETE RESTRICT`，禁止自引用）供 E1-B 退修再交链使用。
  - 新增游标分页索引 `(project_id, task_id, delivery_id)` 与
    `(project_id, task_id, member_id, delivery_id)`（替换旧 `member_idx`）。
  - 补齐非空文本、64 位小写十六进制 `direction_sha256`、`jsonb_typeof(event_ids) = 'array'`、
    非负有限时间戳等 `CHECK` 约束；`rcd_attempt_purpose_valid` 以 `NOT VALID` 添加，
    保证所有新写入与更新立即强校验，同时不因 staging 旧 `0013` 期间可能残留的测试行阻塞升级。
    升级后部署负责人可执行：
    ```sql
    SELECT delivery_id, attempt_purpose
    FROM research_closeout_deliveries
    WHERE attempt_purpose NOT IN (
      'new','repair','new_evidence','new_version',
      'independent_reproduce','handover_recovery','recovered_handoff'
    );
    -- 确认无异常旧行后：
    ALTER TABLE research_closeout_deliveries VALIDATE CONSTRAINT rcd_attempt_purpose_valid;
    ```
  - 将 `research_closeout_delivery_events.delivery_id` 外键从 `ON DELETE CASCADE` 改为
    `ON DELETE RESTRICT`，并参照 `0012-internal-score-ledger.sql` 安装
    `BEFORE UPDATE OR DELETE` 与 `BEFORE TRUNCATE` 只追加触发器（均显式
    `SET search_path = pg_catalog, pg_temp`）。

> **重要部署提示**：即使 `PROOFMESH_RUST_ROUTES` **未启用** `research-closeout`，
> `pm-host` 启动时仍会通过 `verify_startup_migrations` 校对所有已声明的迁移版本，
> 因此上线本版本前必须先执行 `pm-host --migrate`。

### 完整回退与数据保留步骤（由部署负责人执行）

1. **停止写入**：先从 `PROOFMESH_RUST_ROUTES` 移除 `research-closeout`（或回滚二进制前先停服）。
2. **导出保留数据**（在目标 schema 内）：
   ```bash
   psql "$PROOFMESH_DATABASE_URL" -Atc \
     "SELECT coalesce(json_agg(t ORDER BY delivery_id), '[]'::json) FROM research_closeout_deliveries t" \
     > closeout_deliveries_backup.json
   psql "$PROOFMESH_DATABASE_URL" -Atc \
     "SELECT coalesce(json_agg(t ORDER BY event_id), '[]'::json) FROM research_closeout_delivery_events t" \
     > closeout_delivery_events_backup.json
   ```
3. **清理对象并删除迁移记录**（单事务）：
   ```sql
   BEGIN;
   DROP TRIGGER IF EXISTS research_closeout_delivery_events_append_only_trigger ON research_closeout_delivery_events;
   DROP TRIGGER IF EXISTS research_closeout_delivery_events_no_truncate_trigger ON research_closeout_delivery_events;
   DROP FUNCTION IF EXISTS research_closeout_delivery_events_append_only();
   DROP FUNCTION IF EXISTS research_closeout_delivery_events_no_truncate();
   DROP TABLE IF EXISTS research_closeout_delivery_events;
   DROP TABLE IF EXISTS research_closeout_deliveries;
   DELETE FROM schema_migrations WHERE version IN (13, 14);
   COMMIT;
   ```
4. 若同时回退代码，移除 `proofmesh/schema/sql/manifest.json` 中 13/14 条目并用
   `pm-schema-bundle` 重新生成 `rust/crates/pm-data/src/schema_bundle.json`。

## 单事务权威校验与并发去重

`record_delivery` 对首次写入在**同一 PostgreSQL 读写事务**内按固定加锁顺序执行
（先 `pg_advisory_xact_lock(hashtext(current_schema() || ':closeout_fp'), hashtext(canonical_json_key))`，
再 `SELECT ... FROM explorations WHERE work_id = $1 FOR SHARE`，与 claim/publish/revoke 无环）：

1. **幂等重放**：同一 `(work_id, epoch, member_id)` 且归一化内容一致直接返回已存回执
   （`duplicate: true`），不因后续交接、租约过期或项目冻结失败；内容不一致返回 409。
2. **目录绑定与子树**：要求 `project.status == "active"`、`binding.enabled == true`、
   `allowed_work_types` 含 `exploration`；非空 `node_scope` 允许列表节点及其同任务后代节点
   （通过 `nodes.parent_node_id` 递归查询）。对非特权调用方，禁用的绑定与未绑定返回相同 403。
3. **工单与方向契约**：`task_id` 与 `version` 必须匹配（旧版本 409）；`direction` 允许最长
   4096 Unicode 字符（上限 16 KiB UTF-8），保留 `\n`/`\t` 并将 `\r\n` 规范化为 `\n` 后去首尾空白，
   与 `explorations.direction` 归一化后比对；同时记录 `direction_sha256`。
4. **租约与事后补录边界**：
   - **路径 A（活跃租约，正式路径首选）**：`status == 'LEASED'`、`epoch == record.epoch`、
     `operator == member_id`、`agent == instance_id` 且 `expires_at > now`。
   - **路径 B（经服务端事件证实的事后补录）**：仅当 `record.epoch <= order.epoch`、
     该 `(work_id, record.epoch)` **不存在** `kind = 'revoked'` 事件、且 `exploration_events` 中
     存在同 `(work_id, record.epoch, operator = member_id, agent = instance_id)` 且
     `kind IN ('handoff', 'complete')` 的事件时放行（兼容先交接或断线后新代次已被他人领走的场景）。
   - 无上述事件时，过期租约、已吊销代次、非 `LEASED` 状态（如 `OPEN`/`FOCUS_PAUSED`）或
     旧代次均返回 409；他人租约/实例不匹配返回 403。
5. **引用事件归属与范围**：`event_ids` 最多 256 个，每个元素必须在 `1..=i64::MAX` 内，
   服务端去重升序存储；事务内校验每个事件均属于同 `(work_id, epoch, operator, agent)` 且
   `kind` 属于成员产出的允许集合（`conjecture`、`observation`、`question`、`checkpoint`、
   `blocked`、`complete`、`handoff`、`claimed`、`candidate`、`draft_check`、`lean_verified`），
   拒绝 `revoked`/`candidate_rejected` 等宿主或前任事件（400）。
6. **实例归属与 `attempt_purpose`**：`instance_id` 必须等于 `member_id` 或以 `<member_id>:`
   开头且后缀非空（403）；`attempt_purpose` 仅接受 7 值白名单：`new`、`repair`、
   `new_evidence`、`new_version`、`independent_reproduce`、`handover_recovery`、
   `recovered_handoff`（400）。
7. **同指纹原子去重**：在指纹 advisory lock 下检查同 `(project_id, task_id, target_version,
   direction_sha256, input_fingerprint)` 且 `status IN ('delivered_pending_review', 'accepted')`
   的记录（并比对原文 `direction`）。普通 `new` 被阻断返回 409；显式 purpose（`repair`、
   `new_evidence`、`new_version`、`independent_reproduce`）及同 `work_id` 的
   `handover_recovery` / `recovered_handoff` 放行。对非特权调用方，若冲突记录属于他人，
   错误原因中隐藏对方的 `work_id`/`epoch`/`member_id`。

## 权限矩阵与防探测

| 调用方 | 记录交付 | 列出交付 | 去重阻断查询 | 复核/退修/争议 | 撤回 |
|---|---|---|---|---|---|
| 未认证 | 401 | 401 | 401 | 401 | 401 |
| verifier-only / Prover 实例凭据 | 403 | 403 | 403 | 403 | 403 |
| 静态无 `member_id` 管理员凭据 | 403（需成员身份） | 全任务范围 | 可查 | 403（需成员身份） | 403 |
| 普通成员 `M` | 仅以 `M` 及其名下实例写入 | 仅本人回执 | 可查（他人信息脱敏） | 他人回执统一返回 **404**；自审 403 | 仅 `M` 自己的交付 |
| Planner / Admin（含 `member_id`） | 同成员 | 全任务范围 | 可查 | 可复核他人交付并裁决 `disputed`；自审 403 | 仅作者 |

- **可见性一致**：在显式复核者分配队列（E1-B）上线前，`accepted`/`repair`/`disputed` 仅限
  `planner`/`admin`。非特权成员对不存在或属于他人的 `delivery_id` 调用 `decision` 一律返回相同
  `404 delivery not found`，消除存在性与状态预言机。
- **状态机**：
  - `delivered_pending_review` → `accepted` / `repair` / `disputed` / `retracted`
  - `repair` → `disputed` / `retracted`
  - `disputed` → `accepted` / `repair`（Planner/Admin 裁决）/ `retracted`（作者）
  - `accepted` / `retracted` 为终态（重复决策返回 409）。
- **乐观并发与备注校验**：`decision` 在单事务 `FOR UPDATE` 中校验 `epoch` 以及可选的
  `expected_review_version`、`expected_status`，并将 `review_version` 加 1，同事务返回更新后的
  `delivery` 与完整有序 `events`。`note` 规范化 `\r\n` 为 `\n`、上限 2048 字节、拒绝控制/不可见
  Unicode 欺骗字符，并拒绝包含 ProofMesh 凭据令牌模式（`contains_proofmesh_secret`）的文本。

## HTTP 契约（路由组 `research-closeout`，默认关闭）

- **认证与 CSRF**：支持 `Authorization: Bearer <token>` 或浏览器 `__Host-proofmesh_session` Cookie。
  所有 `POST` 端点均调用 `same_origin` 校验（携带 Cookie 时必须带匹配已配置 Web origin 的单个
  `Origin` 头；纯 Bearer 且无 Cookie/Origin 的 CLI 请求放行）。
- **限流与缓存**：所有响应带 `Cache-Control: no-store`；`GET /deliveries` 及
  `GET/POST /delivery-blocker` 接入既有 `state.traffic.apply` 流量控制。
- **端点列表**（均已登记在 `endpoint_directory()`）：
  - `POST /api/research/closeout/deliveries` — 请求体 `{project_id, task_id, target_version,
    direction, input_fingerprint, attempt_purpose, work_id, instance_id, epoch, event_ids?}`；
    响应 `{delivery, duplicate}`。
  - `GET /api/research/closeout/deliveries?project_id=..&task_id=..[&after_delivery_id=..&limit=..]`
    — `limit` 范围 `1..=200`（默认 200）；响应 `{deliveries, scoped_to_member, has_more,
    next_after_delivery_id}`。
  - `GET /api/research/closeout/delivery-blocker` 与 `POST /api/research/closeout/delivery-blocker`
    — 支持 `direction` 或 `direction_sha256`（两者同传须一致；长方向推荐使用 `POST` JSON 或
    `direction_sha256`）；响应 `{blocked, reason, advisory: true}`。
  - `POST /api/research/closeout/deliveries/decision` — 请求体 `{delivery_id, epoch, action,
    note?, expected_review_version?, expected_status?}`；响应 `{delivery, events}`。

---

## E1-B 扩展账本（迁移 `0015`，`#826` E1 / `#833` §2.7）

在 E1-A（`0013` + `0014`）之上增量追加 `0015-research-closeout-extended.sql`
（校验和 `75998770400392298242a2d04b99fb29ed9334fde6e45612cdc378dd10c3d410`），
仍全部挂载于默认关闭的 `research-closeout` 路由组下（未接线扩展仓库时返回 503）：

- **退修再交链（`supersedes_delivery_id`）**：复用 `0014` 预留列；`POST /deliveries`
  支持可选 `supersedes_delivery_id`，在提交事务内校验其指向**同一成员**在同
  `(project_id, task_id, direction)` 下处于 `repair` 或 `retracted` 状态的交付（否则 409）。
- **显式复核者分配与待审队列（`research_closeout_review_assignments`）**：
  - `POST /api/research/closeout/reviews/assign`（Planner/Admin；禁止分配作者本人；同一 `(delivery_id, reviewer_member)` 活跃分配唯一）。
  - `POST /api/research/closeout/reviews/release`（Planner/Admin 或本人）。
  - `GET /api/research/closeout/reviews/queue`（本人待审队列；非特权调用方自动过滤已禁用绑定）。
  - 已分配的非作者普通成员可对目标交付调用 `deliveries/decision`（`accepted`/`repair`/`disputed`，仍不可撤回）；未分配成员仍一律返回 `404 delivery not found`。复核完成后自动将该成员的活跃分配标记为 `completed`。
- **贡献回执（`research_contribution_receipts`，与 `internal_score_events` 严格隔离）**：
  - 独立表存储，不读写 `internal_score_events`，避免证明积分与 closeout 复核/辅助任务回执混算。
  - 支持 `delivery_accepted` / `review_completed` / `aux_accepted` 与 `reversal`，按 `idempotency_key` 幂等，参照 `0012` 安装 `BEFORE INSERT OR UPDATE OR DELETE` 与 `BEFORE TRUNCATE` 只追加触发器（强制单次冲正且同作用域/成员/取反 `units`）。
  - 端点：`POST /receipts`、`POST /receipts/reverse`（Planner/Admin）、`GET /receipts`（非特权仅本人，游标分页）。
- **持久化辅助任务（`research_aux_tasks` + `research_aux_events`）**：
  - `POST /aux/claim` 使用单条条件 `UPDATE ... SET lease_epoch = lease_epoch + 1 WHERE ... RETURNING` 原子 CAS，双实例并发抢单仅 1 个成功；支持过期租约回收。
  - `POST /aux/renew`、`POST /aux/handoff`、`POST /aux/submit` 校验 `(lease_member, lease_instance, lease_epoch, lease_expires_at > now)`；`POST /aux/cancel`（Planner/创建者/当前持有者）；`POST /aux/accept`（Planner/Admin，拒绝自审）。`research_aux_events` 只追加不可改删。
  - 端点：`GET/POST /aux` 及 `/aux/{claim,renew,handoff,submit,cancel,accept}`。
- **被动项目订阅（`research_project_subscriptions`）**：
  - `GET/POST /subscriptions`、`POST /subscriptions/unsubscribe`；仅记录订阅关系，绝不触发认领或模型调用（响应含 `triggers_claims_or_models: false`）。
- **持久化收件箱（`research_inbox_items`）**：
  - 按 `(recipient_member, recipient_instance, event_id)` 唯一去重；状态 `pending | fetched | acked | decided | escalated`。
  - `POST /inbox/ingest`、`GET /inbox`（按 `after_inbox_id` 单调游标分页）、`POST /inbox/ack`（已 `escalated` 返回 `ok: false`）、`POST /inbox/escalate`。
- **E3 `ReactivationSuggestion` 持久化（`research_reactivation_suggestions` + `research_reactivation_routes`）**：
  - `POST /reactivations`（Planner/Admin；按 `suggestion_id` 幂等，同元数据分片合并 `affected_routes`，元数据冲突返回 409）。
  - `GET /reactivations?project_id=..&task_id=..[&target_version=..]`（按索引查询；非特权仅返回目标 `(project_id, task_id)` 的 `affected_routes`）。
- **跨任务授权摘要（`GET /api/research/closeout/summary`）**：
  - 取 `ResearchProjectCatalog` 中已启用的授权绑定交集；非特权调用方隐藏禁用绑定与非活跃项目，并仅统计其本人的交付与待审计数。

### E1-B（仅回退 `0015`，保留 `0014` 已有数据）步骤

1. 停止 `research-closeout` 写入，按需导出 8 张新表为 JSON 备份。
2. 单事务清理：
   ```sql
   BEGIN;
   DROP TRIGGER IF EXISTS research_contribution_receipts_append_only_trigger ON research_contribution_receipts;
   DROP TRIGGER IF EXISTS research_contribution_receipts_no_truncate_trigger ON research_contribution_receipts;
   DROP FUNCTION IF EXISTS research_contribution_receipts_append_only();
   DROP FUNCTION IF EXISTS research_contribution_receipts_no_truncate();
   DROP TRIGGER IF EXISTS research_aux_events_append_only_trigger ON research_aux_events;
   DROP TRIGGER IF EXISTS research_aux_events_no_truncate_trigger ON research_aux_events;
   DROP FUNCTION IF EXISTS research_aux_events_append_only();
   DROP FUNCTION IF EXISTS research_aux_events_no_truncate();
   DROP TABLE IF EXISTS research_reactivation_routes;
   DROP TABLE IF EXISTS research_reactivation_suggestions;
   DROP TABLE IF EXISTS research_inbox_items;
   DROP TABLE IF EXISTS research_project_subscriptions;
   DROP TABLE IF EXISTS research_aux_events;
   DROP TABLE IF EXISTS research_aux_tasks;
   DROP TABLE IF EXISTS research_contribution_receipts;
   DROP TABLE IF EXISTS research_closeout_review_assignments;
   DELETE FROM schema_migrations WHERE version = 15;
   COMMIT;
   ```
   若需连同 `0013`/`0014` 一起回退，先执行上述清理再执行 E1-A 的回退脚本。
