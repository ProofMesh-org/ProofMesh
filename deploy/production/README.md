# Engine 正式发布

Host 构建还会按同一 Verifier 锁定产出独立的[五档受信验证服务包](../verifier-lanes/README.md)。Host 归档、草稿发布、正式接收器和项目绑定各自独立。上线后可在对应发布环境设置 `PRODUCTION_VERIFY_LANES`，例如 `AXIOMS,L2`，让独立 Host 更新和联合发布都核对这些档位已上报且在线。该变量默认空，不负责切流。

日常改动先合入各仓 dev。发布 PR 将 Engine dev 合入 main。合并前在 [release.json](release.json) 固定已评审的 Client 和 Web 完整提交。更新 Client 时同步调整 participant-v3.yml 中固定的 Client checkout 提交，CI 会检查两处一致。Engine 取最终合并提交。Client 可以来自 dev，无须等它先进入 main。Web 从该提交在隔离 runner 上构建静态目录。两个仓库都不需要生产 SSH 权限。独立 Daemon 与独立 Goldbach 服务沿用各自线上版本。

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
2. 需要更新用户侧 Worker（或 `release.json` 中的 `verifier` / `goldbach_baseline`、镜像构建脚本发生变动）时，必须同步更新 `deploy/verifier/release-tag`、Engine 和 Client 两份 Compose；若输入已变更但未递增固定标签，计划阶段（`image.sh`）会直接拒绝复用旧镜像。已有镜像仅在输入完全一致时按同一索引摘要在两个架构上测试复用。确认新标签缺失时，两个架构用本次 release Worker 构建并验收，并在 `publish-release` 完成后由 `Production` 自动排队进入 `promote-participant-alias`（`release-ghcr` 环境审批）提升唯一稳定别名 `:participant-v3`（旧 `:participant-v1` 别名已退役）。Web 或 Client 没有改动时保留对应提交。
3. 核对预发站的设备登录和草稿回执。发布 PR 在两个原生架构上检查稳定版 Client 安装包、Compose、真实 Lean、Mathlib 和 PostgreSQL。amd64 使用待上线的静态 Host，arm64 使用同一提交的原生 Host。CI 里的 GitHub 会话由夹具创建。
4. 合并后重新检查最终 main 提交。Production 调用核心和 Rust CI，发布任务串行执行。生产接收器先备份数据库，切换 Host，检查运行进程、回环、公网和候选 Client 的只读 MCP 握手。随后用 GitHub App 快进 Client v3-dist，逐个比对五个公开下载，再切换 /client/v3/ 镜像和 Web，并从公网比对实际内容。最后创建同名 Engine tag 和 Latest Release，附带 release.json、Host 归档和 Worker。v2 的 GitHub Release 和 Client 自身版本标签由 Client 仓管理。
5. 执行下方 [Verifier 服务端和在线节点升级](#verifier-服务端和在线节点升级)，在发布记录中分别填写两个结果。公网 Production Health 不覆盖这两项。

## Verifier 服务端和在线节点升级

每次主站 `main` 发布进入发布阶段时，`Production` 会按 **`publish-verifier -> publish-host -> publish-channels -> publish-release`** 顺序自动执行（各阶段可独立重跑且隔离密钥）：
- **`publish-verifier`（强制升级，零 SSH 密钥复制）**：先校验 `release.json`、`workbenches-v1.json`、`pm-verifier-lanes` 与 `ProofMesh-Verifier` `main` 祖先关系，再通过 GitHub Actions `workflow_dispatch` 触发 `ProofMesh-Verifier` 自身的 `deploy-production.yml`（直接复用 `ProofMesh-Verifier` `prod-deploy` 环境里已有 SSH 密钥，**无需向主仓复制任何 SSH 私钥**），等待其强制部署重启完成并通过公网 `/v1/claim=401` 与 `/v1/stats=404` 验收；缺失跨仓触发凭据（`VERIFIER_DISPATCH_TOKEN` 或授予 `RELEASE_APP_ID` 对 `ProofMesh-Verifier` 的 `Actions: write` 权限）时直接失败阻断。
- **`publish-host` / `publish-channels` / `publish-release`**：分别负责 Host 蓝绿切流、`v3-dist` 与 Web 资产切换、零 SSH 的 GitHub Release 发布；`Raw CDN` 或 Release API 抖动时只需重跑对应失败阶段，不重复触碰 Host 与 Verifier。
- **`promote-participant-alias`（`new_image=true` 时自动排队）**：当本次发布引入了新的 `participant-v3.X.Y` 镜像时，在 `publish-release` 完成后自动进入 `release-ghcr` 环境审批，复核双架构索引与 `origin/main` 实时标签、上传 `participant-v3-promotion-audit.json` 后把 `:participant-v3` 推进到精确摘要，驱动全网 Watchtower 节点自动更新。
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

## 蓝绿双槽零停机切换（`pm-host@blue` / `pm-host@green`）

单实例 `pm-host.service` 每次发布都会执行 `systemctl restart`，在旧进程退出与新进程重新绑定 `127.0.0.1:8788` 之间存在短暂端口空窗，容易触发反代 502 和在线 MCP/HTTP 连接断开。`receive.py` 原生兼容两种模式：

- **默认单槽兼容模式**：未创建 `/opt/proofmesh/production/host-slot` 时，沿用原有 `pm-host.service` 原地重启逻辑，可先单独升级 `receive.py` 再切换主机布局。
- **蓝绿双槽模式**：当 `/opt/proofmesh/production/host-slot`（普通文件，内容为 `blue` 或 `green`）存在时，`receive.py` 自动执行零停机蓝绿切流：
  1. 将备槽符号链接 `host-<standby>` 指向新版本并重启 `pm-host@<standby>.service`（`blue` 绑定 `127.0.0.1:8788`，`green` 绑定 `127.0.0.1:8789`）；
  2. 仅通过回环验收备槽进程 `/proc/<pid>/exe`、`/api/runtime`（版本、提交、`github_login`）和 `/api/cluster/live?public=1`——此阶段失败完全不影响主槽线上流量；
  3. 备槽就绪后，先执行 `systemctl enable pm-host@<standby>.service`，保留旧槽 enabled，再原子写入 `/opt/proofmesh/production/host-upstream.caddy`（`reverse_proxy 127.0.0.1:<port>`）并执行 `systemctl reload caddy.service` 优雅切流，随后原子更新 `host-slot` 与 `host` 软链；
  4. 通过公网完成 `/api/runtime`、`/api/cluster/live?public=1`、安装器重定向、只读 MCP 握手与 GitHub OAuth 验收；若失败则**先确认旧槽健康，再切回旧槽并确认公网流量已恢复**，确认后禁用备槽，最后停止备槽并还原软链。若回切过程本身无法确认（例如旧槽异常或第二次 `caddy reload` 失败），则**保留新槽进程、启用状态与 `host-<standby>` 软链并输出告警**，防止 Caddy 指向已停服务而 502；
  5. 公网验收通过后，执行 `systemctl disable pm-host@<old>.service`，提交 `host-previous`，最后执行 `systemctl stop pm-host@<old>.service`，由旧进程 `with_graceful_shutdown`（`TimeoutStopSec=45`）自然排空剩余在途请求。`host-slot` 与 `host-upstream.caddy` 在每次切换开始前必须指向同一槽位，否则接收器会停止并要求先修复状态。

### 首次启用蓝绿双槽

1. 安装模板单元 [pm-host@.service](pm-host@.service) 到 `/etc/systemd/system/pm-host@.service`，并创建两个槽位环境文件：
   - `/etc/proofmesh/pm-host-blue.env`：`PROOFMESH_RUST_BIND=127.0.0.1:8788`
   - `/etc/proofmesh/pm-host-green.env`：`PROOFMESH_RUST_BIND=127.0.0.1:8789`
   - 注意：若 `/etc/proofmesh/pm-host.env` 开启了 `PROOFMESH_ARCHIVE_DIR`（单写者独占锁 `writer.lock`），须在两个槽位环境文件中分别覆盖为独立目录（如 `/var/lib/proofmesh/archive/blue` 与 `/var/lib/proofmesh/archive/green`），避免切换重叠期锁冲突。
2. 初始化状态文件与软链（假设当前已在线版本由 `host` 指向）：
   - `ln -sfn "$(readlink -f /opt/proofmesh/production/host)" /opt/proofmesh/production/host-blue`
   - `printf 'blue\n' > /opt/proofmesh/production/host-slot`
   - 将 [host-upstream.caddy](host-upstream.caddy) 复制到 `/opt/proofmesh/production/host-upstream.caddy`（权限 `0644`）。
3. 在正式站 Caddyfile 中，将原本转发给 Host 的 `reverse_proxy 127.0.0.1:8788`（`@engine`、`/auth/github/account` 与 `@client`）替换为 `import {$PROOFMESH_PRODUCTION_ROOT:/opt/proofmesh/production}/host-upstream.caddy`，校验后 `systemctl reload caddy.service`。
4. 停止旧的 `pm-host.service`（并 `disable`），执行 `systemctl daemon-reload && systemctl enable --now pm-host@blue.service` 完成首次切换；此后所有 `main` 发布自动在 `blue` 与 `green` 间零停机交替切换，并同步维护开机自启槽位与 `host-slot` 一致。`receive.py --retention-report` 同时保护 `host-blue` 与 `host-green` 所指版本目录。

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

若 Host 已在运行目标提交，重跑发布时只读取公开镜像清单，无需重新下载 Lean 和 Mathlib 层。接收器会逐字节对比同名发布目录中的文件，包括记录镜像摘要和 Client 提交的 `release.json`。内容一致才继续，跳过备份和 Host 重启。切换网页前仍需验收 GitHub 登录入口、MCP、集群和公开下载。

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
