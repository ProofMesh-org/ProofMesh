# 成员接入

安装向导、设备登录客户端、Agent 注册与远程 stdio 由 [proofmesh-client](https://github.com/ProofMesh-org/proofmesh-client) 维护。成员使用团队对外域名下的加入页与安装入口。Host 管理员应先配置 GitHub 登录、部署 Web 和对应版本的客户端制品。参见 [部署入口](../README.md#运行引擎) 和 [Host 接口契约](INTERFACE_CONTRACT.md)。

## 参与者 Docker Verifier 接入

`ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1` 由 Engine 仓按[参与者镜像发布流程](IMAGE_RELEASE.md#发布参与者的一键安装镜像)发布，`verify-anonymous` 作业通过后才对外使用。镜像内含 Worker、Lean 与预编译 Mathlib，参与者本机只需要 Docker、一份 verifier 设备令牌和团队 Host 的 URL，不需要自己装 Lean。

**Host 版本前提**：`participant-v1` 只接得上支持 `protocol_version` 的 Host，也就是 dev / `pm-host` 线。2.14.0 生产 Host 会在心跳或认领阶段报 `invalid verifier self-check measurement` 或 `Lean L1 requires a heartbeat from a v2.10.0 or newer worker`——镜像能启动、`--version` 也正常，但接不上、领不到活。生产 Host 升级到 dev / `pm-host` 线（或等生产切到支持 `protocol_version` 的版本）之后再放参与者接入。完整对照与发布前冒烟见 [参与者镜像的 Host 兼容性](IMAGE_RELEASE.md#参与者镜像的-host-兼容性)。

### 三步部署

部署方式是 [proofmesh-client](https://github.com/ProofMesh-org/proofmesh-client) 的 `deploy/verifier/compose.yml`：客户端只负责签发令牌，容器由你自己用 compose 管，没有受管状态。该目录随客户端 PR [#27](https://github.com/ProofMesh-org/proofmesh-client/pull/27) 合入后生效，当前尚未在客户端 `main` 上。

```sh
# 1) 生成设备令牌（客户端只做这一步）
proofmesh-client worker enroll \
  --host "$PROOFMESH_URL" --name verifier-1 \
  --role draft_verifier --token-out token.txt

# 2) 准备 .env（令牌只有这一份，权限 0600）
cd deploy/verifier
cp .env.example .env && chmod 600 .env
# 填 PROOFMESH_TOKEN=<token.txt 的内容>、PROOFMESH_URL=https://<团队 Host>

# 3) 起容器
docker compose up -d
docker compose ps        # STATUS 出现 (healthy) 即就绪
```

`PROOFMESH_WORKER_ID` 必须与 `worker enroll --name` 一致，否则 healthcheck 找不到自己的 worker 记录，容器会一直 `unhealthy`。`PROOFMESH_IMAGE_TIER` 用 `basic`；要给 Worker 加 `--admission` 时把 `PROOFMESH_WORKER_FLAGS` 设成 `--admission`（一个变量只放一个参数，多个参数直接改 `compose.yml` 的 `command`）。compose 的 `command` 已包含容器内必需的 `--sandbox-external`，不要删掉——镜像里没有 bwrap，漏了它 Worker 会以 `unsandboxed L1 requires --sandbox-external` 退出。

### 接入前确认

- [ ] Host 的 `PROOFMESH_RUST_ROUTES` 包含 `verifiers`（缺了心跳会被转发给 2.14.0 fallback，症状与版本不兼容相同）。
- **Host 版本**：见上面的「Host 版本前提」。拿不准就问团队 Host 管理员，别直接在 2.14.0 生产 Host 上试。
- **角色与信任**：`worker enroll --role` 有两档——`draft_verifier`（默认，只接本人草稿）与 `trusted_verifier`（先证明运行环境，再领团队任务与证书）。AUTHORITATIVE 档作业还要 Host 管理员分别授予 Worker 信任与调用方权限；准入通过本身不解锁，「接上了但领不到活」不是接入失败。
- **网络**：Host 必须从容器网络可达（反代和防火墙别只放行宿主机 IP），healthcheck 本身就是打 Host 的 `/api/verifiers`。镜像 3 GB 以上，受限网络先读[受限网络下的大镜像限速](IMAGE_RELEASE.md#受限网络下的大镜像限速)。
- **就绪判据**：`docker compose ps` 显示 `(healthy)`。compose 的 healthcheck 是带令牌请求 Host 的 `/api/verifiers`，找自己的 `worker_id` 与 `ONLINE`；纯 Rust 部署要靠 Python fallback 才有这个接口，接不上时 healthcheck 会一直 `unhealthy`，那就改看 `docker compose logs verifier`，或用成员/管理员令牌查 `$PROOFMESH_URL/api/cluster/live` 的 `leaderboards.verifiers[]`。`capability_health.L1_MATHLIB.ok` 为 `true` 表示 Mathlib 自检通过。

## 发布参与者 Docker Verifier（维护者侧）

推一个 `verifier-image-v1-*` tag 只产出**候选**（稳定别名 `participant-v1` 不会动），等 `verify-anonymous` 通过；然后对候选 digest 跑 `--probe-host`（只跑 `--version` 不算验收），并按[合成任务验收](IMAGE_RELEASE.md#host-版本兼容)确认自检和实际领取后，再用 `workflow_dispatch` 显式提升 `participant-v1`。完整命令见[发布参与者的一键安装镜像](IMAGE_RELEASE.md#发布参与者的一键安装镜像)与[发布前冒烟](IMAGE_RELEASE.md#发布前冒烟--version-不算验收)。
