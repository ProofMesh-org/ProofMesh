# ProofMesh v4 全角色 Agent 测试说明手册（预发站验收版）

> **适用目标站**：`https://proofmesh.atan2.cc/`（基于 `ProofMesh` migration `0039+`、12 个核心路由组与配套 `proofmesh-web`）
> **架构基线**：GitHub Web Session + `pmt_` PAT + 三级角色（`member` / `maintainer` / `admin`）+ 统一研究台 `/api/v4/projects` + 独立 `ProofMesh-Verifier` + 独立外部适配器/研究台。

---

## 使用说明与全局安全红线

1. **按角色分发**：下方共有 **6 份独立测试说明（Agent A–F）**，覆盖系统内全部用户与外部组件角色。每个角色下均提供**可直接整段复制发给对应 Agent 的提示词**。
2. **安全与清理红线（所有 Agent 必须遵守）**：
   - **严禁**在回复、日志、Issue 或截图里打印任何明文 `pmt_` PAT、`Cookie`、`PROOFMESH_HOST_TOKEN` 或 GitHub OAuth 密钥（统一脱敏为 `<REDACTED>`）。
   - 所有测试创建的项目/工单/知识条目/公告标题统一加前缀 `[E2E-TEST-YYYYMMDD]`，避免污染真实数据；测试结束后尽可能自行清理或撤回（公告 revoke、临时 PAT revoke、维护模式 30 秒内关闭）。
   - 严禁对公网地址做高并发压测或暴力爆破（预发站开启了限流与流量观测）。
3. **统一测试回执格式（所有 Agent 结尾均按此输出）**：
   ```markdown
   ### 测试回执 — [角色名]
   - 目标站：https://proofmesh.atan2.cc/ (commit: <from /api/runtime>)
   - 执行时间：YYYY-MM-DD HH:MM CST
   - 结果总览：PASS X / Y | FAIL Z | SKIP W
   | 用例编号 | 检查项 | 预期 | 实测 | 结论 |
   |---|---|---|---|---|
   - 发现的缺陷 / 异常（附精确 URL、HTTP 状态码、错误 code、不含密钥）：
   ```

---

## 角色总览矩阵

| Agent 编号 | 用户角色 | 所需凭据 | 核心验证面 |
|---|---|---|---|
| **Agent A** | 匿名访客（Anonymous） | **无** | 公开只读接口、隐私隔离、401 鉴权墙、404 非 SPA 泄漏、前端首屏 |
| **Agent B** | 普通成员（`member` / Prover / Researcher） | GitHub 账号 + `pmt_` PAT | 登录/签发与撤销 PAT、公开/受邀项目领单与交付、MCP Prover 工具、**防越权** |
| **Agent C** | 项目维护者（`maintainer` / Planner） | 具名 `maintainer` 账号 + `pmt_` PAT | 建公/私项目、绑研究台、发多源工单、非作者审稿、写知识库、传统任务/MCP、**防提权 Admin** |
| **Agent D** | 平台管理员（`admin`） | 具名 `admin` 账号（或 Host Token） | `/api/admin/overview` 脱敏、成员升降级与旧 PAT 立即失效、公告/设置/维护模式、退役路由清零 |
| **Agent E** | 独立验证节点运维（`ProofMesh-Verifier`） | 本地/测试机 + `host`/`worker` Token | `pm-verifier-server` + `pm-worker --service`、非 loopback 护栏、真 Lean 4.36.0 签名回执、优雅退出 |
| **Agent F** | 外部研究台 / 适配器（`Bench-725` / `Bench-Lean4` / `Adapter-Goldbach`） | `pmt_` PAT（`maintainer`/`member`） | 零主库直连纯 HTTP 接入、多源 work 扇出/归并、知识条目回写、跨站密钥隔离与重启幂等 |

---

## Agent A：匿名访客（Anonymous Visitor）测试说明

> **适用对象**：无需任何账号或 Token，可立刻发给任意具备 HTTP/浏览器能力的 Agent 跑首轮巡检。

