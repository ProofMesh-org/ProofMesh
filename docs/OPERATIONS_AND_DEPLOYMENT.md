# 集群运维、安全边界与团队部署

本文汇总 Host 实时大屏、两档自由组合邀请码、L1 沙箱安全边界、分布式验证池、客户端热升级、团队部署以及 Goldbach 协作边界。日常证明与调度工作流见[协作工作流与分层派发](WORKFLOW_AND_DISPATCH.md)，角色上手见[五分钟角色指南](ROLE_GUIDES.md)。

## Host 实时集群大屏

打开 Host 的 `/live` 或 `/status` 查看在线 Planner、Prover、Verifier、编译槽位、累计运行指标、成果榜及验证动态。点击任务卡片进入工作台，在「快速拉人加入」管理邀请码并按角色/客户端生成接入命令。页面每 5 秒刷新，Host 运行时长每秒更新。

```sh
proofmesh serve --db team.sqlite3 --tokens-file members.json --public-dashboard --public-live-cache-seconds 2
proofmesh live --url "$PROOFMESH_URL"         # 终端摘要（从 PROOFMESH_TOKEN 读取身份）
proofmesh live --db team.sqlite3 --json       # 离线快照
```

- 开启 `--public-dashboard`（或 `PROOFMESH_PUBLIC_DASHBOARD=1`）后，访客可浏览脱敏快照（包含成员、任务名、贡献量与运行状态；隐藏公告正文、任务标签与诊断详情）。证明内容、工作台和 MCP 仍严格要求令牌。
- 集成监控可读取 `GET /api/cluster/live`；Host 基址用于看板和 REST，MCP 客户端路径另加 `/mcp`。

## 两档自由组合邀请与令牌治理

管理员登录 `/live#invite` 或通过 CLI，只需签发**两类邀请码**（免重启立即生效）：

1. **无 Planner 权限（`prover`）**：成员兑换时可自由勾选 `Prover`、`Verifier` 或 `Prover + Verifier`。勾选 `Verifier` 默认签发低信任 `draft_verifier`（仅能验证本人草稿，防陌生人伪造集群严格结果）；管理员可在后台「成员令牌列表」一键点击 **「设为可信算力」** 将信得过的节点即时升为 `trusted_verifier`（或随时「取消可信」）。
2. **有 Planner 权限（`planner`）**：成员兑换时可自由组合 `Planner`、`Prover`、`Verifier`；勾选 `Verifier` 同样只签发低信任 `draft_verifier`，`trusted_verifier` 必须由管理员在「成员令牌列表」显式授予。

```sh
proofmesh invite create --url "$PROOFMESH_URL" --role prover --max-uses 20
proofmesh invite create --url "$PROOFMESH_URL" --role planner --max-uses 5
proofmesh invite list --url "$PROOFMESH_URL"
proofmesh invite revoke "$INVITE_ID" --url "$PROOFMESH_URL"
proofmesh tokens list --url "$PROOFMESH_URL"
proofmesh tokens trust "$TOKEN_ID" --url "$PROOFMESH_URL"     # 一键设为可信算力
proofmesh tokens untrust "$TOKEN_ID" --url "$PROOFMESH_URL"   # 降回草稿验证器
proofmesh tokens revoke "$TOKEN_ID" --url "$PROOFMESH_URL"    # 立即吊销并释放活跃租约
```

- 请在 HTTPS 团队 Host 上分发群发链接 `/live#invite?code=…&scope=…`；个人令牌仅展示一次。
- 邀请码不再授予可信算力：兑换时请求 `trusted_verifier` 会被拒绝（`invite does not grant requested role`）。已签发的 `trusted_verifier` 令牌继续按可信算力工作，管理员可随时用 `tokens untrust` 降级。
- 成员 ID 限制为 1–32 位 ASCII 字母/数字/点/下划线/连字符，忽略大小写永久保留（吊销后仍保留）。
- 受邀 Planner 建题与后续调优的 priority 默认最高为 80；Host 可用 `PROOFMESH_PLANNER_PRIORITY_CAP` 设置 1–100。Admin 不受此上限限制，仍可设 1–100。
- 上述命令也支持 `--db team.sqlite3` 直接操作本地数据库。

## L1 验证沙箱与公理审计

启用团队鉴权的本地 Lean Host、所有 Lean Worker，以及 `export-merged --check-axioms` / 离线 `proposals approve --db` 默认强制检查 L1 沙箱：

