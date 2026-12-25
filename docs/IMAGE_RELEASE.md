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
手动重试也限定在默认分支，`version_tag` 必须与文件一致。两种入口均须匹配 Compose 版本且通过本次双架构验收，绝不覆盖已存在的不可变标签（旧 `:participant-v1` 渠道已按 DEC-29 退役，`:participant-v3` 为唯一参与者通道）。
标签尚不存在时才构建并推送镜像并验证匿名拉取；若 `production.yml` 已先一步推送同源不可变标签，在 `main` 上通过 `workflow_dispatch` 触发 `participant-v3.yml` 会以只读方式核验双架构索引、一致的 40 位 `org.opencontainers.image.revision`（须为当前 `main` 祖先且 4 个镜像输入文件无差异），通过后直接回读 digest 交给 `promote-stable` 提升稳定别名。更换镜像时同步更新 Client 安装资源中的 Compose 版本。
客户端用自带的 Compose 和 GitHub 设备授权启动，Host 无须额外提供 Compose 文件。

### 稳定别名、可选自动升级与回滚

`participant-v3` 浮动别名只指向已通过双架构验证并正式发布的稳定版 OCI 索引 digest。基础模板 `deploy/verifier/compose.yml` 始终保持固定不可变标签（例如 `participant-v3.3.1`），不包含 Watchtower，并配置 `stop_grace_period: 780s` 与 `PM_VERIFY_DRAIN_TIMEOUT_SECS: ${PM_VERIFY_DRAIN_TIMEOUT_SECS:-750}`（与 Worker 750s 有界排空严格对齐）。

#### 分阶段迁移与发布顺序

1. **阶段一（固定版本 + 有界排空）**：先合入 `ProofMesh-Verifier` 有界排空变更并记录提交号，再更新本仓 `tests/cross_repo/workbenches-v1.json`、`deploy/verifier/release-tag`、`deploy/verifier/compose.yml` 与 `scripts/check_image_pull.py`，发布经过 `amd64`/`arm64` 双架构验收的不可变镜像（如 `participant-v3.4.0`）。
2. **阶段二（客户端凭据持久化）**：发布同步更新 `compose.yml`（字节级一致）的新版 `proofmesh-client`（默认手动固定版本模式）。存量社区节点在空闲窗口重跑一次安装脚本，即可复用现有有效 `draft_verifier.token`，移除 `PM_DRAFT_PAT` 环境变量依赖并启用只读凭据挂载与 780s 排空配置。
3. **阶段三（可选 `participant-v3` 自动升级通道）**：确认新稳定版本健康并由 `promote-stable` 提升到 `participant-v3` 后，社区参与者可显式通过 `--auto-upgrade`（或交互式确认 `y`）切换到 `participant-v3` 与受限 Watchtower。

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
| `ghcr.io/proofmesh-org/proofmesh-verifier:verifier-image-v1-*`（Lean 4.36 + Mathlib 基础层镜像，供 `deploy/verifier/Dockerfile` 按 digest 复用） | [`.github/workflows/participant-image.yml`](../.github/workflows/participant-image.yml) | 推 `verifier-image-v1-*` tag 构建并发布不可变双架构索引 digest；旧 `:participant-v1` 提升别名已退役（DEC-29），唯一参与者通道为 `:participant-v3` |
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

## 发布 Lean 4.36 + Mathlib 基础层镜像（`participant-image.yml`）

> **DEC-29 说明**：旧版 `:participant-v1` 浮动别名与对应的 `workflow_dispatch` 提升流水线已退役。
> [`.github/workflows/participant-image.yml`](../.github/workflows/participant-image.yml) 现仅负责构建并发布
> 不可变 `verifier-image-v1-YYYYMMDD.N` 基础层索引 digest，供 [`deploy/verifier/Dockerfile`](../deploy/verifier/Dockerfile)
> 通过 `FROM ghcr.io/proofmesh-org/proofmesh-verifier@sha256:...` 固定引用；面向参与者的唯一分发通道为
> [`participant-v3.yml`](../.github/workflows/participant-v3.yml)（不可变 `participant-v3.x.y` 与稳定别名 `:participant-v3`）。

### 启用顺序

维护者先通过正常发布流程将工作流交付至默认分支 `main`，确认 `deploy/production/release.json` 中的 `goldbach_baseline` 固定提交与 `lake-manifest.json` SHA-256 已审查合入，随后再为新基础层打标签。构建前会比对默认分支与候选提交的工作流文件，内容不一致时停止。

### 构建并发布不可变基础层（推版本 tag）

在包含该工作流的 Engine 提交上创建一个新版本标签（每次发布唯一一个），然后推送：

```sh
git tag verifier-image-v1-YYYYMMDD.N
git push origin verifier-image-v1-YYYYMMDD.N
```

工作流先用 `baseline` 作业从 `deploy/production/release.json` 读取锁定的 `goldbach_baseline` 仓库、40 位提交与 `lake-manifest.json` SHA-256；再用原生 amd64（`ubuntu-24.04`）和 arm64（`ubuntu-24.04-arm`）runner 各构建一次 `deploy/Dockerfile.verifier` 的 `--target participant`；`publish` 作业把两个架构的 digest 合并成不可变版本 tag `verifier-image-v1-YYYYMMDD.N`，并将索引 digest 及双架构 manifest digest 写入运行 Summary；`verify-anonymous` 作业在无凭据 runner（`permissions: {}`）上匿名读取该版本 tag 索引，确认 `linux` 平台集合恰好是 `amd64` + `arm64`。