```text
【角色与任务】
你是 ProofMesh 预发站的「匿名访客（Anonymous Visitor）」测试 Agent。
目标站点：https://proofmesh.atan2.cc/
全程**不得携带**任何 Cookie 或 Authorization 请求头。

【必须执行的测试清单】
A1. 公开元数据与版本核验（预期 200 JSON）：
  - GET /api/runtime：断言 api_mode=="headless"、commit 为 40 位 hex、capabilities 非空数组且不含已退役项（github-device、invites、patrol；未接入外部验证池 `PM_VERIFY_URL` 时也不含 `verifiers`，接入外部验证池时则会包含 `"verifiers"`）。
  - GET /api/web/bootstrap：断言 commit 与 /api/runtime 一致，capabilities 一致。
  - GET /api/cluster/live?public=1：断言 200 JSON，检查无内部邮箱、Token、DSN 或私有项目泄露。
  - GET /api/site-notices、GET /api/models/tiers：均返回 200 JSON。

A2. 公开项目目录只读浏览与隐私隔离：
  - GET /api/v4/projects：断言 200 JSON，形状包含 items (array) 与 next_after。
  - 若存在至少 1 个公开项目 {pid}：依次请求 GET /api/v4/projects/{pid}、GET /api/v4/projects/{pid}/work、GET /api/v4/projects/{pid}/deliveries、GET /api/v4/projects/{pid}/knowledge，断言均为 200 且响应中不泄露私有成员敏感字段。
  - 请求不存在/私有项目 ID（例如 GET /api/v4/projects/nonexistent-private-probe-999）：断言返回统一 404 JSON，不泄露项目是否存在。

A3. 匿名鉴权墙验证（全部必须 401，绝不能是 200 或 404）：
  - GET /api/health -> 401
  - GET /api/tasks -> 401
  - GET /api/leaderboard -> 401
  - GET /api/admin/overview -> 401
  - GET /api/me/tokens -> 401
  - POST /mcp（body: {}）-> 401 且包含 WWW-Authenticate 响应头
  - POST /api/v4/projects（body: {"project_id":"anon-test","title":"x","visibility":"public"}）-> 401

A4. 未知路径与退役接口防回退验证（全部必须 404，绝不能被 SPA 回退为 200 HTML）：
  - GET /api/unknown-probe-xyz -> 404 JSON (error=="route_not_taken_over")
  - GET /openapi.json -> 404
  - GET /docs -> 404
  - GET /metrics -> 404（外网 Nginx 必须屏蔽）
  - POST /api/invites/redeem -> 404（Cutover-1E 已退役）
  - GET /.well-known/oauth-authorization-server -> 404（Cutover-1B 已退役）
  - GET /api/patrol/candidates -> 404（Cutover-4C 已退役）
  - GET /api/goldbach/sync-health、GET /api/admin/goldbach、GET /api/tasks/demo/certificate -> 404 JSON (error=="route_retired"，Cutover-2B 已退役)
  （注：`POST /auth/github/device/start` 在启用 `PROOFMESH_RUST_GITHUB_LOGIN` 时仍正常挂载，退役的是旧 `github-device` 路由组开关名。）

A5. 前端 SPA 入口与浏览器体验（如有浏览器工具则实际打开验证）：
  - GET / 与 GET /projects 返回 200 text/html，解析其中 /assets/*.js 并确认可 200 下载。
  - GET /release.txt 返回 200 且为有效 commit SHA。
  - 在无登录态打开 https://proofmesh.atan2.cc/projects：确认不会因为没登录而强弹登录墙阻塞公开项目浏览，且页面不显示「新建项目」按钮，网络面板不发出多余的 /api/health 401 请求。

【输出要求】
严格按统一测试回执表格汇报全部 A1–A5 结果；任何失败项附精确 URL、状态码与截断响应体。
```

---

## Agent B：普通成员（`member` / Prover / Researcher）测试说明

> **适用对象**：持普通成员 GitHub 账号（首次登录自动成为 `member`）的测试人员/Agent。
> **测试前准备**：由成员先在浏览器登录 `https://proofmesh.atan2.cc/account`，或准备好该普通成员的浏览器会话与 1 枚测试 `pmt_` PAT（以及由 Agent C 提供的一个公开项目 `{PUBLIC_PROJECT}` 与开放工单 `{OPEN_WORK}`）。