- `--l1-sandbox auto` 优先使用显式配置的 `--l1-image` + Docker，其次使用 Linux `bubblewrap`。缺少可用沙箱时直接拒绝启动（除非显式传入 `--unsafe-host-l1`，并记录警告）。可在 `/api/health` 查看 `l1_sandbox` 与 `unsafe_host_l1`。
- **Docker L1**：断网、`--read-only`、丢弃全部 Linux Capabilities、`no-new-privileges`、非 root，默认限制 `8g` 内存、`64` 进程、`2` CPU，内外层超时留出退出余量，支持 exit 137 OOM 诊断。
- **Linux `bwrap` L1**：从 `--tmpfs /` 构建最小只读根视图，仅挂载必要系统运行库、指定 Lean 工具链和公开项目目录，显式拒绝挂载 `$HOME`、`~/.config`、`~/.ssh` 与整个 `~/.elan/toolchains`；通过 `systemd-run --user --scope` 在启动 Lean 前验证内核 cgroup v2 的 `memory.max`、`memory.swap.max == 0`、`pids.max`、`cpu.max` 全部生效，并附加 `--die-with-parent` 与内层 `timeout`。
- Mathlib 大题建议 `--l1-memory-limit 10g` 或 `12g`，小机器可用 `6g`。严格 L1、合并预检与导出复核均追加 `#print axioms`，仅接受 `propext`、`Classical.choice`、`Quot.sound`。
- 混合版本集群中，Host 要求 Lean L1/AXIOMS Worker 通过心跳上报 `v2.10.0` 及以上版本。

## 分布式验证池与本机优先调度

默认 `--verifier-mode local` 在 Host 本机编译；选用 `remote` 后，低配公网 Host 只跑 Python、SQLite、调度与静态检查，高配 Linux 节点通过出站 HTTPS 长轮询领取编译作业（可位于 NAT 或防火墙后）：

```sh
# Host（公网低配机，挂 HTTPS 反向代理，建议同时传 --trust-proxy-hops 1）
proofmesh init-tokens --planner alice,bob --provers chen,lin --verifiers v1,v2 --admins lead --out pool-members.json
proofmesh serve --db team.sqlite3 --tokens-file pool-members.json --verifier-mode remote --trust-proxy-hops 1

# 可信 Verifier 节点（大内存 Linux 机，配置好 PROOFMESH_TOKEN 与 PROOFMESH_LEAN_PROJECT）
proofmesh verifier-worker --url "$BASE" --worker-id v1 --backend lean --max-concurrency 2 --l1-sandbox bwrap --l1-memory-limit 10g
```

- 成员可用 `proofmesh verifiers --url "$BASE"` 或看板查看节点状态、槽位与排队数。远程 L2 需 Host 加 `--remote-l2`，且至少一台可信 Worker 配置预装镜像 `PROOFMESH_L2_IMAGE`。[独立验证节点指南](ROLE_GUIDES.md#独立验证节点)
- **本机优先草稿核验**：已有 Lean 4.36.0 + Mathlib 缓存的成员可复用本机算力核验自己的草稿；离线或满载时，共享可信池自动兜底。正式证明、胶水、L2 和公理审计始终只派发给可信 Worker。

```sh
proofmesh doctor --write-config ~/.config/proofmesh/verifier.json
proofmesh verifier-worker --config ~/.config/proofmesh/verifier.json --url "$BASE" --backend lean --only-own
```

- `verifier.json` 需保持 `0600` 私有权限，支持持久化 `l1_sandbox`、`l1_image`、`l1_memory_limit`、`unsafe_host_l1` 等字段（CLI 参数优先于配置文件）。

## 客户端与 Worker 热升级

```sh
proofmesh upgrade --url "$PROOFMESH_URL" --check  # 查询 Host 版本
proofmesh upgrade --version 2.11.0                # 安装指定发布版
proofmesh upgrade --source ./ProofMesh            # 安装本地可信工作副本
proofmesh verifier-worker --url "$PROOFMESH_URL" --auto-update
```

Host 只公布版本号；客户端默认从 `https://github.com/zhu-chen/ProofMesh.git` 安装对应的 `vX.Y.Z` 标签，也可用 `--source` / `--update-source` 指定可信来源。Worker 自动升级默认关闭；开启后会等待在途认领、编译和回传全部完成后再升级并重启，失败则冷却后恢复领单。

## 团队部署与 Goldbach 协作边界

- systemd、Caddy 与 L2 Docker 镜像模板位于 [deploy/](../deploy/)；反代场景下建议配置 `--trust-proxy-hops` 并先配置凭据再暴露公网端口。
- 网关使用 Planner 令牌导入真实题目（导入器仅提取 gap ID、模块、命题与导入，支持 `--skeleton skeleton.json`）：

```sh
proofmesh-import-gap .git/goldbach-lease.json --url https://proof.example.org/api/tasks
```

- **Goldbach 协作边界**：真实任务由受控网关持有唯一官方租约与凭据，成员仅使用内部短租约；未获平台权威核验的源码、KProof、租约与凭据仅在私有环境流转，公开仓库与 CI 只使用玩具题 `Conjectures.Demo.EvenSumBound`。
- 合并输出遵守顶部导入、命名空间隔离、根冻结契约断言与禁用占位证明等静态约束；官方 L3 提交由管理员通过原版 `tools/goldbach.py submit` 完成。详细规则与可行性依据见[可行性报告](../feasibility_report.md)和[架构与接口](ARCHITECTURE.md)。
