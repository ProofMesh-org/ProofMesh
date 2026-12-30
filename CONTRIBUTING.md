# 贡献指南

## 本地开发环境

使用 Rust 工具链（MSRV `1.88.0`，见 `rust/Cargo.toml`）作为主开发环境，同时保留 Python 3.11+ 与 `pytest` / `psycopg` 用于离线发布与跨仓回归脚本校验。请勿新增第三方 Python 运行时依赖。

```sh
python -m pip install -e ".[dev]"
```

准备一个独立的本地 PostgreSQL 16 测试库。连接账号需要有权连接该库并创建和删除临时
schema，例如使用测试库的所有者账号。测试和演示会创建临时 schema，HTTP 用例需要本机回环端口。

按实际的账号、密码、端口和库名修改示例连接地址，在运行测试的同一终端设置环境变量。

Linux 或 macOS

```sh
export PROOFMESH_DATABASE_URL='postgresql://proofmesh_dev:proofmesh_dev@127.0.0.1:5432/proofmesh_dev'
```

Windows PowerShell

```powershell
$env:PROOFMESH_DATABASE_URL = 'postgresql://proofmesh_dev:proofmesh_dev@127.0.0.1:5432/proofmesh_dev'
```

## PR 提交与协作

- 一个 PR 聚焦一个独立问题或 Issue，并围绕可复现的协作场景描述改动。
- 未完工或仅供讨论的 PR 标为 **Draft**，就绪后转为 **Ready for review**。
  仓库每 15 分钟自动巡检非 Draft PR。
- 从 Fork 提交 PR 时保持勾选 **Allow edits by maintainers**，便于维护者处理小冲突。

### PR 标题

强烈推荐使用 `<type>(<scope>): <简短说明>`，便于识别涉及模块和潜在冲突。是否采用由作者自行决定。

- `type` 可用 `feat` / `fix` / `docs` / `test` / `ci` / `refactor`。
- 常用 `scope` 有 `service` / `rpc` / `verifier` / `guard` / `merger` / `gateway` /
  `host` / `cli` / `worker` / `reflector` / `docs`。
- 简短说明尽量使用中文（技术术语除外）

### 关联 Issue

- PR 完整覆盖某个 Issue 的全部需求时，必须在 PR 正文写 `Closes #XX`（也可写 `close #XX`）。
  合并到默认分支后，GitHub 会自动关闭该 Issue。
- PR 只覆盖部分需求或只完成子项时，写 `Refs #XX`（也可写“关联 #XX”），并注明仍待完成的需求。
- 涉及多个 Issue 时，逐个填写编号和对应关键词。

## 测试与接口契约

本地提交前，在仓库根目录执行 Rust CI 门禁命令，并在 PR 正文记录结果（完整流程见 [Rust CI](.github/workflows/ci-rust.yml) 与 [主 CI](.github/workflows/ci.yml)）：

```sh
cargo fmt --manifest-path rust/Cargo.toml --all -- --check
cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --manifest-path rust/Cargo.toml --workspace
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-rust-layers
cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test python_residual
```

`proofmesh/schema/sql/migrations/<version>-<name>.sql` 由 `pm-data/build.rs` 在编译期自动发现并内嵌进 `pm-host`（无需手工维护 JSON 迁移列表或提交生成物；新增迁移建议使用 `YYMMDDNN` 版本号避免并行分支撞号，已发布的 `0001..0047` 迁移保持字节级不可变）；无 Python 环境下的原生 PG16 回归门禁见[原生 PG16 测试](docs/NATIVE_PG_TESTS.md)。增删或重命名离线 Python 脚本时同步更新 `docs/505-python-residual.tsv`，填写分类、负责事项与退役条件，既有 Python 回归校验可运行 `python -m pytest -q`。

- 调整 MCP 参数、节点状态或证明格式时，同步更新相关测试和[接口契约](docs/INTERFACE_CONTRACT.md)。
- 测试角色工具目录时，将 `tools/list` 的响应与 `rust/crates/pm-service/src/mcp/catalog.rs` 中的工具集合比对，避免硬编码工具总数。
- 工具 JSON Schema 遵循 OpenAI / Moonshot / Gemini 兼容子集。每个属性显式声明单一 `type`，
  `enum` 与 `type` 一致，数组须声明带类型的 `items`，`required` 只引用同层属性。新增或修改工具时同步更新
  `rust/crates/pm-service/src/mcp/tool_schema.rs` 与 `rust/crates/pm-service/src/mcp/catalog.rs`，并运行 `cargo test --manifest-path rust/Cargo.toml -p pm-service`。

## Windows 兼容性

- 调用 `os.fchmod` 等 POSIX 专属函数前，先检查平台或函数是否可用。
- 清理目录时显式处理 `.git` 对象等只读文件，避免用 `ignore_errors=True` 掩盖失败。
- 写出 JSON 配置统一使用无 BOM 的 UTF-8。

## macOS 兼容性

- 进程组清理要同时容忍 `ProcessLookupError`（Linux ESRCH）与 `PermissionError`（macOS EPERM）：
  两者都表示进程组里已没有可回收的成员。
- 测试夹具不要硬编码 `/usr/bin`：系统工具可能位于 `/bin`，按实际路径查找。
- 平台相关分支用模拟平台参数覆盖，使每个 CI 主机都能验证 macOS/Windows 行为。

## 工单与验证材料

工单、截图、日志和测试夹具只使用公开玩具题。
真实未核验源码、编译日志、团队数据库、KProof、官方租约与凭据留在团队私有环境。
涉及平台权限、租约或提交方式的变化，应先与唯一网关管理员核对。
