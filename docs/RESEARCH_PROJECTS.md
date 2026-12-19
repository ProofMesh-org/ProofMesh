# 研究项目入口（#725 1B）

`GET /api/research/projects` 返回服务端控制的只读项目目录，Web 工作台的
“研究项目 / #725”入口与 Client 的 `api` 命令都读取这一接口。它只负责项目发现：
任务可见性、探索/证明认领资格、预算与租约仍由原任务服务校验，标签不授予管理权限。

## 配置与加载

配置文件通过 Host 进程环境变量 `PROOFMESH_RESEARCH_PROJECTS_FILE` 指定，在 Host
启动装配时由 `load_research_projects` 读取并严格校验：

- `schema_version` 必须为 `1`；
- 每个项目的 `project_id` 唯一且只含字母、数字、`.`、`_`、`-`；
- `status` 仅允许 `active` / `paused` / `archived`；
- 每个 `task_binding` 必须写明 `task_id`、`authorization_source`、
  `allowed_work_types`（`exploration` / `proof`）、`max_concurrent >= 1`；
- 可选 `node_scope` 只保存经批准的节点范围，原任务服务必须在认领时再次校验。

未设置该变量时加载内置的公开 `parity-725` 项目骨架，`task_bindings=[]`、
`binding_status=pending`，界面明确显示“待关联”，不展示任何可领数。生产要展示真实
课题，必须由维护者提供经批准的配置并重启 Host。撤销绑定/修改版本同样通过更新配置
并重启完成；旧客户端缓存不能继续派单，因为派单仍由原任务服务重新校验。

示例见 [`deploy/research-projects.example.json`](../deploy/research-projects.example.json)。
测试中使用的两条隔离课题绑定只在测试夹具中存在，不是线上授权。

## 响应字段

- `schema_version`、`read_only=true`、`catalog_version`：配置目录版本；
- `projects[].project_id/display_name/status/version/summary`：项目标识与版本；
- `directions[]`：A/B 等研究方向（只读说明，不构成调度指令）；
- `maintainers`、`cost_hint`、`acceptance`、`recent_results`：成本提示、验收标准与
  最近成果摘要；
- `task_bindings[]`：仅当服务端配置且 `enabled=true` 时展示；包含 `task_id`、
  `node_scope`、`authorization_recorded`、`allowed_work_types`、`max_concurrent`；
  原始 `authorization_source` 只保留在服务端配置中，公开投影固定为
  `authorization_source="redacted"`，不把内部审批文字暴露给仅有任务读权限的调用者；
- `binding_status`：`pending`（待关联）或 `configured`（已配置绑定）；
- `claimable_count` 固定为 `null`，`work_count_status="not_evaluated"`：当前接口没有
  可靠资格评估，不伪造“可领数”；界面显示“工作范围待核对”或可见数，资格以原任务页为准。

接口沿用任务读权限（`ReadRoute::Tasks`）：未登录返回 401，不泄露内部信息；响应只读，
不写数据库、不创建任务、不领取租约。

## 使用

```sh
# Client 使用现有通用 API 命令读取同一项目标识
proofmesh-client api /api/research/projects --url "$PROOFMESH_URL" \
  --token-file "$PROOFMESH_TOKEN_FILE"

# Web 工作台入口
open https://<host>/projects
```

Web 工作台在 `/projects` 展示项目卡、A/B 方向、工作范围、成本提示与验收标准；
“关注 / 取消关注”仅保存在当前浏览器作用域的 `localStorage`，不触发任何模型调用或
后台认领。选择项目后仍通过原任务页 `/workbench/:taskId` 查看和参与，不复制证明树、
调度器或租约。

## 测试

- `pm-service`：`research_projects::tests` 校验默认待关联、两任务绑定、版本/schema/
  任务类型/重复 ID 拒绝、无 `claimable_count`；
- `pm-router`：`research_projects_route_is_task_authorized_and_reports_binding_state`
  校验未登录 401、Planner/Prover 任务读权限、待关联与已配置状态；
- Web：`projects.test.tsx` 校验正常项目卡、关注作用域、待关联提示、无权限与空列表。
