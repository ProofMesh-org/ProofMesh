# Verifier 镜像发布

> 本文以 `dev` 上已落地的 A1/A2（容器即沙箱）为准。Worker 直接在 `basic` 或
> `heavy` 验证镜像内运行，`--tier` 指定档位，镜像 digest 保存在 `runtime.images` 元数据中。

本文说明怎样构建和发布镜像，以及怎样把发布产物交接给 Worker 与 Host 运维。

## 分工

| 角色 | 负责 |
| :--- | :--- |
| 镜像负责人（人或 CI） | 构建 `basic` / `heavy` 两档镜像，推送 GHCR，给出 manifest list 与每架构 digest，产出 baseline 三元组、`runtime.json` 与准入策略 |
| Worker 发布方 | 用 `python scripts/build_worker.py --runtime-json <runtime.json>` 生成 `worker.pyz` 和 `worker-bundle.json`，在清单的 `runtime` 中保存交接元数据 |
| Host 运维 | 用 [Rust Host 的 systemd 单元](../deploy/pm-host.service.example)和[环境变量模板](../deploy/pm-host.env.example)部署 `pm-host` |

两档镜像来自同一份 `deploy/Dockerfile.verifier`：

- `basic`：Lean 工具链 + L1/公理审计所需的项目构建；
- `heavy`：在 `basic` 之上用 `--build-context prewarmed=DIR` 覆盖 `/project/.lake/build/lib/lean/`，用于 L2、证书导出和预热模块。

## 发布参与者的一键安装镜像

在包含发布工作流的 Engine 提交上创建唯一的镜像版本标签，然后推送该标签：

```sh
git tag verifier-image-v1-YYYYMMDD.N
git push origin verifier-image-v1-YYYYMMDD.N
```

工作流固定同一个 Goldbach 提交，用原生 amd64 和 arm64 runner 构建 Lean + Mathlib L1 参与者镜像，断网编译 `Nat.prime_two` 后再设置 `ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1`。发布后，`verify-anonymous` 作业在独立 runner 上匿名读取该标签的 manifest，验收 `linux/amd64` 和 `linux/arm64`。

