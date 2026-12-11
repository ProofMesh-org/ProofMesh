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
python scripts/check_verifier_image.py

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
