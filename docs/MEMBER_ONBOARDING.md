# 成员接入

Client v3 正式新装使用 `proofmesh-client` 仓库的 `v3-dist` 通道。需要 Python 3.11+。
以下脚本默认连接正式主站 `https://proofmesh.goldbach.tech`；其他团队的 HTTPS Host 请使用下方的[团队 Host 接入](#团队-host-接入)。

```sh
curl -fsSL https://raw.githubusercontent.com/ProofMesh-org/proofmesh-client/v3-dist/install.sh | sh
```

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/ProofMesh-org/proofmesh-client/v3-dist/install.ps1)))
```

开放注册的团队只需 GitHub 授权。选择 Prover、Researcher、Planner 或 Verifier，可多选。
Researcher 复用 Prover 身份。Planner 仅限高级邀请已授权的数学组成员。
按终端输出手动注册 MCP，或把配置提示交给本机 Agent。

> [!WARNING]
> 根路径 `/install.sh`、`/install.ps1` 和 `/client.pyz` 是旧版 v2 入口；按[生产部署约定](../deploy/production/README.md#旧版升级与新装)保留为 `2.15.0`，供旧 profile 继续升级和连接。
> v3 新装请使用上述 `v3-dist`。主站 `/client/v3/` 是独立的 v3 镜像，由生产发布逐文件核验。不要用 v3 安装包覆盖旧 profile 的 `mcp PROFILE` 入口；v3 使用独立目录和 `mcp --url` 配置。

首次安装以 GitHub 用户名作为成员 ID。需要自定义 ID 时可先在个人中心加入。
已绑定成员可以追加身份，保留原成员 ID 和设备。已有旧令牌绑定申请的账号请等待管理员审核。
重装时客户端先在当前站点验证所选身份的本地设备凭据。只有一个成员且凭据均有效时无需重复登录。
多账号、新增身份、凭据已失效或显式指定 `--reauthorize` 时，重新使用 GitHub 授权。
普通链接使用站点的 `/#invite`，无需生成邀请码。新增 Planner 时在个人中心打开高级邀请，
或在终端隐藏输入高级邀请码。回车跳过 Planner 不影响其他已选身份。不要将邀请码交给 Agent。

## 团队 Host 接入

先将 `PROOFMESH_URL` 设为团队提供的 HTTPS 地址。`v3-dist` 安装脚本不会根据这个变量切换 Host，
团队接入应从同一正式通道下载独立的 v3 Client，校验后显式传入 `login --url`。以下为 Linux/macOS 示例：

```sh
mkdir -p proofmesh-client-v3
PROOFMESH_CLIENT_PYZ="$PWD/proofmesh-client-v3/client.pyz"
curl -fsSL https://raw.githubusercontent.com/ProofMesh-org/proofmesh-client/v3-dist/client.pyz -o "$PROOFMESH_CLIENT_PYZ"
curl -fsSL https://raw.githubusercontent.com/ProofMesh-org/proofmesh-client/v3-dist/client.pyz.sha256 -o "$PROOFMESH_CLIENT_PYZ.sha256"
python3 -I -c 'import hashlib,pathlib,sys; p=pathlib.Path(sys.argv[1]); sys.exit(0 if hashlib.sha256(p.read_bytes()).hexdigest() == pathlib.Path(str(p)+".sha256").read_text().strip() else "client.pyz checksum mismatch")' "$PROOFMESH_CLIENT_PYZ" &&
python3 -I "$PROOFMESH_CLIENT_PYZ" login --url "$PROOFMESH_URL" --install
```

保留这个独立目录及安装器输出的 MCP 配置。后文的 `$PROOFMESH_CLIENT_PYZ` 指这里已校验的 v3 文件，
也可设为主站脚本安装的 `~/.local/share/ProofMesh/v3/client.pyz` 的绝对路径。不要指向旧 v2 文件。

## 注册策略

启用 GitHub 登录的 Rust Host 提供 `GET /api/github/join` 查询注册策略。
`POST /api/github/join` 要求有效 GitHub 网页会话或短期设备授权，按成员 ID 和所选角色加入或追加权限。
当 `PROOFMESH_ORIGIN` 指向主站或预发站时默认开放普通注册，其他站点默认需要邀请。
可用 `PROOFMESH_OPEN_REGISTRATION=0` 关闭，或设置为 `1` 主动开放。

开放注册时，首次选择任一普通身份即可同时获得 `prover` 和 `draft_verifier`，无需邀请码。
例如，只选择 Verifier 的新成员也可以用同一个成员账号接入 Prover。安装器只配置这次选中的组件。
已绑定成员再次登录不会自动恢复管理员移除的权限。申请 Planner 仍需高级邀请。
注册需要完成 GitHub 授权。Host 按来源 IP 限制加入请求，并在 `github_audit` 中记录绑定和授权变更。

私有站点关闭普通注册时，请先在个人中心使用对应邀请码加入。
匿名兑换接口仍要求邀请码。高级码只在实际新增 Planner 时扣减次数（私有站点按兑换授权计次）。
公开注册不会授予管理员或可信验证权限。旧 Host 继续使用原邀请流程。

## Verifier

