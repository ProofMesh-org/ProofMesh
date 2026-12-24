# Verifier 镜像发布

> 本文以 `dev` 上已落地的 A1/A2（容器即沙箱）为准。Worker 直接在 `basic` 或
> `heavy` 验证镜像内运行，`--tier` 指定档位，镜像 digest 保存在 `runtime.images` 元数据中。

本文说明怎样构建和发布镜像，以及怎样把发布产物交接给 Worker 与 Host 运维。

## Client v3 参与者验证镜像

[Participant v3](../.github/workflows/participant-v3.yml) 在原生 amd64 和 arm64 上复用已发布的
Lean 4.36 和 Mathlib 层，叠加本次构建的独立 Worker。两种架构都要通过 Rust Host、PostgreSQL、
Docker Compose 与真实 Lean 的正反例验收。测试分别验证本人草稿和其他成员的开放课题草稿，并确认无任务关联的他人草稿和正式作业不会被领取。PR 只验收，不能发布。

### Engine 与 Client 的发版顺序

预发验收直接使用 Client PR 的候选提交。若先等 Client 合入 main，Client 的正式分发又要等 Engine main 发布镜像，两边就会互相等待。

1. 在 Engine 的 [发布清单](../deploy/production/release.json) 中，将 `client` 固定为已审查的 Client 提交号。核对两仓 Compose 配置，在 amd64 和 arm64 上用本次构建的镜像及 DEV 客户端跑通正反例。
2. 合入 Engine dev 前按下文启用 DEV 通道，合入后核对公开安装包和双架构镜像。用 [DEV 安装脚本](MEMBER_ONBOARDING.md#dev-预发测试) 在对应预发 Host 实测设备登录、Worker 注册与自检、MCP 认领、正确和错误草稿回执及租约释放。CI 使用临时登录会话，真实 GitHub 授权需在预发站验证。
3. 在发版记录中留下 Engine 和 Client 的完整提交号、双架构运行链接与预发结果。DEV 包的 `client-bundle.json` 记录了 `engine_commit`，可从该提交的发布清单核对 Client 的提交号。若 Client 候选提交变化，先更新引用并重新验收。
4. 验收通过后再将 Engine dev 合入 main。由[正式发布流程](../deploy/production/README.md)核对正式镜像、切换生产 Host、发布 `v3-dist` 并更新 Web。Client 合入 main 不再承担分发。

### DEV 测试通道

DEV 通道默认只验收。维护者确认预发发布窗口后，可将仓库 Actions 变量 `ENABLE_PARTICIPANT_V3_DEV` 设为 `true`。启用后，Verifier、Worker、打包脚本或此工作流的改动合入 dev 时，流水线自动发布
`ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3-dev-<Engine 完整提交号>`。
两个架构均用固定 Client 提交生成的测试包执行真实草稿验证。镜像通过匿名双架构索引检查后，
将已验收的安装包发布到本仓独立分支 `v3-dev-dist`，再逐个比对公开下载。
测试包绑定同一提交的镜像与预发 Host，详见[测试入口](MEMBER_ONBOARDING.md#dev-预发测试)。
更新 Client 时在工作流中审查并更新固定提交号，无需跨仓写权限。
停用时删除该变量或将其设为 `false`，后续运行只验收。失败可重跑同一提交，已有 DEV 标签只读。旧流水线无法覆盖较新的入口。
需要回退时提交回退改动，验收后产生新的 DEV 版本。已安装的测试节点需重跑脚本更新。

`dev` 分离研究台后，旧安装包记录的 Engine 提交不在新分支历史中。仅当分发分支仍为 `56fa7fc3`、清单仍指向 `6472db86`，且候选为包含 `ed8f2fda` 的当前远端 `dev` 顶端时，工作流允许这一次跨历史更新。新分发提交保留原分发提交作为父节点。后续发布继续要求前版 Engine 是候选的祖先。同一提交重试只接受完全相同的制品树，仍会核对匿名下载。其他分叉须另行评审。

### 正式通道

发布版本随 `deploy/verifier/release-tag` 一同审查。
Production 只在该文件变更进入 main 时自动发布新镜像。其他版本复用已发布镜像，继续执行双架构验收。
手动重试也限定在默认分支，`version_tag` 必须与文件一致。两种入口均须匹配 Compose 版本且通过本次双架构验收，不移动 participant-v1，绝不覆盖已存在的不可变标签。
标签尚不存在时才构建并推送镜像并验证匿名拉取；若 `production.yml` 已先一步推送同源不可变标签，在 `main` 上通过 `workflow_dispatch` 触发 `participant-v3.yml` 会以只读方式核验双架构索引、一致的 40 位 `org.opencontainers.image.revision`（须为当前 `main` 祖先且 4 个镜像输入文件无差异），通过后直接回读 digest 交给 `promote-stable` 提升稳定别名。更换镜像时同步更新 Client 安装资源中的 Compose 版本。
客户端用自带的 Compose 和 GitHub 设备授权启动，Host 无须额外提供 Compose 文件。

### 稳定别名、可选自动升级与回滚

`participant-v3` 浮动别名只指向已通过双架构验证并正式发布的稳定版 OCI 索引 digest。基础模板 `deploy/verifier/compose.yml` 始终保持固定不可变标签（例如 `participant-v3.3.1`），不包含 Watchtower，并配置 `stop_grace_period: 780s` 与 `PM_VERIFY_DRAIN_TIMEOUT_SECS: ${PM_VERIFY_DRAIN_TIMEOUT_SECS:-750}`（与 Worker 750s 有界排空严格对齐）。

#### 分阶段迁移与发布顺序

1. **阶段一（固定版本 + 有界排空）**：先合入 `ProofMesh-Verifier` 有界排空变更并记录提交号，再更新本仓 `tests/cross_repo/workbenches-v1.json`、`deploy/verifier/release-tag`、`deploy/verifier/compose.yml` 与 `scripts/check_image_pull.py`，发布经过 `amd64`/`arm64` 双架构验收的不可变镜像（如 `participant-v3.4.0`）。
2. **阶段二（客户端凭据持久化）**：发布同步更新 `compose.yml`（字节级一致）的新版 `proofmesh-client`（默认手动固定版本模式）。存量社区节点在空闲窗口重跑一次安装脚本，即可复用现有有效 `draft_verifier.token`，移除 `PM_DRAFT_PAT` 环境变量依赖并启用只读凭据挂载与 780s 排空配置。
3. **阶段三（可选 `participant-v3` 自动升级通道）**：确认新稳定版本健康并由 `promote-stable` 提升到 `participant-v3` 后，社区参与者可显式通过 `--auto-upgrade`（或交互式确认 `y`）切换到 `participant-v3` 与受限 Watchtower。

#### Participant 候选同步

```mermaid
flowchart TD
  V[Verifier 已审核提交] -->|verifier.commit| E[Engine dev 候选 E]
  E --> T[Participant v3 双架构测试]
  C0[已锁定的 Client] -->|DEV 安装包| T
  T -->|通过且候选仍有效| P[只读同步补丁]
  P -->|人工审查| C[Client dev PR]
  C -->|锁定 E 并执行 cmp 和真实 E2E| R[已审核 Client 提交 C]
  R -->|回填两个 Client 引用| M[Engine dev → main 发布 PR]
  M --> G[Production 双架构验收与发布门禁]
```

1. Engine 拥有模板、稳定标签和独立 Verifier 锁。先在 Engine dev 提交下方清单的 1、4、5（Engine 侧）、6，保留上次已审核的 Client 引用。两架构从锁定源码构建本地候选，旧 Client 用 `--dev-revision` 测试。若旧安装器不支持新协议，先单独合入向后兼容的 Client 改动并回填引用，再重试。无需等 GHCR 发布稳定镜像。
2. 仅 Engine dev 推送通过两架构测试后，查看 **Participant v3** 的运行摘要。工作流只需 `contents: read`，将公开 Client dev 当作数据，不执行该分支代码。它比较 Client 测试锁指向的 Engine 和当前候选的 Compose、release-tag、Verifier 提交、Dockerfile 和入口脚本。单独改 Verifier 锁也会产生测试候选。正式替换 Worker 必须另换不可变标签，Production 在标签未变时仍拉取既有镜像。
3. 在干净的 Client dev 分支按摘要下载补丁，检查来源和差异后提交一个 PR。先将 RUN_ID 设为对应的 Engine Actions 运行编号。只允许变更测试锁和离线模板，已相同的文件可以没有差异。

```sh
git fetch origin dev
E=$(gh run view "$RUN_ID" -R ProofMesh-org/ProofMesh --json headSha --jq .headSha)
git switch -c "sync/participant-$E" origin/dev
candidate=$(mktemp -d)
gh run download "$RUN_ID" -R ProofMesh-org/ProofMesh -n "participant-candidate-$E" -D "$candidate"
git apply --check "$candidate/participant-candidate.patch"
git apply "$candidate/participant-candidate.patch"
git diff -- tests/participant-engine.sha proofmesh_client/installers/compose.yml
```

4. Client 的普通 PR 始终使用仓内完整 Engine SHA。独立 Verifier 由该 Engine 的锁解析，模板逐字节比较，离线安装包和本地构建的镜像经过真实 E2E。旧 `engine-smoke` 和 `fallback` 维持独立兼容基线。Client 审核合入后才回填下方 2、3。只回填 Client 不改变候选输入，避免循环。

候选测试失败时检查失败作业，修复后重跑或推新候选。相同输入已同步时无补丁。重复运行不写分支，按 Engine SHA 复用同一个审核 PR。并发时只采用仍与 dev 候选输入一致的成功运行，合入前再次核对，新候选取代旧补丁。补丁冲突时从最新 Client dev 重新生成，不强制套用。候选同步不依赖生产 App、发布环境或 DEV 镜像分发开关，不自动合并或发布。

首次启用先将 Client 测试锁与离线模板一起合入 dev，再启用 Engine 作业。撤回未发布候选时关闭同步 PR，已合入则一并还原测试锁和模板，并恢复相应的 Engine 引用。生产回滚仍按下方独立流程执行。

#### 正式发版前 6 文件原子锁版本门禁清单

在将稳定通道与有界排空相关变更（如 `participant-v3.4.0`）从 `dev` 提升至 `main` 正式发布时，必须在**同一个发布 PR** 中原子更新并核对以下 6 处：

1. `tests/cross_repo/workbenches-v1.json`：`verifier.commit` 锁定为目标 `ProofMesh-Verifier` 正式提交（40 位 SHA）。
2. `deploy/production/release.json`：`client` 锁定为已同步 `image: ...:participant-v3.x.y` 的 `proofmesh-client` 正式提交（40 位 SHA）。
3. `.github/workflows/participant-v3.yml`：`proofmesh-client` checkout `ref` 与 `release.json` 中的 `client` 保持一致（由 `test_participant_publish_channel_and_permissions` 强制校验）。
4. `deploy/verifier/release-tag`：更新为目标不可变版本标签（如 `participant-v3.4.0`）。
5. `deploy/verifier/compose.yml`：`image` 更新为 `ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3.x.y`，并与 `proofmesh-client/proofmesh_client/installers/compose.yml` 逐字节一致（由 `production.yml` 的 `cmp` 门禁强制校验）。
6. `scripts/check_image_pull.py`：`DEFAULT_IMAGE` 同步更新为 `ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3.x.y`。

发布与提升操作顺序：

1. 发版 PR 合入 `main` → `production.yml` 自动完成双架构 E2E 并发布不可变镜像 `participant-v3.x.y` 与新版 Client。
2. 人工确认 `participant-v3.x.y` 节点健康（观察窗口）。
3. 维护者在 `main` 手动触发 `participant-v3.yml`（`workflow_dispatch`，输入 `version_tag=participant-v3.x.y`）→ `publish` 只读校验复用 `production.yml` 已发布的同源双架构不可变镜像 → `promote-stable` 按精确 digest 提升 `:participant-v3` 并上传 `participant-v3-promotion-audit.json`。
4. 如需回滚：先取消排队中的 `participant-v3` 运行，在 `main` 手动触发 `participant-v3-rollback.yml`（输入上一良好版本的 `target_tag` 与 `expected_digest`），留存 `participant-v3-rollback-audit.json`；若需持久回退，同步回退 `main` 上的 `deploy/verifier/release-tag`。

#### 稳定别名自动提升（`promote-stable`）

- 仅在 `ProofMesh-org/ProofMesh` 非 PR 的 `refs/heads/main` 且 `needs.publish.result == 'success'`、`needs.release-request.outputs.tag != ''`、`needs.publish.outputs.digest != ''` 全部满足时运行，与回滚工作流共享串行并发组 `participant-v3-stable-alias`（`cancel-in-progress: false`）。
- 严格拒绝 DEV 标签（`participant-v3-dev-*`），要求 `REQUESTED_TAG` 匹配 `^participant-v3\.[0-9]+\.[0-9]+$` 且 `VERIFIED_DIGEST` 匹配 `^sha256:[0-9a-f]{64}$`。
- 登录 GHCR 前实时抓取 `origin main`，确认 `deploy/verifier/release-tag` 与 `deploy/verifier/compose.yml` 仍指向当前版本，阻断过期发布作业覆盖较新的稳定别名；并匿名复核源标签的 digest 与 `linux/amd64` + `linux/arm64` 索引。
- 变更前匿名查询并记录上一个 `participant-v3` digest（首次提升若为 `manifest unknown` 则记录 `"none"`，其他查询错误失败关闭），写入 `$GITHUB_STEP_SUMMARY` 并上传 `participant-v3-promotion-audit.json` 审计构件。
- 通过 `docker buildx imagetools create -t ...:participant-v3 ...@<verified_digest>` 按精确 digest 提升，随后匿名回读校验 digest 与双架构索引完全一致。

#### Watchtower 可选自动升级安全边界

- 默认关闭；仅在用户显式传入 `--auto-upgrade` 或交互确认 `y`（默认 `N`）时生成 `participant.auto-upgrade.yml`。`.dev` 构建禁止启用自动升级。
- Watchtower 需挂载 `/var/run/docker.sock`（具备等同宿主机 root 级别的 Docker 容器管理权限），因此安装器在开启前必须显式提示该权限风险。
- 仅监听唯一项目作用域（`WATCHTOWER_SCOPE=<project>` 与同名 label），启用 `WATCHTOWER_LABEL_ENABLE=true`，仅对 `verifier` 设置 `enable=true`，对 Watchtower 自身设置 `enable=false`，不暴露 HTTP API 或任何端口；配置 `WATCHTOWER_POLL_INTERVAL=3600`、`WATCHTOWER_TIMEOUT=780s`、`WATCHTOWER_CLEANUP=true`。

#### 稳定别名回滚与故障恢复

- **无法依赖 Watchtower 自动恢复启动失败的坏镜像**：Watchtower 默认每小时轮询，且有意不启用 `--include-stopped` / `--revive-stopped`（避免擅自拉起用户手动停止的 Verifier）。若新提升镜像出现启动即崩溃或反复退出，必须走显式回滚与手动恢复。
- **平台侧回滚**：先取消任何排队中的 `participant-v3` 工作流，再由维护者在 `main` 分支手动触发 [Participant v3 Stable Alias Rollback](../.github/workflows/participant-v3-rollback.yml)，输入 `promote-stable` 审计构件/摘要中记录的上一个已知良好 `target_tag` 与 `expected_digest`。工作流共享 `participant-v3-stable-alias` 并发组，匿名校验目标标签与双架构 digest，记录回滚前 digest、操作者、来源提交与运行 ID 到摘要并上传 `participant-v3-rollback-audit.json` 审计构件，按 digest 将 `participant-v3` 指回目标版本并匿名回读校验。若需持久回退，同步回退 `main` 上的 `deploy/verifier/release-tag`。
- **节点侧立即恢复**：受影响参与者可重跑安装脚本并传入 `--no-auto-upgrade`（停止并移除 Watchtower、删除 `participant.auto-upgrade.yml`，通过 `--remove-orphans` 切回 `participant.yml` 中固定的已知良好不可变标签），或直接针对已知良好不可变标签执行 `docker compose ... up -d --force-recreate`。
- **凭据轮换与恢复**：由于 `worker_id` 由 PAT 派生（`draft-<hash>`），若轮换为**不同**的 PAT，必须重新运行安装器（如 `install.sh verifier` 或 `proofmesh login --install verifier`），以便 `PM_VERIFY_WORKER_ID` 及 Mode B 命名卷与 `draft_verifier.token` 一并更新；切勿仅替换 `draft_verifier.token` 后直接执行 `docker compose up -d --force-recreate`（该命令仅适用于使用同一令牌的容器重建，否则旧 `PM_VERIFY_WORKER_ID` 会触发 `lease binding mismatch` 并反复重启）。

## 既有镜像流水线

| 镜像 | 谁构建 | 触发方式 |
| :--- | :--- | :--- |
| `ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1`（参与者一键安装镜像） | [`.github/workflows/participant-image.yml`](../.github/workflows/participant-image.yml) | 推 `verifier-image-v1-*` tag 构建候选；`participant-v1` 只在 `workflow_dispatch` 显式提升时移动 |
| `basic` / `heavy` 两档验证镜像 | 人工 `docker buildx build` | 手动，**不再有 CI 流水线** |

basic/heavy 的组合流水线已删除：它只有手动触发入口，历史运行次数为 0，从未真正产出过这两档
镜像。`deploy/Dockerfile.verifier` 的 `basic` 与 `heavy` stage 保留，按下面的命令手动构建。手动
构建之前先跑一遍静态契约检查：

```sh
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-verifier-image -- deploy/Dockerfile.verifier
```

## 分工

| 角色 | 负责 |
| :--- | :--- |
| 镜像负责人 | 手动构建 `basic` / `heavy` 两档镜像，自行推送 GHCR 并记录每架构 digest，产出 baseline 三元组、`runtime.json` 与准入策略 |
| Worker 发布方 | 检出 `tests/cross_repo/workbenches-v1.json` 中 `verifier.commit` 锁定的 [ProofMesh-Verifier](https://github.com/ProofMesh-org/ProofMesh-Verifier) 到 `independent-verifier`，用 `cargo build --release --locked --manifest-path independent-verifier/Cargo.toml --target x86_64-unknown-linux-musl -p pm-worker --bin pm-worker`（arm64 换 `aarch64-unknown-linux-musl`）构建静态 `pm-worker`，`pm-worker --bundle-info` 生成 schema 2 `worker-bundle.json`；Host 发布包里的 `pm-worker`、`pm-worker.sha256` 与 `worker-bundle.json` 由 [build-host.yml](../.github/workflows/build-host.yml) 产出 |
| Host 运维 | 用 [Rust Host 的 systemd 单元](../deploy/pm-host.service.example)和[环境变量模板](../deploy/pm-host.env.example)部署 `pm-host` |

## 两档镜像：basic 与 heavy（手动构建）

两档镜像来自同一份 `deploy/Dockerfile.verifier`。构建上下文是 Lean 项目目录（含
`lean-toolchain`、`lake-manifest.json` 与 lakefile），不是本仓库：

- `basic`：Lean 工具链 + L1/公理审计所需的项目构建；
- `heavy`：在 `basic` 之上用 `--build-context prewarmed=DIR` 覆盖 `/project/.lake/build/lib/lean/`，用于 L2、证书导出和预热模块。

`basic` 与 `heavy` 两条 stage 都需要 Worker 制品作为命名构建上下文（上下文根目录放静态 `pm-worker`，与
[participant-image.yml](../.github/workflows/participant-image.yml) 相同，需要 `musl-tools`），所以先构建 Worker 再构建镜像：

```sh
worker_bundle=$(mktemp -d)
verifier_rev=$(jq -er .verifier.commit tests/cross_repo/workbenches-v1.json)
git clone https://github.com/ProofMesh-org/ProofMesh-Verifier.git independent-verifier
git -C independent-verifier checkout --detach "$verifier_rev"
cargo build --release --locked --manifest-path independent-verifier/Cargo.toml --target x86_64-unknown-linux-musl -p pm-worker --bin pm-worker
install -m 0755 independent-verifier/target/x86_64-unknown-linux-musl/release/pm-worker "$worker_bundle/pm-worker"

docker buildx build \
  --target basic \
  --load \
  -f deploy/Dockerfile.verifier \
  --build-context worker_bundle="$worker_bundle" \
  -t verifier:basic \
  /path/to/goldbach-proofs/lean
```

（下一条命令要从本地镜像表里 `docker create verifier:basic`，所以这里带 `--load`；用默认 docker
builder 时结果本来就进本地镜像表，用 docker-container 驱动时必须显式 `--load`。）

不传 `--build-arg GOLDBACH_COMMIT` 时 `basic` 对整项目执行 `lake build`；要按官方目标构建，同时传
`GOLDBACH_COMMIT`（40 位提交）、`GOLDBACH_MANIFEST_SHA256` 与空格分隔的 `COMMUNITY_TARGETS`。
`heavy` 需要先取出 `basic` 阶段产出的预热树，再把它当作 `prewarmed` 上下文：

```sh
container=$(docker create verifier:basic)
mkdir -p prewarmed
docker cp "$container:/project/.lake/build/lib/lean/." prewarmed/
docker rm -f "$container"
test -n "$(ls -A prewarmed)"

docker buildx build \
  --target heavy \
  --load \
  -f deploy/Dockerfile.verifier \
  --build-context worker_bundle="$worker_bundle" \
  --build-context prewarmed=prewarmed \
  -t verifier:heavy \
  /path/to/goldbach-proofs/lean
```

手动构建要自己承担原来 CI 负责的事：

- **预热树按架构各取一份**，不能把 amd64 的产物塞进 arm64 镜像（DAEMON-9）。
- 多架构可以 `--platform linux/amd64,linux/arm64` 加 `--push`（跨架构走 QEMU，明显更慢），也可以
  每架构在本机原生构建一次。`docker buildx build` 默认只留构建缓存，想在本机留下镜像要加
  `--load`（仅限单架构，多架构必须 `--push`）。
- **tag 自己定、digest 自己记**：不再有 `build_key` 命名、`heavy-merge` 清单合并和
  `verifier-image-handoff` 工件。推送后用 `docker buildx imagetools inspect <ref>` 取每架构
  digest，写进交接材料。
- 两档的发布前提：确认目标 Host 支持该档位与准入 schema 之后再对外发布。参与者镜像的 Host
  前提见[参与者镜像的 Host 兼容性](#参与者镜像的-host-兼容性)。

## 发布参与者的一键安装镜像

参与者镜像由 [`.github/workflows/participant-image.yml`](../.github/workflows/participant-image.yml)
发布，分两步：

1. **推版本 tag = 构建候选**。工作流只发布不可变的版本 tag（`verifier-image-v1-YYYYMMDD.N`），
   并把候选的索引 digest 写进该次运行的 Summary。**它不会动稳定别名 `participant-v1`**。
2. **显式提升 = 让 `participant-v1` 指向某个已验收的版本 tag**。只有在本节后面的冒烟通过之后，
   才用 `workflow_dispatch` 做提升。

这样"验的是哪一版镜像"不会含糊：稳定别名永远是上一次验收通过的版本，候选在冒烟前不可能被装上。

### 启用顺序

维护者先通过正常发布流程将带 `workflow_dispatch` 的工作流交付至默认分支 `main`，在 Actions 确认手动提升入口可用，随后才能为候选打标签。仅合入 `dev` 时不得启动候选式发布。构建前会比对默认分支与候选提交的工作流文件，内容不一致时停止。提升必须填写实际测试过的索引 `expected_digest`，格式为 `sha256:` 后跟 64 个小写十六进制字符。提升的 `smoke` 作业另需仓库 secret `SMOKE_HOST_URL` 与 `SMOKE_VERIFIER_TOKEN`（目标 Host 地址与专用 verifier 成员令牌），缺任一提升即失败关闭。

### 第一步：构建候选（推版本 tag）

在包含该工作流的 Engine 提交上创建一个新版本标签（每次发布唯一一个），然后推送：

```sh
git tag verifier-image-v1-YYYYMMDD.N
git push origin verifier-image-v1-YYYYMMDD.N
```

工作流先用 `baseline` 作业解析公开 Goldbach 仓 `main` 的 HEAD 提交，把同一个提交固定给两个架构；
再用原生 amd64（`ubuntu-24.04`）和 arm64（`ubuntu-24.04-arm`）runner 各构建一次
`deploy/Dockerfile.verifier` 的 `--target participant`，构建上下文是该项目检出的 `lean/` 目录，外加
静态 musl `pm-worker` 组成的 `worker_bundle`；`participant` stage 断网编译 `Nat.prime_two` 后按
digest 推送。`publish` 作业把两个架构的 digest 合并成镜像索引，**只打本次的
`verifier-image-v1-YYYYMMDD.N` 一个 tag**。候选与提升两次运行的 Summary 都列出索引 digest，
以及从该索引读取的 `linux/amd64` 和 `linux/arm64` 镜像 manifest digest。发布说明可直接复制这三行。
提升命令中的 `expected_digest` 始终取候选的 **index digest**。
`verify-anonymous` 作业接着在无凭据 runner（`permissions: {}`）上匿名读取**该版本 tag** 的索引，
要求 `linux` 平台集合恰好是 `amd64` + `arm64`。

### 第二步：提升（冒烟作业自动执行，失败阻断）

提升入口是 `workflow_dispatch`，填两个输入：

```sh
gh workflow run participant-image.yml --ref main \
  -f promote_version_tag=verifier-image-v1-YYYYMMDD.N \
  -f expected_digest=sha256:<候选索引 digest>
```

该次运行要求从默认分支启动。`smoke` 作业在传入探针凭据之前，先核对版本标签格式和实际索引摘要与 `expected_digest` 一致。随后用 `release-smoke` 检查经认证的 HTTPS 健康响应（`component=pm-host` 且版本非空），再
对这个 **digest** 跑一次 Worker 自带的 `--probe-host`——一次心跳、一次准入读取、一次认领，
三步全 2xx 才算过（digest 固定，写 tag 会命中本地缓存）。`smoke` 失败或缺少仓库 secret 时
`promote` 不会运行，提升被阻断。`promote` 自己也会核对版本 tag 的索引 digest 与
`expected_digest`（不一致即失败），再 `docker buildx imagetools create -t ...:participant-v1
...@<digest>`，最后回读 `participant-v1` 确认指向同一个 digest。提升后 `verify-anonymous`
作业再匿名读一次 `participant-v1`，确认 `amd64` + `arm64` 双架构仍然公开可拉。

`smoke` 作业需要两个仓库 secret（缺任一即失败关闭）：

| secret | 内容 |
| :--- | :--- |
| `SMOKE_HOST_URL` | 目标 Host 根地址（建议预发 Host；探针只认领本人节点、不执行作业，租约到期由 Host 回收） |
| `SMOKE_VERIFIER_TOKEN` | 专用 verifier 成员令牌（低权限、可丢弃） |

探针的准入步要求目标 Host 能应答 `/api/verifiers/admission`：Rust Host 未接管该路由时回退
Python fallback，纯 Rust 部署没配 fallback 会 404——判读见[发布前冒烟](#发布前冒烟--version-不算验收)。

提升前想在本地或预发 Host 上先跑一遍，运行以下命令。

```sh
cargo build --locked --manifest-path rust/Cargo.toml -p pm-tools --bin release-smoke
# 通过专用凭据环境变量 SMOKE_TOKEN 运行，避免将令牌放入参数。
rust/target/debug/release-smoke --token-env SMOKE_TOKEN \
  --image ghcr.io/proofmesh-org/proofmesh-verifier \
  --digest "$EXPECTED_DIGEST" \
  --url "$PROOFMESH_URL"
```

GHCR 首次创建包时默认为 Private。如果匿名验收报 `unauthorized` 或 `denied`，由具备包管理权限的维护者到 [proofmesh-verifier 包设置](https://github.com/orgs/ProofMesh-org/packages/container/proofmesh-verifier/settings) 核实可见性，按组织发布流程将包设为 Public，然后在该次 Actions 运行中单独重跑 `verify-anonymous` 作业。作业通过后，再从没有 GHCR 登录信息的机器验证当前平台的安装：

```sh
digest=sha256:<候选索引 digest>
docker pull ghcr.io/proofmesh-org/proofmesh-verifier@$digest
docker run --rm ghcr.io/proofmesh-org/proofmesh-verifier@$digest --version
docker run --rm ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1 --version   # 提升后核对别名
```

参与者镜像内提供 Worker、Lean 与预编译 Mathlib。v3 复用该镜像的工具链层，替换独立 Worker，见 [成员接入](MEMBER_ONBOARDING.md)。镜像本身的 Host 前提见下一节。

## 参与者镜像的 Host 兼容性

`participant-v1` 是 dev 线的产物：#1014 之前的候选烘进的是 Python Worker zipapp，之后同一流水线改为烘入静态 Rust `pm-worker`
（两者 `--version` 都报 `0.1.0`，心跳带 `protocol_version: 1`）。它只适配支持 `protocol_version` 的 Host，也就是 dev / `pm-host`
线。接不上 2.14.0 生产 Host，复现与根因见
[ProofMesh#481](https://github.com/ProofMesh-org/ProofMesh/issues/481)。

| Host 版本线 | participant-v1 能否接入 | 判据 |
| :--- | :--- | :--- |
| dev / `pm-host`（Rust Host） | 可以 | 心跳带 `protocol_version` 即按协议放行，`effective_worker_kinds` 不会把 L1 剥掉，`update_available` 也为 `false` |
| 2.14.0 生产 Host（Python Host） | 不可以 | 自检字段与 worker 版本门槛都是旧 schema，心跳或认领直接 400 |

接入与发布前按下面两项自检，缺一项就等于 Host 不兼容：

- [ ] Host 的 `PROOFMESH_RUST_ROUTES` 包含 `verifiers`（缺了心跳会被转发给 2.14.0 fallback，症状与版本不兼容相同）。`verifiers` 在 Rust Host 上是可选组：变量未设置时只接管 Phase 1 只读路由；按 [pm-host 环境变量模板](../deploy/pm-host.env.example)部署时已包含它。
- [ ] Host 版本线支持 `protocol_version`（dev / `pm-host` 可以；2.14.0 生产 Host 不行，报错见下）。

**第 2 步（准入策略）404 要分两种原因**：可能是 Rust Host 尚未接管 `/api/verifiers/admission`
（这条路由仍回落到 Python Host），而不是版本线错配。区分方法：

- 看探针 JSON 的 `steps.admission.http_status` 与 `body`：404 且 body 含 `route_not_taken_over`
  （Rust Host 没有可用 fallback 时就是这条，见 `pm-router/src/fallback.rs:20-25`），或直接是空 404，
  说明这条路由没人应答；真错配时 `heartbeat` 或 `claim` 会给出 400 与 schema / 版本门槛的错误文本。
- 看该 Host 是否设置了 `PROOFMESH_FALLBACK_UPSTREAM`：设了才会把未接管的 `/api/verifiers/admission`
  转给 Python Host；**纯 Rust 部署要么等这条路由被接管，要么配上 fallback，`--admission` 模式才可用。**

`/api/verifiers/admission` 的接管状态和 `/api/verifiers/heartbeat`、`/api/verifiers/jobs/claim` 不同：
后两者在 `verifiers` 路由组启用后就是原生实现，admission 目前仍走回退。所以「`heartbeat`/`claim`
绿、只有 `admission` 404」是纯 Rust 部署的典型形态，不是镜像的问题。

### 判断对面是哪条线：看 `component`，不看 `version`

`/api/health` 的 `version` 随构建变化。例如 `dev@66bb00f` 返回 `2.14.0`，`v3.0.0` 返回 `3.0.0`
（`rust/crates/pm-domain/src/lib.rs:9` 的 `HOST_VERSION` 注释就写着「aligned with proofmesh/__init__.py」）。
要看 `component`：

```sh
curl -s -H "Authorization: Bearer $TOKEN" "$PROOFMESH_URL/api/health" \
  | jq '{version, component, backend, verifier_mode}'
```

| 响应特征 | 是哪条线 | 依据 |
| :--- | :--- | :--- |
| `component: "pm-host"`（值固定），没有 `backend` / `verifier_mode` | Rust Host，即 dev / `pm-host` 线 | `rust/crates/pm-domain/src/lib.rs:36-58`（`HealthStatus` 字段与 `skeleton()`），契约测试 `lib.rs:127` |
| 没有 `component`，而有 `backend: "lean"`、`verifier_mode: "remote"` | Python 2.14.0 生产 Host | v2.14.0 的 `proofmesh/server.py:786-795` |

Rust Host 的 `/api/health` 要凭据（匿名 401，因为载荷里带成员角色），用成员或管理员令牌查。

2.14.0 上的两条具体报错：

- `invalid verifier self-check measurement`：2.14.0 的 `validate_selfcheck` 要求每条自检
  measurement 恰好是 `{ok, execution_class, duration_ms, image_id, lean_version}`，而镜像内 Worker
  发的是 `{ok, execution_class, duration_ms, local_environment_id, lean_version,
  reported_toolchain}`。默认参数（自检开启）下心跳即 400。
- `Lean L1 requires a heartbeat from a v2.10.0 or newer worker`：2.14.0 按 `worker_version` 的
  semver 卡 L1 门槛，而 standalone worker 报 `0.1.0`；心跳里带了 `protocol_version: 1` 它也不认。
  用 `--selfcheck-interval 0` 关掉自检后心跳能注册成功，但认领 Lean L1 仍是 400。

生产升级路径：把 Host 升级到 dev / `pm-host` 线（或等生产切到支持 `protocol_version` 的版本）之后
再放参与者接入。在那之前，参与者照着本文档操作会卡在心跳或认领，而 `--version` 一切正常——这正是
#481 里「镜像能跑但接不上」的情形。

### 发布前冒烟：`--version` 不算验收

> 本节流程已由 participant-image.yml 的 `smoke` 作业机械化：`release-smoke` 封装
> `--probe-host`，提升前自动执行、失败阻断（见[第二步：提升](#第二步提升冒烟作业自动执行失败阻断)）。
> 下面的手工步骤仍适用于本地预检与不带 CI 的环境。

`docker run --rm <image> --version` 只证明镜像能起来、Worker 制品没坏，不证明它能接到目标 Host。
发布参与者镜像前，必须对**候选 digest**跑一次 `--probe-host`，失败即阻断提升：

```sh
IMAGE=ghcr.io/proofmesh-org/proofmesh-verifier@sha256:<候选索引 digest>

docker run --rm \
  -v "$TOKEN_FILE":/run/secrets/worker-token:ro \
  "$IMAGE" \
  --url "$PROOFMESH_URL" \
  --token-file /run/secrets/worker-token \
  --worker-id "smoke-$(date +%s)" \
  --tier basic \
  --sandbox-external \
  --probe-host
```

`--probe-host` 是 `worker.py` 里专门的一次性验证入口，不走 `--once`：它**自己**发三次请求——一次
心跳、一次准入策略读取、一次认领（`wait_seconds=0`，不等待、也不执行作业），每一步都必须收到 2xx，
然后把三步结果打成 JSON 写到 stdout；任一步没拿到 2xx（含 400/404/连接失败）就以非零退出。`--once`
做不到这件事：`run_once()` 在编译槽不可用、内存压力暂停、自检未被接受时会**在发认领之前**返回
`False`，而 CLI 丢弃这个返回值照常退出 0。

收到自检代际时，探针使用同一实例 ID 认领。心跳判定实例退役会停止认领，认领响应标记退役也会使探针失败。成功仅证明协议交互，实际作业执行仍需独立验证。

成功时 JSON 形如：

```json
{
  "probe": "host_compatibility",
  "url": "https://proofmesh.example.com",
  "worker_id": "smoke-1733900000",
  "tier": "basic",
  "backend": "lean",
  "worker_version": "0.1.0",
  "protocol_version": 1,
  "steps": {
    "admission": {"ok": true, "baseline_id": "…", "session_seconds": 3600, "probe_groups": ["project"], "challenge": true},
    "claim": {"ok": true, "claimed_job": false},
    "heartbeat": {"ok": true, "answered": true}
  },
  "ok": true
}
```

失败时该步骤带 `http_status` 与 Host 的原始错误体，例如 2.14.0 上的认领：

```json
"claim": {"ok": false, "http_status": 400,
          "body": "{\"error\": \"Lean L1 requires a heartbeat from a v2.10.0 or newer worker\"}"}
```

判据与副作用：

- 退出码 0 **且** `"ok": true`、`steps` 里三步都是 `ok`，才算通过；只看退出码不够。
- **覆盖面有限，别当成全量兼容性证明**：探针只覆盖心跳 / 准入 / 认领三步，**不跑自检**。它证明的
  是「这个 Host 会应答这三类请求、版本门槛放行」，不覆盖自检 schema：`invalid verifier
  self-check measurement` 这类错配（镜像发 `local_environment_id`/`reported_toolchain`，旧 Host 要
  `image_id`）只有在目标 Host 上**真实运行、默认开启自检并完成第一轮自检上报**之后才会暴露。
  所以发布验收是两件事：探针全绿 **+** 在目标 Host 上跑一个真 Worker 观察首轮自检被接受（或确认该
  Host 不校验自检 schema）。
- `--probe-host` 与 `--admission`、`--once` 互斥：它自己做准入策略读取和一次性认领。
- 认领固定 `only_own=true`、`wait_seconds=0`，探针不会执行任何作业；但如果 Host 仍返回一个作业，
  JSON 里 `claimed_job` 为 `true` 并带 `warning`，租约由 Host 到期回收。所以在预发 Host 上跑，或用
  可丢弃的 `worker-id`。
- `docker run` 必须用**候选 digest**（`@sha256:…`）；写 tag 会命中本地缓存，验的可能还是上一版。
- 需要 Host 侧旁证时，用**成员或管理员**令牌读 `$PROOFMESH_URL/api/cluster/live` 的
  `leaderboards.verifiers[]`。注意 verifier-only 令牌拿到的是脱敏视图（没有 `worker_id`），纯 Rust
  部署也没接管 GET `/api/verifiers`（`proofmesh-client` 的 compose healthcheck 走这条）。

发布门禁顺序固定为：构建候选 → 记录候选 digest → **对该 digest 跑 `--probe-host`** → **在目标 Host
上真跑一个 Worker，确认首轮自检被接受** → 通过后才提升 `participant-v1`。任一步失败都是阻断项：不能只跑
`--version` 放行，也不要把已知的 Host 错配写进发布说明后继续发。

## 参与者接入

参与者用上面发布的 `participant-v1` 镜像把自己的机器接成验证 Worker。镜像内含 Worker、Lean 与预编译 Mathlib，参与者本机只需要 Docker 和一份来自团队 Host 的 verifier 设备令牌。

### 前提

- **Host 版本**：`participant-v1` 只接得上支持 `protocol_version` 的 Host（dev / `pm-host` 线）。2.14.0 生产 Host 会在心跳或认领阶段报 400，详见[参与者镜像的 Host 兼容性](#参与者镜像的-host-兼容性)。接入前先向团队 Host 管理员确认版本线。
- **令牌与 URL**：设备令牌用 `proofmesh-client login --role draft_verifier` 生成，团队 Host 的 URL 一并向管理员确认。统一脚本部署方式见 [MEMBER_ONBOARDING](MEMBER_ONBOARDING.md)。

### 手动 docker run

推荐的部署方式是本仓的 `deploy/verifier/compose.yml`（见
[MEMBER_ONBOARDING](MEMBER_ONBOARDING.md)）。不带 compose 时下面的 `docker run` 与它等价，适合
快速验证；compose 与 `docker run` 都不能省 `--sandbox-external`。

令牌文件必须先只读挂载进容器：Worker 在容器内解析 `--token-file`，不挂载会因容器内无此文件直接退出。

```sh
TOKEN_FILE=<宿主机上的令牌文件路径>
docker run --rm \
  -v "$TOKEN_FILE":/run/secrets/worker-token:ro \
  ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1 \
  --url https://<团队 Host> \
  --token-file /run/secrets/worker-token \
  --worker-id <worker 标识> \
  --tier basic \
  --sandbox-external \
  --admission
```

`--sandbox-external` 是硬要求：镜像里没有 bwrap，容器本身就是沙箱，Worker 只有在显式声明「外层
已经隔离」之后才允许直接跑 Lean；漏了它会在建立心跳之前就报
`unsandboxed L1 requires --sandbox-external` 退出。

镜像以非特权用户 `verifier`（UID 1000）运行，Worker 对令牌文件有硬校验：不允许 group/world 可读（须 `chmod 600`），且属主必须是 UID 1000。宿主机文件属主不是 UID 1000 时（如 Linux 其他用户或 macOS 默认 UID 501），挂载后仍会被 Worker 拒绝启动——先 `sudo chown 1000:1000 "$TOKEN_FILE"`；不便改属主时改用环境变量注入：

```sh
docker run --rm --env-file <含 PROOFMESH_TOKEN 的环境文件> \
  ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1 \
  --url https://<团队 Host> \
  --worker-id <worker 标识> \
  --tier basic \
  --sandbox-external \
  --admission
```

环境文件本身同样保持 `0600`，用后及时删除。

### 常用参数

| 参数 | 说明 |
| :--- | :--- |
| `--url` | 团队 Host 地址（HTTPS） |
| `--token` / `--token-file` | verifier 设备令牌，二者互斥；推荐 `--token-file`，避免令牌进入 shell 历史 |
| `--worker-id` | 本 Worker 的标识 |
| `--instance-file` | 单个已准入 Worker 实例的持久本地身份文件；仅在开启 `--admission` 且未传 `--worker-id` 时生效。`docker run --rm` 下须挂载到宿主机持久路径，否则容器每次重启都会丢失身份并生成新的 Worker 标识 |
| `--tier` | 镜像档位；participant-v1 仅预编译 Mathlib，对应 `basic`（用于 L1 校验），`heavy` 仅在全量镜像有意义 |
| `--sandbox-external` | 声明外层部署（容器）已经隔离进程。镜像内没有 bwrap，**必填**；漏了会以 `unsandboxed L1 requires --sandbox-external` 退出 |
| `--admission` | 认领团队草稿/证书前先证明就地环境；新参与者需要 |
| `--probe-host` | 一次性 Host 兼容性验证：发一次心跳、读一次准入策略、发一次认领（`wait_seconds=0`，不等待、不执行作业），三步结果以 JSON 打到 stdout；任一步非 2xx 即非零退出。与 `--admission`、`--once` 互斥 |
| `--only-own` | 只认领属于本人的节点 |
| `--max-concurrency` | 最大并发作业数 |
| `--classes` | 接受的作业类别（`SHORT`、`LONG`） |
| `--memory-tier` | 上报给 Host 的内存容量档 |
| `--selfcheck-interval` | Lean 自检间隔秒数，`0` 关闭 |

完整参数以 `proofmesh/worker.py` 的 `worker_parser()` 或 `--help` 为准。

### Host 版本兼容

`participant-v1` 镜像内的 Worker 走独立 Worker 协议线（`protocol_version = 1`），自检结果按**恰好**下面 6 个字段上报：

```text
ok, execution_class, duration_ms, local_environment_id, lean_version, reported_toolchain
```

Host 侧对同一份测量做**精确字段匹配**。因此 Host 与 Worker 必须来自同一条发布线：Rust `pm-host`（3.0.0 起的发布线，含 `dev`）实现了这套协议与字段集；2.14.0 的 Python Host 仍只接受 `{ok, execution_class, duration_ms, image_id, lean_version}`，并按 `worker_version` 的 semver 判定 Lean 作业资格，会拒绝 `participant-v1`。

`/api/health` 的 `version` 随构建变化。例如 `dev@66bb00f` 返回 `2.14.0`，而 `v3.0.0` 返回 `3.0.0`。请核对 `component` 为 `pm-host`，并确认 `PROOFMESH_RUST_ROUTES` 包含 `verifiers`。仅凭健康检查无法确认验证请求由哪个上游处理。

旧 Python Host 上会出现两种拒绝，按顺序出现：

| 现象 | 原因 | 处理 |
| :--- | :--- | :--- |
| 默认启动时心跳返回 HTTP 400 `invalid verifier self-check measurement` | Host 只接受 `image_id` 五字段，Worker 上报的是 `local_environment_id` + `reported_toolchain` 六字段 | 把 Host 升级到 `pm-host` 3.0.0+，或改用与 2.14.0 同线构建的镜像 |
| 加 `--selfcheck-interval 0` 后心跳通过，`jobs/claim` 返回 HTTP 400 `Lean L1 requires a heartbeat from a v2.10.0 or newer worker` | 2.14.0 只看 `worker_version`；独立 Worker 报告 `0.1.0`，旧 Host 也不读 `capabilities.protocol_version` | 同上。`--selfcheck-interval 0` 只是跳过自检，不解除版本门槛，不是修复手段 |

升级和回滚都要 Host 与 Worker 同步：自检字段是双向精确匹配，新 Host 配旧 Worker（或反过来）会在心跳阶段失败。回滚 Host 时同时换回对应发布线的镜像，不要把 `participant-v1` 留在旧 Host 上。

发布前在与目标环境同版本、同路由配置的隔离预发 Host 做以下检查。使用专用测试成员、验证设备和合成任务。任何一项未通过都应停止更新稳定别名。在候选构建完成后、手动提升前执行。

1. 将 `PROOFMESH_URL` 设为预发 HTTPS 根地址，`MEMBER_TOKEN` 使用已登录测试成员的令牌。关闭 shell 跟踪。预期 HTTP 200，JSON 中 `ok` 为 `true` 且 `component` 为 `pm-host`。匿名请求返回 401。

   ```sh
   curl -fsS -H "Authorization: Bearer ${MEMBER_TOKEN:?}" "${PROOFMESH_URL:?}/api/health" \
     | jq -e '.ok == true and .component == "pm-host"'
   ```

2. 从本次构建记录取得每个目标架构的候选 digest。沿用上面的设备令牌文件挂载和启动参数，镜像改为 `ghcr.io/proofmesh-org/proofmesh-verifier@sha256:<本次候选的64位十六进制摘要>`，为每个实例分配新的测试 `--worker-id`。保持自检开启，核对 Host 已确认该实例的自检结果。
3. 为测试成员准备一个已知 ID 的合成 L1 草稿任务。核对 `jobs/claim` 返回该作业，Host 记录中的领取者与测试 Worker 一致。空队列或只有启动日志均不能通过验收。
4. 待测试租约结束，清理隔离测试环境。记录 Host 提交、候选 digest、自检及测试作业 ID。更新稳定别名前逐架构比对待发布摘要与测试记录，若发生重建则重测。

### 准入与信任前提

在 [ProofMesh#472](https://github.com/ProofMesh-org/ProofMesh/issues/472) / [ProofMesh#452](https://github.com/ProofMesh-org/ProofMesh/issues/452) / [ProofMesh#466](https://github.com/ProofMesh-org/ProofMesh/issues/466) 的门控下，新加入的参与者 Worker 注册并心跳之后：

- 带 `--admission` 证明就地环境后，可认领 **DRAFT** 档的团队草稿与 L1 作业；
- **AUTHORITATIVE** 档作业要求 Worker 已被 Host 标记可信（`verifier_workers.trusted`，由管理员设置）且认领调用方具备 `trusted_verifier` 或管理员权限——准入通过本身不会解锁 AUTHORITATIVE；新参与者默认两者皆无，会出现「接上了但领不到活」，这不是接入失败，需团队 Host 管理员分别授予 Worker 信任与调用方权限；
- 拿不到活时先核对准入与信任状态，再查网络。

### 校验镜像 digest

参与者镜像有 3 GB 以上，拉取前后都建议核对 digest，避免拉到不一致或不完整的层：

```sh
docker pull ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1
docker inspect --format='{{index .RepoDigests 0}}' \
  ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1
```

按 tag 拉取多架构镜像时，将 `RepoDigests` 中该镜像的索引 digest 与提升运行 Summary 的
`index digest` 比较。要复核单个架构，运行
`docker buildx imagetools inspect ghcr.io/proofmesh-org/proofmesh-verifier@<索引 digest>`，
按平台名核对 Summary 中的 manifest digest。原生构建工件 `digest-amd64` 和 `digest-arm64`
可能指向包含构建证明的索引，因此请以最终索引里的平台清单为准。

### 受限网络下的大镜像限速

镜像层 blob 经 GHCR 307 重定向到 `pkg-containers.githubusercontent.com`，部分受限网络实测单流仅 ~23 KB/s（全量拉取需数十小时），`docker pull` 会长时间全层 Waiting、零 Downloading。此时：

- 为 Docker 配置可达代理，或改用可达的镜像源；
- 先探明 blob 速度再决定是否拉取：运行仓库内的 `scripts/check_image_pull.py`（匿名、只读；取 pull token → 读 manifest 选目标架构 → 对最大层做有界测速 → 按压缩总大小估算拉取时长，给出结论与退出码：0 可行 / 1 过慢 / 2 探测失败；`--image`、`--platform`、`--probe-mb`、`--max-estimate-minutes`、`--timeout` 可调，详见 `--help`）；
- 请维护者按目标架构核对 Summary 中的 manifest digest，提供 `docker save` 导出的 tar 包并
  单独计算该文件的 SHA-256。接收方用文件校验值核对 tar 包，再用 `docker load` 导入。

## 产出与交接材料

手动构建没有稳定的 tag 命名，命名与记录都由构建者负责。要交给 Worker 发布方与 Host 运维的
最小集合：

| 产物 | 来源 |
| :--- | :--- |
| 镜像引用 | `ghcr.io/<owner>/<image_name>@sha256:<digest>`：每架构一个，另加自己合并出的索引 digest |
| `runtime.json` / `admission-policy.json` / `summary.md` | 手动运行 `pm-tools` 的 `image-manifest` |

`baseline_kind=goldbach` 表示按官方目标构建，`baseline_kind=project` 表示普通 Lake 项目；两者生成
相同的准入策略字段，`baseline.project_revision` 记录构建使用的项目提交。至少给一组探针
（`--probe NAME=Import[,Import]`，可以重复传入）。

`pm-tools` 的 `image-manifest` 只接受小写、带 digest 的镜像引用，并强制至少一组探针：

```sh
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin image-manifest -- \
  --out-dir dist/image \
  --lean-toolchain leanprover/lean4:v4.36.0 \
  --lake-manifest-sha256 <lake-manifest.json 的 sha256> \
  --dockerfile-sha256 "$(sha256sum deploy/Dockerfile.verifier | cut -d' ' -f1)" \
  --project-revision <Lean 项目的 40 位提交> \
  --baseline-kind goldbach \
  --runtime-tier basic \
  --session-seconds 3600 \
  --l1 ghcr.io/<owner>/<image_name>@sha256:<digest> \
  --probe project=Mathlib \
  --digest amd64=sha256:<amd64 digest> \
  --digest arm64=sha256:<arm64 digest>
```

约定（原来由流水线强制，现在由构建者自己守）：

- 部署时用 `name@sha256:<digest>` 固定镜像；镜像路径必须小写。
- **凡是会改变镜像内容的输入都自己记录**：Lean 项目提交、`deploy/Dockerfile.verifier` 指纹、构建
  上下文子目录、`COMMUNITY_TARGETS`、`baseline_kind`、`runtime_tier`、预热模块列表。两个 ProofMesh
  ref 可以在外部项目同一提交上并行发布、各带不同的 Dockerfile，哪个 digest 对应哪份构建定义只有
  你的记录能说清。
- **构建上下文里不要放凭据**：checkout 外部项目时用 `persist-credentials: false`（或手工 clone 后
  删掉 `project/.git`）。否则 `COPY . .` 会把带 `packages: write` 的 token 与 git 历史一起烘进镜像。
- heavy 的每架构 tag 只是中间物，对外引用一律用合并后的清单 digest；两个架构的预热产物各自构建，
  不跨架构复用（DAEMON-9）。
- **只发布 Dockerfile 钉住的 Lean 版本**：`deploy/Dockerfile.verifier` 的 `basic` 与 `participant`
  stage 都有 `test "$(cat lean-toolchain)" = "leanprover/lean4:v${LEAN_VERSION}"` 断言，不一致时构建
  直接失败。不做静默降级：先改 `ARG LEAN_VERSION` 与两个架构的 SHA256。

## 镜像和 Worker 制品交接

1. 构建 Worker 制品。

   ```sh
   mkdir -p dist/worker
   verifier_rev=$(jq -er .verifier.commit tests/cross_repo/workbenches-v1.json)
   git clone https://github.com/ProofMesh-org/ProofMesh-Verifier.git independent-verifier
   git -C independent-verifier checkout --detach "$verifier_rev"
   cargo build --release --locked --manifest-path independent-verifier/Cargo.toml --target x86_64-unknown-linux-musl -p pm-worker --bin pm-worker
   install -m 0755 independent-verifier/target/x86_64-unknown-linux-musl/release/pm-worker dist/worker/pm-worker
   (cd dist/worker && sha256sum pm-worker > pm-worker.sha256 && ./pm-worker --bundle-info > worker-bundle.json)
   ```

   `worker-bundle.json` 由 `pm-worker --bundle-info` 按运行中的二进制生成（schema 2：`platform`、`architecture`、
   `files.pm-worker` 的大小与 SHA-256、`runtime` 与 `argv` 模板）；镜像 digest 与 `runtime.json` 不进入该清单，
   由发布记录单独保存。正式发布包由 [build-host.yml](../.github/workflows/build-host.yml) 另外写入
   `engine_commit` 与 `engine_version`。原 Python 打包器的 `--runtime-json` 交接方式已随 #1014 退役。

2. Worker 本地准入策略。生成的 `admission-policy.json` 包含 `baseline`、`probes`
   和 `session_seconds`。需要构建缺失模块的 Worker 可以用
   `--policy dist/image/admission-policy.json` 加载该文件，也可以设置
   `PROOFMESH_WORKER_BASELINE_POLICY` 指向容器内可读的策略路径。生成器用
   `baseline` 和 `probes` 计算 `baseline_id`，用来核对 Worker 加载的基线与交接材料是否一致。

3. Rust Host 部署。按 [README 的运行引擎步骤](../README.md#运行引擎)初始化数据库并启动
   `pm-host`。systemd 部署可参考[环境变量模板](../deploy/pm-host.env.example)，其中
   `PROOFMESH_RUST_L1_SANDBOX=remote` 选择远程验证，Worker 使用上一步的本地策略。

4. 预热模块随镜像发布。heavy 档的额外产物就是 `basic` 阶段产出的那棵树（按架构各取一份）。原
   工作流的 `prewarmed_modules` 输入只参与 tag 命名，现在没有流水线，只需在自己的发布记录里写清
   镜像包含哪些预热模块。

## 本地能验证什么

```sh
# Dockerfile 静态验收（非 root、OCI label、无 docker.sock、sha256sum -c、ARG 保留）
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-verifier-image -- deploy/Dockerfile.verifier

# BuildKit 语法/结构 lint，不构建镜像（仍需先构建 pm-worker 放进 worker_bundle 上下文）
worker_bundle=$(mktemp -d)
verifier_rev=$(jq -er .verifier.commit tests/cross_repo/workbenches-v1.json)
git clone https://github.com/ProofMesh-org/ProofMesh-Verifier.git independent-verifier
git -C independent-verifier checkout --detach "$verifier_rev"
cargo build --release --locked --manifest-path independent-verifier/Cargo.toml --target x86_64-unknown-linux-musl -p pm-worker --bin pm-worker
install -m 0755 independent-verifier/target/x86_64-unknown-linux-musl/release/pm-worker "$worker_bundle/pm-worker"
docker buildx build --call=check --build-context worker_bundle="$worker_bundle" -f deploy/Dockerfile.verifier --build-context prewarmed=/tmp/empty .

# Worker 协议、bundle-info 与恢复用例
cargo test --locked --manifest-path independent-verifier/Cargo.toml -p pm-worker
```

## 只能在 CI / 真机上验证的部分

- **arm64 真实编译**：参与者镜像走原生 `ubuntu-24.04-arm` runner；手动构建 basic/heavy 时若用
  `--platform linux/arm64` 单机跨架构构建会落到 QEMU，`lake exe cache get` 与 `lake build` 能否在
  超时内完成要实测（首次通常最慢）。
- **GHCR 推送与可见性**：`packages: write`、包是否公开、匿名 `docker pull` 是否可用。
- **真实 Lean 项目上下文**：`lake-manifest.json`、`GRH` / `checklemma` / `COMMUNITY_TARGETS` 里的目标是否真实存在。
- **heavy 预热树**：`du -sh prewarmed` 必须非空；为空说明 `basic` 阶段没有产出 `.lake/build/lib/lean/`。
- **participant-v1 能不能接到目标 Host**：只能对真实 Host 做心跳 + 认领来证明，见
  [参与者镜像的 Host 兼容性](#参与者镜像的-host-兼容性)。

## 常见失败

| 现象 | 原因 |
| :--- | :--- |
| `RUN test "$(cat lean-toolchain)"` 失败 | 构建上下文里的 `lean-toolchain` 与 `deploy/Dockerfile.verifier` 的 `ARG LEAN_VERSION` 不一致；先改 ARG 与两个架构的 SHA256（流水线级的版本比对已随组合流水线一起删除，现在只剩这条 Dockerfile 断言） |
| `unsandboxed L1 requires --sandbox-external` | 容器内起 Worker 时漏了 `--sandbox-external`（镜像里没有 bwrap，外层容器才是沙箱） |
| `sha256sum -c` 失败 | `GOLDBACH_MANIFEST_SHA256` 与上下文里的 `lake-manifest.json` 不符 |
| `COPY --from=prewarmed` 阶段报错或产物为空 | 预热树没准备好：`basic` 阶段没有产出 `.lake/build/lib/lean/`，或 `prewarmed` 目录空 |
| arm64 构建超时 / exec format error | 未启用 QEMU，或缓存下载链路受限 |
| GHCR 403 / 404 | token 缺 `packages: write`，或镜像路径含大写 |
| Worker 策略计算出的 `baseline_id` 与 `runtime.json` 不一致 | 核对 `baseline`、`probes`，以及两个文件是否来自同一次发布 |
| heavy 镜像发布了但 Worker 只拿到 basic 授权 | Worker 上报的是 `--tier basic`，或没有通过 heavy 档的策略探针 / L2 预检 / 整题证书探针；策略里已没有按镜像或按 Worker 的白名单 |
| 心跳或认领 400（`invalid verifier self-check measurement` / `v2.10.0 or newer worker`） | Host 与镜像版本线错配，见[参与者镜像的 Host 兼容性](#参与者镜像的-host-兼容性) |

## 与工具链单一真相源的关系

Lean 版本与资产摘要仍由 `deploy/Dockerfile.verifier` 的 `LEAN_VERSION` / `LEAN_SHA256` / `LEAN_ARM64_SHA256` 三个 `ARG` 决定；REF-1 会把它们的取值钉到 `proofmesh/toolchain.py` 上，因此升级 Lean 版本时必须同时改这三个 `ARG`，并让构建上下文的 `lean-toolchain` 与之一致——`basic` / `participant` stage 的断言会拒绝不一致的构建。CI 里跑这条断言的只剩参与者流水线，basic/heavy 要自己在构建机上跑通。


## A1/A2 的当前契约（容器即沙箱）

Worker 在 `basic` 或 `heavy` 验证镜像内直接运行 Lean：

```text
Host（控制面）
  └─ Worker 容器（basic 或 heavy）
        └─ lake env lean 就地执行
```

因此：

- Worker 的主要启动参数：

  ```text
  --url / --token-file / --tier basic|heavy / --sandbox-external
  ```

- `--admission` 是布尔开关，`--tier` 接受 `basic` 或 `heavy`；容器内运行时 `--sandbox-external`
  必填，否则 Worker 以 `unsandboxed L1 requires --sandbox-external` 拒绝启动。
- 兼容期内，Worker 仍接受旧的 `--l1-image`、`--l2-image`，策略读取器仍接受
  `images`、`image_profiles`、`worker_bindings` 等旧字段。这些值会被忽略并打印弃用提示。
- `pm-worker --bundle-info` 生成的 `worker-bundle.json` 使用 `schema: 2`，`runtime` 描述该二进制支持的运行档。
  [ProofMesh Client](https://github.com/ProofMesh-org/proofmesh-client) 读取该清单，
  使用其中的 `argv` 启动 Worker。
