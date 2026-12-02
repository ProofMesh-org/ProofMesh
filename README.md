# ProofMesh

**A logical agent cluster for collaborative Lean 4 theorem proving**

> 可以把 ProofMesh 理解为一个**开源、透明、随时可摘下的「Lean 4 虚空终端（Akasha Terminal）」**：把社区里零散的 AI Agent 算力与碎片时间汇聚成共享集群，交给懂数学的 Planner 协作推进形式化证明。

ProofMesh 是为 [goldbach-proofs](https://github.com/CGandGameEngineLearner/goldbach-proofs) 及类似大型形式化数学项目构建的 **Agent 协作数学证明基础设施**，让不同时在线的成员接力证明同一个 Lean 4 定理：Codex CLI、Claude Code、Cursor、Gemini CLI、Qwen Code、OpenCode、VS Code Copilot、Cline、Roo Code、Continue、goose、Zed、Kimi Code、Copilot CLI、iFlow CLI、Antigravity 共 16 种客户端，注册配置由 `proofmesh connect` 生成。成员领取闭合子引理，可以提交完整证明，也可以先证明“这些更小的子引理足以推出我的目标”，再把子任务留给下一班。服务将整棵证明树拼成一个单文件。

<details>
<summary>如果你玩过《原神》，10 秒看懂 ProofMesh（开源透明版「虚空终端」）</summary>

- **戴上虚空终端 ↔ 一行命令接入 MCP**：本地无需安装重型 Lean/Mathlib 环境，Codex CLI 一条命令连上就能贡献碎片化算力；**随时可摘**（支持 `available_minutes` / `token_budget` 自设上限，掉线自动保留 checkpoint 交接）。
- **汇聚须弥算力 ↔ 分布式逻辑 Agent 集群**：把大家零散的 20–30 分钟和闲置 Token 聚成共享算力池，交给有数学背景的 **Planner** 规划方向与可控拆题——且不是“教令院一言堂”，支持复数 Planner 并行推进各自课题。
- **拒绝“虚假的梦境” ↔ Lean 4 内核 + `#print axioms` 公理审计**：任何 `sorry`、占位符或越权公理都会被独立 Verifier 节点池当场拦下，只有严格通过编译检查的闭合引理才能合入最终证明。
- **反大贤者黑箱 ↔ 公开透明的实时节点榜**：绝不暗箱收割算力，也不抢功——你证过的每条引理、交接的草稿、反挂机服务端活跃时长、自报 Token 与 Verifier 编译算力全部实时上榜，并写入最终鸣谢。

</details>

仓库提供 Python 3.11+ 标准库实现、SQLite 黑板、HTTP 看板、按角色提供的 MCP 工具（Prover 14 个，Planner 和 Admin 默认各 26 个，开启 `--allow-agent-approve-replan` 后各 27 个），以及公开玩具定理 `Conjectures.Demo.EvenSumBound` 的完整演示。

一台机器即可兼任房主、Planner 和 Prover。Planner 使用同一 MCP 端点自主证明、拆分 1–8 个子引理、写指导意见、回收租约，以及取回合并证明和鸣谢。可把单人模式或相应团队角色的提示词直接交给 Codex。[五分钟角色指南](docs/ROLE_GUIDES.md)

## Host 实时集群大屏

打开 Host 的 `/live` 或 `/status` 查看在线 Planner、Prover、Verifier 和编译槽位、累计运行指标、成果榜及验证动态。点击任务卡片进入工作台，在「快速拉人加入」按角色生成接入命令。页面每 5 秒刷新，Host 运行时长每秒更新。

房主可用 `proofmesh serve --db team.sqlite3 --tokens-file members.json --public-dashboard` 开放匿名大屏，或设置 `PROOFMESH_PUBLIC_DASHBOARD=1`。公开数据包含成员、任务名、贡献量与运行状态，证明内容和 MCP 仍需令牌。默认启用令牌的 Host 也要求大屏访客登录。

```sh
proofmesh live --url "$PROOFMESH_URL"         # 终端摘要，可从环境读取 PROOFMESH_TOKEN
proofmesh live --db team.sqlite3 --json       # 离线快照
```

集成监控可读取 `GET /api/cluster/live`。URL 使用 Host 基址，MCP 客户端另加 `/mcp`。

## 客户端升级

```sh
proofmesh upgrade --url "$PROOFMESH_URL" --check  # 查询 Host 版本
proofmesh upgrade --version 2.10.0                # 安装指定发布版
proofmesh upgrade --source ./ProofMesh            # 安装本地可信工作副本
proofmesh verifier-worker --url "$PROOFMESH_URL" --auto-update
```

Host 只公布版本号。客户端默认从 `https://github.com/zhu-chen/ProofMesh.git` 安装对应的 `vX.Y.Z` 标签，也可用 `--source` 或 Worker 的 `--update-source` 自行指定可信来源。自动升级默认关闭；启用后，Worker 会等待在途作业完成再重启。大屏显示 Host 和 Worker 版本，房主可用 `--public-live-cache-seconds 5` 为匿名快照启用五秒缓存。

## 任务公告与共享经验板

在任务工作台发布 Mathlib 引理、证明思路、阻塞或问题，可关联具体节点。领取节点时只推送最近 10 条权威公告。同伴笔记数见 `untrusted_notes_count`，按需调用 `list_notes` 查看。Planner 和 Admin 可发布权威广播。访客可查看公告总数。成员登录后可阅读最近 20 条公告和任务标签。

```sh
proofmesh notes post --url "$PROOFMESH_URL" --task-id "$TASK_ID" --kind question --content "两个子节点是否都需要自然数假设？"
proofmesh notes list --url "$PROOFMESH_URL" --task-id "$TASK_ID" --since-id 0 --limit 10 --json
```

远程命令从 `PROOFMESH_TOKEN` 读取身份。本机房主可将 `--url` 换为 `--db team.sqlite3`，以本地 Planner 身份读写公告。

## 自助邀请与令牌吊销

管理员或单令牌房主登录 `/live#invite`，选择 prover 或 planner、次数和有效期，复制群发链接 `/live#invite?code=…`。成员打开链接，填写成员 ID，将仅显示一次的个人令牌保存到本机 `PROOFMESH_TOKEN`，即可使用页面生成的接入命令。请在 HTTPS 团队 Host 上分发链接。

```sh
proofmesh invite create --url "$PROOFMESH_URL" --role prover --max-uses 20
proofmesh invite list --url "$PROOFMESH_URL"
proofmesh invite revoke "$INVITE_ID" --url "$PROOFMESH_URL"
proofmesh tokens list --url "$PROOFMESH_URL"
proofmesh tokens revoke "$TOKEN_ID" --url "$PROOFMESH_URL"
```

命令从环境变量读取管理员令牌，也支持 `--db team.sqlite3` 直接操作本地数据库。作废邀请码会关闭后续兑换。吊销个人令牌会同步释放该成员所有活跃租约。成员名永久保留，注册时忽略大小写。两项操作均无需重启 Host。

## L1 验证环境

团队鉴权的本地 Lean Host 和所有 Lean Worker 启动时检查 L1 沙箱。默认 `--l1-sandbox auto` 优先使用显式配置的 `--l1-image` 和 Docker，其次使用通过探测的 Linux bubblewrap。缺少可用沙箱时启动失败。单机无鉴权开发允许自动回退；运维显式选择 `--unsafe-host-l1` 时，服务会记录警告。可在 `/api/health` 查看 `l1_sandbox` 和 `unsafe_host_l1`。

Docker 默认限制 8g 内存、64 个进程和 2 个 CPU。Linux 的 bubblewrap 使用只读宿主文件系统和私有网络、临时目录，用户级 systemd scope 可用时施加内存和任务数限制。应使用仅能读取验证项目和工具链的专用账户。Mathlib 大题可用 `--l1-memory-limit 10g` 或 `12g`，小机器可用 `6g`。严格 L1 和合并预检仅接受 `propext`、`Classical.choice`、`Quot.sound`。

## Codex CLI 快速接入

以下命令请由你在本机终端审核后手动执行，切勿交给 Agent 自动执行。先在专用账户或客户端配置中仅启用 ProofMesh MCP。每次启动 Prover 都创建私有空目录，避开含 SSH 密钥、`.git` 或其他秘密的目录。下面是 POSIX 终端示例，Windows 可在 WSL 中运行。

```sh
workspace=$(mktemp -d /tmp/proofmesh-sandbox.XXXXXXXX) && cd "$workspace"
```

从团队取得 MCP 地址 `PROOFMESH_URL`、成员令牌 `PROOFMESH_TOKEN` 和成员 ID；定向参与时再取得任务 ID。私有服务可任选一种连接方式。在启动 Codex 的 shell 中设置环境变量。

**默认不设时间和 Token 上限。** Codex 可直接连接 Streamable HTTP 开工：

```sh
codex mcp add proofmesh --url "$PROOFMESH_URL" --bearer-token-env-var PROOFMESH_TOKEN
```

需要预算时可在认领时声明 `available_minutes`、`max_verify_attempts` 或供 Agent 自行跟踪的 `token_budget`。无论声明多长时间，服务端都会在不活跃超过短租约（默认 25 分钟）后回收节点。长时间推导时请在到期前调用 `renew_lease`。

需要本地时间和调用次数上限时，先安装 ProofMesh 命令行入口，再注册 stdio 代理：

```sh
codex mcp add proofmesh -- proofmesh-mcp-stdio --url "$PROOFMESH_URL" --max-minutes 20 --max-calls 15
```

私有 stdio 代理需在 Codex 配置 `[mcp_servers.proofmesh]` 下设置 `env_vars = ["PROOFMESH_TOKEN"]`，由环境转交令牌。运行 `codex mcp list` 检查注册结果。[Codex MCP 配置](https://developers.openai.com/codex/mcp/)

在上述目录启动只读 Codex 会话。进程环境只传入一个业务凭据 `PROOFMESH_TOKEN`。将成员接入指南中的 Standard Prover System Prompt 粘贴给它。

```sh
env -i HOME="$HOME" PATH="$PATH" TERM="$TERM" PROOFMESH_TOKEN="$PROOFMESH_TOKEN" codex --sandbox read-only --disable shell_tool --disable unified_exec
```

## Claude Code

在同一个专用空目录手动完成 MCP 注册后启动 Claude Code。

```sh
claude --disallowedTools "Bash,Edit,Write,MultiEdit,NotebookEdit,Read,Glob,Grep,WebFetch,WebSearch" --allowedTools "mcp__proofmesh__*"
```

本机演示可执行 `claude mcp add --transport http proofmesh http://127.0.0.1:8765/mcp`。

## Cursor

使用 stdio 时，请在自己的虚拟环境中手动运行 `python -m pip install git+https://github.com/zhu-chen/ProofMesh.git@v2.10.0`，再在专用空目录配置 `proofmesh-mcp-stdio`。将 Cursor 的可用工具限制为 ProofMesh MCP。

在 `.cursor/mcp.json` 的 `mcpServers.proofmesh.url` 中填写团队 MCP 地址。私有服务的鉴权和 stdio 配置见[成员接入指南](docs/MEMBER_ONBOARDING.md#cursor)。

## 更多客户端

`proofmesh clients` 列出全部已核对的客户端，`proofmesh connect --client <id>` 直接打印该客户端可粘贴的注册配置；`--json` 输出机器可读结构，`--mode stdio` 强制使用本地 stdio 代理，`--token-env` 指定令牌所在的环境变量（与默认名 `PROOFMESH_TOKEN` 相同时不写入配置，保持与页面固定版本的兼容），`--token-file` 让代理改从私有文件读取；`--shell posix|cmd|powershell` 控制命令的引用风格（默认按当前平台，Windows 下为 cmd，带空格的路径仍是单个参数）。

```sh
proofmesh clients
proofmesh connect --client gemini-cli
proofmesh connect --client claude-code --json
```

| 客户端 | `--client` | 默认传输 | 注册位置 |
| :--- | :--- | :--- | :--- |
| Codex CLI | `codex` | 命令行 | `codex mcp add` |
| Claude Code | `claude-code` | 命令行 | 用户级 MCP 配置 |
| Cursor | `cursor` | stdio 代理 | `.cursor/mcp.json` |
| Gemini CLI | `gemini-cli` | stdio 代理 | `~/.gemini/settings.json` |
| Qwen Code | `qwen-code` | stdio 代理 | `~/.qwen/settings.json` |
| OpenCode | `opencode` | Streamable HTTP | `opencode.json` |
| VS Code + GitHub Copilot | `vscode-copilot` | Streamable HTTP | `.vscode/mcp.json` |
| Cline | `cline` | stdio 代理 | `cline_mcp_settings.json` |
| Roo Code | `roo-code` | Streamable HTTP | `.roo/mcp.json` |
| Continue | `continue` | Streamable HTTP | `~/.continue/config.yaml` |
| goose | `goose` | stdio 代理 | `~/.config/goose/config.yaml` |
| Zed | `zed` | stdio 代理 | `~/.config/zed/settings.json` |
| Kimi Code | `kimi-code` | Streamable HTTP | `~/.kimi-code/mcp.json` |
| GitHub Copilot CLI | `copilot-cli` | Streamable HTTP | `~/.copilot/mcp-config.json` |
| iFlow CLI | `iflow` | stdio 代理 | `~/.iflow/settings.json` |
| Antigravity | `antigravity` | stdio 代理 | `~/.gemini/config/mcp_config.json` |

两条规则决定用哪种传输：**令牌不落盘**——只有能在 HTTP 头里展开环境变量的客户端才写 HTTP 条目，其余一律走 `proofmesh-mcp-stdio` 本地代理（令牌从 `PROOFMESH_TOKEN` 读取，或用 `--token-file` 指向一个 0600 私有文件）；**`harness` 填注册表里的 `harness` 字段**（多数与 `--client` 相同，VS Code Copilot 与 Copilot CLI 分别上报 `github-copilot` / `github-copilot-cli`）。每个客户端的字段差异（OpenCode 的 `mcp.servers`、Continue 的 `requestOptions.headers`、Cline 的 `streamableHttp` 与 Roo 的 `streamable-http` 等）已由生成器处理，不要手抄。

## 五分钟运行

在仓库根目录执行：

```sh
python3 examples/run_demo.py
```

演示启动临时 HTTP 服务，把内部租约缩短到 1 秒。三个模拟客户端通过 MCP 完成掉线回收、失败记录交接和递归拆分，最后打印 `2 + 2 ≤ 8` 的五个 Lean 声明。默认 `backend=mock` 用于演练协作流程。已有 Lean 4 和 Lake 时可用 `python3 examples/run_demo.py --verifier-backend lean` 做真实 L1 编译。

长期运行同一个演示黑板：

```sh
python3 -m proofmesh.server --db demo.sqlite3 --seed-demo --verifier-backend mock
```

打开 <http://127.0.0.1:8765/> 查看节点、规划指导、剩余租期、失败记录、合并证明与贡献记录。客户端连接 `http://127.0.0.1:8765/mcp`。

安装命令行入口后也可执行：

```sh
python3 -m venv .venv
. .venv/bin/activate
python -m pip install -e .
proofmesh serve --db demo.sqlite3 --seed-demo --verifier-backend mock
```

房主可用 `proofmesh doctor --lean-project "$PROOFMESH_LEAN_PROJECT"` 核对工具链和 Mathlib 缓存，用 `proofmesh smoke-test --backend lean` 在临时黑板演练认领、验证、拆分和合并。默认的 `proofmesh smoke-test` 使用 mock。

```sh
proofmesh init-tokens --planner alice,bob --provers chen,lin --admins lead --out team-tokens.json
proofmesh serve --db team.sqlite3 --tokens-file team-tokens.json --verifier-backend lean
```

具名 Planner 建题后成为 `owner_planner`，可用 `update_task_policy` 添加 `co_planners`、调整 `priority` 或暂停自动派发。Admin 可管理全黑板。Prover 调用 `claim_next_node` 即可从多位 Planner 的任务中认领下一节点，指定节点时仍可用 `claim_node`。控制台、`GET /api/dispatch/queue` 和 `proofmesh dispatch-queue --url "$BASE"` 展示同一排名，Planner 和 Admin 也可调用 MCP 的 `get_dispatch_queue`。

### 按模型能力派发

ProofMesh 2.6 的 Host 以 FrontierMath v2（Epoch AI）和 MathArena（ETH Zurich）为分级参考。随版本发布的 S/A/B/C 目录分别代表前沿攻坚、强证明、常规证明和机械工作，C 档以 deepseek-flash 为下限。低于下限及未分类模型归 U，设置 `min_tier="C"` 即可限制领取资格。运行 `proofmesh tiers` 查看完整目录，或用 `proofmesh tiers gpt-6.2-astra deepseek-flash --json` 分类。查询运行中的 Host 可加 `--url "$BASE"`。

Planner 可在 `child_specs` 中用 `{"difficulty":"hard","min_tier":"A"}` 标记瓶颈，或在工作台点击「调整分级」。常规展开可设为 `chore`。Prover 认领时传实际的 `model_id`。Host 优先派发难度匹配的节点，最低档位允许时也会跨档派发。

### 处理卡住的节点

同一版本的失败报告会影响路由。常规节点连续积累两条不同失败记录后，较低档模型再次报告策略受阻、超时或内存耗尽，可触发升档。需要修改证明树时，Host 把节点标为 `NEEDS_REPLAN`，并在任务公告中写入触发原因。

Prover 可用 `propose_replan` 提交新胶水、保留的直属子节点和建议新增的子命题。Lean L1 验证通过后，Planner 可在工作台查看理由并点击「采纳重拆」或「拒绝」。默认由人类通过工作台或 `proofmesh proposals approve/reject` 审批。Host 显式启用 `--allow-agent-approve-replan` 后才开放 MCP 审批。已保留子树的证明与署名继续计入贡献榜。每个节点最多重拆五次。

```sh
proofmesh planner-watch --url "$BASE" --once --json
proofmesh proposals list --url "$BASE" --task-id "$TASK_ID" --status PENDING --json
proofmesh proposals approve "$PROPOSAL_ID" --url "$BASE" --task-id "$TASK_ID"
```

`planner-watch` 默认每 15 秒检查一次。用 `--on-event-cmd` 指定本地程序，它从环境变量 `PROOFMESH_WATCH_EVENT_JSON` 读取待处理节点和提案 ID。上述命令也可用 `--db team.sqlite3` 操作本地黑板。

用 `proofmesh status --db team.sqlite3` 查看任务 ID。任务合并后可用 `proofmesh export-merged "$TASK_ID" --db team.sqlite3 --check-axioms --out Proof.lean` 导出经 Lean 公理检查的源码。远程操作可把 `--db team.sqlite3` 换成 `--url "$BASE"`，并通过环境变量 `PROOFMESH_TOKEN` 提供令牌。控制台显示最近验证耗时和峰值内存，Planner 可直接设置指导或释放租约。

私有部署在 HTTPS 反向代理后提供服务，成员使用各自的内部令牌。兼容的单令牌配置 `PROOFMESH_TOKEN` 拥有规划者权限。看板连接表单仅在当前页面使用令牌。各客户端的配置、令牌传递方式与接手提示词见[成员接入指南](docs/MEMBER_ONBOARDING.md)。

控制台和 `GET /api/tasks/<id>/credits` 展示成员的验证叶子、已采纳拆分、协助交接及促成重规划的报告，并提供可复制的原始署名。各窗口以冒号前的成员名合计。服务端活跃时间只计到最后一次活动，最多折算 6 分。可选的自报 Token 最多折算 4 分；一个验证叶子值 10 分。

成员可用 `proofmesh leaderboard --url "$BASE"` 或 `GET /api/leaderboard` 查看全榜。房主可用 `proofmesh leaderboard --db team.sqlite3 --json` 导出，Planner 可调用 MCP 工具 `get_leaderboard`。证明提交、拆分、检查点、失败报告和 Planner 重规划均支持按增量填报 `tokens_used`、`input_tokens`、`output_tokens`。

## 分布式验证池

默认的 `--verifier-mode local` 在 Host 本机编译。选用 `remote` 后，低配公网 Host 只运行 Python、SQLite、调度和静态检查。多位 Planner 和 Prover 继续连接同一 MCP 地址。每台较高配 Linux 节点安装 Lean 4.36.0 和相应项目缓存，通过出站 HTTPS 长轮询领取编译任务，可位于 NAT 或防火墙后。

在 Host 上生成具名凭据并启动服务，使用现有 HTTPS 反向代理公开 Host。

```sh
proofmesh init-tokens --planner alice,bob --provers chen,lin --verifiers v1,v2 --admins lead --out pool-members.json
proofmesh serve --db team.sqlite3 --tokens-file pool-members.json --verifier-mode remote
```

在各验证节点的私有环境中设置 Host 基址 `BASE`、该节点的 `PROOFMESH_TOKEN` 和 `PROOFMESH_LEAN_PROJECT`。下例用于 v1，第二台使用自己的令牌和节点 ID。

```sh
proofmesh verifier-worker --url "$BASE" --worker-id v1 --backend lean --max-concurrency 2
```

成员可用 `proofmesh verifiers --url "$BASE"` 或看板查看节点、队列与完成数。房主可用 `proofmesh verifiers --db team.sqlite3 --json` 读取上次启动的 Host 配置和数据库快照。远程 L2 需要 Host 加 `--remote-l2`，并在至少一个 Worker 上设置预装镜像 `PROOFMESH_L2_IMAGE`。[验证节点部署](docs/ROLE_GUIDES.md#独立验证节点)

Planner、Prover 或 Admin 也可以在自己的机器上运行 Worker。在成员名单中用同一个名字兼任两种角色，例如 `--planner alice --provers bob --verifiers alice,gpu1`。Alice 用同一枚令牌连接 MCP 和 Worker。Host 仅为草稿检查设置本机优先。正式证明、胶水、L2 和公理审计交给静态可信 Worker。本机离线或已满时，共享池立即可领。本机心跳正常却未领取时，共享池在默认 3 秒后接手。

已有 Goldbach 或 goldbach-proofs 检出的成员可直接复用 Lean 4.36.0 和 Mathlib 缓存。在自己的机器上执行以下命令。持有静态可信身份时，去掉 `--only-own` 可参与共享池。仅草稿身份始终只能领取自己的草稿。

```sh
proofmesh doctor --write-config ~/.config/proofmesh/verifier.json
proofmesh verifier-worker --config ~/.config/proofmesh/verifier.json --url "$BASE" --backend lean --only-own
```

## 掉线后保留了什么

```mermaid
flowchart LR
    A[16 种 Agent 客户端] -->|MCP HTTP 或 stdio| B[ProofMesh 服务]
    B <--> D[(SQLite WAL 黑板)]
    B --> V[L1 单节点检查]
    V -->|证明或已检查的拆分| D
    D -->|叶子全部完成| M[命名空间合并器]
    M -->|配置预装镜像| L[L2 Docker 全文件编译]
    D --> W[私有看板]
```

若几名成员同时填一个证明里的 `sorry`，后续成员往往需要还原前面成员留下的局部变量和 tactic 状态。ProofMesh 把交接点固定为带完整命题和依赖的闭合引理。例如，证明者先提交 `2 + 2 ≤ 4` 和 `4 ≤ 6` 两个子目标以及使用传递性的胶水证明，就可以下线。两个子目标可分别认领。默认 25 分钟租约到期后开放重领，已提交的拆分与保存的草稿都保存在 SQLite 中。

建题时可用 `shared_prelude` 定义所有节点共用的概念或引理，证明中用 `ProofMesh.Shared.<名称>` 引用。例如，在 `sub_2` 的子题规格中写 `"depends_on": ["sub_1"]`，即可在其证明中用 `sub_1` 作为假设。两个节点可并行认领，合并时先输出 `sub_1` 的闭合定理。

## Goldbach 协作边界

按本仓库的调研报告，真实任务由受控网关持有唯一官方租约和凭据，成员使用内部短租约。未获平台权威核验的源码、KProof、租约和凭据仅在私有环境流转。公开仓库和 CI 只使用玩具题。

合并文件遵守顶部导入、命名空间隔离、禁用占位证明等静态约束。线上提交前还需核对冻结签名、固定工具链、社区依赖传递闭包，完成干净环境编译和官方内核复核。L3 由管理员通过原版 `tools/goldbach.py submit` 执行。本演示的终点是本地合并或已配置的 L2 预检。

[可行性与平台规则依据](feasibility_report.md) · [架构与接口](docs/ARCHITECTURE.md) · [成员接入](docs/MEMBER_ONBOARDING.md) · [贡献指南](CONTRIBUTING.md)

## 团队部署

在较高配 Linux 节点部署 Verifier。将每位成员的内部令牌写入服务账户可读的私有 JSON 文件，通过 `--tokens-file` 加载。网关使用 planner 令牌导入任务，成员使用各自的 prover 令牌连接 MCP。systemd、Caddy 和 L2 镜像模板在 [deploy](deploy/)。

```sh
proofmesh-import-gap .git/goldbach-lease.json --url https://proof.example.org/api/tasks
```

设置 `PROOFMESH_TOKEN` 为内部 planner 令牌。导入器只提取 gap ID、模块、命题和导入。可追加 `--skeleton skeleton.json` 提供初始拆分。成员可提交多行命题和节点局部 `helpers`。规划者通过 `replan_node` 替换子树。可选 toolkit 的 `check_guards.py` 接入方式见[架构与接口](docs/ARCHITECTURE.md)。

## 联系我们与支持

ProofMesh 是面向 [CGandGameEngineLearner/goldbach-proofs](https://github.com/CGandGameEngineLearner/goldbach-proofs) 以及类似大规模形式化数学工程构建的开源 Agent 协作证明基础设施。

- **QQ 交流群**：`839963861`（欢迎加入交流 Lean 4 形式化、多 Agent 协作证明、集群部署或贡献算力）
- **GitHub 仓库**：如果这个项目对你有帮助或觉得有趣，欢迎随手点一个 **Star ⭐** 支持一下！也欢迎通过 Issue 和 PR 一起共建。