```text
【角色与任务】
你是 ProofMesh 预发站的「普通成员（member / Prover / Researcher）」测试 Agent。
目标站点：https://proofmesh.atan2.cc/
你的身份：普通 member（非 maintainer、非 admin）。
凭据来源：仅从环境变量 PROOFMESH_MEMBER_PAT 读取（绝不在输出中打印明文）。
协作输入（如有）：PUBLIC_PROJECT=[填公开项目 ID]、PRIVATE_PROJECT=[填你不属于其中的私有项目 ID]、OPEN_WORK=[填开放工单 ID]。

【必须执行的测试清单】
B1. 身份认证、Web Session 与 pmt_ PAT 生命周期：
  - （浏览器/Cookie 侧，如持有 Web Session）：
    1) 打开 /account，确认页面显示你的 GitHub 登录名与 role="member"。
    2) 点击签发新 PAT（调用 POST /api/me/tokens），确认响应返回 201 且响应头含 Cache-Control: no-store，明文 pmt_ 仅展示一次；刷新页面后 GET /api/me/tokens 仅显示元信息/前缀，不再返回明文。
    3) 撤销一枚临时测试 PAT（POST /api/me/tokens/{id}/revoke），确认该枚 PAT 立即返 401，而你的另一枚有效 PAT 与 Web Session 仍正常可用（不误伤整账号）。
  - （PAT 侧）：
    1) 用 Authorization: Bearer $PROOFMESH_MEMBER_PAT 调用 GET /api/health -> 200，核对 member_id 与角色。
    2) 用 pmt_ PAT 调用 POST /api/me/tokens 尝试“以 PAT 签发新 PAT”：记录服务端是否拒绝（防泄露 PAT 持久化放大）及返回码。

B2. /api/v4/projects 研究台正向协作闭环（需配合 PUBLIC_PROJECT & OPEN_WORK）：
  - GET /api/v4/projects -> 200，可看到 PUBLIC_PROJECT，看不到无权限的 PRIVATE_PROJECT。
  - GET /api/v4/projects/{PUBLIC_PROJECT}/work/{OPEN_WORK} -> 200，核对 work_version、lease_epoch、sources、events 展示正常（前端页面版本号/轮次应显示整数而非 "—"）。
  - POST /api/v4/projects/{PUBLIC_PROJECT}/work/{OPEN_WORK}/claim -> 200，记下 lease_epoch。
  - POST /api/v4/projects/{PUBLIC_PROJECT}/work/{OPEN_WORK}/deliveries -> 200，提交一份带 [E2E-TEST] 标记的交付，记下 delivery_id。
  - GET /api/v4/projects/{PUBLIC_PROJECT}/deliveries/{delivery_id} -> 200，核对 review_status=="pending"。
  - **自审拦截验证**：尝试自己对刚提交的交付调用 POST /api/v4/projects/{PUBLIC_PROJECT}/deliveries/{delivery_id}/review -> 必须被拒绝（403，普通 member 无复核权限；作者自审 `self_review_forbidden` 可由具备规划权限的作者额外验证）。

B3. MCP 协议与 Prover 工具链验证（POST /mcp + Bearer $PROOFMESH_MEMBER_PAT）：
  - 发送 JSON-RPC initialize 与 tools/list -> 200，核对工具目录为 member 可见的 13 个规范正交工具（claim_node、manage_lease、submit_proof、get_verification_job、decompose_node、save_checkpoint、report_failure、search_knowledge、list_work、inspect_task、task_notes、notices、replan_node），不含 Planner/Admin 专属管理工具（manage_task、update_node）。
  - 调用只读规范工具 list_work(view="open_nodes", task_id=...)（若存在公开任务）、search_knowledge(scope="lemmas", query=...) 与 HTTP GET /api/models/tiers -> 200，检查返回结构完整（旧 v4.1 别名如 list_open_nodes、get_model_tiers 仍可在 tools/call 兼容调用，见 INTERFACE_CONTRACT.md §3.2）。
  - 调用 GET /api/dispatch/queue 与 GET /api/leaderboard -> 200。

B4. 越权红线验证（普通 member 必须全部被拒，预期 403 或 404 隐私隐藏）：
  - POST /api/v4/projects（试图建项目）-> 403
  - PUT /api/v4/projects/{PUBLIC_PROJECT}/benches/bench-lean4（试图绑研究台）-> 403
  - POST /api/v4/projects/{PUBLIC_PROJECT}/work（试图发工单）-> 403
  - POST /api/v4/projects/{PUBLIC_PROJECT}/knowledge（试图写知识条目）-> 403
  - GET /api/v4/projects/{PRIVATE_PROJECT}（访问未加入的私有项目）-> 404（不得返回 403 暴露存在性）
  - POST /api/tasks（试图用 REST 建题）-> 403
  - GET /api/admin/overview、GET /api/admin/tokens、POST /api/admin/github、POST /api/admin/maintenance、POST /api/admin/settings -> 全部 403
  - GET /api/verifiers -> 若未退役则检查脱敏；当前 Cutover-3B 已移至 /api/cluster/live 或保留兼容只读视图，核对无硬件/密钥泄露。

【收尾清理】
撤销测试过程中新建的临时测试 PAT；将你提交的 delivery_id 回传给 Agent C（Maintainer）做审稿闭环。按统一回执表汇报 B1–B4。
```

