# 五档受信 Lean 验证服务

在项目所有者、运维和验证环境负责人明确同意后，按项目逐档接入。普通成员不需要重装客户端。专用队列不会接收旧桥接器的心跳，也不会把参与者草稿升级为受信结果。全局 L1 继续保留。五档的通过结果只作为签名证据，交付保持 `unverified` 并等待人工复核。

## 确认发布物和拓扑

1. 核对 [Verifier #27](https://github.com/ProofMesh-org/ProofMesh-Verifier/pull/27)、[Host #1106](https://github.com/ProofMesh-org/ProofMesh/pull/1106) 和 [容量投影 #1102](https://github.com/ProofMesh-org/ProofMesh/pull/1102) 都在所选发布组合中。Host 需启用 PostgreSQL 16、`projects`、`live`、`runtime`、后台任务和正常的 L1。核对现有迁移 0028 的 `pm_delivery_verifications` 表。这里没有新迁移。
2. 从同一轮 Build Host 的 `*-verifier-lanes` 制品或 Engine Release 取得 Linux amd64 包和摘要。先从可信发布记录核对来源与摘要，再解压到受控新目录。核对 `bundle.json` 的 Engine 提交和 `tests/cross_repo/workbenches-v1.json` 的 Verifier 锁定，逐文件校验用 `sha256sum -c SHA256SUMS`。下文命令在已验证的解压目录执行。上传包不会替换服务器上的固定接收器。
3. 每档一个受信队列和一个专用 Worker，安装在同一台隔离的计算节点。队列只监听回环。Host 可经运维管理的专用转发访问相同回环端口，或在各档配置独立的 `host_url`，使用仅允许 Host 的受信 HTTPS 入口。不要公开 `/v1` 或穿过草稿路由。Worker 只需本地地址。Host 无需安装 Lean，也不要把 PM 数据库凭据放到计算节点。
4. 计算节点准备 Linux、systemd、Bash、GNU coreutils、flock 和 useradd。Host 操作另需 curl 和 jq。节点应隔离其他租户，限定网络、CPU、内存与磁盘。每个 Worker 的 cgroup 内存上限为配置值另加 512 MiB，队列上限为 512 MiB。五档可分机部署。先评估重型任务的实际峰值与并发总预算。

示例资源值用于小型合成试跑。在约 8 GiB 内存的 Linux 上，前四档各设 1536 MiB 与 300 秒，证书档设 5888 MiB 与 600 秒。一次重启后的证书试跑从提交到回执约 302 秒，含文件缓存的 cgroup 峰值到达 6400 MiB。实际项目请先预热并用代表性输入测量冷、热两种情况。证书档宜独占此规格的节点，不要按示例把所有 Worker 的上限叠加到同一台机器。

部署角色由运维清单与连接目标明确指定，不能根据机器名推断。不同节点可共用同一份渲染计划，各自只接收对应档位的两份配置。将每个队列的本地端口映射到 Host 端独立的受控入口，逐个验证通道及证书后再运行签名试跑。Host、计算与预发环境可以独立迁移。

## 准备可信基线与密钥

用 `profile.example.json` 制作运维自己的 `plan.json`，删除暂不部署的档位。填写项目、环境前缀、工具绝对路径、每档独立的回环端口、超时、内存、40 位项目提交和 64 位 Lake 清单摘要。示例占位符故意不能直接通过。环境和 Worker ID 按档位生成。每档绑定一个项目，当前同名档位不能在 Host 内重复注册。

| 名称 | systemd 实例 | 交付种类 | 必要条件 |
| --- | --- | --- | --- |
| AXIOMS | axioms | audit | 冻结声明与传递公理检查 |
| L2 | l2 | preflight | 可执行 toolkit、官方 CLI 守卫、Node、Python 和已准入的导入闭包 |
| BUILD_L1 | build-l1 | module_build | 独立基线、`modules` 白名单，环境以 `:build-l1` 结束 |
| BUILD_L2 | build-l2 | module_build | 独立基线、`modules` 白名单，环境以 `:build-l2` 结束 |
| CERTIFICATE | certificate | certificate | 预编译的 Mathlib、定义模块和真实 `.lake/build/bin/checklemma` |

在计算节点将对应版本和缓存部署到 `/srv/pm-lean/<实例>`。预热 Lake，逐项验证 `.proofmesh-revision`、`lake-manifest.json`、`lean-toolchain` 和已安装工具的来源。项目目录需为真实目录，源码、基线文件、工具和依赖由运维持有，服务账户可读且不可修改，工具可执行。构建的输出目录按档专用，不能共享、复用其他身份拥有的构建树或向其中链接外部目录。详情见[执行端部署说明](https://github.com/ProofMesh-org/ProofMesh-Verifier/blob/35a5658651c3c3fe3991e3e410a39fc730867005/docs/TRUSTED_LEAN_LANES.md)。

在可信管理机的私有目录生成环境文件。每个项目独立保管一份密钥。也可由机密管理系统按同一 JSON 格式提供每档三个独立的 32 字节随机值，用小写十六进制表示，依次用于提交、执行和回执。

```sh
umask 077
bin/verifier-deploy init /secure/keys.json
bin/verifier-deploy render /secure/plan.json /secure/keys.json /secure/render-01
```

首次才执行 `init`。重跑 `render` 时复用密钥，使用新的输出目录。原文件拒绝覆盖。只将 `host/` 发给 Host，将该实例的 `queue/<实例>.env` 和 `worker/<实例>.env` 发给对应节点的 root。保密传输，接收目录 0700，文件 0600。不要把整份密钥、其他档的文件或任何凭据放进仓库、Actions、日志、命令行或第三方服务。

## 安装与准入

计算节点先检查目标端口和已有服务。以公理档为例。

```sh
sudo bash install-node.sh axioms /secure/queue/axioms.env /secure/worker/axioms.env
sudo systemctl enable --now pm-queue@axioms pm-lean@axioms
```

重复安装相同文件不会清空状态。更换程序前停派发、排空任务、停止对应 Worker 和队列，备份状态和配置，再安装并启动。安装器拒绝直接覆盖不同的旧配置。改变环境或轮换凭据需单独审查之前的在途请求和密钥保留期。

若 Lake 依赖是 root 持有的只读 Git 工作区，先逐个审核来源、版本和写权限，再在对应的安装命令末尾附加 `--admit-root-packages`。该选项只在这个 Worker 的挂载命名空间中为固定的 `.lake/packages/<包名>` 路径添加 Git 信任项。依赖或系统 Git 策略更新时重新核对并安装。不要配置通配符或修改全机信任策略。L2 需要完整官方 CLI 包，只有入口脚本会缺少导入模块。

Host 上先做小流量验收。以下 `probe` 会对指定队列创建一个新的测试请求，等待受信 Worker 的签名通过回执，核对 11 项绑定、身份和租约。只用获准的测试输入。证明类使用合成定理，构建类会发送给定源码，字节必须与白名单模块完全一致。不要提供令牌或非公开文件。探测不改 PM 数据，超时后先检查队列再重试。

```sh
bin/verifier-deploy probe /secure/host AXIOMS
bin/verifier-deploy probe /secure/host L2
bin/verifier-deploy probe /secure/host BUILD_L1 Example /secure/samples/l1/Example.lean
bin/verifier-deploy probe /secure/host BUILD_L2 Example /secure/samples/l2/Example.lean
bin/verifier-deploy probe /secure/host CERTIFICATE
```

试跑只在本机 Host 配置目录写入对应的 `<实例>.probe.json`，包含请求标识和签名回执，目录必须可写。重试先作废上次记录。切流时会重新验证签名、项目、环境、Worker 和请求 ID 中的时间，只接受最近 24 小时的成功结果。确保管理机与 Host 时钟准确。工具或环境变更后更换环境标识并重新试跑。紧急关闭和回退不依赖这些记录。

## 项目所有者确认

`binding` 只读取项目并输出待审的 JSON。访问私有项目时由本地机密管理器注入仅可读取目标项目的 `PM_DEPLOY_PROJECT_READ_TOKEN`，仅交给受信 PM 地址。公开项目不需要凭据。示例按全新试点编写，已有项目须保留所需的自定义工作与交付种类，调整内容需使用新清单版本。

```sh
bin/verifier-deploy binding http://127.0.0.1:8788 alpha lean4-delivery.example.json > proposed.json
```

所有者审核差异后用规划身份 `PUT /api/v4/projects/alpha/benches/lean4-proof`，请求体为 `proposed.json`，包含刚读取的 `expected_revision`。若 409，重新读取并复核。CI 不发 PUT，也不创建工单。回退清单同样先读取最新 revision。项目启用新清单后，已创建工单仍绑定旧版本。

新工单明确指定新版本。证明类用 `theorem_node`，冻结 `spec.frozen_statement`、导入及允许的依赖，交付为含 `proof_body` 的 JSON 文本。L2 和证书用 `theorem Conjectures.Demo.Test : True` 这样的具名声明。构建类用 `module`，指定 `target_module`、`build_tier` 和 `module_source_sha256`，交付为完全匹配的源码。只提交 `leaf_proof` 不会产生五个新任务。一个交付只派一个自动能力。对现有交付的只读对拍和证据边界见 [Host 手册](https://github.com/ProofMesh-org/ProofMesh/pull/1106)。

## 灰度和回滚

先核对该项目对应能力的存量待派发记录，评估是否允许处理全部积压。完成正反例、真实业务依赖与对拍后，再在 Host 侧执行。示例假设服务名为 `pm-host`、回环端口 8788。

```sh
bin/verifier-deploy check /secure/host AXIOMS http://127.0.0.1:8788
sudo bash activate-host.sh /secure/host AXIOMS
# 首档验收完成后才扩大
sudo bash activate-host.sh /secure/host AXIOMS,L2,BUILD_L1,BUILD_L2,CERTIFICATE
```

`check` 和生成配置的 `select` 只发 GET，验证当前项目、清单、`/v1/stats` 的认证、Worker、环境和档位。激活脚本只在本机显式执行，维护独立的 `94-delivery-lanes.conf` 和 root 专用的 `/etc/proofmesh-lanes/active.env`，不改 L1 和草稿池的配置。私有项目以 root 身份用受控环境提供同一只读令牌。激活需短暂重启 Host。若重启或容量检查失败会恢复之前的配置并重启。检查切换后的业务交付、签名回执和人工复核状态。仅看到在线不能证明作业一定能通过。

- 单档下线时重新传入保留档位的完整列表。紧急暂停所有专用档用 `sudo bash activate-host.sh /secure/host off`。返回上次配置用 `sudo bash activate-host.sh /secure/host rollback`。两者无需访问发生故障的原队列。保留状态、密钥和台账，停用期间对账也会暂停。
- 在发布所用 GitHub Environment（独立 Host 更新为 `prod-deploy`，联合发布为 `production`）设置 `PRODUCTION_VERIFY_LANES` 为期望在线的档位列表。留空保持原检查行为。它只检查部署结果，不能开启派发。下线某档时同步调整预期。未上报或离线将使发布任务失败，满载的在线节点仍合格。联合发布在继续分发 Client 和 Web 前检查。远端发布检查失败时由运维核对现场后决定回退，Actions 不修改队列、项目或本机开关。
