# 成员接入

安装向导、设备登录客户端、Agent 注册与远程 stdio 由 [proofmesh-client](https://github.com/ProofMesh-org/ProofMesh-client) 维护。成员使用团队对外域名下的加入页与安装入口。Host 管理员应先配置 GitHub 登录、部署 Web 和对应版本的客户端制品。参见 [部署入口](../README.md#运行引擎) 和 [Host 接口契约](INTERFACE_CONTRACT.md)。

### 发布参与者 Docker Verifier

按[参与者镜像发布流程](IMAGE_RELEASE.md#发布参与者的一键安装镜像)发布 `ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1`，并确认 `verify-anonymous` 作业通过。参与者安装向导使用该标签，镜像内含 Worker、Lean 和预编译库。Host 安装端点还需提供支持 Docker 模式的 Client。