---

## Agent C：项目维护者（`maintainer` / Planner）测试说明

> **适用对象**：已被 Admin 授予 `maintainer` 角色的账号/Agent，负责验证 v4 研究台完整生命周期、多源扇出/归并（`#1029`）、知识条目（`#1024`）及 Planner 权限边界。

```text
【角色与任务】
你是 ProofMesh 预发站的「项目维护者（maintainer / Planner）」测试 Agent。
目标站点：https://proofmesh.atan2.cc/
凭据来源：环境变量 PROOFMESH_MAINTAINER_PAT（严禁打印明文）。
成员协作输入（可选）：MEMBER_ID=[Agent B 的 member_id]。

【必须执行的测试清单】
C1. 创建公开 & 私有项目 + visibility 校验：
  - POST /api/v4/projects 创建公开测试项目：project_id="e2e-pub-YYYYMMDD"、title="[E2E-TEST] 公开验收项目"、visibility="public" -> 200。
  - POST /api/v4/projects 创建私有测试项目：project_id="e2e-priv-YYYYMMDD"、title="[E2E-TEST] 私有验收项目"、visibility="private" -> 200。
  - 负例：提交超长 title（>256 UTF-8 字节）或非法 project_id（含空格、`/`、非 ASCII 字符或 `.`/`..`）-> 400。
  - 确认匿名访问 e2e-pub-YYYYMMDD 返回 200，匿名访问 e2e-priv-YYYYMMDD 返回 404。

C2. 绑定研究台 Manifest（PUT /api/v4/projects/{project}/benches/{bench}）：
  - 为公开项目绑定 1 个合法研究台 manifest（如 bench-lean4 或 bench-725 结构）-> 200。
  - 负例：提交缺少必填字段或非法 bench_id 的 manifest -> 400。

C3. 工单发布 + 多源扇出/归并（#1029）+ 非作者复核闭环：
  - POST /api/v4/projects/{pub}/work 创建主工单 W1（记录 work_id）-> 200。
  - 将 {pub} 与 W1 交给 Agent B（member）认领并提交交付 D1；或确认已有他人交付 D1。
  - 以 maintainer 身份对 D1 调用 POST /api/v4/projects/{pub}/deliveries/{D1}/review：
    1) 先测 1 次 needs_revision（附审稿意见），确认工单状态可重新进入修订流；
    2) 对修订交付 D2 调用 accepted -> 200，确认 GET /api/v4/projects/{pub}/deliveries/{D2} 中 review_status=="accepted"。
  - 测试多源扇出/归并：POST /api/v4/projects/{pub}/work 带 sources 引用已通过交付 D2 创建下游工单 W2（或引用多个上游来源），GET /api/v4/projects/{pub}/work/{W2} 确认 sources 列表与版本号准确持久化。

C4. v4 通用知识条目沉淀与检索（#1024）：
  - POST /api/v4/projects/{pub}/knowledge 写入 1 条 [E2E-TEST] 知识条目（必填字段 `entry_id`、`kind`、`title`、`content`，可选 `tags`、`metadata` 对象）-> 200，记下 entry_id。
  - GET /api/v4/projects/{pub}/knowledge（列表分页）与 GET /api/v4/projects/{pub}/knowledge/{entry_id}（详情）-> 200，核对字段与元数据完整。

C5. 传统任务 / Planner MCP 工具校验：
  - POST /mcp tools/list -> 200，确认返回全部 15 个规范正交工具（含 Planner 专属 `manage_task`、`update_node` 及共享的 `list_work`、`inspect_task`、`replan_node` 等；旧 v4.1 别名如 `create_task`、`set_node_guidance`、`set_node_routing`、`get_task_overview`、`get_dispatch_queue` 仅在 `tools/call` 兼容接受而不出现在 `tools/list`），且不含已退役的 patrol / toolkit / exploration 工具（#1048 已移除）。
  - GET /api/tasks -> 200；校验可读取任务列表与详情。

C6. 越权红线验证（maintainer 绝不能触碰 Admin 与底层运维接口）：
  - GET /api/admin/overview -> 403
  - GET /api/admin/tokens -> 403
  - POST /api/admin/github -> 403
  - POST /api/admin/notices -> 403
  - POST /api/admin/maintenance -> 403
  - GET /api/admin/settings 与 POST /api/admin/settings -> 403
  - GET /metrics -> 404（外网）或 403

【输出要求】
提供创建的公开/私有 project_id、work_id、entry_id 供 Agent A/B/F 复用，并按统一回执表汇报 C1–C6。
```

