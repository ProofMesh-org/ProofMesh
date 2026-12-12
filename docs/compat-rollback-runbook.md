# 跨仓独立回滚手册骨架（#277）

回滚路径与留痕格式。部署侧模板（systemd / Caddy / 双上游切换）以 #287 的
deploy/ 文档为准；本手册只承载验收级回滚步骤与留痕。

## 路径一：仅回退 web 静态制品

1. 记录当前组合 id 与 manifest 条目（`docs/compat-manifest.json`）。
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

### 先辨认两个构建

同一个 `worker_version` 和协议区间可能对应不同的程序。先记录来源提交、制品 SHA-256、字节数与协议。下面是 Windows x64、Git Bash、CPython 3.12.14、zlib 1.3.2 的本地结果，两个构建均报告 Worker 0.1.0、协议 [1, 1]。

| 来源 | 字节数 | 本次构建的 SHA-256 |
| --- | ---: | --- |
| A · dev `ec62542` | 113506 | `c5887fc231fa139144b1100e9d5f716b112fc6a367bdf4b259281b7bcd58ad40` |
| B · v3.0.0 `ef31e31` | 108310 | `2e31a65291f7d02d62762f24f68588ebba5da6c40c1fb6e0fdfcd890204d34be` |

用包含这两个提交的完整可信检出，在仓库根目录的独立 shell 运行。可设 `PYTHON` 指向 Python 3.11+ 的绝对路径。输出保存在新建的 `worker-check/`，请勿提交。只加载本地构建的帮助入口，按 A → B → A 核对启动与复原，任一步失败即停止。不同压缩库或检出换行可能影响摘要，表中数值仅用于复现实验。部署时以可信发布清单为准，同目录的摘要只能检查一致性。

```sh
set -eu
test ! -e worker-check
mkdir worker-check
root="$PWD/worker-check"
git clone -q --no-checkout . "$root/src"
a=ec625427d0eab7fc25b9e7fac02e2990e86e7fff
b=ef31e318d60a1030b9af24a958aa6f0e462f28d5
for ref in "$a" "$b"
do
  (
    cd "$root/src"
    git checkout -q --detach "$ref"
    test -z "$(git status --porcelain)"
    "${PYTHON:-python3}" scripts/build_worker.py --out "$root/$ref"
  )
done
for ref in "$a" "$b" "$a"
do
  (
    cd "$root/$ref"
    "${PYTHON:-python3}" -I - "$ref" <<'PY'
import hashlib, json, pathlib, sys
p = pathlib.Path
m = json.loads(p("worker-bundle.json").read_bytes())
data = p("worker.pyz").read_bytes()
sha = hashlib.sha256(data).hexdigest()
if (m["engine_commit"] != sys.argv[1] or m["artifact"] != "worker.pyz"
        or m["files"]["worker.pyz"]["size"] != len(data)
        or m["files"]["worker.pyz"]["sha256"] != sha
        or p("worker.pyz.sha256").read_text().strip() != sha):
    sys.exit("worker bundle mismatch")
print(m["engine_commit"], m["worker_version"], m["protocol"], len(data), sha)
PY
    "${PYTHON:-python3}" -I worker.pyz --help >/dev/null
  )
done
```

### 再验证隔离环境中的互通

1. 固定 Engine、数据库、Web 和 Client。为 A、B 分别登记[矩阵](compat-matrix.md)组合，保存实际提交、镜像摘要与制品清单。检查旧 Worker 是否满足目标 Host 的版本、协议和自检要求。旧版不获准时记失败并停止，不降低准入标准。
2. 使用合成任务，保留一条排队作业和一个有效的 Prover 租约。让 A 停止取新作业，等待已经领取的作业完成，再停止 A。确认同一身份没有并行的旧进程。
3. 只切换 Worker 到 B。核实进程实际加载的制品摘要、心跳和自检，确认排队作业可领取、完成并查回唯一回执，原 Prover 租约仍有效且代次不变。记录切换前后队列和回执数。
4. 同样排空后恢复 A，用新合成作业复查，并确认 B 完成的作业没有重新入队。失败时保留脱敏证据，恢复到最后已知可用制品，单独记录恢复结果。

矩阵驱动的 Worker 列若设 `worker_build: true` 会重新构建当前检出。检查旧包时在隔离副本将该行设为 `worker_build: false`，`worker_artifact` 指向 B 的 `worker.pyz`，保留相邻的 `.sha256` 文件。该列仅检查归档和可用的摘要。以上本地 A → B → A 没有连接 Host，不能据此登记跨版本互通通过。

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
