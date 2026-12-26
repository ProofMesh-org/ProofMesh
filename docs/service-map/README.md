# ProofMesh 跨仓服务地图

从一次交付出发，先定位谁接收、谁执行、谁写入最终状态。要核对系统约束，读[系统架构真相源](../SYSTEM_ARCHITECTURE.md)。要复核某一组具体版本，读这里的[清单](services.json)和[接口核对记录](REVIEW.md)。

本图以 [Host 4.3.1 的发布清单](../../deploy/production/release.json)为起点，收录十个公开仓库。代码和模板只能说明这些版本支持什么。确认运行环境还需检查实际制品、启用的能力和独立验证服务。

```mermaid
flowchart LR
  Web[Web 工作台] -->|会话与查询| H[Host]
  Client[成员客户端] -->|REST / MCP| H
  H -->|业务事务| Db[(PostgreSQL)]
  H -->|派发与查询| V[Verifier]
  W[Worker] -->|申领与回传| V
  V -.->|身份复核| H
  W -->|本地执行| L[Lean / Lake]
  A[Goldbach 适配器] -->|项目与结算| H
  A -.->|受控 CLI| S[Goldbach 主站]
  B[725 研究台] -.->|项目交付| H
```

[完整拓扑源图](topology.mmd) · [配置源图](configuration.mmd) · [离线查询页](index.html)

下载本目录后直接打开 `index.html`。按 `/` 可以搜索服务名、配置键、端口或源码位置。选择服务查看上下游，在“版本锁定”中区分发行、部署与回归用例。页面内嵌数据，无需启动服务。

## 沿着配置排查

| 问题 | 先查什么 | 再查什么 |
| --- | --- | --- |
| 静态站能打开，业务请求失败 | Web 实际请求源与 Caddy 反代，特别是 `PROOFMESH_UPSTREAM` | Host 绑定端口、数据库连接、请求角色及 `PROOFMESH_CAPABILITIES` |
| 有项目入口却无法交付 | `projects` 是否挂载，项目类型与请求字段是否匹配 | 自动核验选项、`PM_VERIFY_DELIVERY_LANES`、项目身份 |
| 作业一直等待 | Host 的 `PM_VERIFY_URL`、Verifier 的队列及持久目录 | Worker 入口、成员登记、能力和环境匹配、租约到期时间 |
| 已执行却未显示已验证 | 回执签名、作业身份、尝试次数与是否实际执行 | 目标能力是否为 `lean4:l1`。单独查看 `verification_status` 和 `review_status` |
| 需要复跑 725 实验 | 冻结候选、任务规格、`runner_v1` 与专用通道 | Worker 的程序白名单及留出集复核。实验结果的证据范围见[接口核对](REVIEW.md) |
| 适配器的外部受理结果未知 | 本地账本、提交键、保护状态和站点回执 | 确认远端是否已受理再决定下一步，避免重复交付 |

```mermaid
flowchart TB
  Browser[浏览器和客户端] --> Proxy[Compose 入口 8080]
  Proxy -->|PROOFMESH_UPSTREAM| Host[Host 容器 8788]
  Host -->|PROOFMESH_DATABASE_URL| PG[(PG 5432)]
  Host -->|PROOFMESH_CAPABILITIES| Core[core]
  Host -.->|另行开启| Proj[projects / admin-control]
  Host -.->|PM_VERIFY_URL| Internal[Verifier 内部入口 8791]
  Proxy -.->|PROOFMESH_VERIFIER_UPSTREAM| Member[Worker 受限入口 8792]
  Internal --> Queue[独立验证队列]
  Member --> Queue
```

端口来自示例。独立 Host、Compose 容器和公开反代各有自己的监听地址。默认自托管组合只启动 Web、Host 和 PG。验证服务、成员 Worker 与外联适配器需分别配置。浏览器只能持有公开配置，服务提交凭据和回执密钥应分别配置在服务端。

## 版本和恢复

日常代码和文档变更向 `dev` 提 PR。准备正式发布时，按[发布流程](../../deploy/production/README.md)核对版本和组件锁定，再从 `dev` 向 `main` 提发布 PR。若检查提示版本复用，先核对目标分支与已有标签，避免为文档更新改动发布版本。

- `release` 表示主控发布选择的组件。以清单快照为例，主控选择 Web `c53113b4`，自托管 `compose` 选择 `0b148b2e`。复现前先确定使用了哪套构建。
- `fixture` 表示跨仓回归测试固定的版本，允许与最新源码不同。升级前保留旧样例，分别比较旧版本与候选的请求、响应和失败路径。
- 恢复时检查两条数据链。PG 保存业务状态与派发记录，独立验证服务保存正式队列、载荷和签署信息。用同一作业贯通派发、执行、回执与结算，确认重复回执不会重复入账。

## 建议演进顺序

| 阶段 | 可复验的交付标准 | 未通过时 |
| --- | --- | --- |
| 1. 对齐版本 | 每个候选组合记录镜像摘要、源码提交和启用能力。用同一请求区分权限不足、接口未启用及字段不兼容 | 保留上一组已验证制品和固定回归样例 |
| 2. 验证及恢复 | 用合成任务覆盖正反例、草稿、过期租约、重启和重复回执，分别核对作业状态、核验和评审 | 暂停新派发，保留作业标识和未确认回执 |
| 3. 管理入口与观测 | 用同一窗口核对公开和管理视图、缺测与真实零。新入口先做只读比对，再验证恢复路径 | 保留原管理入口，关闭新增写入 |
| 4. 外联与研究台 | 用模拟网关覆盖受理后断连、重复冲正和保护过期。在隔离执行器验证候选与冻结清单一致 | 中止自动重试，优先对账 |

## 给维护者与 Agent

`services.json` 中的 `repositories` 记录各仓源码提交、角色、配置和证据，`external` 补充数据库、站点与执行进程等节点。按 `edges` 的方向、状态和条件追踪调用。示意图省略了部分测试和迁移关系。证据路径最前面的 ID 对应仓库，其余是仓内路径与一基行号。先用该仓的 `sha` 定位代码，再核对 `pins` 中的目标版本。

更新快照时一起检查源码行号、版本锁定、示意图和 [REVIEW.md](REVIEW.md)。在本目录用 Node.js 执行以下命令。浏览页面本身不依赖 Node.js。

```sh
node sync-map.mjs
node sync-map.mjs --check
```

脚本同步内嵌清单与页面内容安全策略，并检查节点、关系和版本引用。新增节点时同步更新脚本的 ID 列表、页面布局和静态备用内容。