如需在本地或预发 Host 上校验某个候选 digest 与 Host `/api/health` 契约，可运行原生 `release-smoke` 驱动：

```sh
cargo build --locked --manifest-path rust/Cargo.toml -p pm-tools --bin release-smoke
# 通过专用凭据环境变量 SMOKE_TOKEN 运行，避免将令牌放入参数。
rust/target/debug/release-smoke --token-env SMOKE_TOKEN \
  --image ghcr.io/proofmesh-org/proofmesh-verifier \
  --digest "$EXPECTED_DIGEST" \
  --url "$PROOFMESH_URL"
```

GHCR 首次创建包时默认为 Private。如果匿名验收报 `unauthorized` 或 `denied`，由具备包管理权限的维护者到 [proofmesh-verifier 包设置](https://github.com/orgs/ProofMesh-org/packages/container/proofmesh-verifier/settings) 核实可见性，按组织发布流程将包设为 Public，然后在该次 Actions 运行中单独重跑 `verify-anonymous` 作业。发布完成后，将索引 digest 写入 `deploy/verifier/Dockerfile` 的 `FROM ...@sha256:...` 并走 `participant-v3.yml` 验收与发布：

```sh
digest=sha256:<基础层索引 digest>
docker pull ghcr.io/proofmesh-org/proofmesh-verifier@$digest
docker run --rm ghcr.io/proofmesh-org/proofmesh-verifier@$digest --version
```

## 独立 Verifier 架构与 Host 兼容性

内置 `/api/verifiers/*`（含 `/api/verifiers/admission`、`/api/verifiers/heartbeat`、`/api/verifiers/jobs/claim`）与旧版 fallback 代理已分别于 #387 与迁移 `0026` 退役（相应路径在 `pm-host` 返回 `404 route_retired` / `404 route_not_taken_over`）。当前唯一受支持的验证链路是独立仓库 [ProofMesh-Verifier](https://github.com/ProofMesh-org/ProofMesh-Verifier) 的 `pm-verifier-server`（`/v1/*` 协议）配合静态 Rust `pm-worker --service` 及 `participant-v3.x.y` / `:participant-v3` 容器镜像，详见 [成员接入](MEMBER_ONBOARDING.md) 与 [`deploy/verifier/compose.yml`](../deploy/verifier/compose.yml)。

### 判断对面是否是原生 Rust `pm-host`：看 `/api/health` 契约

`/api/health` 的 `version` 随构建变化（例如 `v4.2.1`）。当前原生 Rust `pm-host` 返回的
`/api/health` 响应不再包含已废弃的 `component` 字段，而是返回完整运行契约：

```sh
curl -s -H "Authorization: Bearer $TOKEN" "$PROOFMESH_URL/api/health" \
  | jq '{ok, version, api_mode, database_backend, backend, verifier_mode}'
```

| 响应特征 | 含义 | 依据 |
| :--- | :--- | :--- |
| `ok: true`、`version` 非空、`api_mode: "headless"`、`database_backend: "postgresql"`，并带有 `backend` / `verifier_mode` / `roles` | 原生 Rust `pm-host`（v4+） | `pm-service/src/live/mod.rs`、`pm-host/src/wiring/read.rs` 与 `release-smoke.rs` 契约校验 |
| 仅有 `{"ok": true}`（无 `api_mode` / `database_backend`） | 独立 `pm-verifier-server` `/healthz`（而非 Host `/api/health`） | `pm-verifier-server` `/healthz` |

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

发布门禁顺序固定为：构建不可变 `participant-v3.x.y` → 双架构 E2E 验收（`production.yml` / `participant-v3.yml`）→ 通过后通过 `promote-stable` 提升唯一稳定别名 `:participant-v3`（旧 `:participant-v1` 通道与 `--probe-host` 均已退役）。

## 参与者接入

参与者统一使用 `deploy/verifier/compose.yml` 与 `:participant-v3`（或固定不可变标签 `participant-v3.x.y`）接入独立 Verifier 服务，详见 [MEMBER_ONBOARDING](MEMBER_ONBOARDING.md)（旧 `:participant-v1` 手动 `--admission` / `--probe-host` 接入方式已按 DEC-29 退役）。

### 校验镜像 digest

参与者镜像有 3 GB 以上，拉取前后都建议核对 digest，避免拉到不一致或不完整的层：

```sh
docker pull ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3
docker inspect --format='{{index .RepoDigests 0}}' \
  ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3
```

按 tag 拉取多架构镜像时，将 `RepoDigests` 中该镜像的索引 digest 与 `participant-v3.yml` 提升运行 Summary 的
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
- **participant-v3 端到端验收**：必须通过 `participant-v3.yml` / `production.yml` 在真实 `pm-host` + `pm-verifier-server` + PostgreSQL 16 上跑通 `e2e_participant.py`（旧 `:participant-v1` 通道已退役）。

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
