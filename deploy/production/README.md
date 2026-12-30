# Engine 正式发布

Host 构建还会按同一 Verifier 锁定产出独立的[五档受信验证服务包](../verifier-lanes/README.md)。Host 归档、草稿发布、正式接收器和项目绑定各自独立。上线后可在对应发布环境设置 `PRODUCTION_VERIFY_LANES`，例如 `AXIOMS,L2`，让独立 Host 更新和联合发布都核对这些档位已上报且在线。该变量默认空，不负责切流。

日常改动先合入各仓 dev。发布 PR 将 Engine dev 合入 main。合并前在 [release.json](release.json) 固定已评审的 Client 和 Web 完整提交。正式发布的 Client、Web、Verifier pin 必须是对应仓库 main 的祖先提交。participant-v3.yml 的 stable-client 与 release.json 保持一致，DEV Client checkout 单独固定在已合入 Client dev 的提交，BOM CI 检查其可达性；实际 DEV zipapp 的 Compose 只允许将稳定镜像标签替换为本次 Engine SHA 对应的 DEV 标签，其余内容与 Host 候选 Compose 逐字节一致。正式发布准备工具不修改 DEV pin。Engine 取最终合并提交。Web 从该提交在隔离 runner 上构建静态目录。两个仓库都不需要生产 SSH 权限。独立 Daemon 与独立 Goldbach 服务沿用各自线上版本。

合并发布 PR 前，按 [BOM 检查](../../.github/workflows/bom-drift.yml) 确认 Client、Web、Verifier 及各基线的固定提交都已进入各自 main 的历史。跨仓合并时保留固定 SHA。

## 官方生产站公网地址

设置组织变量 `PROOFMESH_PRODUCTION_ORIGIN` 为无路径和尾斜线的 HTTPS 地址，须与 Host 的 `PROOFMESH_ORIGIN` 一致。蓝绿部署从 `/etc/proofmesh/server.env` 读取。单实例部署缺少该文件时，从 `/etc/proofmesh/github-login.env` 读取。配置文件须由 root 管理、禁止组和其他用户写入，且各自只能定义一次地址。两个文件同时存在时，地址必须一致。正式发布共用该地址，接收器按回执生成 stable 安装配置。旧回执回滚沿用当前地址，换域名须同步 OAuth、DNS 和 Caddy。

首次联合发布前，等待在途发布结束，由运维备份并更新 `/usr/local/libexec/proofmesh-production-receive`（源码 `deploy/production/receive.py`）及仍在使用的旧 wrapper。用发布 SSH 身份执行只读 `origin-v1 <https-origin>`，确认返回 `production-origin-v1` 后再启动工作流。

## HTTPS 代理（Caddy）独立升级与回退

针对 #1300，生产 Caddy 固定升级到 v2.11.9，并要求版本至少为 v2.11.7。该修复只替换 HTTPS 代理二进制，和 PostgreSQL 迁移、pm-host Engine 版本切换保持独立，因此可以单独演练、验收和回退。脚本 [upgrade-caddy.sh](upgrade-caddy.sh) 会校验官方 v2.11.9 tarball 的 SHA-256 与 SHA-512，候选二进制会先执行 Caddyfile 校验，之后才备份当前二进制并原子替换。

先记录当前基线，再执行只读预检。记录 Caddy 进程启动时间、HTTP/2 panic 计数、HTTP 5xx 计数和请求延迟，时间窗口至少覆盖最近 24 小时。

```bash
sudo deploy/production/upgrade-caddy.sh --check \
  --caddy-bin /usr/bin/caddy \
  --caddyfile /etc/caddy/Caddyfile
```

执行升级时保留默认的 `/opt/proofmesh/production/caddy-backups`，也可以按隔离环境传入 `--backup-dir`。`systemctl reload caddy.service` 只重新加载配置，不会替换已经运行的 Caddy 进程。升级必须原子替换二进制并执行 `systemctl restart caddy.service`，同时保留 `cap_net_bind_service` 和当前文件权限。

```bash
sudo deploy/production/upgrade-caddy.sh --upgrade \
  --caddy-bin /usr/bin/caddy \
  --caddyfile /etc/caddy/Caddyfile \
  --verify-url https://proofmesh.example.com
```

正式环境使用 `proofmesh-proxy.service` 时，服务单元通过 `AmbientCapabilities=CAP_NET_BIND_SERVICE` 提供低端口绑定能力。对应的升级参数如下，脚本不需要再次调用 `setcap`。

```bash
sudo deploy/production/upgrade-caddy.sh --upgrade \
  --caddy-bin /usr/local/bin/proofmesh-caddy \
  --caddyfile /etc/proofmesh-proxy/Caddyfile \
  --restart-cmd "systemctl restart proofmesh-proxy.service" \
  --no-setcap
```

配套回退必须继续使用同一份目标路径、Caddyfile 和 service。每次升级备份会记录 canonical target path，回退前会核对 `--caddy-bin`，路径不一致时不会修改二进制或重启服务。

```bash
sudo deploy/production/upgrade-caddy.sh --rollback \
  --caddy-bin /usr/local/bin/proofmesh-caddy \
  --caddyfile /etc/proofmesh-proxy/Caddyfile \
  --restart-cmd "systemctl restart proofmesh-proxy.service" \
  --no-setcap
```

升级后再次记录进程启动时间、panic 计数、5xx 计数和延迟，并核对 HTTP/1.1、HTTP/2、TLS、首页、`/api/runtime`、`/api/cluster/live?public=1`、只读 `/mcp` initialize 以及首页引用的静态资源。若验收失败，先查看脚本输出的回退命令。需要立即恢复上一份二进制时执行以下命令。

```bash
sudo deploy/production/upgrade-caddy.sh --rollback \
  --caddy-bin /usr/bin/caddy \
  --caddyfile /etc/caddy/Caddyfile \
  --verify-url https://proofmesh.example.com
```

升级完成后保持 24 小时观察窗口。只有在 panic 计数保持为零、5xx 没有异常回升、HTTP/2 与 HTTP/1.1 验收持续通过且延迟处于基线可接受范围内，才关闭 #1300。此过程不包含数据库迁移和 Engine cutover。

## 准备一次发布

> **一键准备工具**：可直接在 Actions 手动触发 [Prepare Release](../../.github/workflows/release-prep.yml)（默认 `dry_run=true` 预演，确认后改 `false` 自动创建 `release/vX.Y.Z -> main` PR），或在本地运行 `python3 scripts/release_prep.py --bump patch --verify-main-ancestry --check-compose-parity --dry-run` 同步下方全部版本、锁文件与 BOM 声明并完成自检。

