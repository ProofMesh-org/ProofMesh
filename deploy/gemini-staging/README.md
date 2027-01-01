# ProofMesh MCP OAuth 兼容层 · 预发

独立 Node 24.2+ 单进程。目录内执行 `npm ci --ignore-scripts && npm test`。测试通过本地 HTTP 模拟两个成员、管理员和 gzip Host，无真实凭据或外部写操作。原 Host 与直接 Bearer 客户端保持原样。

## 授权边界

一个实例手工注册一个可信 HTTPS 客户端，多位成员分别授权。授权页在可信 HTTPS 收取用户专用预发 PAT。网关以该凭据向固定上游 https://proofmesh.atan2.cc 请求 GET /api/me/tokens。Host 鉴别完整 PAT，网关只在本人返回列表里按 Host 的提示格式定位唯一记录。冲突、非活动、管理员、混合角色和非 Prover/Planner PAT 均拒绝。提示不是身份证明。每次请求复核成员、记录 ID 和角色，实际工具权限由 Host 再裁剪。网关对用户 PAT 有完全访问能力，只能由可信预发运维托管。

授权码 90 秒，S256 PKCE，访问令牌 15 分钟。默认不续期。用户勾选续期后，机密客户端可以在首次发令牌后 24 小时内携同一个 refresh_token 和客户端凭据续期，刷新响应不另发刷新令牌。公共客户端每次刷新必须保存新返回的 refresh_token，不能并发刷新。重用旧令牌会撤销该次授权及其全部令牌。两种模式都不延长原有的 24 小时上限。每次续期重新验证 PAT。映射及 PAT 只驻留进程内存。机密客户端使用 client_secret_post，公共客户端仅提供 client_id。向 /gemini/revoke 提交有效访问令牌或刷新令牌（token 字段），撤销该次授权及其所有令牌。用户可在 ProofMesh 撤销专用 PAT 使后续请求失效。重启使全部授权失效。撤销不会中断已经送达 Host 的请求。

## 日常只读查询

从 e945908d 升级无需改环境变量、路由或 Host。更新网关、重启并重新授权后，在 Gemini 的 Tool schemas 点击 Sync schema，检查三个新工具均为 Read-only。可以直接要求 Gemini “只用 get_submission_status 查上次提交，再用 list_my_leases 看我的租约”。在 Event Log 核对实际工具名。客户端最终决定是否提示确认。

| 工具 | 参数 | 用途 |
| --- | --- | --- |
| `get_submission_status` | 提交回包的 `operation`、`node_id`、整数 `lease_epoch`、`submission_id` | 读本人默认代理的提交快照。草稿的 operation 为 verify_draft，正式证明为 submit_proof，拆题用 submit_skeleton 或 submit_refinement。不会触发 Verifier 轮询或结算。 |
| `get_lease_status` | 仅 `node_id` | 查节点租约，拒绝返回其他成员的活动租约。 |
| `list_my_leases` | `{}` | 列出当前成员的活动租约。 |

三者都拒绝多余字段，不接受 job_id、action、agent_id 或 member_id。若只有 job_id、曾指定自定义 agent_id，或需要主动轮询结算，使用原有 Prover 工具 get_verification_job 并按提示确认。Host 正常更新认证和在线记录。查询本身不续租、不释放、不更改作业状态。

## Gemini Prover 预发验收

沿用已验证的 ORIGIN、CLIENT_ID、完整 REDIRECT_URI 和 https://proofmesh.atan2.cc/gemini/mcp 。保持 `PUBLIC_CLIENT=1`，设置 `ENABLE_PROVER=1`、`ENABLE_CHECKPOINT=0`，仅重启该网关。实例不限定任务，验收必须明确指定独立测试节点。还原只读时关闭两个写开关并重启，旧令牌随进程失效。

