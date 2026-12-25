> **归档文档（历史留痕，不再维护）**：适用版本/基线 `#575 / c3218925`；现役替代入口见 [离线档案排查](../OFFLINE_ARCHIVE_INVESTIGATION.md)。

# 跨节点离线调查演练：25 小时样本、最近 24 小时对账

本演练验证发布的 `pm-archive-inspect` 对 Host、Worker、Gateway 本地卷的调查能力。测试驱动在临时目录生成合成归档，按 UTC 小时把活动文件重命名为封段，然后启动真正的 CLI 进程读取。容器版本运行相同查询与断言。25 小时指样本时间跨度，未运行 25 小时 staging，未启动真实 Worker、执行证明、写事务 outbox 或访问提交网关。

## 复跑

在仓库根目录运行；离线构建需要本机已有 Cargo 依赖。第一条测试不需要容器。第二条显式执行默认跳过的 Podman 用例，镜像须已在本地，名称或本地镜像 ID 可用 `PM_ARCHIVE_DRILL_IMAGE` 指定。

```sh
export CARGO_TARGET_DIR="$PWD/rust/target"
cargo test --locked --offline --manifest-path rust/Cargo.toml -p pm-tools \
  --test archive_drill -- --exact synthetic_cross_node_archive_drill --nocapture
podman image exists docker.io/library/debian:trixie
PM_ARCHIVE_DRILL_IMAGE=docker.io/library/debian:trixie \
  cargo test --locked --offline --manifest-path rust/Cargo.toml -p pm-tools \
  --test archive_drill -- --exact synthetic_cross_node_archive_drill_offline_container --ignored --nocapture
```

容器测试先检查本地镜像，再以 `--pull=never --network=none --read-only --cap-drop=all --security-opt=no-new-privileges` 启动 CLI。可执行文件、预期清单和三个卷均位于同一临时目录，通过 `/incident:ro,Z` 只读挂载。故障由测试驱动注入临时样本。容器随每次查询退出移除，测试结束自动释放临时目录。

## 从告警到回执

1. 三个节点各从 `2026-01-01T00:00:00Z` 起每分钟写一个稳定 ID，直至 `2026-01-02T01:00:00Z`，含首尾各 1,501 条。每个节点产生 25 个封段和编号 26 的活动段。
2. 最近 24 小时使用半开区间 `[2026-01-01T01:00:00Z, 2026-01-02T01:00:00Z)`，包含每节点分钟序号 60–1499，各 1,440 个。结束边界的活动段标记不计入窗口。预期清单从生产者键和计划时间生成，并加入六个 F1 任务事件 ID，不通过扫描归档生成。
3. 用 UTC 区间和预期清单对账，再按告警中的任务、作业和 trace 限定同一条链。以下是测试在容器中调用的参数，可用于已有的同布局合成快照。

```sh
/incident/inspect --node host=/incident/host --node worker=/incident/worker \
  --node gateway=/incident/gateway --from 2026-01-01T01:00:00Z \
  --until 2026-01-02T01:00:00Z --expected-ids /incident/expected.ids --limit 0
/incident/inspect --node host=/incident/host --node worker=/incident/worker \
  --node gateway=/incident/gateway --from 2026-01-01T01:00:00Z \
  --until 2026-01-02T01:00:00Z --task-id task-1 --job-id job-1 --trace-id trace-1
```

4. 六个事件都在各节点第 24 段：Host `host.accept → job.queued`，Worker `worker.claim → worker.complete`，Host `job.verified`，Gateway `gateway.receipt`。Worker 完成记录包含模拟执行耗时；验证通过及对外回执分别来自后两条记录。测试逐行核对规范化事件内容、节点别名和段号，校验回执的 `ACCEPTED` 状态及与 Host 相同的 outbox 摘要。该顺序来自合成样本的受控时钟，在真实事件中应同时核对关联字段。
5. 故障阶段仅删 Worker 第 10 段。其应有的分钟序号是 540–599，属于该日 UTC 09:00–09:59。测试逐个核对 60 个缺失 ID。Gateway 的应急槽提交字节置 1，重放原回执；活动段末尾增加一条非法 JSON 和一个无换行残尾。再次扫描后，校验原活动段字节未被修复或截断。

## 合成结果

本次实测基线 `d334790d1d40588d51e293b021b547c21de50c9f`，Linux、Rust 1.100.1、Podman 5.8.9。本地 Debian trixie 镜像 ID 为 `sha256:e94e0ef014004824e778a450941b2d74896bd1be7ebd5b31f0465134797c38c8`。原生进程和只读禁网容器的结果一致。

| 查询 / 输入 | CLI 退出码 | 实测证据 |
| --- | --- | --- |
| 三卷完整，按清单核对 | 0 | 4,320 个逐分钟 ID + 6 个任务链 ID，共 4,326 个唯一匹配，缺失和重复均为 0；各卷可见段号 1–26 |
| 同一任务、作业、trace | 0 | 六条记录，来自三个节点，最终回执状态 `ACCEPTED` |
| 完整卷，无此任务 | 1 | 0 匹配 |
| 注入三类故障后核对清单 | 3 | 4,267 个物理匹配、4,266 个唯一 ID；Worker 段缺口 `[10,10]`、60 个缺失 ID；Gateway 回执重复 1、坏行 1、残尾 1 |
| 缺失 Gateway 卷 | 4 | 输入错误 1，其他卷仍可读取；调查证据不完整 |

保留此表、运行命令、代码和镜像标识即可复核本次演练；完整 ID 清单由测试按固定规则重建。现场调查请使用只读快照及脱敏导出，不要对现场源卷执行这些故障注入步骤。
