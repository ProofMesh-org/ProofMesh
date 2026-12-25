# Engine 正式发布

Host 构建还会按同一 Verifier 锁定产出独立的[五档受信验证服务包](../verifier-lanes/README.md)。Host 归档、草稿发布、正式接收器和项目绑定各自独立。上线后可在对应发布环境设置 `PRODUCTION_VERIFY_LANES`，例如 `AXIOMS,L2`，让独立 Host 更新和联合发布都核对这些档位已上报且在线。该变量默认空，不负责切流。

日常改动先合入各仓 dev。发布 PR 将 Engine dev 合入 main。合并前在 [release.json](release.json) 固定已评审的 Client 和 Web 完整提交。更新 Client 时同步调整 participant-v3.yml 中固定的 Client checkout 提交，CI 会检查两处一致。Engine 取最终合并提交。Client 可以来自 dev，无须等它先进入 main。Web 从该提交在隔离 runner 上构建静态目录。两个仓库都不需要生产 SSH 权限。独立 Daemon 与独立 Goldbach 服务沿用各自线上版本。

## 准备一次发布

1. 订好 Engine 版本，核对 `pyproject.toml`、`rust/Cargo.toml`、`Cargo.lock` 和 `rust/crates/pm-domain/src/lib.rs` 的 `HOST_VERSION`（与 `plan.py` 校验一致）。使用新的稳定版本。发布 PR 会拒绝版本分歧、倒退和指向其他提交的标签。
2. 需要更新用户侧 Worker 时，同步更新 deploy/verifier/release-tag、Engine 和 Client 两份 Compose。未换标签时两个架构都拉取既有镜像测试。换标签时用同一份 release Worker 构建候选，正式版不移动 participant-v1。Web 或 Client 没有改动时保留对应提交。
3. 核对预发站的设备登录和草稿回执。发布 PR 在两个原生架构上检查稳定版 Client 安装包、Compose、真实 Lean、Mathlib 和 PostgreSQL。amd64 使用待上线的静态 Host，arm64 使用同一提交的原生 Host。CI 里的 GitHub 会话由夹具创建。
4. 合并后重新检查最终 main 提交。Production 调用核心和 Rust CI，发布任务串行执行。生产接收器先备份数据库，切换 Host，检查运行进程、回环、公网和候选 Client 的只读 MCP 握手。随后用 GitHub App 快进 Client v3-dist，逐个比对五个公开下载，再切换 /client/v3/ 镜像和 Web，并从公网比对实际内容。最后创建同名 Engine tag 和 Latest Release，附带 release.json、Host 归档和 Worker。v2 的 GitHub Release 和 Client 自身版本标签由 Client 仓管理。

`#1194` 起，Host 启动配置与 `--check-migrations` 会拒绝已退役的 `PROOFMESH_RUST_ROUTES`、`PROOFMESH_RUST_TAKEOVER`、`PROOFMESH_DB_SCHEMA`（含空串或与新键同设）以及非法的 `PROOFMESH_CAPABILITIES`。**上线前必须人工核对并清理所有实际 env 源**（以生产 unit 实际加载的 `EnvironmentFile`、drop-in、启动脚本及 `/etc/proofmesh/v3-db.env` 等为准），把路由配置迁入 `PROOFMESH_CAPABILITIES`（旧空 `PROOFMESH_RUST_TAKEOVER` 对应 `PROOFMESH_CAPABILITIES=none`）、schema 配置迁入 `PROOFMESH_RUST_PG_SCHEMA` 并删除旧键：

- 正式 `production.yml` → `publish.sh` → `deploy/production/receive.py` 发布流只做 SQL 账本核对与备份，**不运行候选 Host 配置预检**。若实际 Host env 残留旧键，会在重启及健康检查阶段被候选 Host 拒绝，并进入 `receive.py` 既有回滚（回切链接并重启旧版）。
- `proofmesh-prod-host-deploy.sh` 的 host-only 路径只 source `/etc/proofmesh/v3-db.env`（以及继承的调用进程环境）运行 `--check-migrations`；该预检只保证其显式加载/继承的环境范围，不能覆盖 systemd unit 的 Host env 或 drop-in 中未出现在该范围里的旧键。

## 首次启用前

以下配置独立于合并到 dev 的操作。先在隔离环境演练成功、失败和重跑。生产环境使用下文独立的 `/opt/proofmesh/production` 目录布局与 `receive.py`，勿原地套用预发部署脚本。

