# ProofMesh 仓库约定

- Python 3.11+，运行时依赖 `psycopg` 3（PostgreSQL 驱动，见 `pyproject.toml`）。pytest 仅用于开发。保留根目录的 `feasibility_report.md`。
- `db.py` 管理 PostgreSQL 连接、事务与 advisory lock，`service.py` 负责认领、提交和状态转换。Host 通过 HTTP 提供 `rpc.py` 的角色工具契约。Planner 可通过 MCP、服务或 REST 建题。
- 每个节点是闭合命题。定理名、命题与导入在领取前冻结，成员提交 Lean 证明项。子节点和已检查的胶水证明必须在同一事务写入。
- 编译期间释放数据库写锁。写回时检查持有者、到期时间和认领轮次。保留断线草稿、编译归因和当前版本的失败记录。
- `guard.py` 是静态规则入口，`verifier.py` 负责 L1/L2，`merger.py` 负责子先父后的隔离拼装。区分 mock、真实 Lean、容器预检和平台权威核验。
- 禁止加入真实未核验证明、工作目录、租约、令牌或 KProof。官方提交只经过受控网关和官方工具。不要给普通成员暴露上传接口。
- 从仓库根目录运行 `pytest -q` 和 `python3 -m proofmesh.cli smoke-test --dev-mock`。数据库测试和冒烟用例需要可建 schema 的 PROOFMESH_DATABASE_URL，HTTP 测试需要本地回环端口。冒烟用例用 `Conjectures.Demo.EvenSumBound`。

## 版本发布流程

版本号与发布物逐环核对一致才算发版完成（#226 的教训：tag 内容落后于版本号，CLI 安装指引会指向不完整的代码）：

1. `proofmesh/__init__.py` 的 `__version__` 与 `pyproject.toml` 的 `version` 在同一提交改为同一版本。
2. tag `vX.Y.Z` 打在包含全部 Engine 和 Verifier Worker 发布内容的提交上。
3. README/docs 里手写的版本示例（`proofmesh upgrade --version ...`、`git+...@v...` 安装命令）不随 `__version__` 派生，发版时逐处核对。
4. Web 与成员客户端分别在 proofmesh-web 和 ProofMesh-client 发版。若部署 Host 安装入口，校验并配置同一 Client 发布版的完整制品目录。
5. 打 tag 后创建同名 GitHub Release 并置为 Latest：`proofmesh upgrade` 按 git tag 安装（`git+...@v{版本}`），Release 是通告面——Release 落后于 tag 时，浏览 releases 页的成员会误以为没有新版本。