- 有 Docker Compose v2 时选择 Verifier。只安装正式主站验证节点时运行
  `curl -fsSL https://raw.githubusercontent.com/ProofMesh-org/proofmesh-client/v3-dist/install.sh | sh -s -- verifier`；
  Windows PowerShell 使用上述正式 `install.ps1` 命令并在末尾加 `verifier`。
  团队 Host 则使用[已校验的 v3 Client](#团队-host-接入)执行
  `python3 -I "$PROOFMESH_CLIENT_PYZ" login --url "$PROOFMESH_URL" --install verifier`。
  客户端用 GitHub 授权获取个人验证凭据，使用随 client.pyz 打包的
  [Compose 文件](../deploy/verifier/compose.yml)。首次启动需要下载含 Lean 和 Mathlib 的镜像（数 GB）；
  受限网络下 GHCR 层 blob 可能被限速到无法在合理时间完成，拉取前先用 `python scripts/check_image_pull.py`
  测速，慢则配置代理或改用离线 tar 包（见 [IMAGE_RELEASE「受限网络下的大镜像限速」](IMAGE_RELEASE.md#受限网络下的大镜像限速)）。
  容器通过环境变量读取凭据。本机 Docker 管理员可以读取环境，不要分享 inspect 或 config 输出。
  v3 参与者 Compose 已配置 `--no-only-own`，请勿添加 `--admission`。
  Host 确认共享能力并接受 Lean（`L1`）与 Mathlib（`L1_MATHLIB`）两项自检后，容器可按 [v3 参与者验证范围](ROLE_GUIDES.md#v3-参与者验证范围)领取草稿。
  开放派单课题的基础草稿源码可能在其他成员的机器上编译。
- 无 Docker 时，Linux 机器需具备可用的 bwrap、systemd 用户资源限制、匹配的 Lean 与 Mathlib。
  在受信任的 Engine 检出运行 `cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin build-worker -- --out dist`。
  设置 `PROOFMESH_LEAN_PROJECT` 和 `PROOFMESH_WORKER_PYZ` 为项目与 dist/worker.pyz 的绝对路径，
  然后用[已校验的 v3 Client](#团队-host-接入)执行
  `python3 -I "$PROOFMESH_CLIENT_PYZ" login --url "$PROOFMESH_URL" --install verifier --direct`。
  默认仅验证本人草稿。Worker 在前台运行，退出终端即停止。
  基础模式扫描扩展库失败时，本次进程只申报 Lean 和 Mathlib，仍需通过 Host 自检。需要扩展时请修复项目并重启 Worker。
  不要在普通宿主机使用容器专用的 --sandbox-external。
- 需要单独授权时使用 `python3 -I "$PROOFMESH_CLIENT_PYZ" login --url "$PROOFMESH_URL" --role draft_verifier --token-out ~/.config/proofmesh/verifier.token`。
  正式验证需管理员手动授予 `trusted_verifier` 并配置可信 Worker。安装脚本的两种方式都只接草稿。

## DEV 预发测试

本节的 Engine 仓库 `v3-dev-dist` **仅供 DEV 预发验收**，不是正式 `proofmesh-client/v3-dist` 的替代源。
确认 [Participant v3](../.github/workflows/participant-v3.yml) 的 dev-installer 任务成功后，
在安装过程中通过 GitHub 登录[预发站](https://proofmesh.dwknowledge.cloud)。使用 Python 3.11+ 和 Docker Compose v2。
维护者启用 DEV 发布通道并确认公开下载可用后，以下命令仅安装预发个人 Verifier，去掉末尾的身份参数可打开多选菜单。

```sh
curl -fsSL https://raw.githubusercontent.com/ProofMesh-org/ProofMesh/v3-dev-dist/install.sh | sh -s -- verifier
```

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/ProofMesh-org/ProofMesh/v3-dev-dist/install.ps1))) verifier
```

终端显示 DEV 标识。安装目录、Host 凭据、MCP 名称及容器均与正式版隔离。
预发站的身份授权独立于主站。仅用于预发成员的草稿验证测试，不授予可信验证权限。
Docker 模式仍遵循 [v3 参与者验证范围](ROLE_GUIDES.md#v3-参与者验证范围)，双自检及 Host 共享确认通过后可以领取预发站共享草稿；Direct 模式仅验证本人草稿。
不要将 DEV 安装包、凭据或生成的 MCP 配置用于正式主站或其他团队 Host。

## Host 发布前核对

启用 GitHub 设备登录，核对 start、poll、account、activate 与多角色授权。配置 verifiers 路由组，
验证心跳和任务领取均由支持 protocol_version 的 Host 处理。未接管的登录路由需有效上游。
v3 参与者共享草稿无需访问 `/api/verifiers/admission`。另行部署准入 Worker 时，若 Host 未接管该路由，需为其配置上游。
排查 `participant-v1` 与旧版 2.14.0 Host 的自检问题时，参见[旧版镜像兼容说明](IMAGE_RELEASE.md#参与者镜像的-host-兼容性)。

客户端内置 Compose 配置，不依赖单独的静态文件路由。个人镜像由 [v3 流水线](../.github/workflows/participant-v3.yml)
构建并验收。先合入 Engine 的 dev 分支，待已审核的 `release-tag` 变更进入默认分支 main 自动发布，确认新镜像双架构均可匿名读取，再合入 Client 主分支。
Rust Host 必须包含本次草稿回执修复。旧版向普通回执写入空 artifact_sha256，Python 任务处理器会将编译结果误判为环境故障。
Client 发布流水线从公开地址下载并逐一比对制品。主站 Web 上线前核对正式渠道，预发 Web 只依赖 DEV 渠道。
主站成员无需自行构建、配置镜像地址或手填令牌。

```sh
curl -fsSL https://raw.githubusercontent.com/ProofMesh-org/proofmesh-client/v3-dist/install.sh | sh
```
