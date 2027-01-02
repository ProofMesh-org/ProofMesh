# 成员接入与 v4 升级

## 第一次登录官网

1. 还没有 GitHub 账号？先到 [GitHub 注册](https://github.com/signup)，按提示完成验证。已有账号可跳过这一步。
2. 用同一个浏览器打开 [ProofMesh 官网](https://proofmesh.goldbach.tech/)，点击「GitHub 登录」。从点击开始计时，请在 10 分钟内核对 GitHub 账号、按提示授权并返回官网。
3. 在个人中心确认成员身份。站点开放注册时，新用户首次登录通常会自动加入团队。若已登录却显示「尚未绑定」，请联系站点管理员，无需再次注册。

**登录超时或失效了怎么办？** 点击「重新登录」，用原来的 GitHub 账号重新授权即可。不要刷新旧页面，也不要把地址栏中的链接或包含该链接的截图发给别人。

## 正式站成员通知

ProofMesh 正式站已升级至 v4（4.x）。使用 2.14.0 的成员请从 https://proofmesh.goldbach.tech/join 升级到 v4 或更新版本。使用旧 GitHub 设备凭据或旧 OAuth 授权的成员，请按安装器提示重新授权。已经能正常连接的成员无需统一重装或换令牌。

Windows / Codex 用户请按安装器输出更新 MCP 启动命令和凭据文件路径，重启后确认能列出工具。直连 HTTP MCP 的客户端需支持 gzip 请求协商及响应解压。遇到 `429 compression required` 请先检查压缩支持和代理。遇到 `401` 请核对站点和凭据来源，必要时重新授权。反馈时只提供客户端版本、状态码和脱敏后的错误说明，请勿发送令牌、授权码或完整配置。

## 谁需要重新授权

客户端版本和凭据类型可以分别检查。升级客户端解决协议兼容问题，凭据能否继续使用取决于站点保存的授权。

| 当前情况 | 建议操作 |
| --- | --- |
| 2.14.0 客户端或仍调用它的 MCP 配置 | 换用新版安装器，并按输出更新启动命令。安装目录名中的 `v3` 是分发路径，实际版本以 `--version` 为准。 |
| 旧 GitHub 设备凭据或旧 OAuth 授权 | 原有授权存储已移除，使用新版安装器登录，或为直连客户端配置当前站点签发的个人令牌。 |
| 仍有效的成员令牌或个人令牌 | 先验证，能正常连接就继续使用。不要仅凭安装时间或一次 401 删除凭据。 |
| 已撤销、过期，或成员资格已移除 | 核对站点和账号。成员资格缺失时先联系管理员，获授权后再登录。 |

迁移 [0022](../proofmesh/schema/sql/migrations/0022-drop-oauth-tables.sql) 和
[0025](../proofmesh/schema/sql/migrations/0025-simplify-identity-tables.sql) 移除了旧 OAuth 和设备记录，保留了 `member_tokens`。
Host [按凭据摘要查询](../rust/crates/pm-service/src/auth/mod.rs)，并[检查撤销、到期与成员状态](../rust/crates/pm-data/src/repo/auth.rs)。
未发送令牌与令牌未通过校验均可能得到 `401 bearer token required`，不能通过这条文案判断具体原因。

## 安装与验证

准备 Python 3.11 或更新版本。以下命令以正式站 Prover 为例。使用其他站点时，请换成该团队的可信 HTTPS 地址，并使用该站点的凭据。去掉末尾的 `prover` 可打开角色菜单。Researcher 复用 Prover 凭据，Planner 需要管理员授予角色。

### Windows 和 Codex

在 PowerShell 中运行安装器。如果已经安装新版，可先跳到下方检查步骤。

```powershell
$site = 'https://proofmesh.goldbach.tech'
$installer = [scriptblock]::Create((Invoke-RestMethod "$site/install.ps1"))
& $installer prover
```

如需更换账号或强制重新授权，在同一窗口使用 `& $installer -Reauthorize prover`。
新版安装器通过 GitHub 设备授权申请当前账号获准的角色，符合条件的本地凭据可复用。账号或角色不符时先核对[个人中心](https://proofmesh.goldbach.tech/account)。不要向聊天窗口提供邀请码或凭据。

检查本机版本。对于 Prover 或 Planner，按 MCP 配置中 `--token-file` 的实际路径检查站点和身份。没有 `py` 启动器时可将 `py -3` 换成安装器使用的 Python 3.11+ 解释器。

```powershell
$client = Join-Path $env:LOCALAPPDATA 'ProofMesh\v3\client.pyz'
py -3 -I $client --version
$credentialFile = Read-Host '输入本机凭据文件的绝对路径，勿输入令牌内容'
py -3 -I $client doctor --url https://proofmesh.goldbach.tech --token-file $credentialFile
```

使用环境变量的成员可将最后两个参数换成 `--token-env PROOFMESH_TOKEN`，或使用自己配置的变量名。`doctor` 的 `--url` 接受站点根地址，检查 `/api/health` 和 `/api/runtime`。只访问公开的 `/api/runtime` 无法验证身份。

将 Codex 中对应 MCP 服务的命令和参数一起更新为安装器打印的内容，确认使用新版 `client.pyz` 和相应角色的凭据文件。重启使用该配置的客户端，检查 `initialize` 和 `tools/list`。如果 `doctor` 成功而 MCP 仍失败，检查是否还在运行旧进程、旧路径、另一站点或另一套代理配置。

### macOS、Linux 和 WSL

```sh
curl -fsSL https://proofmesh.goldbach.tech/install.sh | sh -s -- prover
python3 -I "$HOME/.local/share/ProofMesh/v3/client.pyz" --version
```

需要重新授权时将第一行末尾改为 `sh -s -- prover --reauthorize`。按安装器输出注册 stdio 服务。Windows 和 WSL 的路径与进程环境各自独立，请在实际运行 MCP 的环境中检查。

### 直连 HTTP MCP 与错误排查

- 正式站的 `POST /mcp` 要求客户端声明可接受的响应压缩格式，例如 `Accept-Encoding: gzip`，并能按 `Content-Encoding` 解压。v4（4.x）的 stdio 代理已支持 gzip。若原生客户端无法解压，可使用安装器提供的 stdio 配置。
- 发送请求时仍用 `Content-Type: application/json`。可以直接发送 UTF-8 JSON，也可以将正文压缩一次并加上 `Content-Encoding: gzip`。请求是否压缩与响应协商相互独立。
- Host 的 JSON 正文上限为 32 MiB，按原文或解压后的大小计算。发送压缩请求时，gzip 压缩体上限为 16 MiB。`POST /mcp` 支持拼接多个 gzip 成员，传输大小和解压后的大小分别按所有成员合计。`POST /api/verification-jobs` 使用 gzip 时只接受单个成员。
- 反向代理可能先拒绝请求。[Caddy 示例](../deploy/Caddyfile.example)对 `/mcp` 的传输正文另限 4 MiB，实际以部署配置为准。压缩无法放宽[源码或工具参数上限](INTERFACE_CONTRACT.md#lean-提交上限)。
- 收到 `400` 时检查 gzip 是否完整及解压后能否解析为 JSON。收到 `413` 时缩小请求。收到 `415` 时检查媒体类型和编码，避免重复设置或叠加 `Content-Encoding`。Host 将受限查询的响应按压缩前的字节数计入流量预算。
- 明确收到 `429 compression required` 时，单纯等待 `Retry-After` 无法修复协商。核对本机版本和代理是否保留该请求头。普通查询限流才按返回的退避时间重新查询。不要自动重放认领、提交或续租。
- 收到 `401` 时，确认客户端从正确站点对应的私有文件或环境变量读取凭据，且代理转发了 `Authorization`。直连使用 Bearer 认证。不要把令牌放入 URL、命令行明文或排障记录。
- 只有连接中断、没有收到 HTTP 响应时，无法由此推断凭据状态。记录时间、版本、连接方式和脱敏错误，检查代理及网络。

## Verifier

- 有 Docker Compose v2 时选择 Verifier，或只安装验证节点
  `curl -fsSL https://proofmesh.goldbach.tech/install.sh | sh -s -- verifier`。
  客户端用 GitHub 授权获取个人验证凭据，使用随 client.pyz 打包的
  Compose 配置。首次启动需要下载含 Lean 和 Mathlib 的镜像（数 GB）；
  受限网络下 GHCR 层 blob 可能被限速到无法在合理时间完成，拉取前先用 `python scripts/check_image_pull.py`
  测速，慢则配置代理或改用离线 tar 包（见 [IMAGE_RELEASE「受限网络下的大镜像限速」](IMAGE_RELEASE.md#受限网络下的大镜像限速)）。
  容器通过环境变量读取凭据。本机 Docker 管理员可以读取环境，不要分享 inspect 或 config 输出。
  独立草稿服务确认节点通过自检后，容器可接本人和其他成员的共享草稿。
  开放派单课题的基础草稿源码可能在其他成员的机器上编译。
- 无 Docker 时，Linux 机器需具备可用的 bwrap、systemd 用户资源限制、匹配的 Lean 与 Mathlib。
  在 [ProofMesh-Verifier](https://github.com/ProofMesh-org/ProofMesh-Verifier) 检出本仓 `tests/cross_repo/workbenches-v1.json` 锁定的 `verifier.commit`，
  运行 `cargo build --release --locked -p pm-worker --bin pm-worker`，再按 [Compose 文件](../deploy/verifier/compose.yml)
  中的 `PM_VERIFY_URL`、`PM_VERIFY_WORKER_TOKEN`、`PM_VERIFY_WORKER_ID`、`PM_VERIFY_PLANS` 运行 `pm-worker --service`，连接独立验证服务。
  原 Python Worker zipapp 的直装路径已随 #1014 退役。
  不要在普通宿主机使用容器专用的 --sandbox-external。
- 个人节点只接草稿。可信验证节点需要管理员另行配置，不会通过重装自动升级权限；可信队列与多档派发部署见[独立 Verifier 派发与可信队列部署](VERIFIER_DELIVERY.md)。

## DEV 预发测试

确认 [Participant v3](../.github/workflows/participant-v3.yml) 的 dev-installer 任务成功后，
在安装过程中通过 GitHub 登录[预发站](https://proofmesh.atan2.cc)。使用 Python 3.11+ 和 Docker Compose v2。
维护者启用 DEV 发布通道并确认公开下载可用后，以下命令仅安装预发个人 Verifier，去掉末尾的身份参数可打开多选菜单。

```sh
curl -fsSL https://raw.githubusercontent.com/ProofMesh-org/ProofMesh/v3-dev-dist/install.sh | sh -s -- verifier
```

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/ProofMesh-org/ProofMesh/v3-dev-dist/install.ps1))) verifier
```

终端显示 DEV 标识。安装目录、Host 凭据、MCP 名称及容器均与正式版隔离。
预发站的身份授权独立于主站。仅测试个人草稿，不提升到可信验证。

## Host 发布前核对

- 启用 GitHub 设备登录，核对 `/auth/github/device/start`、`/auth/github/device/poll` 和按角色发放的个人令牌。检查有权、未获授权与部分获准三种情况。v4 使用轮询结果中的 `issued`，无需调用旧版加入、邀请码兑换或设备激活接口。
- 验证正式站安装跳转、实际下载的 `client.pyz` 版本与摘要，以及带 gzip 的 MCP 初始化和工具发现。确认旧客户端的压缩错误与真实限流可区分。使用测试账号，记录状态码时省略所有授权信息。
- 验证个人节点使用独立草稿服务，镜像自检及任务领取正常。确认正式站与预发站的制品和凭据隔离。主站成员无需自行构建镜像或手填令牌。