1. 查两份发现文档的 `scopes_supported` 和匿名 MCP 401 的 `WWW-Authenticate`，应包含 `mcp.read mcp.prover`。在 Gemini 重新发起连接，仅核对授权请求的 scope，不记录完整 URL。两个 scope 顺序不限。缺省或仅 `mcp.read` 时不会升级。若 Gemini 仍只发送只读范围，在能配置默认 scope 的 Connected Console 客户端登记两项并重新授权，勿手改授权链接或借只读令牌执行写入。参见 [Google OAuth](https://developers.google.com/connected-apps/mcp/oauth)。
2. 只有请求两项、用户在预发授权页明确勾选 Prover 写入且本人 PAT 唯一角色为 prover 时才允许写入。未勾选仅授予读取。原 `ENABLE_CHECKPOINT=1` 只开放额外的检查点操作，要求单独的 `mcp.checkpoint` 范围和本人同意，与 Prover 开关互斥。
3. 重新授权后在 [Developer Mode](https://developers.google.com/connected-apps/mcp/dev-mode/usage) 的 Tool schemas 点击 Sync schema，检查 Event Log、Raw schema 和安全标记。只读工具为 list_work、inspect_task、search_knowledge 和下列三个查询。旧的 get_verification_job 按 job_id 轮询可能结算，故仅向 Prover 开放。
4. Prover 另开放 claim_node、manage_lease、save_checkpoint、submit_proof、report_failure、decompose_node，仍与 Host 返回的目录取交集。上述工具及 Prover 的 get_verification_job 均声明 `readOnlyHint=false`、`destructiveHint=true` 和 `openWorldHint=true`。依照 [Google 写操作确认约定](https://developers.google.com/connected-apps/mcp/server-optimization)，先在 Gemini 取消一次认领并确认没有写入，再逐次批准。若无确认提示，停止写入验收，恢复只读。OAuth 同意只能授予工具权限，网关无法独立证明 Gemini 显示了逐次确认。
5. 仅用测试 node_id 和真实 model_id、harness 认领。用 manage_lease(action=renew) 续租，保存检查点，提交草稿，按原键回查（草稿的 operation 为 verify_draft），最后用 save_checkpoint(release=true) 不传正文释放。检查点和证明需成对传入 lease_epoch 与 submission_id，每个新操作用独立编号，重试复用原编号。QUEUED 只代表入队，须以实际验证结果判断成败。第二成员应无法接管租约或读取他人的作业。

该配置用于 Developer Mode。正式上架前应按 Google 的工具快照约束固定各权限版本的 schema。

## 客户端模式

每个进程仅支持一种模式，一个固定的 CLIENT_ID 和一个精确的 REDIRECT_URI。切换模式后重启服务，已有授权失效，用户需重新连接。

- 默认机密模式保留客户端密钥和原有 Basic、POST 认证。没有密钥时启动失败。
- Gemini 公共模式显式设置 `PUBLIC_CLIENT=1`。沿用已核准的 ORIGIN、CLIENT_ID 和 REDIRECT_URI，无需挂载或输入客户端密钥。在 Developer Mode 中填写原 /gemini/mcp 地址和登记的 Client ID，Client secret 留空。发现文档的令牌、撤销认证方法均应仅为 `none`。换码、刷新和撤销均要求在表单中提供登记的 client_id。授权码仍强制 S256 和原始回调。授权页仍须每位用户输入自己的预发 PAT。
- 关闭公共模式时恢复客户端密钥挂载并取消 PUBLIC_CLIENT，重启服务。两个模式均保持 ENABLE_CHECKPOINT 关闭。

## Deploy Staging 与独立 Compose

主仓保留适配器和预发配方。Host、Worker 发布包和正式环境不包含网关。Linux 上用 Node 24、Docker Compose v2 和空闲的 127.0.0.1:8787，在本目录运行 `bash build.sh` 验证 OAuth、打包、启动容器并检查发现和匿名 401。指定私有的 `RUNNER_TEMP` 目录可保留 `gemini.tar.gz`。归档只有两个运行脚本和锁定的纯 JS 依赖。

PR 只验证。dev 生成 `gemini-staging-release`，默认关闭网关上传。启用顺序如下。

1. 核对主仓 [#1529](https://github.com/ProofMesh-org/ProofMesh/pull/1529) 及 [#1559](https://github.com/ProofMesh-org/ProofMesh/pull/1559) 的实际安装版本。按 `deploy/staging/README.md` 独立安装接收器、受限密钥和 sudoers。原 Host SSH 命令和密钥不变。
2. 将本目录的 Dockerfile 和 compose.yaml 由管理员安装到 `/opt/proofmesh-staging/gemini/`，更新配方也走人工审核。预拉 Dockerfile 指定的基础镜像。在该目录创建仅 root 可读写的 `.env`，首次仅写 `GEMINI_IMAGE=pm-staging/gemini:unset`。将已核实的 ORIGIN、CLIENT_ID、REDIRECT_URI、PUBLIC_CLIENT、ENABLE_PROVER 和 ENABLE_CHECKPOINT 从现有服务配置移到本机 `gateway.env`，权限 0600。创建独立 `secrets/`，公共模式留空。仅机密模式放入容器 node 用户可读的 client_secret。不要放 PAT 或其他服务配置。
3. 在批准的维护窗口停旧网关，再按接收器说明用对应 dev 制品执行首次 bootstrap。保留现有 HTTPS 路由，确认反向代理仍能访问宿主机回环地址。用下文的发现、401、重新授权和工具检查验收。首次失败时停止新网关、恢复原服务。后续本地健康失败会回退镜像，外网检查失败需人工核查。
4. 验收后在 GitHub staging 环境配置专用 `STAGING_GEMINI_SSH_KEY`，复用 Host 的预发地址、用户、端口和受信主机指纹。最后设置 `STAGING_GEMINI_ENABLED=1`。通过 Host 外部检查后才会发送 `compose-v1 gemini <SHA>` 并复查 HTTPS。关闭开关仅停止后续上传。网关实际重启后成员需重新授权。

## 路由与手动验收

1. 核实独立预发机和上游身份，记录原站 /api/runtime 与健康状态。解包后在隔离目录安装依赖，以专用无特权用户启动 `node gateway.mjs`，仅监听 127.0.0.1:8787。禁用 core dump、调试和请求日志，限制内存、请求速率和出站访问。
2. 服务管理器设置 ORIGIN 为预发 HTTPS 源（如 https://proofmesh.atan2.cc，无尾斜线），CLIENT_ID 为已登记客户端 ID，REDIRECT_URI 为经核实的完整 HTTPS 回调（无通配符、查询或片段）。[Google OAuth 文档](https://developers.google.com/connected-apps/mcp/oauth) 列出回调域名与路径。只登记对应客户端的确切地址。仅机密模式下，由密钥管理器生成独立 32 字节以上随机密钥，以 base64url 形式只读挂载到 /run/secrets/client_secret，权限 0400。只将这份客户端密钥填入客户端配置。服务端无需预置任何 PAT。
3. 检查路径无冲突，仅新增下列 HTTPS 路由，反代到本机服务并保留完整路径。保留 Authorization、Content-Type、Origin 和查询串，剥离 Cookie，关闭缓存与敏感日志，OAuth 表单上限 64 KiB，/gemini/mcp 反代上限 4 MiB。现有 /mcp、其他 well-known 和站点路由不变。若原域存在不可信脚本或覆盖此路径的 Service Worker，使用获批的隔离源。

   - /gemini/ 下的路径
   - /.well-known/oauth-protected-resource/gemini/mcp
   - /.well-known/oauth-authorization-server/gemini

4. 上述两个发现地址以及 /gemini/.well-known/oauth-authorization-server 均应返回 200。匿名 POST /gemini/mcp 应返回 401 与 WWW-Authenticate。按 [Gemini Developer Mode](https://developers.google.com/connected-apps/mcp/dev-mode/usage) 填 ORIGIN 加 /gemini/mcp、客户端 ID，按上述模式处理密钥。在浏览器核对授权页来源，只向该页面提交本人专用预发 PAT。
5. 用两个独立测试成员在 Inspector 核对 initialize、tools/list 返回的 schema 和只读 tools/call，核对 Host 的脱敏身份记录。撤销一方后应仅该方被拒。复查原 /mcp 和站点健康。回滚时撤下新增路径，停止独立服务、断开客户端、销毁客户端密钥并撤销测试 PAT，无数据库变更。