- 在 Client dev 接入 [Client #38](https://github.com/ProofMesh-org/proofmesh-client/pull/38)，确保 Client main 不再独立写 v3-dist。创建仅安装到 proofmesh-client 的 GitHub App，授予 Contents 写权限。用分支规则约束其分发写入到 v3-dist，保护源分支。Engine 需能向已有 GHCR 包发布。
- Engine 的 production Environment 限制 main。设置变量 RELEASE_APP_ID 和 secrets RELEASE_APP_PRIVATE_KEY、PRODUCTION_HOST、PRODUCTION_USER、PRODUCTION_SSH_KEY、PRODUCTION_SSH_KNOWN_HOSTS，非默认 SSH 端口用 PRODUCTION_PORT。首次切换保留环境审批，验收后在改用合并授权时移除二次审批。main 分支的 `ci.yml` 仍对历史锁定提交运行 `skeleton-lean` 实测，并将 `release-gate` 和 Linux、Windows 的 `verify` 作业列为必需检查。以发布 PR 实际出现的检查名配置。
- 生产接收器使用 Linux、Python 3.11+、PG16 客户端、systemd。将 receive.py 作为 root 所有的固定文件安装到 /usr/local/libexec，使用专用 SSH 公钥的 restrict 与强制命令，sudo 仅允许执行该固定接收器并保留 SSH_ORIGINAL_COMMAND。禁止通用 shell、端口转发及任意命令参数。接收器只支持 status、host 和 assets。接收器文件升级单独评审，禁止让上传包替换它。
- 准备 root 管理的 /opt/proofmesh/production 和 releases 子目录。为当前已验证版本准备初始目录，内含 bin/pm-host、worker、web（含同源 web/client/v3 镜像）、client、host.env 和有 engine 完整提交号、version 的 release.json。host、assets 与 web 符号链接指向对应目录。pm-host.service 的 ExecStart 指向 /opt/proofmesh/production/host/bin/pm-host，并通过可选的 host.env 注入 PROOFMESH_BUILD_COMMIT。Caddy 站点根目录指向 /opt/proofmesh/production/web，/client/v3/ 优先从 web/client/v3 读取并回退至 assets/client，Worker 制品从 host/worker 读取。旧 Python 兼容 Host（proofmesh-compat-v3.service）已退役，根路径 /install.sh 与 /install.ps1 由纯 Rust Host 重定向到 /client/v3/。
- 配置 root 的 libpq service proofmesh-production，与运行中 Host 的数据库及 search_path 保持一致。为无登录权限的 proofmesh-smoke 建立独立目录 /etc/proofmesh-smoke（root:proofmesh-smoke，0750）。专用 Prover 验收凭据存放在该目录的 prover.token（proofmesh-smoke，0400），无需授予它访问 /etc/proofmesh 的权限。接收器仅调用 initialize 和 tools/list，不领取或提交任务。确认备份空间、备份留存和恢复演练。pg_restore --list 只能检查备份目录可读。
- 核对实际 schema_migrations 与提交清单（包括版本 0）。自动发布不执行 DDL。涉及删表或删列时，按[停服与恢复操作单](../../docs/host-rollback.md)另行审批，须在迁移前停写并备份。接收器校验清单后生成的备份可能已经包含新结构。出现待迁移或记录漂移时停止，按[回退演练](../../docs/host-rollback.md)验证目标版本组合并另行批准迁移后重跑。同一轮重构中已经通过的旧迁移演练不能替代本次演练。

## 同源安装器与分发通道

- 正式 Web 构建使用 `VITE_PROOFMESH_INSTALLER_CHANNEL=v3-dist`。`production.yml` 同时产出 GitHub Raw 通道包（`client/`，推往 `proofmesh-client` 的 `v3-dist`）与同源托管包（`web/client/v3/`，内嵌正式站 origin）。发布任务先比对 `v3-dist` 公开下载，随后原子切换 `assets` 与 `web` 链接，并从公网比对 `/`、`/client/v3/*` 以及 `/install.sh`、`/install.ps1` 的 307 重定向。
- 发布前实测 GitHub 网页授权及设备授权。接收器只验证匿名会话、缺少 state 的回调拒绝、GitHub 授权跳转、正式回调地址及 PKCE 参数，不使用真人身份换取凭据。

## 中断与回退

集群快照的回环和公网读取各允许等待 30 秒。单次超时后，接收器在正式机上对同一地址再读一次。连续超时、非法 JSON 和其他错误仍会中断验收。静态文件和其他接口保持原有时限。

若 Host 已在运行目标提交，重跑发布时只读取公开镜像清单，无需重新下载 Lean 和 Mathlib 层。接收器会逐字节对比同名发布目录中的文件，包括记录镜像摘要和 Client 提交的 `release.json`。内容一致才继续，跳过备份和 Host 重启。切换网页前仍需验收 GitHub 登录入口、MCP、集群和公开下载。

- Host 验收失败时恢复旧 host 链接并重启。安装包尚未开放。发布开始前要求新 Host 保持旧 Client 可用。
- Client 公开下载失败时保持新 Host 和原站点。站点比对失败时恢复 assets 链接。此时部分用户可能已下载新版 Client，禁止自动退回不兼容的 Host。检查 host-previous、assets-previous 和 GitHub 分发分支，按实际兼容性向前修复。
- 对同一 main 提交优先重跑失败的任务。已有镜像必须来自该提交，已发布的同一棵安装包文件树复用原分发提交，生产目录拒绝同名不同内容。若 main 已前进，旧任务停止，重新核对待发布的镜像标签及版本。处理进程强制中断时检查运行进程和链接，确认状态后再重试。旧版本目录和带时间戳的备份按运维留存策略管理。

## 40 GB 主机的空间管理

构建、镜像分发和双架构验收都留在 Actions。主机只接收静态 Host、Worker、Web、Client 与清单。每次解包前检查文件系统至少有 4 GiB 余量加 512 MiB 的解包预算，解包过程中再逐文件检查。备份前用当前数据库占用估算本次所需空间，压缩输出每写入 4 MiB 再检查一次余量。4 GiB 是部署停止阈值，其他进程仍可能并发消耗磁盘。

接收器以 0600 权限写入临时备份。只有 pg_dump 成功、文件同步落盘且 pg_restore --list 可读后，才将它移入 backups。预检失败时不切换服务，正常异常退出会回收此次临时目录。机器断电或强制终止后仍需检查临时文件。每次迁移前另做异机备份和恢复演练。

在主机上以管理员身份运行已安装的 `receive.py --retention-report`，查看当前可用字节数、预留量和待复核文件。该命令与部署共用锁，不通过 SSH 强制命令开放。版本目录和备份各保留最新三份，另保护 host、assets 及两者的 previous 链接目标。清单只列本接收器命名格式的候选项，未核对异地副本和回滚需求前不要删除。接收器不自动删除历史版本、备份、Goldbach 项目或 Lean 缓存。
