# Verifier 镜像发布

> **状态（2026-12-10）**：A1/A2（容器即沙箱）正在推进，`dev` 当前仍是本文描述的
> “镜像 digest 进入 Worker argv”形态；A1/A2 落地后 Worker 直接在 `basic`/`heavy`
> 镜像内运行，启动参数改为 `--tier`，`runtime.images` 只保留为元数据。下方“digest
> 回填”是**过渡期**操作；A1/A2 后的目标契约见文末。

本文只讲**镜像负责人**这条线：谁构建、怎么触发、产出什么、digest 怎么回填。角色与准入语义见[运维与部署](OPERATIONS_AND_DEPLOYMENT.md)，Worker 打包见 `scripts/build_worker.py`。

## 分工

| 角色 | 负责 |
| :--- | :--- |
| 镜像负责人（人或 CI） | 构建 `basic` / `heavy` 两档镜像，推送 GHCR，给出 manifest list 与每架构 digest，产出 baseline 三元组、`runtime.json` 与准入策略 |
| Worker 发布方 | `python scripts/build_worker.py --runtime-json <runtime.json>` 把 digest 注入 `worker-bundle.json` 的 `runtime` 与 `argv`，不再手改镜像摘要 (#301) |
| Host 运维 | 用生成的 `admission-policy.json` 启动 `proofmesh serve --verifier-mode remote --verifier-admission-policy <policy>` |

两档镜像来自同一份 `deploy/Dockerfile.verifier`：

- `basic`：Lean 工具链 + L1/公理审计所需的项目构建；
- `heavy`：在 `basic` 之上用 `--build-context prewarmed=DIR` 覆盖 `/project/.lake/build/lib/lean/`，用于 L2、证书导出和预热模块。

## 触发

```sh
gh workflow run images.yml \
  -f project_repo=CGandGameEngineLearner/goldbach-proofs \
  -f project_ref=<分支|tag|commit> \
  -f context_subdir=lean \
  -f baseline_kind=goldbach \
  -f community_targets="Conjectures.Demo.Something" \
  -f session_seconds=3600 \
  -f publish=true
```

- `baseline_kind=project` 用于普通 Lake 项目（不传 `GOLDBACH_*` 构建参数），此时必须给 `-f probes=name=Import[,Import]`（分号分隔多组）。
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

- 不使用 `latest`；服务端与 Worker 只引用 `name@sha256:<digest>`。`proofmesh/admission.py` 的镜像正则只接受**小写**路径 + digest，`github.repository_owner` 里有大写时工作流会先转小写。
- **tag 带 `build_key`**：`build_key = sha256(project_revision + dockerfile_sha256 + context_subdir + community_targets + baseline_kind + runtime_tier + prewarmed_modules)[:8]`。凡是会改变镜像内容的输入都进 tag，**包括本次运行所用的 `deploy/Dockerfile.verifier` 指纹**：两个 ProofMesh ref 可以在外部项目同一 commit 上并行发布，各自带着不同的构建定义，build_key 不同即 tag 不同，不会互相覆盖。
- `manifest` 作业只用 `needs.*.outputs.digest` 组装不可变引用，从不使用 tag。
- **heavy 的合并与读取都按 digest**：每个架构的 `docker/build-push-action` 输出 `digest`，作业把它写进 `digest-<arch>.txt` 并上传 artifact `heavy-digest-<arch>`；`heavy-merge` 下载后用 `sha256:[0-9a-f]{64}` 校验格式，再 `imagetools create -t <merged_tag> <image>@<amd64> <image>@<arm64>`，合并出的清单 digest 从 `--metadata-file` 读取而不是回读 tag，per-arch 也按 `<image>@<merged_digest>` 读取。任一 digest 缺失或格式非法即失败。
- `basic` / `heavy` 作业 checkout 的是 `context` 采样到的 `project_revision`，不是可变的 `project_ref`，避免作业间 `main` 前移导致镜像与 baseline 错位。
- **构建上下文里没有凭据**：三个 project checkout 都设了 `persist-credentials: false`，`basic` / `heavy` 在 `docker build` 之前还会删掉 `project/.git`。否则 `context_subdir=.` 时 `COPY . .` 会把带 `packages: write` 的 token 与 git 历史一起烘进镜像。
- heavy 的每架构 tag 是构建中间物，稳定引用请用合并后的清单。两个架构的预热产物各自构建，不跨架构复用（DAEMON-9）。
- **只发布 Dockerfile 钉住的 Lean 版本**：`context` 作业会比对项目 `lean-toolchain` 与 `deploy/Dockerfile.verifier` 的 `ARG LEAN_VERSION`，不一致立即失败并提示要先改 ARG 与双架构摘要。不做静默降级。

## digest 回填

1. Worker bundle：

   ```sh
   python scripts/build_worker.py --out dist/worker --runtime-json dist/image/runtime.json
   ```

   `worker-bundle.json` 会自动带上 `--backend lean --l1-sandbox docker --l1-image <l1> --l2-image <l2> --admission shared`。

2. Host 准入策略：

   ```sh
   proofmesh serve --verifier-mode remote --verifier-admission-policy dist/image/admission-policy.json
   ```

   `baseline_id` 由脚本按与 Host 完全相同的指纹算出：有 `probes` 时哈希 `{"baseline","probes"}`，Goldbach（无 probes 键）时只哈希 baseline。改 baseline 或 probes 会换 id，已登记的旧镜像必须重新写入策略。

3. **Worker 绑定（heavy 档必须）**：`AdmissionPolicy.authorized_environment()` 在没有 `worker_bindings` 记录时固定返回 `profile="basic", modules=[]`，所以只发布 heavy 镜像而不给绑定，实际授权仍会退化成 basic。用 `-f worker_bindings='w1=alice@<l1 digest>;<w2=...>'`（分号分隔，`|` 可再指定 l2 镜像）随流水线生成，或事后手工补进策略：

   ```json
   "worker_bindings": {"w1": {"member_id": "alice", "image": "ghcr.io/...@sha256:..."}}
   ```

   `summary.md` 在没有绑定且声明了 heavy 档时会显式打印这条警告。生成器对未批准镜像、非法 worker/member id、重复绑定都直接退出非零。

4. heavy 档的预热模块用 `-f prewarmed_modules=MODULE@sha256,...` 填入；留空合法，但 heavy 档就没有额外预热模块（准入仍按 `profile=heavy` 通过）。

5. Worker 侧要按同一份策略构建模块时，启动参数是 `--baseline-policy dist/image/admission-policy.json`（等价环境变量 `PROOFMESH_WORKER_BASELINE_POLICY`）；不传这个策略，Worker 不会构建缺失模块，预热模块清单也不会生效。

## 本地能验证什么

```sh
# Dockerfile 静态验收（非 root、OCI label、无 docker.sock、sha256sum -c、ARG 保留）
python scripts/check_verifier_image.py

# BuildKit 语法/结构 lint，不构建
docker buildx build --call=check -f deploy/Dockerfile.verifier --build-context prewarmed=/tmp/empty .

# 交接文件生成与契约（含与 Host 的 baseline_id 一致性、与 build_worker 的联动）
pytest -q tests/test_image_release.py
```

## 只能在 CI / 真机上验证的部分

- **arm64 真实编译**：QEMU 下的 `lake exe cache get` 与 `lake build` 是否能在 180 分钟超时内完成（首次通常最慢）。
- **GHCR 推送与可见性**：`packages: write`、包是否公开、匿名 `docker pull` 是否可用。
- **真实 Lean 项目上下文**：`lake-manifest.json`、`GRH` / `checklemma` / `COMMUNITY_TARGETS` 里的目标是否真实存在。
- **heavy 预热树**：日志里的 `du -sh prewarmed` 必须非空；为空说明 `basic` 阶段没有产出 `.lake/build/lib/lean/`。
- 本工作流尚未在 GitHub 上实跑过，第一次运行请按上面的 dry run → 单架构 → 双架构顺序推进。

## 常见失败

| 现象 | 原因 |
| :--- | :--- |
| `the project pins leanprover/lean4:vX, but deploy/Dockerfile.verifier builds vY` | 项目工具链与镜像钉住的版本不一致；先改 `ARG LEAN_VERSION` 与两个摘要，再重跑 |
| `RUN test "$(cat lean-toolchain)"` 失败 | 构建上下文里的工具链与 `LEAN_VERSION` 不一致（旧版流水线才会走到这里） |
| `sha256sum -c` 失败 | `GOLDBACH_MANIFEST_SHA256` 与上下文里的 `lake-manifest.json` 不符 |
| `the basic stage did not produce .lake/build/lib/lean` | 项目没有可构建目标，或 `lake build` 被跳过 |
| arm64 构建超时 / exec format error | 未启用 QEMU，或缓存下载链路受限 |
| GHCR 403 / 404 | token 缺 `packages: write`，或镜像路径含大写 |
| `baseline_id` 与 Host 不一致 | 策略里的 baseline/probes 与生成时不同（改过 probe 列表或 manifest sha） |
| heavy 镜像发布了但 Worker 只拿到 basic 授权 | 策略里缺 `worker_bindings`；`authorized_environment()` 在没有绑定时固定退化为 basic |

## 与工具链单一真相源的关系

Lean 版本与资产摘要仍由 `deploy/Dockerfile.verifier` 的 `LEAN_VERSION` / `LEAN_SHA256` / `LEAN_ARM64_SHA256` 三个 `ARG` 决定；REF-1 会把它们的取值钉到 `proofmesh/toolchain.py` 上，因此升级 Lean 版本时必须同时改三处（单一真相源 + Dockerfile + 工作流的版本 tag 会自动跟随 `lean-toolchain`）。


## A1/A2 后的目标契约（容器即沙箱）

A1/A2 合入后，Worker 不再在宿主机上用 Docker 启动兄弟容器，而是直接运行在
`basic` / `heavy` 验证镜像内：

```text
Host（控制面）
  └─ Worker 容器（basic 或 heavy）
        └─ lake env lean 就地执行
```

因此：

- Worker 启动参数变为：

  ```text
  --url / --token-file / --backend / --tier basic|heavy
  ```

  不再注入 `--l1-image` / `--l2-image` / `--admission shared`。

- `runtime.json` 的 `images` 保留为**元数据**，表示该 Worker 来自哪个镜像/baseline；
  `scripts/build_worker.py` 不再把它注入 `argv`。
- `--l1-image` / `--l2-image` 保留 1 个 release 的 deprecation warning，之后移除。
- 准入策略收敛为 `baseline` + `probes` + `images`；`image_profiles` /
  `worker_bindings` 等旧字段保留 1 个 release 的“接受并忽略 + warning”窗口。
- `--admission` 由三档改为布尔，`--tier` 由 Worker 自报、Host 编译探针验真。
- `worker-bundle.json` 暂保持 `schema: 1`；后续与生成器一起升 `schema: 2`（带
  `tier` / `baseline`）。

在 A1/A2 合入前，本文上面的 digest 回填步骤仍然有效；合入后以 A1/A2 PR 和
`docs/IMAGE_RELEASE.md` 的更新为准。
