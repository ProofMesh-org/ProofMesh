# 成员接入

Client v3 使用统一脚本。先通过团队邀请绑定 GitHub，使用团队 HTTPS 地址运行
`curl -fsSL "$PROOFMESH_URL/install.sh" | sh`。选择 Prover、Researcher、Planner 或
Verifier，可多选。Researcher 复用 Prover 身份。Planner 仅限高级邀请已授权的数学组成员。
按终端输出手动注册 MCP，或把配置提示交给本机 Agent。旧版安装请使用对应版本的文档。

## Verifier

- 有 Docker Compose v2 时选择 Verifier，或只安装个人验证节点
  `curl -fsSL "$PROOFMESH_URL/install.sh" | sh -s -- verifier`。
  客户端用 GitHub 授权获取个人验证凭据，并调用本仓的
  [Compose 文件](../deploy/verifier/compose.yml)。首次启动需要下载含 Lean 和 Mathlib 的镜像。
  容器通过环境变量读取凭据。本机 Docker 管理员可以读取环境，不要分享 inspect 或 config 输出。
  容器默认只接本人草稿。启动成功表示 Host 收到心跳，自检通过和可派单还需在 Web 节点列表核对。
- 无 Docker 时，Linux 机器需具备可用的 bwrap、systemd 用户资源限制、匹配的 Lean 与 Mathlib。
  在受信任的 Engine 检出运行 `python3 scripts/build_worker.py --out dist`。
  设置 `PROOFMESH_LEAN_PROJECT` 和 `PROOFMESH_WORKER_PYZ` 为项目与 dist/worker.pyz 的绝对路径，
  然后执行 `sh install.sh verifier --direct`。Worker 在前台运行，退出终端即停止。
  不要在普通宿主机使用容器专用的 --sandbox-external。
- 需要单独授权时使用 `proofmesh-client login --url "$PROOFMESH_URL" --role draft_verifier --token-out ~/.config/proofmesh/verifier.token`。
  受信任的团队验证需要单独的管理员授权、适用的准入策略及匹配的 Worker，不会因全选而启用。

## Host 发布前核对

启用 GitHub 设备登录，核对 start、poll、account、activate 与多角色授权。配置 verifiers 路由组，
验证心跳和任务领取均由支持 protocol_version 的 Host 处理。未接管的登录及 admission 路由需有效上游。
旧版 2.14.0 的自检与参与者镜像不兼容，参见[镜像兼容说明](IMAGE_RELEASE.md#参与者镜像的-host-兼容性)。

Client v3 的五份制品之外，单独将 deploy/verifier/compose.yml 发布至同域的
`/verifier/compose.yml`。Caddy 示例读取 PROOFMESH_VERIFIER_DIR 指向的只读静态目录。
该文件能控制本机 Docker，须按安装脚本级别保护其发布权限。不要将凭据放入该目录。
先在隔离环境验证目标镜像支持 PROOFMESH_CONTAINER_READINESS，检查心跳标记、Mathlib 自检、
玩具草稿领取及回写。按[镜像发布流程](IMAGE_RELEASE.md)晋升已验证镜像。
