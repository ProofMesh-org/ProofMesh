# 成员接入

安装向导、设备登录客户端、Agent 注册与远程 stdio 由 [proofmesh-client](https://github.com/ProofMesh-org/ProofMesh-client) 维护。成员使用团队对外域名下的加入页与安装入口。Host 管理员应先配置 GitHub 登录、部署 Web 和对应版本的客户端制品。参见 [部署入口](../README.md#运行引擎) 和 [Host 接口契约](INTERFACE_CONTRACT.md)。

### 发布参与者 Docker Verifier

在 `main` 上运行 GitHub Actions 的 Verifier 镜像发布工作流，选择官方 Goldbach 项目、`main`、`lean`、`goldbach`、`proofmesh-verifier` 并启用发布。basic 镜像包含 Worker、Lean 和预编译库。参与者安装向导使用 `ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1`。包需要允许匿名拉取；部署前从未登录 GHCR 的 Docker 环境拉取该标签并运行 `--version`。Host 安装端点还需提供支持 Docker 模式的 Client。
