# ProofMesh 架构契约

本文是跨仓职责、Host 迁移和发布门禁的当前真相源。现有 Python 实现的详细状态机与协议说明保留在 [架构参考](ARCHITECTURE_REFERENCE.md)；发生冲突时，以代码和已合入的接口契约为准，更新本文后再改变跨仓边界。

## 拓扑与仓库职责

```text
浏览器 ── Nginx ── proofmesh-web（静态产物）
                  └─ ProofMesh Host（Python；Rust 热路径逐步接管）── PostgreSQL 16
                     ├─ proofmesh-client（远程 CLI / MCP stdio）
                     └─ Verifier Worker（独立进程与镜像）── Lean
```

| 仓库 | 负责 | 不负责 |
| --- | --- | --- |
| [`ProofMesh`](https://github.com/ProofMesh-org/ProofMesh) | Host 控制面、单一数据库 schema/迁移、证明状态机、受控 Verifier Worker 构建 | 打包 Web 静态页面或现场生成成员客户端 |
| [`proofmesh-web`](https://github.com/ProofMesh-org/proofmesh-web) | React 19 + TypeScript 静态前端，由 Nginx 托管 | BFF、业务鉴权、数据库和证明核验 |
| [`proofmesh-client`](https://github.com/ProofMesh-org/proofmesh-client) | 可独立发布的远程成员 CLI 与 MCP stdio 代理 | Host 数据库模式和服务端状态机 |
| [`proofmesh-daemon`](https://github.com/ProofMesh-org/proofmesh-daemon) | **归档候选**：当前空仓，不作为构建或发布依赖；由仓库管理员执行归档 | 承接 #274/#306/#307 已由主仓负责的 Worker 功能，或建立第二套 Host |

成员客户端、Web 和 Worker 只依赖 [Host 接口契约 #273](https://github.com/ProofMesh-org/ProofMesh/issues/273)；跨仓发布必须验证旧版兼容和独立回滚（[#277](https://github.com/ProofMesh-org/ProofMesh/issues/277)）。未来若需要独立常驻守护进程，先以新 RFC 说明为何不能由现有 Worker 承担。

## Python 与 Rust 的路由边界

Rust Host 的目标分层为 `pm-domain ← pm-data ← pm-service ← pm-router`，仅 `pm-host` 装配；依赖方向由 `scripts/check_rust_layers.py` 和 `ci-rust.yml` 检查。迁移路线见 [#312](https://github.com/ProofMesh-org/ProofMesh/issues/312)。当前 Python Host 仍是生产基线，Rust 按路由灰度接管。

| Phase 1 Rust 热路径（GET） | 边界 |
| --- | --- |
| `/api/health`、`/api/runtime`、`/api/cluster/live`、`/api/models/tiers`、`/api/site-notices`、`/api/tasks` | 保持 [#273](https://github.com/ProofMesh-org/ProofMesh/issues/273) 的状态码、鉴权、JSON 字段、ETag/304 与错误语义；未经契约对拍不得切流 |
| 其余 HTTP/MCP 路由 | 灰度期透明转发给 Python Host；`reflector`、`exploration`、`goldbach_gateway`、复杂 admin 写接口及任务写状态机不进入 Phase 1 |

Phase 2 是否接管 Verifier `claim/heartbeat` 写路径，取决于 [#317](https://github.com/ProofMesh-org/ProofMesh/issues/317) 对同一 PostgreSQL 16 实例的契约、P99/QPS/RSS、混合读写和回滚实测；Rust 骨架合入不等于业务路由已切换。

## 单一数据库真相源

PostgreSQL 16 的 DDL 和有序迁移只由主仓 `proofmesh/schema/` 与 `proofmesh/migrations.py` 维护（[#304](https://github.com/ProofMesh-org/ProofMesh/pull/304)、[#319](https://github.com/ProofMesh-org/ProofMesh/pull/319)）。Rust `pm-data` 使用参数化 SQL 消费现有 schema，Phase 1 只接触热路径需要的核心表；不得建第二套迁移或在 Rust 侧自行改变 schema。存储并发和业务一致性分别由 [#285](https://github.com/ProofMesh-org/ProofMesh/issues/285)、[#286](https://github.com/ProofMesh-org/ProofMesh/issues/286) 推进。

## 开发、验证与发布

日常改动以 `dev` 为目标分支，预发环境验证后由里程碑 PR 进入 `main`；生产发布再经过受保护的审批与回滚流程（[#287](https://github.com/ProofMesh-org/ProofMesh/issues/287)）。Python/PG 契约与回归走 `verify`，Rust 编译、测试和分层检查走 `ci-rust.yml`；两者不能代替 [#317](https://github.com/ProofMesh-org/ProofMesh/issues/317) 的双实现黑盒对拍。

保持在途节点租约、提交回执、同域登录和成员客户端协议兼容。切换前验证跨仓版本组合与回滚，不把单仓 CI 通过当成生产切流验收。
