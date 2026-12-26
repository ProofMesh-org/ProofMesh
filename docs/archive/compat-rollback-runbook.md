> **归档文档（历史留痕，不再维护）**：适用版本/基线 `#277 / #1014 / #1037`；现役替代入口见 [Host 数据库切换与回滚](../host-rollback.md)。

# 跨仓独立回滚手册骨架（#277）

回滚路径与留痕格式。部署侧模板（systemd / Caddy / 双上游切换）以 #287 的
deploy/ 文档为准；本手册只承载验收级回滚步骤与留痕。

## 路径一：仅回退 web 静态制品

1. 记录当前组合 id 与各侧版本清单。
2. 将 `proofmesh-web` 静态制品切到上一受支持版本（部署操作走 #287 模板）。
3. 验证：登录页与公开大屏可达、鉴权查询正常、Engine 与数据库未动。
4. 确认在途租约不失效（#277 正文要求：跨版本升级后在途租约保持有效）。
5. 留痕：日期、组合 id、操作、结果、验证命令输出。

## 路径二：仅回退 client 版本

1. 记录当前组合 id。
2. 将成员客户端切到上一版本（旧安装 URL 入口保留）。
3. 验证：旧安装 URL 可拉取、旧命令可用、登录与认领链路正常。
4. 留痕格式同路径一。

## 路径三：仅回退 Worker 制品

当前 Worker 是静态 Rust 二进制 `pm-worker`；Python Worker zipapp 及其打包器已随 #1014 退役，
旧版 A/B 构建核对脚本见该提交之前的本文件历史（`git show 639fd9a^:docs/compat-rollback-runbook.md`）。

### 先辨认两个构建

同一个 `worker_version` 和协议区间可能对应不同的程序（Python 与 Rust Worker 都报 0.1.0）。先记录来源提交、
`platform` / `architecture`、`pm-worker` 的 SHA-256、字节数与协议。发布包里的 `worker/pm-worker`、
`worker/pm-worker.sha256` 与 `worker/worker-bundle.json` 由
[build-host.yml](../.github/workflows/build-host.yml) 同次生成，回滚时三者必须来自同一个历史发布，不要混用。

在 Linux 上对 A、B 两个已解包的发布目录按 A → B → A 核对，任一步失败即停止：

```sh
set -eu
for dir in "$A" "$B" "$A"
do
  (
    cd "$dir/worker"
    sha256sum -c pm-worker.sha256
    ./pm-worker --version
    ./pm-worker --bundle-info | jq -e --slurpfile m worker-bundle.json \
      '.files["pm-worker"] == $m[0].files["pm-worker"] and .schema == 2'
  )
done
```

`--bundle-info` 只描述正在运行的二进制，不能认证下载来源；部署时须以可信发布记录中的 `sha256sum -c pm-worker.sha256` 摘要及 `worker-bundle.json` 为准（旧版 `--personal` 模式及 `select-personal-worker` / `deploy/Dockerfile.worker-rust` 已退役）。#1037 起 `pm-worker` 源码在
[ProofMesh-Verifier](https://github.com/ProofMesh-org/ProofMesh-Verifier)，回滚 Worker 时同时记录发布所用的 `verifier.commit`（见 `tests/cross_repo/workbenches-v1.json`）。

### 再验证隔离环境中的互通

1. 固定 Engine、数据库、Web 和 Client。为 A、B 分别登记版本组合，保存实际提交、镜像摘要与制品清单。检查旧 Worker 是否满足目标 Host 的版本、协议和自检要求。旧版不获准时记失败并停止，不降低准入标准。
2. 使用合成任务，保留一条排队作业和一个有效的 Prover 租约。让 A 停止取新作业，等待已经领取的作业完成，再停止 A。确认同一身份没有并行的旧进程。
3. 只切换 Worker 到 B。核实进程实际加载的制品摘要、心跳和自检，确认排队作业可领取、完成并查回唯一回执，原 Prover 租约仍有效且代次不变。记录切换前后队列和回执数。
4. 同样排空后恢复 A，用新合成作业复查，并确认 B 完成的作业没有重新入队。失败时保留脱敏证据，恢复到最后已知可用制品，单独记录恢复结果。

以上本地 A → B → A 没有连接 Host，不能据此登记跨版本互通通过。

## 留痕格式

```text
date: <ISO8601>
combination: <manifest id>
path: web-static | client | worker | engine
scope: local-artifact | staging
action: <一句话操作>
result: pass | fail
evidence: <验证命令与输出所在路径或链接>
```

## 与 #317 的关系

#317 DoD4 的「<10s 一键回滚演练」是 Engine 侧灰度回滚（Nginx upstream /
环境变量开关），与本手册的跨仓制品回滚是两条独立路径；演练留痕各自记录，
不互相替代。
