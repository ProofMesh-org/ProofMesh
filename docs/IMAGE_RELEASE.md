# Verifier 镜像发布

本文说明 `participant-v3` 参与者镜像、`participant-v1` 基础工具链镜像与 `basic`/`heavy` 专用验证镜像的构建、验收、发布及 `pm-worker` 制品交接与回滚核对。

- **`participant-v3`（当前发布入口）**：由 `deploy/verifier/Dockerfile`、`deploy/verifier/compose.yml` 与 `deploy/verifier/participant-entrypoint.sh` 驱动，内含静态 `pm-worker` 并以 `pm-worker --service` 对接独立 `pm-verifier-server`。
- **`participant-v1`（共享基础镜像层）**：由 `.github/workflows/participant-image.yml` 基于 `deploy/Dockerfile.verifier --target participant` 构建，现仅作为 `deploy/verifier/Dockerfile` 复用的 Lean 4.36 + Mathlib 多架构基础镜像层。
- **`basic` / `heavy`（手动构建）**：用于专有环境或五档可信服务，按本文命令手工构建并通过 `check-verifier-image` 契约校验。

## Client v3 参与者验证镜像

[Participant v3](../.github/workflows/participant-v3.yml) 在原生 amd64 和 arm64 上复用 `participant-v1` 已发布的 Lean 4.36 和 Mathlib 层，叠加本次从 `tests/cross_repo/workbenches-v1.json` 锁定提交构建的静态 `pm-worker`。两种架构都要通过 Rust Host、PostgreSQL、独立 `pm-verifier-server`、Docker Compose 与真实 Lean 的正反例验收。PR 只验收，不能发布。

### Engine 与 Client 的发版顺序

预发验收使用已合入 Client dev 的独立固定提交。正式发布流程与全仓顺序见 [Engine 正式发布](../deploy/production/README.md)。