GHCR 首次创建包时默认为 Private。如果匿名验收报 `unauthorized` 或 `denied`，由具备包管理权限的维护者到 [proofmesh-verifier 包设置](https://github.com/orgs/ProofMesh-org/packages/container/proofmesh-verifier/settings) 核实可见性，按组织发布流程将包设为 Public，然后在该次 Actions 运行中单独重跑 `verify-anonymous` 作业。作业通过后，再从没有 GHCR 登录信息的机器验证当前平台的安装：

```sh
docker pull ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1
docker run --rm ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1 --version
```

参与者镜像内提供 Worker、Lean 和预编译项目。参与者从团队 Host 的安装入口登录并启动一个 verifier 容器。

## 参与者接入

参与者用上面发布的 `participant-v1` 镜像把自己的机器接成验证 Worker。镜像内含 Worker、Lean 与预编译 Mathlib，参与者本机只需要 Docker 和一份来自团队 Host 的 verifier 设备令牌。

### 前提

- **版本兼容**：`participant-v1` 只能接入 Rust `pm-host` 发布线（3.0.0 起，含 `dev`），不能接入 2.14.0 的旧 Python Host；判据、拒绝症状与升级/回滚步骤见 [Host 版本兼容](#host-版本兼容)（背景见 [ProofMesh#481](https://github.com/ProofMesh-org/ProofMesh/issues/481)）。
- **令牌与 URL**：参与者经团队对外域名下的加入页与安装入口登录，获取 verifier 设备令牌并记下团队 Host 的 URL。安装向导与设备登录客户端由 [proofmesh-client](https://github.com/ProofMesh-org/proofmesh-client) 维护，成员侧说明见 [MEMBER_ONBOARDING](MEMBER_ONBOARDING.md)。

### 一键运行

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
  --admission
```

镜像以非特权用户 `verifier`（UID 1000）运行，Worker 对令牌文件有硬校验：不允许 group/world 可读（须 `chmod 600`），且属主必须是 UID 1000。宿主机文件属主不是 UID 1000 时（如 Linux 其他用户或 macOS 默认 UID 501），挂载后仍会被 Worker 拒绝启动——先 `sudo chown 1000:1000 "$TOKEN_FILE"`；不便改属主时改用环境变量注入：

```sh
docker run --rm --env-file <含 PROOFMESH_TOKEN 的环境文件> \
  ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1 \
  --url https://<团队 Host> \
  --worker-id <worker 标识> \
  --tier basic \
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
| `--admission` | 认领团队草稿/证书前先证明就地环境；新参与者需要 |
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

发布前在与目标环境同版本、同路由配置的隔离预发 Host 做以下检查。使用专用测试成员、验证设备和合成任务。任何一项未通过都应停止更新稳定别名。当前自动发布流程没有人工暂停点，须在触发发布前完成独立候选测试，或在发布流水线中将更新别名放到测试通过之后。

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

比较要在同一层级进行：`participant-v1` 是多架构索引，按 tag 拉取后 `RepoDigests` 给出的是索引 digest。核对参照：各架构 digest 记录在 participant-image 工作流每次运行的 `digest-amd64` / `digest-arm64` 工件里；多架构索引 digest 目前没有独立发布记录，可用 `docker buildx imagetools inspect ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1` 现场查看——从平台列表中取出对应平台的 manifest digest，与工件里的 per-arch digest 比较。

### 受限网络下的大镜像限速

镜像层 blob 经 GHCR 307 重定向到 `pkg-containers.githubusercontent.com`，部分受限网络实测单流仅 ~23 KB/s（全量拉取需数十小时），`docker pull` 会长时间全层 Waiting、零 Downloading。此时：

- 为 Docker 配置可达代理，或改用可达的镜像源；
- 先探明 blob 速度再决定是否拉取（测速脚本见 [ProofMesh#483](https://github.com/ProofMesh-org/ProofMesh/issues/483)）；
- 请维护者提供 `docker save` tarball 与对应 digest，离线 `docker load` 导入。

## 触发

GitHub [要求默认分支包含此工作流](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/manually-run-a-workflow)才能手动触发。`--ref dev` 选择本仓的工作流版本。
将示例中的 `project_ref` 和社区目标换成要构建的值。

```sh
gh workflow run images.yml --ref dev \
  -f project_repo=CGandGameEngineLearner/goldbach-proofs \
  -f 'project_ref=<分支|tag|commit>' \
  -f context_subdir=lean \
  -f baseline_kind=goldbach \
  -f probes=project=Mathlib \
  -f community_targets="Conjectures.Demo.Something" \
  -f session_seconds=3600 \
  -f publish=true
```

- `baseline_kind=goldbach` 构建官方目标，`baseline_kind=project` 构建普通 Lake 项目。两种模式生成相同的准入策略字段，`baseline.project_revision` 记录构建使用的项目提交。用 `-f probes=name=Import[,Import]` 至少给一组探针，多组用分号分隔。
- `publish=false` 只构建不推送，`heavy-merge` 与 `manifest` 作业会跳过——dry run 用来验证 arm64/QEMU 与上下文，不产出可引用的 digest。
- 工作流**没有** push / 定时触发：一次完整运行要为两个架构各下载一次 Lean 发行包并编译项目，发布必须是显式动作。

## 产出

| 产物 | 位置 |
| :--- | :--- |
| basic 清单 | `ghcr.io/<owner>/<image_name>:lean4-<版本>-basic-<build_key>`（amd64 + arm64 的 manifest list） |
| heavy 清单 | `ghcr.io/<owner>/<image_name>:lean4-<版本>-heavy-<build_key>`，由 `-heavy-amd64-<build_key>` 与 `-heavy-arm64-<build_key>` 合并而成 |
| 交接文件 | artifact `verifier-image-handoff`：`runtime.json`、`admission-policy.json`、`summary.md` |
| 摘要 | Actions Summary 里的 manifest list digest、每架构 digest、`dockerfile_sha256` 与 `build_key` |

约定：

- 部署时用 `name@sha256:<digest>` 固定镜像。交接生成器 `scripts/image_manifest.py` 要求镜像引用使用小写路径和摘要，工作流会先将 `github.repository_owner` 转成小写。
- **tag 带 `build_key`**：`build_key = sha256(project_revision + dockerfile_sha256 + context_subdir + community_targets + baseline_kind + runtime_tier + prewarmed_modules)[:8]`。凡是会改变镜像内容的输入都进 tag，**包括本次运行所用的 `deploy/Dockerfile.verifier` 指纹**：两个 ProofMesh ref 可以在外部项目同一 commit 上并行发布，各自带着不同的构建定义，build_key 不同即 tag 不同，不会互相覆盖。
- `manifest` 作业只用 `needs.*.outputs.digest` 组装不可变引用，从不使用 tag。
- **heavy 的合并与读取都按 digest**：每个架构的 `docker/build-push-action` 输出 `digest`，作业把它写进 `digest-<arch>.txt` 并上传 artifact `heavy-digest-<arch>`；`heavy-merge` 下载后用 `sha256:[0-9a-f]{64}` 校验格式，再 `imagetools create -t <merged_tag> <image>@<amd64> <image>@<arm64>`，合并出的清单 digest 从 `--metadata-file` 读取而不是回读 tag，per-arch 也按 `<image>@<merged_digest>` 读取。任一 digest 缺失或格式非法即失败。
- `basic` / `heavy` 作业 checkout 的是 `context` 采样到的 `project_revision`，不是可变的 `project_ref`，避免作业间 `main` 前移导致镜像与 baseline 错位。
- **构建上下文里没有凭据**：三个 project checkout 都设了 `persist-credentials: false`，`basic` / `heavy` 在 `docker build` 之前还会删掉 `project/.git`。否则 `context_subdir=.` 时 `COPY . .` 会把带 `packages: write` 的 token 与 git 历史一起烘进镜像。
- heavy 的每架构 tag 是构建中间物，稳定引用请用合并后的清单。两个架构的预热产物各自构建，不跨架构复用（DAEMON-9）。
- **只发布 Dockerfile 钉住的 Lean 版本**：`context` 作业会比对项目 `lean-toolchain` 与 `deploy/Dockerfile.verifier` 的 `ARG LEAN_VERSION`，不一致立即失败并提示要先改 ARG 与双架构摘要。不做静默降级。

## 镜像和 Worker 制品交接

1. 构建 Worker 制品。

   ```sh
   python scripts/build_worker.py --out dist/worker --runtime-json dist/image/runtime.json
   ```

   `worker-bundle.json` 的 `argv` 会自动带上 `--tier <basic|heavy>`（Lean 是默认后端，argv 里不再出现后端参数）；镜像 digest 留在 `runtime.images` 元数据里，**不再进 argv**（Worker 本身就运行在该镜像内）。旧 `--l1-image`/`--l2-image` 仅在兼容窗口内接受并打 deprecation 警告。

2. Worker 本地准入策略。生成的 `admission-policy.json` 包含 `baseline`、`probes`
   和 `session_seconds`。需要构建缺失模块的 Worker 可以用
   `--policy dist/image/admission-policy.json` 加载该文件，也可以设置
   `PROOFMESH_WORKER_BASELINE_POLICY` 指向容器内可读的策略路径。生成器用
   `baseline` 和 `probes` 计算 `baseline_id`，用来核对 Worker 加载的基线与交接材料是否一致。

3. Rust Host 部署。按 [README 的运行引擎步骤](../README.md#运行引擎)初始化数据库并启动
   `pm-host`。systemd 部署可参考[环境变量模板](../deploy/pm-host.env.example)，其中
   `PROOFMESH_RUST_L1_SANDBOX=remote` 选择远程验证，Worker 使用上一步的本地策略。

4. 预热模块随镜像发布。heavy 档的额外产物由
   `-f prewarmed_modules=MODULE@sha256,...` 填进构建上下文。留空时 heavy 档仍可发布。

## 本地能验证什么

```sh
# Dockerfile 静态验收（非 root、OCI label、无 docker.sock、sha256sum -c、ARG 保留）
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-verifier-image -- deploy/Dockerfile.verifier

# BuildKit 语法/结构 lint，不构建
worker_bundle=$(mktemp -d)
python3 scripts/build_worker.py --out "$worker_bundle"
docker buildx build --call=check --build-context worker_bundle="$worker_bundle" -f deploy/Dockerfile.verifier --build-context prewarmed=/tmp/empty .

# Worker 打包、档位校验与镜像摘要元数据
pytest -q tests/test_worker_bundle.py
```

## 只能在 CI / 真机上验证的部分

- **arm64 真实编译**：QEMU 下的 `lake exe cache get` 与 `lake build` 是否能在 180 分钟超时内完成（首次通常最慢）。
- **GHCR 推送与可见性**：`packages: write`、包是否公开、匿名 `docker pull` 是否可用。
- **真实 Lean 项目上下文**：`lake-manifest.json`、`GRH` / `checklemma` / `COMMUNITY_TARGETS` 里的目标是否真实存在。
- **heavy 预热树**：日志里的 `du -sh prewarmed` 必须非空；为空说明 `basic` 阶段没有产出 `.lake/build/lib/lean/`。

## 常见失败

| 现象 | 原因 |
| :--- | :--- |
| `the project pins leanprover/lean4:vX, but deploy/Dockerfile.verifier builds vY` | 项目工具链与镜像钉住的版本不一致；先改 `ARG LEAN_VERSION` 与两个摘要，再重跑 |
| `RUN test "$(cat lean-toolchain)"` 失败 | 构建上下文里的工具链与 `LEAN_VERSION` 不一致（旧版流水线才会走到这里） |
| `sha256sum -c` 失败 | `GOLDBACH_MANIFEST_SHA256` 与上下文里的 `lake-manifest.json` 不符 |
| `the basic stage did not produce .lake/build/lib/lean` | 项目没有可构建目标，或 `lake build` 被跳过 |
| arm64 构建超时 / exec format error | 未启用 QEMU，或缓存下载链路受限 |
| GHCR 403 / 404 | token 缺 `packages: write`，或镜像路径含大写 |
| Worker 策略计算出的 `baseline_id` 与 `runtime.json` 不一致 | 核对 `baseline`、`probes`，以及两个文件是否来自同一次发布 |
| heavy 镜像发布了但 Worker 只拿到 basic 授权 | Worker 上报的是 `--tier basic`，或没有通过 heavy 档的策略探针 / L2 预检 / 整题证书探针；策略里已没有按镜像或按 Worker 的白名单 |

## 与工具链单一真相源的关系

Lean 版本与资产摘要仍由 `deploy/Dockerfile.verifier` 的 `LEAN_VERSION` / `LEAN_SHA256` / `LEAN_ARM64_SHA256` 三个 `ARG` 决定；REF-1 会把它们的取值钉到 `proofmesh/toolchain.py` 上，因此升级 Lean 版本时必须同时改三处（单一真相源 + Dockerfile + 工作流的版本 tag 会自动跟随 `lean-toolchain`）。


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
  --url / --token-file / --tier basic|heavy
  ```

- `--admission` 是布尔开关，`--tier` 接受 `basic` 或 `heavy`。
- 兼容期内，Worker 仍接受旧的 `--l1-image`、`--l2-image`，策略读取器仍接受
  `images`、`image_profiles`、`worker_bindings` 等旧字段。这些值会被忽略并打印弃用提示。
- 生成的 `worker-bundle.json` 使用 `schema: 1`，`runtime` 保存交接的元数据。
  [ProofMesh Client](https://github.com/ProofMesh-org/proofmesh-client) 读取该清单，
  使用其中的 `argv` 启动 Worker。