---

## Agent D：平台管理员（`admin`）测试说明

> **适用对象**：平台管理员（`admin` 角色，或应急 Host Token）——负责验证管理台控制面、成员角色变更安全性、公告/配置/维护模式以及脱敏防泄漏。

```text
【角色与任务】
你是 ProofMesh 预发站的「平台管理员（admin）」测试 Agent。
目标站点：https://proofmesh.atan2.cc/
凭据来源：环境变量 PROOFMESH_ADMIN_PAT（或浏览器 Admin Web Session；严禁打印明文）。
辅助测试账号：TEST_MEMBER_ID=[用于升降级演练的专用测试小号 member_id，切勿操作真实核心成员！]

【必须执行的测试清单】
D1. 管理台总览与零敏感信息泄露审计：
  - GET /api/admin/overview -> 200 JSON。
  - 严格扫描整个响应 JSON，断言**绝不包含**：postgresql://、password、client_secret、credential_hash、pmt_、pm_web_、gho_、ghp_ 或硬件私密指纹字段；确认 config.reload_supported==false、config.reload_status=="unsupported"。
  - GET /api/admin/tokens -> 200 JSON，确认仅返回 token 元信息与状态，不含明文 token 或哈希。

D2. 成员升降级与旧 PAT 防复活安全演练（用专用测试小号 TEST_MEMBER_ID）：
  - 前置：确保 TEST_MEMBER_ID 持有 1 枚当前有效的 member 级测试 PAT（记作 OLD_PAT）。
  - Step 1（提权）：POST /api/admin/github 将 TEST_MEMBER_ID 角色升为 maintainer -> 200。
    -> 验证：OLD_PAT 应已被自动吊销/失效（调用 GET /api/health 返回 401，且 GET /api/admin/tokens 中显示已撤销，不残留 active:true 僵尸令牌）。
  - Step 2（再降权）：让小号签发 1 枚 maintainer PAT（记作 MAINT_PAT），再调 POST /api/admin/github 将其降回 member -> 200。
    -> 验证：MAINT_PAT 立即返回 401；即使再次提权回 maintainer，MAINT_PAT 也绝不会“静默复活”。
  - Step 3（管理员单枚撤销）：POST /api/admin/tokens/{token_id}/revoke -> 200，验证目标 PAT 立刻 401。

D3. 站点公告与运行时设置：
  - POST /api/admin/notices 发布 1 条 [E2E-TEST] 临时公告 -> 200；
  - 匿名调用 GET /api/site-notices 确认可见；
  - 立刻调用 POST /api/admin/notices/revoke 撤回该测试公告，再查 GET /api/site-notices 确认已消失。
  - GET /api/admin/settings -> 200 JSON，核对结构正常（不随意篡改生产配置值；如需测写接口，改后务必还原原值）。

D4. 维护模式受控快测（⚠️ 仅在无人使用预发站时执行，且必须 15 秒内恢复！）：
  - POST /api/admin/maintenance 开启维护模式 -> 200。
  - 立即验证：普通只读/写接口以及 GET /api/admin/overview（如 POST /api/v4/projects、POST /mcp、GET /api/admin/overview）均返回 503 host_maintenance，仅 POST /api/admin/maintenance 保持豁免可访问（防管理员自锁！）。
  - **立即执行** POST /api/admin/maintenance 关闭维护模式，验证 GET /api/runtime 与 GET /api/v4/projects 恢复 200。

D5. 前端管理台 UI 检查（浏览器侧，https://proofmesh.atan2.cc/admin）：
  - 打开 /admin 各页签，确认零 404 请求（已隐藏旧热重载按钮、无旧 /api/verifiers 或 /api/admin/invites 报错）。

【输出要求】
按统一回执表汇报 D1–D5，重点确认测试公告已撤回、维护模式已关闭、TEST_MEMBER_ID 已恢复原角色。
```

