# 成员接入

安装向导、设备登录客户端、Agent 注册与远程 stdio 由 [proofmesh-client](https://github.com/ProofMesh-org/ProofMesh-client) 维护。成员使用团队对外域名下的加入页与安装入口。Host 管理员应先配置 GitHub 登录、部署 Web 和对应版本的客户端制品。参见 [部署入口](../README.md#运行引擎) 和 [Host 接口契约](INTERFACE_CONTRACT.md)。

### 发布参与者 Docker Verifier

按[参与者镜像发布流程](IMAGE_RELEASE.md#发布参与者的一键安装镜像)发布 `ghcr.io/proofmesh-org/proofmesh-verifier:participant-v1`，并确认 `verify-anonymous` 作业通过。参与者安装向导使用该标签，镜像内含 Worker、Lean 和预编译库。Host 安装端点还需提供支持 Docker 模式的 Client。

`participant-v1` 只能接入 Rust `pm-host` 发布线（3.0.0 起，含 `dev`）；2.14.0 旧 Python Host 会以自检字段或 Worker 版本门槛拒绝它。发布前按[版本兼容与故障定位](IMAGE_RELEASE.md#host-版本兼容)对目标 Host 做冒烟，Host 与 Worker 必须同线升级和回滚。
