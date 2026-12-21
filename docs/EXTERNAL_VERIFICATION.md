# 将 Host 叶节点证明交给独立验证服务

启用范围为 Lean 叶节点的 HTTP 和 MCP 草稿、正式证明。两种提交都交给受信的
`lean4:l1` Worker。草稿结果只供提交者检查，不能结算节点。志愿者使用的
`pm-draft-server` 不参与这条链路。固定模块构建或 overlay 的导入在此路径上会被拒绝。
此开关不处理 glue、证书、模块构建或 v4 项目交付。

## 预发配置

1. 参考 [ProofMesh-Verifier 切换指南](https://github.com/ProofMesh-org/ProofMesh-Verifier/blob/bcab89979fdb84ccaef482b1d74da75c72a71f4c/docs/CUTOVER_AND_SWITCHOVER.md)
   启动独立 `pm-verifier-server` 与受信的 `pm-worker --service`。使用同一
   `PM_VERIFY_WORKER_ID`、`PM_VERIFY_ENVIRONMENT` 和能力 `lean4:l1`，给该环境单独的
   `PM_VERIFY_STATE` 持久卷。通过内网 HTTPS 或回环 HTTP 访问，勿将队列管理端点开放给成员。
2. 为 Host 和 Worker 共享一个专用的 `PM_VERIFY_PLANS` 目录。Host 是目录所有者，
   Worker 专用组只有读取权限。推荐权限 `2750`，计划文件为 `0640`。同一 UID 的本地测试可用
   `0700`，文件为 `0600`。使用仓库的 systemd 模板时在服务的 `[Service]` 段启用
   `ReadWritePaths=/var/lib/pm-verifier/plans`，路径需匹配实际配置。Worker 在独立的受限环境中
   运行 Lean，不能读取 Host 凭据或数据库。
3. 在 Host 上以只读配置提供 `PM_VERIFY_LEAN_TEMPLATE` 指向的 JSON。必填字段为
   `lean`、`directory`（Worker 内的绝对路径）、`toolchain`、`revision` 和
   `manifest_sha256`，基线取自受信工作区的 lean-toolchain、项目版本和 lake-manifest.json。
   可选 `lake` 绝对路径和 `timeout_secs`（1 到 600）。源码、签名、导入和请求由 Host 生成。
4. 按 [pm-host.env.example](../deploy/pm-host.env.example) 配置 Host，启用 PostgreSQL、
   `mcp` 路由组和后台任务。三项凭据均需互异且至少 32 个可见 ASCII 字符。通过受保护的
   EnvironmentFile 让 Host 和队列服务共享 `PM_VERIFY_SUBMIT_TOKEN`、`PM_VERIFY_RECEIPT_KEY`。
   只有 Worker 和队列服务共享 `PM_VERIFY_WORKER_TOKEN`。最后设置
   `PROOFMESH_EXTERNAL_VERIFIER=1` 并重启 Host。

## 验收与回退

使用专用预发任务领取节点，提交 `submit_proof(mode="draft")`，用 `get_verification_job`
查到成功并确认节点仍为 `LEASED`。再分别提交错误和正确的正式证明，只有后者可将节点变为
`VERIFIED`。记录 job_id 以便从服务的 `PM_VERIFY_STATE/queue.json` 和
`signed_receipts/` 对账。Host 在现有 `submission_receipts` 中保存待交付内容，按 job_id
恢复派发和查询，完成后只保留作业结果和私有签名证据。租约失效或超过 30 分钟未完成的提交
按失败结束。轮换密钥、改变验证环境或回退时先停止新提交并排空在途作业。
设置 `PROOFMESH_EXTERNAL_VERIFIER=0` 后重启会暂停派发和回写，已保存的结果仍可查询。

本地回归使用一次性 PostgreSQL 16 容器和 Lean 4.36.0。传入编译好的可执行文件路径。

```sh
python3 scripts/e2e_external_verifier.py "$HOST" "$VERIFIER_SERVER" "$WORKER" "$LEAN"
```
