# Verifier 镜像发布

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
| basic 清单 | `ghcr.io/<owner>/<image_name>:lean4-<版本>-basic-<revision 前 12 位>`（amd64 + arm64 的 manifest list） |
| heavy 清单 | `ghcr.io/<owner>/<image_name>:lean4-<版本>-heavy-<revision>`，由 `-heavy-amd64-<revision>` 与 `-heavy-arm64-<revision>` 合并而成 |
| 交接文件 | artifact `verifier-image-handoff`：`runtime.json`、`admission-policy.json`、`summary.md` |
| 摘要 | Actions Summary 里的 manifest list digest 与每架构 digest |

约定：

- 不使用 `latest`；服务端与 Worker 只引用 `name@sha256:<digest>`。`proofmesh/admission.py` 的镜像正则只接受**小写**路径 + digest，`github.repository_owner` 里有大写时工作流会先转小写。
- **tag 带 revision 后缀**：同一 Lean 版本的不同 baseline 不会互相覆盖；`manifest` 作业只用 `needs.*.outputs.digest` 组装不可变引用，从不使用 tag。
- 并发组只按「同一 image_name + project_repo + project_ref」串行化；不同 ref 可以并行，因为 tag 已按 revision 区分。
- `basic` / `heavy` 作业 checkout 的是 `context` 采样到的 `project_revision`，不是可变的 `project_ref`，避免作业间 `main` 前移导致镜像与 baseline 错位。
- heavy 的每架构 tag 是构建中间物，稳定引用请用合并后的清单。两个架构的预热产物各自构建，不跨架构复用（DAEMON-9）。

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

   `baseline_id` 由脚本按与 Host 完全相同的指纹（`{"baseline","probes"}` 的紧凑排序 JSON）算出：改 baseline 或 probes 会换 id，已登记的旧镜像必须重新写入策略。

3. heavy 档的预热模块用 `-f prewarmed_modules=MODULE@sha256,...` 填入；留空合法，但 heavy 档就没有额外预热模块（准入仍按 `profile=heavy` 通过）。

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
| `RUN test "$(cat lean-toolchain)"` 失败 | 构建上下文的工具链与 `LEAN_VERSION` 不一致 |
| `sha256sum -c` 失败 | `GOLDBACH_MANIFEST_SHA256` 与上下文里的 `lake-manifest.json` 不符 |
| `the basic stage did not produce .lake/build/lib/lean` | 项目没有可构建目标，或 `lake build` 被跳过 |
| arm64 构建超时 / exec format error | 未启用 QEMU，或缓存下载链路受限 |
| GHCR 403 / 404 | token 缺 `packages: write`，或镜像路径含大写 |
| `baseline_id` 与 Host 不一致 | 策略里的 baseline/probes 与生成时不同（改过 probe 列表或 manifest sha） |

## 与工具链单一真相源的关系

Lean 版本与资产摘要仍由 `deploy/Dockerfile.verifier` 的 `LEAN_VERSION` / `LEAN_SHA256` / `LEAN_ARM64_SHA256` 三个 `ARG` 决定；REF-1 会把它们的取值钉到 `proofmesh/toolchain.py` 上，因此升级 Lean 版本时必须同时改三处（单一真相源 + Dockerfile + 工作流的版本 tag 会自动跟随 `lean-toolchain`）。
