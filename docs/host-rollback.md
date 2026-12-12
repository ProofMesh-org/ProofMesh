# 在升级后的 PostgreSQL 16 上回退 v3.0.0 Host

这项演练检查 [#349](https://github.com/ProofMesh-org/ProofMesh/issues/349) 和 [#505](https://github.com/ProofMesh-org/ProofMesh/issues/505) 的 Host 二进制回退窗口。保留新版数据库，切回旧版 Host 后，原 Prover 需要能续租、读回提交状态、重试同一提交并写入新 checkpoint。

## 复跑

在 Engine 仓库根目录运行。准备独立、空白的 PostgreSQL 16 测试库，把连接地址放入 `PROOFMESH_DATABASE_URL`。测试账号需要创建临时 schema 的权限。测试使用独立的随机 schema，退出时清理该 schema。使用本机回环端口，不需要 Python、外部网关或在线账号。

```sh
set -eu
: "${PROOFMESH_DATABASE_URL:?请先配置独立的 PG16 测试库}"
lab=$(mktemp -d)
git archive v3.0.0 | tar -x -C "$lab"
cargo build --locked --manifest-path "$lab/rust/Cargo.toml" \
  --target-dir "$lab/target" -p pm-host
export PM_V3_HOST="$lab/target/debug/pm-host"
cargo test --locked --manifest-path rust/Cargo.toml -p pm-host \
  --test host_rollback -- --ignored --nocapture
```

[集成测试](../rust/crates/pm-host/tests/host_rollback.rs) 要求显式提供旧版二进制。旧版与当前版本分别构建，避免同名可执行文件相互覆盖。默认工作区测试会跳过这项演练。

## 判断依据

1. 用 v3.0.0 的 `pm-host --migrate` 初始化库。通过 REST 创建合成任务，通过 MCP 领取节点并保存带提交 ID 的 checkpoint。
2. 停止旧进程，用候选版本迁移并启动。检查原有迁移记录的版本、名称、校验和与应用时间均保留。读取任务并续租，重放原 checkpoint，提交一份合成证明并保留排队中的作业。
3. 停止候选进程，直接启动旧版 Host。保留数据库和队列现状，跳过旧版迁移。用同一身份、租约轮次和提交 ID 查询并重试。要求返回同一作业，原 checkpoint 可重放，新 checkpoint 可写入，迁移记录保持不变。

任一断言失败都应暂停该版本组合的回退放行。保留错误信息和对应提交，先在隔离库定位失败步骤。

## 2026-12-12 演练记录

Linux x86_64，PostgreSQL 16.2，Cargo 1.100.1。旧版取自 [v3.0.0](https://github.com/ProofMesh-org/ProofMesh/commit/ef31e318d60a1030b9af24a958aa6f0e462f28d5)，候选版取自 [dev](https://github.com/ProofMesh-org/ProofMesh/commit/aaff0fd744583ddfce4cd647b767c2872b4c3494)。两个版本均从对应提交按 Cargo.lock 本地编译。

| 阶段 | 预期 | 实测 |
| --- | --- | --- |
| v3.0.0 建库并写入 | 迁移到 7，建立第一轮租约 | 版本 7，领取成功，首次保存 checkpoint 成功 |
| dev 升级 | 追加迁移，保留原租约和回执 | 追加 8、9，原迁移记录未变，同轮续租成功，checkpoint 重放返回原保存时间，提交进入 QUEUED |
| v3.0.0 复用升级后的库 | 同轮可续租，重试不重复入队，允许新写入 | 任务与持有人一致，续租成功，查询与重试均返回原作业，新增 checkpoint 成功。最终保留两条 checkpoint 回执、一条公开验证作业，迁移记录仍到 9 且逐行未变 |

这个结果只覆盖上述提交组合与读写路径。迁移或 Host 版本变化后应重新运行。

## 验收范围

使用真实 Rust Host 进程、HTTP/MCP 和 PostgreSQL，验证后端设为 mock，关闭后台回收。作业保持排队以检验在途提交。Worker 执行、正式提交、生产切流和 Web / Client 独立回退仍需单独验收。历史数据、备份恢复和旧 Python 读路径见[迁移演练记录](pg-migration-evidence.md)。