1. 订好 Engine 版本，核对 `pyproject.toml`、`rust/Cargo.toml`、`Cargo.lock` 和 `rust/crates/pm-domain/src/lib.rs` 的 `HOST_VERSION`（与 `plan.py` 校验一致）。使用新的稳定版本。发布 PR 会拒绝版本分歧、倒退和指向其他提交的标签。
2. 需要更新用户侧 Worker（或 `release.json` 中的 `verifier` / `goldbach_baseline`、镜像构建脚本发生变动）时，必须同步更新 `deploy/verifier/release-tag`、`scripts/check_image_pull.py` 以及 Engine 和 Client 两份 Compose；若输入已变更但未递增固定标签，计划阶段（`image.sh`）与 `scripts/release_prep.py` 都会直接拒绝复用旧镜像。已有镜像仅在输入完全一致时按同一索引摘要在两个架构上测试复用。`publish-release` 完成后，`Production` 会先通过只读作业 `check-participant-alias` 比对回执中的目标摘要与当前公开 `:participant-v3` 摘要：若已一致则直接跳过（no-op），只要存在差异（含新推标签或中途失败后重跑复用已有固定标签的恢复场景）即自动排队进入 `promote-participant-alias`（`release-ghcr` 环境审批）提升唯一稳定别名 `:participant-v3`（旧 `:participant-v1` 别名已退役）。Web 或 Client 没有改动时保留对应提交。
3. 核对预发站的设备登录和草稿回执。发布 PR 在两个原生架构上检查稳定版 Client 安装包、Compose、真实 Lean、Mathlib 和 PostgreSQL。amd64 使用待上线的静态 Host，arm64 使用同一提交的原生 Host。CI 里的 GitHub 会话由夹具创建。
4. 合并后重新检查最终 main 提交。Production 调用核心和 Rust CI，发布任务串行执行。生产接收器先备份数据库，切换 Host，检查运行进程、回环、公网和候选 Client 的只读 MCP 握手。随后用 GitHub App 快进 Client v3-dist，逐个比对五个公开下载，再切换 /client/v3/ 镜像和 Web，并从公网比对实际内容。最后创建同名 Engine tag 和 Latest Release，附带 release.json、Host 归档和 Worker。v2 的 GitHub Release 和 Client 自身版本标签由 Client 仓管理。
5. 执行下方 [Verifier 服务端和在线节点升级](#verifier-服务端和在线节点升级)，在发布记录中分别填写两个结果。公网 Production Health 不覆盖这两项。

## Verifier 服务端和在线节点升级

每次主站 `main` 发布进入发布阶段时，`Production` 会按 **`publish-verifier -> publish-host -> publish-channels -> publish-release`** 顺序自动执行（各阶段可独立重跑且隔离密钥）：
- **`publish-verifier`（强制升级，零 SSH 密钥复制）**：先校验 `release.json`、`workbenches-v1.json`、`pm-verifier-lanes` 与 `ProofMesh-Verifier` `main` 祖先关系，再通过 GitHub Actions `workflow_dispatch` 触发 `ProofMesh-Verifier` 自身的 `deploy-production.yml`（直接复用 `ProofMesh-Verifier` `prod-deploy` 环境里已有 SSH 密钥，**无需向主仓复制任何 SSH 私钥**），等待其强制部署重启完成并通过公网 `/v1/claim=401` 与 `/v1/stats=404` 验收；缺失跨仓触发凭据（`VERIFIER_DISPATCH_TOKEN` 或授予 `RELEASE_APP_ID` 对 `ProofMesh-Verifier` 的 `Actions: write` 权限）时直接失败阻断。
- **`publish-host` / `publish-channels` / `publish-release`**：分别负责 Host 蓝绿切流、`v3-dist` 与 Web 资产切换、零 SSH 的 GitHub Release 发布；`Raw CDN` 或 Release API 抖动时只需重跑对应失败阶段，不重复触碰 Host 与 Verifier。
- **`check-participant-alias` -> `promote-participant-alias`（按公开 `:participant-v3` 摘要差异自动排队）**：`publish-release` 完成后，只读比对回执中的 `digest` 与当前公开 `:participant-v3` 摘要；若已一致直接 no-op，若不同（含新建固定标签或先前发布已推固定标签但后续阶段失败后的重跑恢复）则自动进入 `release-ghcr` 环境审批，复核双架构索引与 `origin/main` 实时标签、上传按尝试次序命名的 `participant-v3-promotion-audit-attempt-<n>`（含 `participant-v3-promotion-audit.json`，重跑不冲突且保留历次审计记录）后把 `:participant-v3` 推进到精确摘要（审批期间若已一致则同样 no-op），驱动全网 Watchtower 节点自动更新。
- **`sync-daemon-pins`（可选异步）**：配置 `DAEMON_SYNC_APP_ID` / `DAEMON_SYNC_APP_PRIVATE_KEY` 后自动向 `proofmesh-daemon` 开 PR 更新 `release-pins.json`（`continue-on-error: true`，不阻塞发布）。

如需独立热修或回退 Verifier，以及提升用户侧 `:participant-v3` 自动更新通道，仍可按下方操作执行并留档（公网 Production Health 不覆盖这两项）。

### 1. 部署独立 Verifier Server

1. 比对 [Verifier 仓库](https://github.com/ProofMesh-org/ProofMesh-Verifier) 的 `main` 与回执中的 `verifier`。如果提交不同，用 `gh api repos/ProofMesh-org/ProofMesh-Verifier/commits/<提交> --jq .commit.tree.sha` 分别取两者的 Git 树。树不同就停止，树相同则记录两份提交和树摘要。只允许部署已核对的源码。
2. 需要更新时，在 [Deploy Production Unified Verifier Server](https://github.com/ProofMesh-org/ProofMesh-Verifier/actions/workflows/deploy-production.yml) 选择 `main` 运行。也可执行下方命令。确认本次运行的 `head_sha` 匹配已核对的提交。

   ```bash
   gh workflow run deploy-production.yml -R ProofMesh-org/ProofMesh-Verifier --ref main
   ```

3. `build` 通过后，先协调暂停 Host、桥接和其他来源向该服务提交新验证，允许在途任务继续续租、完成和回写回执。确认各入口已停派，保持到第 5 步验收完成。草稿验证只存在内存中，SSH 接收器在重启前不会复查队列。若无法维持停派，暂缓审批。
4. 通过受信的内部监控检查 `/v1/stats`，等待 `queued_jobs`、`queued_draft_jobs` 和 `leased_jobs` 归零。核对 Host 无未结验证，备份并校验 `PM_VERIFY_STATE` 目录，保留上一版程序和部署记录。再次确认停派和排空后才批准 `prod-deploy`。从审批到 SSH 切换期间持续观察有无新任务。
5. 确认 `deploy` 作业成功，核对运行程序和 `pm-verifier-server.release` 中的提交，防止误判自动回退。内部 `/healthz` 应健康，公网匿名 `POST /v1/claim` 返回 401、`GET /v1/stats` 返回 404。受信节点、草稿节点恢复就绪后，仅放行受控验收任务。核对验证回执和 Host 入账结果，再恢复各入口的新验证提交。异常时保持停派，暂停通道提升，按[服务端说明](https://github.com/ProofMesh-org/ProofMesh-Verifier/blob/main/deploy/README.md)核对快照兼容性后再回退。

### 2. 单独触发在线节点自动更新

1. 核对正式镜像双架构测试、固定版本的健康情况和上一个稳定版的标签及摘要。确认 Engine `main` 的 [release-tag](../verifier/release-tag) 和 [Compose](../verifier/compose.yml) 与回执一致。进入 [Participant v3](https://github.com/ProofMesh-org/ProofMesh/actions/workflows/participant-v3.yml)，选择 `main`，将 `version_tag` 设为回执中镜像的固定标签。以下命令从当前已核对的发布提交读取标签。

   ```bash
   tag=$(cat deploy/verifier/release-tag)
   gh workflow run participant-v3.yml -R ProofMesh-org/ProofMesh --ref main -f version_tag="$tag"
   ```

2. 确认两个架构的测试、`release-request` 和 `publish` 均通过，再批准 `release-ghcr`。核对 `promote-stable` 实际执行成功。下载 `participant-v3-promotion-audit`，保存其中的 `participant-v3-promotion-audit.json`。审计文件在提升之前生成，必须另行匿名回读 GHCR。确认 `participant-v3` 和固定标签的索引摘要均等于回执的 `digest`，两个索引均含 `linux/amd64` 和 `linux/arm64`。不匹配时停止发布，按[稳定别名回滚流程](../../docs/IMAGE_RELEASE.md)操作。
3. 分开记录通道已更新和实际节点覆盖情况。启用自动升级的节点默认每 3600 秒轮询一次，优雅停止上限 780 秒。固定版或已停止的节点不跟随。对于有管理权限的节点，核对运行容器的镜像 ID 和目标平台的配置摘要。仅凭在线数量或 `worker_version` 无法确认节点版本，不可观测的节点记为未知。

### 发布记录

- [ ] 服务端已核对。填写目标提交、实际部署提交、部署运行链接、队列与健康结果。
- [ ] 自动更新通道已核对。填写运行链接、审计文件、旧标签及摘要、目标标签及回读摘要。
- [ ] 节点观察已记录。填写观察时间、在线和就绪数量、已核实升级数量、未知范围及异常。仅在证据充分时报告全量完成。

## Web 构建与验收

首次使用新格式前，先独立评审并更新固定安装的接收器。Web 作业让 Vite 将模块清单写到 `dist/web-manifest.json`，避免上传时遗漏隐藏目录。`web-sha256.txt` 记录该清单、首页和 `assets/` 下所有文件的构建摘要。打包时把两份清单移到站点目录之外，与 `release.json` 同级，并将摘要清单的 SHA-256 写入回执的 `web_sha256` 字段。

接收新包和切换站点前均校验本地摘要，交叉核对 HTML 入口、样式、静态依赖和懒加载模块。切换后逐项核对首页和构建资源的 HTTP 200、媒体类型及解压后的字节摘要。重定向、替代脚本的 HTML 或过期内容都会使验收失败，沿用现有重试与恢复流程。验收覆盖 Vite 构建产物，保留独立注入的 `/bootstrap.js`。没有 Web 清单和回执字段的历史安装目录仍可按原有首页及安装器检查恢复，新上传的包必须带齐清单。

## 首次启用前

以下配置独立于合并到 dev 的操作。先在隔离环境演练成功、失败和重跑。生产环境使用下文独立的 `/opt/proofmesh/production` 目录布局与 `receive.py`，勿原地套用预发部署脚本。

- 在 Client dev 接入 [Client #38](https://github.com/ProofMesh-org/proofmesh-client/pull/38)，确保 Client main 不再独立写 v3-dist。创建仅安装到 proofmesh-client 的 GitHub App，授予 Contents 写权限。用分支规则约束其分发写入到 v3-dist，保护源分支。Engine 需能向已有 GHCR 包发布。
- Engine 的 production Environment 限制 main。设置变量 RELEASE_APP_ID 和 secrets RELEASE_APP_PRIVATE_KEY、PRODUCTION_HOST、PRODUCTION_USER、PRODUCTION_SSH_KEY、PRODUCTION_SSH_KNOWN_HOSTS，非默认 SSH 端口用 PRODUCTION_PORT；对于强制 Verifier 升级，**无需复制 Verifier SSH 私钥**——只需二选一配置跨仓 Actions 触发凭据：① 在 `production` 环境新增细粒度 PAT `VERIFIER_DISPATCH_TOKEN`（仅需 `ProofMesh-org/ProofMesh-Verifier` 的 `Actions: Read and write` 权限），或 ② 在组织设置中为现有 `RELEASE_APP_ID`（`proofmesh-release`）补充 `ProofMesh-Verifier` 的 `Actions: write` 与 `Contents: read` 权限。可选配置 `DAEMON_SYNC_APP_ID` 与 `DAEMON_SYNC_APP_PRIVATE_KEY` 用于自动同步 `proofmesh-daemon/release-pins.json`。首次切换保留环境审批，验收后在改用合并授权时移除二次审批。main 分支的 `ci.yml` 仍对历史锁定提交运行 `skeleton-lean` 实测，并将 `release-gate` 和 Linux、Windows 的 `verify` 作业列为必需检查。以发布 PR 实际出现的检查名配置。
- 生产接收器使用 Linux、Python 3.11+、PG16 客户端、systemd。将 receive.py 作为 root 所有的固定文件安装到 /usr/local/libexec，使用专用 SSH 公钥的 restrict 与强制命令，sudo 仅允许执行该固定接收器并保留 SSH_ORIGINAL_COMMAND。禁止通用 shell、端口转发及任意命令参数。接收器只支持 status、host 和 assets。接收器文件升级单独评审，禁止让上传包替换它。
- 准备 root 管理的 /opt/proofmesh/production 和 releases 子目录。为当前已验证版本准备初始目录，内含 bin/pm-host、worker、web（含同源 web/client/v3 镜像）、client、host.env 和有 engine 完整提交号、version 的 release.json。host、assets 与 web 符号链接指向对应目录。pm-host.service 的 ExecStart 指向 /opt/proofmesh/production/host/bin/pm-host，并通过可选的 host.env 注入 PROOFMESH_BUILD_COMMIT。Caddy 站点根目录指向 /opt/proofmesh/production/web，/client/v3/ 优先从 web/client/v3 读取并回退至 assets/client，Worker 制品从 host/worker 读取。旧 Python 兼容 Host（proofmesh-compat-v3.service）已退役，根路径 /install.sh 与 /install.ps1 由纯 Rust Host 重定向到 /client/v3/。
- 配置 root 的 libpq service proofmesh-production，与运行中 Host 的数据库及 search_path 保持一致。为无登录权限的 proofmesh-smoke 建立独立目录 /etc/proofmesh-smoke（root:proofmesh-smoke，0750）。专用 Prover 验收凭据存放在该目录的 prover.token（proofmesh-smoke，0400），无需授予它访问 /etc/proofmesh 的权限。接收器仅调用 initialize 和 tools/list，不领取或提交任务。确认备份空间、备份留存和恢复演练。pg_restore --list 只能检查备份目录可读。
- 核对实际 schema_migrations 与提交清单（包括版本 0）。自动发布不执行 DDL。涉及删表或删列时，按[停服与恢复操作单](../../docs/host-rollback.md)另行审批，须在迁移前停写并备份。接收器校验清单后生成的备份可能已经包含新结构。出现待迁移或记录漂移时停止，按[回退演练](../../docs/host-rollback.md)验证目标版本组合并另行批准迁移后重跑。同一轮重构中已经通过的旧迁移演练不能替代本次演练。

## Host 异常退出后的自动恢复

[#890](https://github.com/ProofMesh-org/ProofMesh/issues/890) 从故障发生开始计时。固定等 5 秒再启动进程会耗尽整个恢复预算。[单实例样例](../pm-host.service.example) 和[双槽模板](pm-host@.service) 都用 `Restart=on-failure`。在 systemd 254 及以上版本，[自动重启等待时间](https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html#RestartSteps=)从 500 毫秒增至 1 秒，之后保持 2 秒。每个单元[在 20 秒内最多启动 8 次](https://www.freedesktop.org/software/systemd/man/latest/systemd.unit.html#StartLimitIntervalSec=)，包含首次启动和手动启动。旧版 systemd 可能忽略退避参数而持续按 500 毫秒重试，部署前须先在对应版本上验证。主动停止、发布切换和数据库长时间不可用需要各自的处理流程。

单元由管理员另行安装。先备份原单元及其覆盖配置，保留现场的 `ExecStart`、环境文件和隔离设置。以蓝槽为例，先用 `systemd-analyze verify` 检查待安装文件，安装并执行 `systemctl daemon-reload` 后核对实际生效值。单实例用 `pm-host.service`，绿槽用 `pm-host@green.service`。只更新发布包不会改变重启策略。

```bash
systemctl --version
systemctl show pm-host@blue.service -p Restart -p RestartUSec -p RestartSteps \
  -p RestartMaxDelayUSec -p StartLimitIntervalUSec -p StartLimitBurst -p NRestarts
```

在隔离环境对测试实例注入一次异常退出，记录已鉴权心跳、真实非空领单、预先生成的结果被确认并可读回三者中最晚的时间，再观察 60 秒。另用持续失败的临时单元确认启动限额生效。若触发 `start-limit-hit`，先查日志并修复退出原因，必要时还原原单元并重新加载。确认活动槽和端口归属后再针对故障单元执行 `systemctl reset-failed` 并启动、验收。不要在自动发布中循环清除失败计数。

## 蓝绿双槽零停机切换（`pm-host@blue` / `pm-host@green`）

单实例 `pm-host.service` 每次发布都会执行 `systemctl restart`，在旧进程退出与新进程重新绑定 `127.0.0.1:8788` 之间存在短暂端口空窗，容易触发反代 502 和在线 MCP/HTTP 连接断开。`receive.py` 原生兼容两种模式：

- **默认单槽兼容模式**：未创建 `/opt/proofmesh/production/host-slot` 时，沿用原有 `pm-host.service` 原地重启逻辑，可先单独升级 `receive.py` 再切换主机布局。
- **蓝绿双槽模式**：当 `/opt/proofmesh/production/host-slot`（普通文件，内容为 `blue` 或 `green`）存在时，`receive.py` 自动执行零停机蓝绿切流：
  1. 通过下文的代理重载检查后，将备槽符号链接 `host-<standby>` 指向新版本并重启 `pm-host@<standby>.service`（`blue` 绑定 `127.0.0.1:8788`，`green` 绑定 `127.0.0.1:8789`）；
  2. 仅通过回环验收备槽进程 `/proc/<pid>/exe`、`/api/runtime`（版本、提交、`github_login`）和 `/api/cluster/live?public=1`——此阶段失败完全不影响主槽线上流量；
  3. 备槽就绪后，先执行 `systemctl enable pm-host@<standby>.service`，保留旧槽自启。默认原子写入 `host-upstream.caddy` 并重载选定的代理服务。选择下文的静态配置时，只重命名路由标记。两种方式随后都更新 `host-slot` 与 `host` 软链；
  4. 通过公网完成 `/api/runtime`、`/api/cluster/live?public=1`、安装器重定向、只读 MCP 握手与 GitHub OAuth 验收；若失败则**先确认旧槽健康，再切回旧槽并确认公网流量已恢复**，确认后禁用备槽，最后停止备槽并还原软链。若回切过程本身无法确认（例如旧槽异常或第二次 `caddy reload` 失败），则**保留新槽进程、启用状态与 `host-<standby>` 软链并输出告警**，防止 Caddy 指向已停服务而 502；
  5. 公网验收通过后，执行 `systemctl disable pm-host@<old>.service`，提交 `host-previous`，最后执行 `systemctl stop pm-host@<old>.service`，由旧进程 `with_graceful_shutdown`（`TimeoutStopSec=45`）自然排空剩余在途请求。`host-slot` 与 `host-upstream.caddy` 在每次切换开始前必须指向同一槽位，否则接收器会停止并要求先修复状态。

### 同机双槽交接后台任务

同一台 Linux 主机上，若两槽使用同一个数据库和同一组验证通道，可在公共环境文件中启用以下配置。

```ini
PROOFMESH_RUST_BACKGROUND_TASKS=true
PROOFMESH_RUST_BACKGROUND_LOCK_FILE=/etc/proofmesh/host-background.lock
```

1. 首次启用前先让现用槽在单实例维护窗口升级到支持此设置的版本。两槽的二进制都必须支持此设置，旧版会忽略未知变量。不要用两个不受同一把锁约束的进程试切流。
2. 由管理员在 root 管理的持久本地目录中预建一个空的普通文件，建议 `root:root 0444`。服务账号须能打开该文件，无权替换文件或目录。两槽必须看到同一个设备号和 inode。不要使用 `PrivateTmp` 下的路径、软链接、发布目录、网络文件系统或各自的容器卷。运行中不得替换、轮转、重新创建或删除文件。
3. 若启用 `PROOFMESH_ARCHIVE_DIR`，在分槽环境中使用不同的持久目录，分别规划容量、检索与恢复。归档原有的独占写锁仍生效。数据库迁移按原发布顺序只运行一次。
4. 先核对现用槽日志中的 `background writers acquired local lock`，再启动备用槽。用 `lslocks` 对照 systemd 的 `MainPID` 和锁文件，确认仅现用槽持有写锁，备用槽应记录 `background writers waiting for local lock`。两槽应能分别通过有鉴权的业务探测。
5. 旧槽排空后，最后一个写入任务退出才释放锁。备用槽约每 100 ms 尝试一次。确认新槽取得锁，用一条可追踪的测试交付核对唯一回执、版本和审核状态。若回退，在原持锁槽仍运行时停止备用槽，并确认原槽继续处理任务。若未如期交接，暂停后续发布，先查进程、锁与未完成请求，不要删除锁文件。

此设置覆盖租约回收、整题合并、主通道及各项目通道的后台核对。两槽的请求处理和进程内只读缓存刷新可同时运行。等待期间旧槽仍按自己的通道配置处理队列，新槽的本地唤醒信号不会传给旧槽，可能需等待一次定时扫描。异常退出时在途请求仍需依靠原请求 ID 和持久回执去重。跨主机部署需另行安排单写入方。未设置锁文件时保留原启动行为。

### 为每个槽分配归档目录

仅在启用本地检查点归档时安装[可选的 systemd 配置](pm-host-archive.conf.example)。原模板保留 `ProtectSystem=strict`。普通文件权限允许写入时，服务的挂载命名空间仍可能将持久目录设为只读，启动时会出现 `checkpoint log configuration error: Read-only file system`。

1. 在管理员控制的 `/var/lib/proofmesh/host-archive` 下分别准备 `blue` 和 `green` 两个独立的普通目录。每个目录归运行账号所有，权限 `0700`，父目录由 root 管理并允许服务账号穿越。不要复用、覆盖或递归改属已有归档。迁移时先保留旧目录和可恢复的备份。
2. 将示例作为 `/etc/systemd/system/pm-host@.service.d/20-archive.conf` 安装。systemd 展开 `%i`，按实例分别设置归档目录及其写入例外。检查所有 `EnvironmentFile=`，包括发布目录中的 `host.env`。文件内同名变量会覆盖 `Environment=`，须先消除冲突。自定义路径时同步修改两行，避免给父目录或后台锁文件加写权限。按两份预算和磁盘余量核对容量。
3. 在维护窗口执行 `systemctl daemon-reload`，先检查 `systemctl show pm-host@blue.service -p ProtectSystem -p ReadWritePaths` 及对应的 green 实例。运行中的进程要在各自下次重启后才使用新配置。按单槽升级和切换流程逐个验收。若出现只读、权限或 `writer.lock` 错误，保持原槽服务，检查路径和实际挂载权限。
4. 在专用验收任务保存检查点，确认两槽各自的归档可读、重启后仍可打开，并核对数据库中的检查点。可分别用同版本 `pm-host --archive-capacity DIR BUDGET_BYTES` 读取容量计数，另行核验事件内容。回退时保存两份归档，恢复配套的环境配置及写入例外，逐个重启验证。

### 换槽前检查代理

接收器默认检查 `caddy.service`。使用 `proofmesh-proxy.service` 的主机请由管理员在 `/opt/proofmesh/production/host-proxy-service` 写入该服务全名。文件只接受这两个名称之一，可带一个末尾换行。由 root 持有，建议权限 `0644`，拒绝组或其他用户可写的文件、符号链接与非普通文件。保持生产根目录由 root 管理。发布包、环境变量和 SSH 参数均不能指定服务。

```bash
sudo /usr/local/libexec/proofmesh-production-receive --check-host-proxy
```

此命令仅限本机，不创建锁或启动服务。默认检查 systemd 的 `Id`、`LoadState=loaded`、`ActiveState=active` 与 `CanReload=yes`。采用下文的静态配置时还会检查当前路由与实际响应，此时允许 `CanReload=no`。实际换槽先确认活动槽软链和 `host` 指向同一版本，再在改动软链和启动备槽之前检查代理。切换与回滚共用本次选定的服务。重载检查失败时先核对服务名和 `ExecReload`，禁止用重启代替重载。

**关闭管理 API 的站点**。先核对运行中 Caddy 的二进制、启动参数、配置路径和服务权限。仅在已演练的 Caddy 2.11.9 以 `caddy run --config` 启动、未使用 `--resume` 且没有经管理 API 修改配置时，才考虑采用 [SIGUSR1 重读原文件](https://caddyserver.com/docs/command-line#signals)。下列 drop-in 只适用于尚未设置 `ExecReload`、主进程就是 Caddy 且路径完全匹配的 `proofmesh-proxy.service`。须先在隔离环境核实，接收器不会安装它。

```ini
[Service]
ExecReload=/usr/local/bin/proofmesh-caddy validate --config /etc/proofmesh-proxy/Caddyfile --adapter caddyfile
ExecReload=/bin/kill -USR1 $MAINPID
```

安装后用 `systemctl daemon-reload` 读取单元定义，再执行本机检查。[发出信号属于异步操作](https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html#ExecReload=)。重载后如第一次读取 `/api/runtime` 时版本、提交号或本次回滚标记不匹配，接收器会在 50 毫秒后多查一次，仍保留原有重试次数。这个快速复查只涉及身份读取。必须经代理确认目标提交、业务响应和实际接流端口。回切也要做同样的验证，不能根据命令退出码停旧实例。验收前保留原配置与两端进程。不得在服务不明或版本不支持时试发信号。

### 可选的静态 Caddy 配置

重载时 Caddy 会[关闭空闲连接](https://caddyserver.com/docs/caddyfile/options#grace-period)。在隔离环境中，已连上但请求头尚未发完的 HTTP/1.1 客户端也可能断开。要避免每次发布重载代理，可以在已完成双槽与内部入口迁移的站点单独安装 [host-markers.caddy](host-markers.caddy)。默认配置和旧版接收器都不会自动启用此方式。

1. 暂停发布，确认没有待处理的重载和 `host-rollback-pending`。备份代理配置及原接收器。核对活动槽、`host`、在服版本、开机自启、后台任务的单写保障与监听端口。先单独升级接收器。
2. 在 root 管理的 `/opt/proofmesh/production` 安装静态片段，并按当前 `host-slot` 创建唯一的空文件 `host-route-blue` 或 `host-route-green`。目录和文件均由 root 持有，禁止组和其他用户写入。路由标记须为独立普通文件。让代理账户可遍历目录、读取片段。保持这些文件在站点静态资源根目录之外。
3. 将同目录的 `host-upstream.caddy` 改为单行 `import host-markers.caddy`。公网 Host 路由和本机入口仍导入同一个 `host-upstream.caddy`。保留 Verifier、下载和静态路由的优先级。用实际服务环境验证完整 Caddyfile 并在维护窗口加载一次。没有重载能力的主机须提前安排这次配置生效，切勿直接向未知进程发送信号。
4. 在公网及受管的本机入口检查 `/api/runtime` 的 `X-ProofMesh-Route`、版本及完整提交。此路由头只有公开的槽名，不参与鉴权。禁止缓存探测响应，CDN 应保留查询参数及此响应头。运行上述只读预检及 `--check-host-consumers`，在隔离环境做一次成功切换和一次受控回滚后再恢复发布。

[Caddy 文件匹配器](https://caddyserver.com/docs/caddyfile/matchers#file)按蓝、绿、蓝的顺序检查固定路径。最后一次检查覆盖绿标记恰好在前两次检查之间被移到蓝槽的情形。未匹配时返回 503。接收器拒绝缺失、重复、槽名不一致或权限不安全的标记。不要手动创建第二个标记。切换时只在同一目录重命名现有文件，保留原有连接。公网和已启用的内部入口都必须在同一份探测响应中给出唯一正确的槽名、版本与提交。正常换槽还须通过现有业务验收。

标记移动后新请求可立即选中新槽。已经选槽但尚未连到 Host 的请求仍会尝试原地址。为这些请求保留至少 3 秒，取自 Caddy HTTP 上游的[默认连接超时](https://caddyserver.com/docs/caddyfile/directives/reverse_proxy#the-http-transport)。业务验收计入这段时间，若有剩余等待，结束后会再次检查消费者和实际响应。随后才停止原实例，由 Host 排空已接收的请求。这个窗口不能覆盖任意长的挂起。若站点增加排队中间件、连接数限制或延长超时，须另行测量并复核停槽时机。不要为此自动重放写请求。

回滚先确认原实例健康，再将标记移回原槽，执行同一等待与复查流程。若无法确认，保留两端进程、版本链接和回滚记录，按下节的人工流程核对实际接流端及自启设置。退出此方式时暂停发布，先恢复指向已验收活动槽的单行 `reverse_proxy` 配置并加载、核对全部入口。在确认代理已脱离静态片段后，移除路由标记，检查重载能力再恢复自动换槽。旧接收器必须等到此时才能恢复。

### 异步重载期间回滚

第一次重载可能尚未生效，公网暂时仍返回旧版本。只要尝试了正向重载，接收器就会在回滚前写入 `host-rollback-pending`，并在恢复的上游片段前添加只作用于 `/api/runtime` 的随机响应头 `X-ProofMesh-Rollback`。请求不携带标记。接收器须从同一响应读到唯一且与本次一致的标记、原版本和提交号，再核验登录能力与公开快照，才能停备槽。验收后恢复原片段的字节和权限。当前运行配置可能继续返回该公开标记，直至下一次重载。它不作为凭据使用。

预发应确认代理按顺序处理重载、所有 Host 入口引用同一片段、上游缓存和 CDN 透传此响应头。若确认失败，保留两端和回滚记录，后续自动换槽会被阻止。暂停发布，核对两槽的回环提交、实际接流端口、代理重载日志与公网响应。确认没有待执行的重载后，对齐 `host`、运行槽软链、上游片段、`host-slot`、开机自启和后台任务。再次通过业务探测并确认旧连接排空，方可由管理员清理 `host-rollback-pending` 并恢复发布。不要直接删除记录重试。

### 给本机 Verifier 和 Goldbach 适配器保留固定入口

停掉旧槽前要核对两条链路。Verifier 在执行需要最新身份的操作时会访问 Host 的 `/api/health`。适配器经 Host 读取项目、管理派发保护并回流积分。公网已切换时，直连旧槽的进程仍会访问原端口。

1. 暂停发布，保持原服务接流。确认 8790 空闲，先安装 `host-upstream.caddy` 并指向当前活动槽。管理员将 [host-loopback.caddy](host-loopback.caddy) 安装到同一生产目录。在主 Caddyfile 的站点块外用 `import /opt/proofmesh/production/host-loopback.caddy` 引入。固定入口与公网引用同一上游片段，使用 [bind](https://caddyserver.com/docs/caddyfile/directives/bind) 仅监听 IPv4 回环。校验、重载，确认只有 `127.0.0.1:8790` 在监听，核对 `http://127.0.0.1:8790/api/runtime` 的版本和提交。
2. 维护窗口内逐项迁移。先按独立 Verifier 操作规程排空在途租约，将 `PM_VERIFY_HOST_URL` 改为 `http://127.0.0.1:8790`。保留队列和签名配置，用专用测试 Worker 核验实时鉴权、带任务的领单和持久回执。不要把 Worker 自己使用的 Verifier 地址改成 Host 地址。
3. 适配器切换前停止新派发，核对未决回执、派发保护和唯一写入者。Host 地址参与保护标识，先在原地址完成对账并确认没有在途保护。保留原 SQLite、写入者代次与幂等键。将 `PROOFMESH_BASE_URL` 改为上述固定地址，已启用的 `PROOFMESH_SETTLEMENT_SINK_URL` 同步换源并保留原项目路径。保持原有签名与派发策略，核验名册、项目访问和待推数量。不能通过启动第二个写入者来验证切换。
4. 本机执行只读检查，之后在演练环境分别验收切换和回滚。检查不修改服务或写入配置。

```bash
sudo /usr/local/libexec/proofmesh-production-receive --check-host-consumers
```

接收器对运行中的 `pm-verifier-server.service` 和 `proofmesh-goldbach-adapter.service` 检查主进程启动环境中的上述 Host 地址。只报告服务和字段名，不输出实际地址、令牌或其他环境值。直连任一槽端口、主进程处于切换中或无法确认其配置时，先处理再换槽。仅静态身份的 Verifier 可省略 `PM_VERIFY_HOST_URL`。独立容器、别名、已停服务、外部代理、手工隧道及其他服务须另行盘点。

存在 `host-loopback.caddy` 或检测到固定入口时，接收器会在启动备槽前、切换后停旧槽前、回滚后停候选槽前检查固定入口实际返回的版本和提交。回滚还需在同一响应看到本轮唯一标记。不能确认时保留两槽并按上节恢复。首次手工迁移也要核对该入口。回退到单槽时，先确认所有消费者都能访问存活的 Host 并完成在途对账，再撤销固定入口。不要在已有调用方使用它时移除监听。

切流前，`Type=simple` 可能在备槽进程执行目标二进制文件之前就返回 PID。若可执行文件尚未匹配或回环连接失败，两种情况共用 0.1、0.25、0.5 秒的三次快速复查，随后按原间隔等待冷启动。只有确认目标二进制文件身份后才检查回环服务，身份持续不符时禁止切流。若 systemd 连续两次报告 `MainPID=0`（间隔 1 秒），接收器提前终止本次发布，停备槽并恢复其原链接。运行中的主槽继续接流。检查备槽日志，尤其是归档目录和 `ReadWritePaths` 是否匹配。该策略只用于切流前的备槽，不影响在线主槽自恢复或回滚核验。

### 首次启用蓝绿双槽

1. 暂停并发发布，保留现有 `pm-host.service` 在 8788 接流。安装 [槽位模板](pm-host@.service)，从可信配置源准备公共环境和 `pm-host-blue.env`、`pm-host-green.env`，分别绑定 `127.0.0.1:8788` 与 `127.0.0.1:8789`。核对旧版与候选版共用的 schema、连接池和资源预算。
2. 开启归档时，按上文为两槽分别配置持久目录并验证恢复。重叠期只保留一个后台任务执行方。使用同机后台锁时，两槽均需启用后台任务。若预热实例配置 `PROOFMESH_RUST_BACKGROUND_TASKS=0`，需要后台处理的自动 Runner 等请求可能无法通过预检。没有可靠交接时保持单槽。
3. 完成代理检查。将 [上游片段](host-upstream.caddy) 安装到 `/opt/proofmesh/production/host-upstream.caddy`，初始指向原 8788。在 Caddyfile 的所有 Host 转发处使用 `import {$PROOFMESH_PRODUCTION_ROOT:/opt/proofmesh/production}/host-upstream.caddy`。校验并重载选定服务，确认旧实例仍能处理请求。按上节完成内部入口和调用方迁移，暂不写 `host-slot`。
4. 将 `host-green` 链接到已验证的发行目录，先启动并回环验收 `pm-host@green.service`。确认自启和回退路径后，原子切换片段到 8789，校验、重载并核对固定入口与公网版本、提交、集群、MCP 与登录。若两端提交相同，另用按端口区分的访问计数确认流量确实到达新槽。失败则恢复 8788 片段和原配置，确认旧实例接流后才停绿槽。无法确认时保留两端并停止后续操作。
5. 确认流量、在途请求和后台任务交接后，才能停用旧的单实例。将 `host` 与 `host-green` 对齐到已验收目录，确认仅绿槽自启，最后原子写入内容为 `green` 的 `host-slot`。确认 8788 已空闲，准备下一轮的蓝槽并复核开机与回滚状态，再恢复发布。后续自动切换同样要求后台任务具备单写保障。

### 模型目录写入暂停

首次启用动态目录前安装本版 `receive.py` 和 `pm-host@.service`，执行 `systemctl daemon-reload`，确保两个槽都通过模板启动并得到 `PROOFMESH_HOST_SLOT=%i`。服务用户需要读取生产目录和 `host-slot`。两槽共享同一台 Linux 主机、同一生产目录 inode 和同一 PG 库。单槽不设置该变量。已有目录写入能力但尚未启用该保护的旧进程须先停写并排空，再进行首次升级。

接收器在启动备槽前对生产目录取排他 flock，等待在途目录写入和发布完成，直到公网验证、旧槽退役或回滚结束才解锁。备槽在锁内从 PG 加载最新快照。此时 PUT、DELETE 和文件 reload 返回 503，读取继续，切换完成后请刷新目录和版本再重试。只有 `host-slot` 指向的进程可写。不要绕过接收器手动切槽。异常中断后先核对上游、活动槽和开机单元，重启待接管槽重新加载目录并核对管理概览的 tier_reload.digest 后再恢复流量。

## 切换后保留上一版的懒加载资源

正式站点使用 Caddy 直读静态目录。首次启用及既有站点升级时，将 [web-assets.caddy](web-assets.caddy) 作为独立评审、由管理员维护的配置片段安装到 Caddyfile 同目录。在站点已有的 `route` 内、所有 SPA 的 `try_files` 或首页重写之前加入 `import web-assets.caddy`，保留原有 Host、安装器和 Worker 路由。若原先在站点顶层使用 `try_files`，将它和首页的 `file_server` 一并移入该 `route` 末尾的兜底 `handle`。合并代码或上传发布包不会更新 Caddy 配置。

片段默认使用 `/opt/proofmesh/production`，隔离演练可用 `PROOFMESH_PRODUCTION_ROOT` 指定临时根目录。`/assets/` 先查 `web`，仅对缺失的 Vite 八位哈希脚本、样式、字体和 PNG 查 `web-previous`。两处均缺失时返回禁止缓存的 404。接收器在切换 `web` 前准备好 `web-previous`，无需复制文件或修改版本目录。兼容窗口为上一次 Web 切换到下一次 Web 切换，连续发布时更早的标签页可能需要刷新。

在隔离站点先打开旧首页，确保工作台未预取，再切换发布目录。分别用旧标签页和新窗口首次进入工作台及证明树，核对模块和样式的响应类型及内容摘要。验证未知脚本返回 404、普通前端路由仍加载新首页。Linux 上的 [Caddy 回归](../../rust/README.md#deployment-parity-499)使用临时目录和 Unix 套接字演练两次切换。

## 同源安装器与分发通道

- 正式 Web 构建使用 `VITE_PROOFMESH_INSTALLER_CHANNEL=v3-dist`。`production.yml` 同时产出 GitHub Raw 通道包（`client/`，推往 `proofmesh-client` 的 `v3-dist`）与同源托管包（`web/client/v3/`，内嵌正式站 origin）。发布任务先比对 `v3-dist` 公开下载，随后原子切换 `assets` 与 `web` 链接，并从公网比对 `/`、`/client/v3/*` 以及 `/install.sh`、`/install.ps1` 的 307 重定向。
- 发布前实测 GitHub 网页授权及设备授权。接收器只验证匿名会话、缺少 state 的回调拒绝、GitHub 授权跳转、正式回调地址及 PKCE 参数，不使用真人身份换取凭据。

## 中断与回退

若上次回执中的镜像消失或摘要改变、双架构来源标签不一致，或回执与镜像查询失败，发布会停止。先核对回执和镜像仓库，再重跑。上次推送若只发布了新镜像，尚未生成回执，后续提交可复用来源提交可追溯且镜像输入未变的双架构镜像。计划后才出现的标签只接受本次提交的镜像，禁止覆盖。

集群快照的回环和公网读取各允许等待 30 秒。单次超时后，接收器在正式机上对同一地址再读一次。连续超时、非法 JSON 和其他错误仍会中断验收。静态文件和其他接口保持原有时限。

只读 MCP 握手子进程单次最多等待 30 秒。首次超时后，接收器等待 2 秒并在剩余时间内重试一次。两次握手及退避共用 60 秒预算。再次超时或剩余时间不足时，接收器中止验收，切换中的 Host 按下述流程回退。

若 Host 已在运行目标提交，重跑发布时只读取公开镜像清单，无需重新下载 Lean 和 Mathlib 层。接收器会逐字节对比同名发布目录中的文件，包括记录镜像摘要和 Client 提交的 `release.json`。内容一致才继续，跳过备份和 Host 重启。双槽重试在本机、公网和上游文件均核对通过后检查开机自启，先启用当前槽的自启，再关闭另一槽的自启。遇到异常的 unit 状态或上游配置时停止并交由管理员核对。切换网页前仍需验收 GitHub 登录入口、MCP、集群和公开下载。

- Host 和 assets 各自在验收通过后才更新对应的 previous 链接。Host 验收失败时恢复旧 host 链接并重启，保留原 host-previous。安装包尚未开放。发布开始前要求新 Host 保持旧 Client 可用。
- Client 公开下载失败时保持新 Host 和原站点。切换网页前先让 web-previous 指向原站点，供旧页面继续读取资源。站点切换或比对失败时恢复 assets、web 及各自的 previous 链接，首次切换前没有的链接也会移除。此时部分用户可能已下载新版 Client，禁止自动退回不兼容的 Host。检查 host-previous、assets-previous、web-previous 和 GitHub 分发分支，按实际兼容性向前修复。
- 对同一 main 提交优先重跑失败的任务。已有镜像必须来自该提交，已发布的同一棵安装包文件树复用原分发提交，生产目录拒绝同名不同内容。若 main 已前进，旧任务停止，重新核对待发布的镜像标签及版本。处理进程强制中断时检查运行进程和链接，确认状态后再重试。旧版本目录和带时间戳的备份按运维留存策略管理。

## 40 GB 主机的空间管理

构建、镜像分发和双架构验收都留在 Actions。主机只接收静态 Host、Worker、Web、Client 与清单。每次解包前检查文件系统至少有 4 GiB 余量加 512 MiB 的解包预算，解包过程中再逐文件检查。备份前用当前数据库占用估算本次所需空间，压缩输出每写入 4 MiB 再检查一次余量。4 GiB 是部署停止阈值，其他进程仍可能并发消耗磁盘。

接收器以 0600 权限写入临时备份。只有 pg_dump 成功、文件同步落盘且 pg_restore --list 可读后，才将它移入 backups。预检失败时不切换服务，正常异常退出会回收此次临时目录。机器断电或强制终止后仍需检查临时文件。每次迁移前另做异机备份和恢复演练。

在主机上以管理员身份运行已安装的 `receive.py --retention-report`，查看当前可用字节数、预留量和待复核文件。该命令与部署共用锁，不通过 SSH 强制命令开放。版本目录和备份各保留最新三份，另保护 host、assets 及两者的 previous 链接目标。清单只列本接收器命名格式的候选项，未核对异地副本和回滚需求前不要删除。接收器不自动删除历史版本、备份、Goldbach 项目或 Lean 缓存。

## 生产巡检

[Production Health](../../.github/workflows/production-health.yml) 使用公开站点和正式 Release 的 release.json 核对运行版本、完整提交、集群快照、Client 安装包摘要、首页和静态资源。新版本合入 main 期间，Latest 继续代表当前正式基线。4.4.0 起，缺失的哈希脚本必须返回 404，禁止回退到 HTML。

- 工作流进入默认分支后，每小时第 17 和 47 分钟（UTC）巡检，Production 的 main 推送批次结束后也会触发。Actions 页面可手动选择 Production Health。查看 probe 作业和 Summary 中的失败项。
- PR 只运行离线契约测试。巡检文件合入 dev 后触发一次公网检查。权限仅为 contents 读取，不使用部署密钥、SSH 或数据库连接。工作流不会批准发布、迁移、重启服务或更改站点。
- 发布中间状态可能短时出现运行版本与 Latest 不一致。先核对 Production 批次、Release 和分发阶段，待同一批次结束再复查。公网通过不能证明数据库备份、迁移或进程重启次数符合要求。
- 可在有 gh 登录的工作站运行 `python scripts/check_production_health.py`。使用 `python -B -m unittest discover -s tests -p test_production_health.py` 验证离线契约。