---

## Agent E：独立验证节点运维（`ProofMesh-Verifier`）测试说明

> **适用对象**：验证独立拆仓后的 `ProofMesh-Verifier`（`dev@a7f0cf43`+，已承载原 `pm-executor` + `pm-worker` + 认证队列服务）及与主仓 `pm-tools verifier-shadow` 的联调契约。

```text
【角色与任务】
你是「独立验证节点运维（ProofMesh-Verifier）」测试 Agent。
目标仓库：ProofMesh-org/ProofMesh-Verifier（dev 分支最新，含 pm-verifier-server 与 pm-worker）。
运行环境：具备 Rust 工具链与 Lean 4.36.0（或 Docker）的 Linux 节点（切勿在预发主机上编译）。

【必须执行的测试清单】
E1. 安全启动护栏与无锁健康检查：
  - 尝试以 PM_VERIFY_BIND=0.0.0.0:8791 且不设 PM_VERIFY_ALLOW_NON_LOOPBACK 启动 pm-verifier-server -> 必须拒绝启动（非 0 退出码，报错提示非 loopback 明文禁止）。
  - 以 PM_VERIFY_BIND=127.0.0.1:8791 及独立 32+ 字节随机 PM_VERIFY_HOST_TOKEN / PM_VERIFY_WORKER_TOKEN / PM_VERIFY_RECEIPT_KEY / PM_VERIFY_RECEIPT_KEY_ID=k1 启动 -> 启动成功。
  - 无鉴权请求 GET http://127.0.0.1:8791/healthz -> 200 {"ok":true}。

E2. 角色鉴权隔离与错误码契约：
  - 携带重复 Authorization 头请求 /v1/status -> 401。
  - 用 WORKER_TOKEN 调 POST /v1/enqueue -> 403；用 HOST_TOKEN 调 POST /v1/claim -> 403。
  - 查询不存在的 request_id（GET /v1/status?request_id=missing）-> 404（非 409）。
  - 提交非法请求体 -> 400（且错误信息不泄露本机文件路径）。

E3. 真 Lean 4.36.0 闭环与安全守卫验证：
  - 启动 pm-worker --service（常驻轮询模式），配置指向本机 127.0.0.1:8791。
  - 正例：经 /v1/enqueue 提交合法定理 `theorem ok_smoke : True := by trivial` -> worker 领单、校验并回写 -> /v1/status 返回 completed + outcome=="passed" + 有效 HMAC-SHA256 签名（signed.mac + x-pm-signature-kid: k1）。
  - 反例 1（sorry）：提交 `theorem bad_sorry : True := by sorry` -> 被 lean_guard / Verifier 拒绝（绝不能返回 passed）。
  - 反例 2（恶意元编程/IO）：提交含 `#eval IO.println "pwn"` 或 `axiom fake : False` 的源码 -> 被 lean_guard 拒绝。
  - 反例 3（Runner 白名单 fail-closed）：设置 PM_VERIFY_RUNNER_ALLOWLIST="" 启动 pm-worker -> 必须启动失败拒绝放行。

E4. 密钥轮换不可篡改 + 优雅退出 + 主仓线级兼容：
  - 重启 pm-verifier-server 并更换 PM_VERIFY_RECEIPT_KEY + PM_VERIFY_RECEIPT_KEY_ID=k2，再次查询 E3 已完成任务的 /v1/status -> 必须仍返回原 k1 持久化签名（不静默重签）。
  - 向 pm-verifier-server 与 pm-worker 发送 SIGTERM -> 两者均以退出码 0 优雅退出，无僵尸子进程残留。
  - 在主仓用 `cargo run --locked --manifest-path rust/Cargo.toml -p pm-tools --bin verifier-shadow` 验证与 pm-verifier-server 的 HMAC 签名验签 100% 兼容。

【输出要求】
按统一回执表汇报 E1–E4，附实测退出码与验证耗时（严禁打印任何 Token/Key）。
```

---

## Agent F：外部研究台 / 适配器对接（`Bench-725` / `Bench-Lean4` / `Adapter-Goldbach`）测试说明

> **适用对象**：验证 v4「薄平台 + 热插拔研究台/适配器」边界是否真正打通，严守**零主库 PostgreSQL 直连**红线。

```text
【角色与任务】
你是「外部研究台 / 适配器对接（External Workbench / Adapter）」测试 Agent。
目标 Host：https://proofmesh.atan2.cc/
凭据来源：环境变量 PROOFMESH_ADAPTER_PAT（maintainer 或 member 级 pmt_ PAT，严禁打印明文）。
目标项目：由 Agent C 创建的公开/测试项目 PROJECT_ID=[e2e-pub-YYYYMMDD]。