1. 在 Engine 的 [发布清单](../deploy/production/release.json) 中固定已审查的 `client` 与 `web` 提交号，正式引用须进入各自 main 历史。需要同步参与者镜像时先执行下方的候选同步。
2. 需要预发验证时按下文启用 DEV 通道，核对公开安装包与双架构镜像，并用 [DEV 预发测试](MEMBER_ONBOARDING.md#dev-预发测试) 在预发 Host 实测设备登录、Worker 注册与草稿验证。
3. 验收通过后再通过 Engine 发布 PR 进入 `main`，由 [正式发布流程](../deploy/production/README.md) 统一推进镜像、Host、`v3-dist` 与 Web。

### DEV 测试通道

DEV 通道默认只验收。维护者确认预发发布窗口后，可将仓库 Actions 变量 `ENABLE_PARTICIPANT_V3_DEV` 设为 `true`。启用后，相关改动合入 `dev` 时，流水线自动发布
`ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3-dev-<Engine 完整提交号>`。
两个架构均用固定 Client 提交生成的测试包执行真实草稿验证。镜像通过匿名双架构索引检查后，将已验收的安装包发布到本仓独立分支 `v3-dev-dist`，再逐个比对公开下载。测试包绑定同一提交的镜像与预发 Host，详见[测试入口](MEMBER_ONBOARDING.md#dev-预发测试)。停用时删除该变量或将其设为 `false`，后续运行只验收。

`dev` 分离研究台后，旧安装包记录的 Engine 提交不在新分支历史中。仅当分发分支仍为 `56fa7fc3`、清单仍指向 `6472db86`，且候选为包含 `ed8f2fda` 的当前远端 `dev` 顶端时，工作流允许这一次跨历史更新。新分发提交保留原分发提交作为父节点。后续发布继续要求前版 Engine 是候选的祖先。同一提交重试只接受完全相同的制品树，仍会核对匿名下载。

### 正式通道

发布版本随 `deploy/verifier/release-tag` 一同审查。`production.yml` 核对最近一次正式发布的回执和目标标签，确认新标签缺失才安排构建。复用镜像时按索引摘要验收双架构，发布前再次核对。查询异常或回执摘要不符时停止。手动 `workflow_dispatch` 限定在默认分支，`version_tag` 必须与 `deploy/verifier/release-tag` 及 `deploy/verifier/compose.yml` 一致，绝不覆盖已存在的不可变标签（旧 `:participant-v1` 渠道已按 DEC-29 退役，`:participant-v3` 为唯一参与者通道）。

若 `production.yml` 已先一步推送同源不可变标签，在 `main` 上手动触发 `participant-v3.yml` 会以只读方式核验双架构索引、一致的 40 位 `org.opencontainers.image.revision`（须为当前 `main` 祖先且 4 个镜像输入文件无差异），通过后直接回读 digest 交给 `promote-stable` 提升稳定别名。更换镜像时同步更新 Client 安装资源中的 Compose 版本。

### 稳定别名、可选自动升级与回滚

`participant-v3` 浮动别名只指向已通过双架构验证并正式发布的稳定版 OCI 索引 digest。基础模板 `deploy/verifier/compose.yml` 始终保持固定不可变标签（例如 `participant-v3.4.0`），不包含 Watchtower，并配置 `stop_grace_period: 780s` 与 `PM_VERIFY_DRAIN_TIMEOUT_SECS: ${PM_VERIFY_DRAIN_TIMEOUT_SECS:-750}`（与 Worker 750s 有界排空严格对齐）。

#### Participant 候选同步

```mermaid
flowchart TD
  E[Engine release/v* 候选 E] --> P[只读 Client 补丁]
  C[Client main 快照] --> P
  P --> R[人工审核 Client PR 和真实 E2E]
  R --> M[Client main 已审核提交]
  M --> B[回填 Engine 正式 BOM]
  D[独立 Client dev 引用] --> T[DEV 安装包双架构检查]
  B --> G[Engine 发布 PR 的 BOM 与 Production 双架构门禁]
  T --> G
```

**准备候选。** Engine 维护者先在 `release/v*` 提交候选 E，核对稳定标签、Compose、独立 Verifier 和 Goldbach 基线。若新模板尚未进入 Client main，可先在本地准备候选并推送发布分支；正式 Prepare Release 的 Compose 一致性检查仍需在回填后通过。不要从可能落后的 Engine dev 自动同步。镜像构建输入变化时按发布规则换用新的不可变标签。

**生成提案。** [Participant Client patch](../.github/workflows/participant-candidate.yml) 在发布分支推送后只读比较 Client main 快照。只改 Client/Web 回填不生成新补丁。变更时下载 `participant-candidate-<E>`，仅接受当前分支最新完整 SHA 对应的构件。重复推送会取消同分支旧任务。若由默认 GitHub token 推送而未触发，或需针对另一个已审核 Client 基线生成，在干净的 Engine 候选 E 完整检出中执行以下命令。令相邻的 Client 检出指向目标基线。

```sh
python3 scripts/participant_candidate.py --engine-revision "$(git rev-parse HEAD)" \
  --client-root ../proofmesh-client --output-dir ../candidate
cd ../proofmesh-client
git apply --check ../candidate/participant-candidate.patch
git apply ../candidate/participant-candidate.patch
git diff -- .github/workflows/ci.yml proofmesh_client/installers/compose.yml
```

**审核与回填。** 补丁未经验收，只更新 Client `participant-smoke` 的两个静态完整 SHA 和离线模板。自动流程启用前须将 [Client #80](https://github.com/ProofMesh-org/proofmesh-client/pull/80) 的通用测试及 CI 校验带入 Client main，保留 main 已有的模板及两个静态引用，不能直接覆盖为落后的 dev 版本。脚本拒绝较低镜像版本。同标签的 Verifier 与项目基线变化仍需人工审核，提案本身不能授权复用不可变镜像。维护者核对来源、基线与实际差异后开 Client PR。源码和 zipapp 的逐字节检查及本地候选镜像 E2E 不依赖稳定镜像上线。Client 审核提交进入 main 后才回填 `release.json.client`。若模板结构变化，另将对应变更合入 Client dev 并更新 DEV 引用。正式和预发 origin 沿用各自构建参数。

补丁不写仓库、不接触发布凭据。候选校验失败时停止，修正后重新生成。基线变化或冲突时丢弃旧补丁。同一候选复用一个审核 PR。未发布时可关闭提案或一并还原两个引用及模板，正式回滚沿用原发布流程。

#### 正式发版前 6 文件原子锁版本门禁清单

在将稳定通道变更（如 `participant-v3.4.0`）从 `dev` 提升至 `main` 正式发布时，必须在**同一个发布 PR** 中原子更新并核对以下 6 处：

1. `tests/cross_repo/workbenches-v1.json`：`verifier.commit` 锁定为目标 `ProofMesh-Verifier` 正式提交（40 位 SHA）。
2. `deploy/production/release.json`：`client` 锁定为已同步 `image: ...:participant-v3.x.y` 的 `proofmesh-client` 正式提交（40 位 SHA）。
3. `.github/workflows/participant-v3.yml`：`proofmesh-client` checkout `ref` 独立指向 Client dev 已包含的提交，核对 DEV 安装包中只有镜像标签变化。
4. `deploy/verifier/release-tag`：更新为目标不可变版本标签（如 `participant-v3.4.0`）。
5. `deploy/verifier/compose.yml`：`image` 更新为 `ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3.x.y`，并与 `proofmesh-client/proofmesh_client/installers/compose.yml` 逐字节一致（由 `production.yml` 的 `cmp` 门禁强制校验）。
6. `scripts/check_image_pull.py`：`DEFAULT_IMAGE` 同步更新为 `ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3.x.y`。

发布与提升操作顺序：

1. 发版 PR 合入 `main` → `production.yml` 自动完成双架构 E2E 并发布不可变镜像 `participant-v3.x.y` 与新版 Client。
2. 按[生产发布流程](../deploy/production/README.md#verifier-服务端和在线节点升级)核对独立 Verifier Server。需要更新时在 Verifier 仓单独运行 `deploy-production.yml`，确认服务端和固定镜像节点健康后再提升稳定通道。
3. 维护者在 `main` 手动触发 `participant-v3.yml`（`workflow_dispatch`，输入 `version_tag=participant-v3.x.y`）→ `publish` 只读校验复用 `production.yml` 已发布的同源双架构不可变镜像 → `promote-stable` 按精确 digest 提升 `:participant-v3` 并上传 `participant-v3-promotion-audit.json`。
4. 如需回滚：先取消排队中的 `participant-v3` 运行，在 `main` 手动触发 `participant-v3-rollback.yml`（输入上一良好版本的 `target_tag` 与 `expected_digest`），留存 `participant-v3-rollback-audit.json`；若需持久回退，同步回退 `main` 上的 `deploy/verifier/release-tag`。

#### 稳定别名自动提升（`promote-stable`）

- 仅在 `ProofMesh-org/ProofMesh` 非 PR 的 `refs/heads/main` 且 `needs.publish.result == 'success'`、`needs.release-request.outputs.tag != ''`、`needs.publish.outputs.digest != ''` 全部满足时运行，与回滚工作流共享串行并发组 `participant-v3-stable-alias`（`cancel-in-progress: false`）。
- 严格拒绝 DEV 标签（`participant-v3-dev-*`），要求 `REQUESTED_TAG` 匹配 `^participant-v3\.[0-9]+\.[0-9]+$` 且 `VERIFIED_DIGEST` 匹配 `^sha256:[0-9a-f]{64}$`。
- 登录 GHCR 前实时抓取 `origin main`，确认 `deploy/verifier/release-tag` 与 `deploy/verifier/compose.yml` 仍指向当前版本，阻断过期发布作业覆盖较新的稳定别名；并匿名复核源标签的 digest 与 `linux/amd64` + `linux/arm64` 索引。
- 变更前匿名查询并记录上一个 `participant-v3` digest（首次提升若为 `manifest unknown` 则记录 `"none"`，其他查询错误失败关闭），写入 `$GITHUB_STEP_SUMMARY` 并上传 `participant-v3-promotion-audit.json` 审计构件。
- 通过 `docker buildx imagetools create -t ...:participant-v3 ...@<verified_digest>` 按精确 digest 提升，随后匿名回读校验 digest 与双架构索引完全一致。

#### Watchtower 可选自动升级安全边界

- **正式渠道的 Client 安装器新装 Verifier 时默认启用自动升级**。启用时生成 `participant.auto-upgrade.yml`，覆盖基础模板中的固定镜像，跟踪 `participant-v3` 并启动 Watchtower。单独使用基础模板仍为固定版本。
- 若要固定版本，安装时传入 `--no-auto-upgrade`（PowerShell 安装脚本用 `-NoAutoUpgrade`）。显式开启用 `--auto-upgrade`（PowerShell 用 `-AutoUpgrade`）。两种开关均跳过询问。DEV 客户端或 `participant-v3-dev-*` 镜像只支持固定版本，拒绝开启自动升级。
- 正式渠道未指定开关时，交互提示为 `[Y/n]`。回车或 EOF 会启用自动升级，即使之前使用固定版本。输入 `n` 或 `no` 可关闭。
- 正式渠道无终端且未指定开关时按凭据目录判断。有 `participant.auto-upgrade.yml` 则保持开启，只有 `participant.json` 而无该文件则保持关闭。两者均不存在时按新装处理，默认开启。
- Watchtower 需挂载 `/var/run/docker.sock`（具备等同宿主机 root 级别的 Docker 容器管理权限），因此安装器在开启前必须显式提示该权限风险。
- 仅监听唯一项目作用域（`WATCHTOWER_SCOPE=<project>` 与同名 label），启用 `WATCHTOWER_LABEL_ENABLE=true`，仅对 `verifier` 设置 `enable=true`，对 Watchtower 自身设置 `enable=false`，不暴露 HTTP API 或任何端口；配置 `WATCHTOWER_POLL_INTERVAL=3600`、`WATCHTOWER_TIMEOUT=780s`、`WATCHTOWER_CLEANUP=true`。

#### 稳定别名回滚与故障恢复

- **无法依赖 Watchtower 自动恢复启动失败的坏镜像**：Watchtower 默认每小时轮询，且有意不启用 `--include-stopped` / `--revive-stopped`。若新提升镜像出现启动即崩溃或反复退出，必须走显式回滚与手动恢复。
- **平台侧回滚**：先取消任何排队中的 `participant-v3` 工作流，再由维护者在 `main` 分支手动触发 [Participant v3 Stable Alias Rollback](../.github/workflows/participant-v3-rollback.yml)，输入 `promote-stable` 审计构件/摘要中记录的上一个已知良好 `target_tag` 与 `expected_digest`，按 digest 将 `participant-v3` 指回目标版本并匿名回读校验。若需持久回退，同步回退 `main` 上的 `deploy/verifier/release-tag`。
- **节点侧立即恢复**：受影响参与者可重跑安装脚本并传入 `--no-auto-upgrade`（停止并移除 Watchtower、删除 `participant.auto-upgrade.yml`，通过 `--remove-orphans` 切回 `participant.yml` 中固定的已知良好不可变标签），或直接针对已知良好不可变标签执行 `docker compose ... up -d --force-recreate`。
- **凭据轮换与恢复**：由于 `worker_id` 由 PAT 派生（`draft-<hash>`），若轮换为**不同**的 PAT，必须重新运行安装器（如 `install.sh verifier` 或 `proofmesh login --install verifier`），以便 `PM_VERIFY_WORKER_ID` 及命名卷与凭据一并更新；切勿仅替换令牌后直接执行 `docker compose up -d --force-recreate`，否则旧 `PM_VERIFY_WORKER_ID` 会触发 `lease binding mismatch`。

## 既有镜像流水线

| 镜像 | 谁构建 | 触发方式 |
| :--- | :--- | :--- |
| `ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3`（当前唯一参与者发布通道） | [`.github/workflows/participant-v3.yml`](../.github/workflows/participant-v3.yml) / [`production.yml`](../.github/workflows/production.yml) | PR 验收；合入 `main` 发布不可变标签并由 `workflow_dispatch` 提升 `:participant-v3` 稳定别名 |
| `ghcr.io/proofmesh-org/proofmesh-verifier:verifier-image-v1-*`（Lean 4.36 + Mathlib 基础层镜像，供 `deploy/verifier/Dockerfile` 按 digest 复用） | [`.github/workflows/participant-image.yml`](../.github/workflows/participant-image.yml) | 推 `verifier-image-v1-*` tag 构建并发布不可变双架构索引 digest；旧 `:participant-v1` 提升别名已退役（DEC-29） |
| `basic` / `heavy` 两档验证镜像 | 人工 `docker buildx build` | 手动，**无 CI 流水线** |

手动构建 `basic` / `heavy` 之前先跑静态契约检查：

```sh
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-verifier-image -- deploy/Dockerfile.verifier
```

## 分工

| 角色 | 负责 |
| :--- | :--- |
| 镜像负责人 | 手动构建 `basic` / `heavy` 两档镜像，自行推送 GHCR 并记录每架构 digest，产出 baseline 三元组与交接清单 |
| Worker 发布方 | 检出 `tests/cross_repo/workbenches-v1.json` 中 `verifier.commit` 锁定的 [ProofMesh-Verifier](https://github.com/ProofMesh-org/ProofMesh-Verifier)，用 `cargo build --release --locked --target x86_64-unknown-linux-musl -p pm-worker --bin pm-worker`（arm64 换 `aarch64-unknown-linux-musl`）构建静态 `pm-worker`，生成 `pm-worker.sha256` 与 schema 2 `worker-bundle.json`（Host 发布包由 [build-host.yml](../.github/workflows/build-host.yml) 产出） |
| Host 运维 | 用 [Rust Host 的 systemd 单元](../deploy/pm-host.service.example)和[环境变量模板](../deploy/pm-host.env.example)部署 `pm-host` |

## 两档镜像：basic 与 heavy（手动构建）

两档镜像来自同一份 `deploy/Dockerfile.verifier`。构建上下文是 Lean 项目目录（含 `lean-toolchain`、`lake-manifest.json` 与 lakefile），不是本仓库：

- `basic`：Lean 工具链 + L1/公理审计所需的项目构建；
- `heavy`：在 `basic` 之上用 `--build-context prewarmed=DIR` 覆盖 `/project/.lake/build/lib/lean/`，用于 L2、证书导出和预热模块。

`basic` 与 `heavy` 两条 stage 都需要静态 `pm-worker` 作为 `worker_bundle` 命名构建上下文（需要 `musl-tools`），先构建 Worker 再构建镜像：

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
  /path/to/lean-project
```

不传 `--build-arg LAKE_PREBUILD_TARGETS` 时 `basic` 对整项目执行 `lake build`；按需预构建指定模块并做清单校验时，可传 `PROJECT_REVISION`（40 位提交，可选）、`LAKE_MANIFEST_SHA256`（可选，核验 `lake-manifest.json`）与空格分隔的 `LAKE_PREBUILD_TARGETS`（可选，每个目标须为合法 Lean 模块标识符）。`heavy` 需要先取出 `basic` 阶段产出的预热树，再把它当作 `prewarmed` 上下文：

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
  /path/to/lean-project
```

手动构建注意事项：

- **预热树按架构各取一份**，不能把 amd64 的产物塞进 arm64 镜像。
- 多架构可以 `--platform linux/amd64,linux/arm64` 加 `--push`，也可以每架构在本机原生构建。`docker buildx build` 默认只留构建缓存，单架构想在本机留下镜像须加 `--load`。
- 推送后用 `docker buildx imagetools inspect <ref>` 记录每架构 digest。

## 发布 Lean 4.36 + Mathlib 基础层镜像（`participant-image.yml`）

> **DEC-29 说明**：旧版 `:participant-v1` 浮动别名与对应的 `workflow_dispatch` 提升流水线已退役。
> [`.github/workflows/participant-image.yml`](../.github/workflows/participant-image.yml) 现仅负责构建并发布
> 不可变 `verifier-image-v1-YYYYMMDD.N` 基础层索引 digest，供 [`deploy/verifier/Dockerfile`](../deploy/verifier/Dockerfile)
> 通过 `FROM ghcr.io/proofmesh-org/proofmesh-verifier@sha256:...` 固定引用；面向参与者的唯一分发通道为
> [`participant-v3.yml`](../.github/workflows/participant-v3.yml)（不可变 `participant-v3.x.y` 与稳定别名 `:participant-v3`）。

### 启用顺序

维护者先通过正常发布流程将工作流交付至默认分支 `main`，确认 `deploy/production/release.json` 中的 `goldbach_baseline` 固定提交与 `lake-manifest.json` SHA-256 已审查合入，随后再为新基础层打标签。构建前会比对默认分支与候选提交的工作流文件，内容不一致时停止。

### 构建并发布不可变基础层（推版本 tag）

```sh
git tag verifier-image-v1-YYYYMMDD.N
git push origin verifier-image-v1-YYYYMMDD.N
```

工作流先用 `baseline` 作业从 `deploy/production/release.json` 读取锁定的 `goldbach_baseline` 仓库、40 位提交与 `lake-manifest.json` SHA-256；再用原生 amd64（`ubuntu-24.04`）和 arm64（`ubuntu-24.04-arm`）runner 各构建一次 `deploy/Dockerfile.verifier` 的 `--target participant`（断网编译 `Nat.prime_two`）；`publish` 作业把两个架构的 digest 合并成不可变版本 tag `verifier-image-v1-YYYYMMDD.N`，并将索引 digest 及双架构 manifest digest 写入运行 Summary；`verify-anonymous` 作业在无凭据 runner（`permissions: {}`）上匿名读取该版本 tag 索引，确认 `linux` 平台集合恰好是 `amd64` + `arm64`。

如需在本地或预发 Host 上校验某个候选 digest、可选独立 `pm-verifier-server` 的 `/healthz` 以及无网络容器契约探针（`--version`、`--bundle-info`、`--healthcheck`），可运行原生 `release-smoke` 驱动：

```sh
cargo build --locked --manifest-path rust/Cargo.toml -p pm-tools --bin release-smoke
rust/target/debug/release-smoke --token-env SMOKE_TOKEN \
  --image ghcr.io/proofmesh-org/proofmesh-verifier \
  --digest "$EXPECTED_DIGEST" \
  --url "$PROOFMESH_URL" \
  --verifier-url "$PM_VERIFY_URL"
```

注意：`release-smoke` 不再执行已退役的 `--probe-host`，也不连接真实 Lean 执行任务；完整的真实 Lean + Compose 端到端验收由 `participant-v3.yml` 与 `production.yml` 中的 `scripts/e2e_participant.py` 承担。

`production.yml` 的双架构集成还会在隔离的 PG16、独立验证器和候选镜像中运行 Rust 用例 `pg_refinement_keep_child::auto_close_through_mcp_and_lean`。该用例检查全部闭合、部分保留、回退和重放。每个架构都须核对镜像内的 Lean 版本与 `release.json` 一致，并确认目标用例恰好 1 项通过、0 项失败、0 项忽略。筛选未命中或验证器不可用都会阻止发布。

GHCR 首次创建包时默认为 Private。若 `verify-anonymous` 报 `unauthorized` 或 `denied`，由包管理员在 [proofmesh-verifier 包设置](https://github.com/orgs/ProofMesh-org/packages/container/proofmesh-verifier/settings) 设为 Public 后重跑该作业。

## 参与者接入与容器契约（`participant-v3`）

参与者镜像通过 `deploy/verifier/compose.yml` 与 `deploy/verifier/participant-entrypoint.sh` 启动 `pm-worker --service`，通过环境变量 `PM_VERIFY_URL`、`PM_VERIFY_WORKER_TOKEN`、`PM_VERIFY_WORKER_ID` 对接独立 `pm-verifier-server`（完整接入命令见[成员接入与 v4 升级](MEMBER_ONBOARDING.md#verifier)）。

### `/api/health` 响应字段核对

`pm-host` 的 `GET /api/health` 始终要求已认证凭据（匿名返回 `401`）。连接 PostgreSQL 16 运行时，实际响应包含：

```sh
curl -fsS -H "Authorization: Bearer ${MEMBER_TOKEN:?}" "${PROOFMESH_URL:?}/api/health" \
  | jq '{ok, version, database_backend, backend, verifier_mode, l1_sandbox, unsafe_host_l1, roles}'
```

- 已接库 `pm-host`（`pm-service/src/live/mod.rs`、`pm-host/src/wiring/read.rs`）：返回 `ok`、`version`、`api_mode`（`"headless"`）、`database_backend`（`"postgresql"`）、`backend`（`lean`/`mock`）、`verifier_mode`（`"remote"`）、`roles`、`role`、`member_id`、`l1_sandbox`、`unsafe_host_l1`、`metacognition`（Planner 另带 `planner_can_approve_replan`）。
- 仅返回 `{"ok": true}` 而无 `api_mode`/`database_backend` 的是独立 `pm-verifier-server` `/healthz`。

### `pm-worker` 制品校验与回滚核对

发布归档中的 `worker/pm-worker`、`worker/pm-worker.sha256` 与 `worker/worker-bundle.json`（`schema: 2`）由 [build-host.yml](../.github/workflows/build-host.yml) 同次生成，回滚或切换时三者必须来自同一次发布，不得混用，并同步记录 `tests/cross_repo/workbenches-v1.json` 中锁定的 `verifier.commit`。

在 Linux 上切换或回滚已解包目录时，按以下顺序校验（任一步失败即停止）：

```sh
(
  cd "$RELEASE_DIR/worker"
  sha256sum -c pm-worker.sha256
  ./pm-worker --version
  ./pm-worker --bundle-info | jq -e --slurpfile m worker-bundle.json \
    '.files["pm-worker"] == $m[0].files["pm-worker"] and .schema == 2'
)
```

`--bundle-info` 仅描述二进制自身属性，不认证下载来源；按发布清单选型时可使用 `pm-tools` 中的 `select-personal-worker`。

发布门禁顺序固定为：构建不可变 `participant-v3.x.y` → 双架构 E2E 验收（`production.yml` / `participant-v3.yml`）→ 通过后通过 `promote-stable` 提升唯一稳定别名 `:participant-v3`（旧 `:participant-v1` 通道与 `--probe-host` 均已按 DEC-29 退役）。

### 校验镜像 digest

参与者镜像体积超过 3 GB，拉取前后建议核对索引与平台清单 digest：

```sh
IMAGE_REF=ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3
docker pull "$IMAGE_REF"
docker inspect --format='{{index .RepoDigests 0}}' "$IMAGE_REF"
docker buildx imagetools inspect ghcr.io/proofmesh-org/proofmesh-verifier@<索引 digest>
```

原生构建产物 `digest-amd64` / `digest-arm64` 可能指向含构建证明的索引，核对时以最终索引中的 `linux/amd64` 与 `linux/arm64` 清单 digest 为准。

### 受限网络下的大镜像限速

镜像层 blob 经 GHCR 307 重定向到 `pkg-containers.githubusercontent.com`，部分受限网络实测单流仅 ~23 KB/s（全量拉取需数十小时），`docker pull` 会长时间全层 Waiting、零 Downloading。此时：

- 为 Docker 配置可达代理，或改用可达的镜像源；
- 先探明 blob 速度再决定是否拉取：运行仓库内的 `scripts/check_image_pull.py`（匿名、只读；取 pull token → 读 manifest 选目标架构 → 对最大层做有界测速 → 按压缩总大小估算拉取时长，给出结论与退出码：0 可行 / 1 过慢 / 2 探测失败；`--image`、`--platform`、`--probe-mb`、`--max-estimate-minutes`、`--timeout` 可调，详见 `--help`）；
- 请维护者按目标架构核对 Summary 中的 manifest digest，提供 `docker save` 导出的 tar 包并单独计算该文件的 SHA-256。接收方用文件校验值核对 tar 包，再用 `docker load` 导入。

## 产出与交接材料

手动构建 `basic`/`heavy` 镜像时，需交付每架构及合并索引的 `@sha256:<digest>` 引用，以及 `pm-tools` `image-manifest` 生成的 `runtime.json`、`admission-policy.json` 与 `summary.md`：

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

手动构建约定：

- 部署时用小写 `name@sha256:<digest>` 固定镜像。
- 记录所有改变镜像内容的输入（Lean 提交、`deploy/Dockerfile.verifier` 指纹、`LAKE_PREBUILD_TARGETS`、预热模块列表）。
- 构建上下文中不得包含 `.git` 或凭据文件。
- 两个架构的预热产物各自构建，不跨架构复用；`deploy/Dockerfile.verifier` 会断言上下文 `lean-toolchain` 与 `ARG LEAN_VERSION` 一致。

## 镜像和 Worker 制品交接

1. 构建或提取与 `tests/cross_repo/workbenches-v1.json` 一致的 `pm-worker` 制品，生成 `pm-worker.sha256` 与 `worker-bundle.json`（`schema: 2`）：

   ```sh
   mkdir -p dist/worker
   verifier_rev=$(jq -er .verifier.commit tests/cross_repo/workbenches-v1.json)
   git clone https://github.com/ProofMesh-org/ProofMesh-Verifier.git independent-verifier
   git -C independent-verifier checkout --detach "$verifier_rev"
   cargo build --release --locked --manifest-path independent-verifier/Cargo.toml --target x86_64-unknown-linux-musl -p pm-worker --bin pm-worker
   install -m 0755 independent-verifier/target/x86_64-unknown-linux-musl/release/pm-worker dist/worker/pm-worker
   (cd dist/worker && sha256sum pm-worker > pm-worker.sha256 && ./pm-worker --bundle-info > worker-bundle.json)
   ```

2. Rust Host 与独立 Verifier 队列的部署与环境变量配置见 [运维与部署](OPERATIONS_AND_DEPLOYMENT.md)、[Host 配置参考](HOST_CONFIG_REFERENCE.md) 与 [五档受信验证服务](../deploy/verifier-lanes/README.md)。

## 本地能验证什么

```sh
# Dockerfile 静态验收（非 root、OCI label、无 docker.sock、sha256sum -c、ARG 保留）
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-verifier-image -- deploy/Dockerfile.verifier

# BuildKit 语法/结构 lint（需先备好 worker_bundle）
docker buildx build --call=check --build-context worker_bundle="$worker_bundle" -f deploy/Dockerfile.verifier --build-context prewarmed=/tmp/empty .

# Worker 协议、bundle-info 与恢复用例
cargo test --locked --manifest-path independent-verifier/Cargo.toml -p pm-worker
```

## 只能在 CI / 真机上验证的部分

- **arm64 真实编译**：参与者镜像走原生 `ubuntu-24.04-arm` runner；单机 QEMU 跨架构构建极慢，须在真机或 runner 实测。
- **GHCR 推送与匿名拉取**：验证包可见性为 Public 且 `linux/amd64` + `linux/arm64` 索引完整。
- **heavy 预热树与真实 Lean 上下文**：`prewarmed` 目录非空且目标模块存在于 `lake-manifest.json` 对应版本。
- **participant-v3 端到端 Compose 与真实 Lean 验收**：必须通过 `participant-v3.yml` / `production.yml` 中的 `scripts/e2e_participant.py` 在真机或 Actions runner 上验证（旧 `:participant-v1` 通道已退役）。

## 常见失败

| 现象 | 原因 |
| :--- | :--- |
| `RUN test "$(cat lean-toolchain)"` 失败 | 构建上下文的 `lean-toolchain` 与 `deploy/Dockerfile.verifier` 的 `ARG LEAN_VERSION` 不一致；同步修改 `LEAN_VERSION`、`LEAN_SHA256`、`LEAN_ARM64_SHA256` |
| `sha256sum -c` 失败 | `LAKE_MANIFEST_SHA256` 与上下文 `lake-manifest.json` 不符 |
| `COPY --from=prewarmed` 阶段报错或产物为空 | `basic` 阶段未产出 `.lake/build/lib/lean/`，或 `prewarmed` 目录为空 |
| arm64 构建超时 / `exec format error` | 未启用 QEMU，或缓存下载链路受限 |
| GHCR `403` / `404` | token 缺 `packages: write`、包未设为 Public，或镜像路径含大写 |
| `pm-worker --healthcheck` 返回 `1` | 无新鲜心跳文件（`PM_VERIFY_HEARTBEAT_FILE` 默认 `/tmp/proofmesh-heartbeat`），或 Worker 未连通独立 Verifier |

## 与工具链单一真相源的关系

Lean 版本与发行包摘要由 `deploy/Dockerfile.verifier` 的 `LEAN_VERSION`、`LEAN_SHA256`、`LEAN_ARM64_SHA256` 三个 `ARG` 决定，并由 `pm-tools` 的 `check-verifier-image` 校验其存在性与非空约束。升级 Lean 版本时须同步更新这三个 `ARG`，并保持构建上下文 `lean-toolchain` 一致。
