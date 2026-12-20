# 工具库快照（已迁移）

主仓不再维护 Lean 工具库快照构建器、MCP `search_toolkit_catalog`、`search_knowledge(scope="toolkit")` 或 `GET /api/toolkit/search`。相关代码与示例已从 `pm-service` 移除。

外部工具库快照应通过通用 v4 项目知识接口只读挂载：

- `POST /api/v4/projects/{project}/knowledge` 写入 `entry_id, kind, title, content, tags, metadata`；
- `GET /api/v4/projects/{project}/knowledge?kind=...&tag=...&q=...` 按项目、类型、标签与全文检索；
- 公开项目允许匿名只读，私有项目按成员/规划权限隔离。

工具库的生成、版本固定与 Lean 专属元数据由外部工具库仓库维护；主仓不解析工具库源码、不读取外部 Git 仓库。