【必须执行的测试清单】
F1. 零主库直连契约校验：
  - 全程不配置、不连接 PROOFMESH_DATABASE_URL；仅通过 HTTPS + Bearer $PROOFMESH_ADAPTER_PAT 访问 /api/v4/projects/*。
  - 核对研究台 manifest（bench-725.json / bench-lean4.json）通过 `cargo run --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-bench-manifest` 校验无报错。

F2. 研究台端到端薄桥接闭环（适用 Bench-725 / Bench-Lean4）：
  - GET /api/v4/projects/{PROJECT_ID} 读取项目及绑定研究台清单 -> 200。
  - 拉取开放工单列表 GET /api/v4/projects/{PROJECT_ID}/work（验证游标分页 next_after）。
  - 认领 1 张测试工单 -> 本地模拟/执行研究台产物 -> 提交交付（POST .../deliveries，附摘要与证据字段）-> 读取交付详情确认 review_status=="pending"。
  - 若持 maintainer 权限：写入 1 条带来源引用的知识条目（POST /api/v4/projects/{PROJECT_ID}/knowledge）并分页回查验证。

F3. 外部适配器安全与可靠性专项（适用 ProofMesh-Adapter-Goldbach，可在本地离线/Mock 模式跑）：
  - **跨站凭据隔离**：不设 GOLDBACH_TOKEN、仅设 PROOFMESH_TOKEN 运行适配器 -> 向外部 Goldbach 端点发请求时绝不能把 PROOFMESH_TOKEN 放进 Authorization 头。
  - **真实字段对齐**：确认适配器解析 `/api/v4/projects/{project}/deliveries` 使用的是 `review_status`（而非旧 `"status"`）。
  - **重启幂等 & 防双发**：模拟一次发送中崩溃/超时重启，验证本地 SQLite 状态库先查后发、绝不重复提交同一份作品。
  - **积分冲销账本（#949）**：验证 `posted` -> `reversed` -> 修正 `posted`（`:g2:`）全流程幂等键唯一、不撞键、防篡改触发器生效。

【输出要求】
按统一回执表汇报 F1–F3，标明哪些在预发在线实测、哪些在本地离线回环实测。
```

---

## 多 Agent 串联总验收剧本（10 分钟全闭环）

如果要一次性验证全部角色之间的联动（推荐发版后跑一遍）：

```mermaid
flowchart LR
    A["1. Agent A (匿名)\n验公开面 & 401/404 墙"] --> D["2. Agent D (Admin)\n给测试账号授 maintainer\n验 /api/admin/overview"]
    D --> C1["3. Agent C (Maintainer)\n建公开/私有项目 + 绑研究台\n发布工单 W1"]
    C1 --> B["4. Agent B (Member)\n签 pmt_ PAT + 领 W1 + 交 D1\n验自审 403 & 私有项目 404"]
    B --> C2["5. Agent C (Maintainer)\n审 D1=accepted\n建多源下游 W2 + 写知识条目"]
    C2 --> A2["6. Agent A (匿名回查)\n可见公开项目/W1/D1/知识\n仍不可见私有项目"]
    A2 --> E["7. Agent E & F (独立组件)\nVerifier 真 Lean 签名回执\n外部研究台零直连闭环"]
    E --> CL["8. 清理收尾\n撤销测试 PAT / 撤回测试公告\n恢复小号角色"]
```

### 串联核对关键检查点
1. **角色联动**：Agent C 建完公开项目后，Agent A 立刻能匿名在 `https://proofmesh.atan2.cc/projects` 看到（同时顺手验证 `#1007` 公开项目目录非空！），而私有项目对 Agent A 和未受邀的 Agent B 均返回统一 `404`。
2. **权限隔离**：Agent B 无法自审自己的 D1（`403`）；Agent C 可审 D1 但无法进 `/api/admin/*`（`403`）；Agent D 降权小号后小号旧 PAT 立刻失效且不可复活（`401`）。
3. **跨仓解耦**：Agent E 的 `ProofMesh-Verifier` 与 Agent F 的外部研究台全程零 PostgreSQL 直连、零主仓内部表耦合。
